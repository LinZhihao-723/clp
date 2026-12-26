#!/usr/bin/env python3
"""
Runs the benchmark queries over a directory of archives through the C interface of
libclp_velox.so, merges the partial results and compares them with the expected values.

Usage: python3 -I check_library.py [options] <libclp_velox.so> <archives dir> [query ID...]
"""

import argparse
import ctypes
import json
import math
import statistics
import sys
import time
from pathlib import Path

SOURCE_FILESYSTEM = 0
HAS_BEGIN, HAS_END, FILTER_ROWS_IN_CLP_S = 1, 2, 8
ABI_VERSION = 4
LOG_LEVEL_WARNING = 1
TYPES = {"BIGINT": 0, "DOUBLE": 1, "TIMESTAMP": 2}
FUNCTIONS = {"count": 0, "sum": 1, "min": 2, "max": 3}
KIND_INT64, KIND_FLOAT64 = 1, 2


class String(ctypes.Structure):
    _fields_ = [("data", ctypes.c_char_p), ("size", ctypes.c_uint64)]


class Error(ctypes.Structure):
    _fields_ = [
        ("message", ctypes.c_char_p),
        ("capacity", ctypes.c_uint64),
        ("size", ctypes.c_uint64),
    ]


class InitOptions(ctypes.Structure):
    _fields_ = [
        ("log_level", ctypes.c_int32),
        ("reserved", ctypes.c_int32),
        ("max_free_memory", ctypes.c_uint64),
    ]


class Archive(ctypes.Structure):
    _fields_ = [
        ("source", ctypes.c_int32),
        ("reserved", ctypes.c_int32),
        ("location", String),
        ("archive_id", String),
    ]


class Column(ctypes.Structure):
    _fields_ = [("path", String), ("type", ctypes.c_int32), ("reserved", ctypes.c_int32)]


class Aggregate(ctypes.Structure):
    _fields_ = [("function", ctypes.c_int32), ("column", ctypes.c_int32)]


class Request(ctypes.Structure):
    _fields_ = [
        ("archive", Archive),
        ("query", String),
        ("begin_millisecs", ctypes.c_int64),
        ("end_millisecs", ctypes.c_int64),
        ("flags", ctypes.c_uint32),
        ("batch_rows", ctypes.c_uint32),
        ("columns", ctypes.POINTER(Column)),
        ("num_columns", ctypes.c_uint64),
        ("aggregates", ctypes.POINTER(Aggregate)),
        ("num_aggregates", ctypes.c_uint64),
    ]


class Value(ctypes.Structure):
    _fields_ = [
        ("kind", ctypes.c_int32),
        ("reserved", ctypes.c_int32),
        ("int64_value", ctypes.c_int64),
        ("float64_value", ctypes.c_double),
    ]


STAT_NAMES = (
    "num_schemas_matched",
    "num_schemas_scanned",
    "num_rows_scanned",
    "num_rows_matched",
    "num_batches",
    "total_nanos",
    "open_nanos",
    "table_nanos",
    "filter_nanos",
    "column_nanos",
    "aggregation_nanos",
    "num_schemas_counted",
    "num_values_viewed",
    "num_values_copied",
    "num_table_bytes_decompressed",
    "num_table_bytes_read",
)


class Stats(ctypes.Structure):
    _fields_ = [(name, ctypes.c_uint64) for name in STAT_NAMES]


def to_string(text):
    data = text.encode()
    return String(data, len(data))


def merge(function, current, value):
    if value is None:
        return current
    if current is None:
        return value
    if function in ("count", "sum"):
        return current + value
    return min(current, value) if function == "min" else max(current, value)


def equals(actual, expected):
    if isinstance(expected, float) and actual is not None:
        return math.isclose(actual, expected, rel_tol=1e-9)
    return actual == expected


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("library")
    parser.add_argument("archives")
    parser.add_argument("query_ids", nargs="*", metavar="query ID")
    parser.add_argument("--row-filter", choices=("velox", "clp-s", "both"), default="both")
    parser.add_argument("--runs", type=int, default=1, help="Times are the average of the runs.")
    parser.add_argument("--batch-rows", type=int, default=0, help="0 is the library's default.")
    parser.add_argument("--max-free-memory", type=int, default=0, help="Bytes. 0 leaves malloc unchanged.")
    parser.add_argument("--queries", type=Path, default=Path(__file__).parent.parent / "queries.json")
    parser.add_argument("--output", type=Path, help="Appends one JSON object per run to this file.")
    return parser.parse_args()


def read_clocks():
    """The clock of all times, and the one that the kernel adjusts, both in nanoseconds."""
    return tuple(time.clock_gettime_ns(c) for c in (time.CLOCK_MONOTONIC_RAW, time.CLOCK_MONOTONIC))


class UnsupportedError(RuntimeError):
    pass


class Library:
    def __init__(self, path, max_free_memory):
        self.library = ctypes.CDLL(path)
        self.buffer = ctypes.create_string_buffer(4096)
        self.error = Error(ctypes.cast(self.buffer, ctypes.c_char_p), len(self.buffer), 0)
        if self.library.clp_velox_abi_version() != ABI_VERSION:
            raise RuntimeError("the library has another version of the interface")
        options = InitOptions(LOG_LEVEL_WARNING, 0, max_free_memory)
        self.check(self.library.clp_velox_init(ctypes.byref(options), ctypes.byref(self.error)))

    def check(self, status):
        if status != 0:
            message = f"status {status}: {self.buffer.raw[: self.error.size].decode()}"
            raise (UnsupportedError if status == 3 else RuntimeError)(message)

    def run(self, query, archives, row_filter, batch_rows):
        """Aggregates all archives. Returns the merged values and the sums of the statistics."""
        paths = []
        aggregates = []
        for aggregate in query["aggregates"]:
            column_idx = -1
            if aggregate["column"] is not None:
                column = (aggregate["column"], TYPES[aggregate["column_type"]])
                if column not in paths:
                    paths.append(column)
                column_idx = paths.index(column)
            aggregates.append(Aggregate(FUNCTIONS[aggregate["function"]], column_idx))
        columns = (Column * len(paths))(*(Column(to_string(p), t, 0) for p, t in paths))
        aggregates = (Aggregate * len(aggregates))(*aggregates)
        time_range = query["time_range_ms"] or {}
        begin_ms, end_ms = time_range.get("begin"), time_range.get("end")
        flags = (
            (HAS_BEGIN if begin_ms is not None else 0)
            | (HAS_END if end_ms is not None else 0)
            | (FILTER_ROWS_IN_CLP_S if row_filter == "clp-s" else 0)
        )

        merged = [None] * len(aggregates)
        totals = dict.fromkeys(STAT_NAMES, 0)
        for archive in archives:
            request = Request(
                Archive(SOURCE_FILESYSTEM, 0, to_string(str(archive)), to_string(archive.name)),
                to_string(query["kql"]),
                begin_ms or 0,
                end_ms or 0,
                flags,
                batch_rows,
                columns,
                len(columns),
                aggregates,
                len(aggregates),
            )
            values = (Value * len(aggregates))()
            stats = Stats()
            self.check(
                self.library.clp_velox_aggregate_archive(
                    ctypes.byref(request),
                    values,
                    ctypes.c_uint64(len(values)),
                    ctypes.byref(stats),
                    ctypes.byref(self.error),
                )
            )
            for name in STAT_NAMES:
                totals[name] += getattr(stats, name)
            for i, value in enumerate(values):
                partial = {KIND_INT64: value.int64_value, KIND_FLOAT64: value.float64_value}.get(
                    value.kind
                )
                merged[i] = merge(query["aggregates"][i]["function"], merged[i], partial)
        return merged, totals


def main():
    args = parse_args()
    library = Library(args.library, args.max_free_memory)
    queries = json.loads(args.queries.read_text())["queries"]
    archives = sorted(Path(args.archives).iterdir())
    row_filters = ("clp-s", "velox") if args.row_filter == "both" else (args.row_filter,)
    output = args.output.open("a") if args.output else None
    num_failed = 0
    clock_rates = []
    for query in queries:
        if args.query_ids and query["id"] not in args.query_ids:
            continue
        expected = query["expected"]
        runs = {row_filter: [] for row_filter in row_filters}
        for run_idx in range(args.runs):
            for row_filter in row_filters:
                name = f"{query['id']} {row_filter}"
                begin = read_clocks()
                try:
                    values, stats = library.run(query, archives, row_filter, args.batch_rows)
                except UnsupportedError as e:
                    # Velox doesn't filter strings, and only those queries may be refused.
                    is_ok = row_filter == "velox" and '"' in query["kql"]
                    num_failed += not is_ok
                    if run_idx == 0:
                        print(f"{name} {'refused' if is_ok else 'REFUSED'}: {e}", flush=True)
                    continue
                elapsed, adjusted = (e - b for b, e in zip(begin, read_clocks(), strict=True))
                clock_rates.append(adjusted / elapsed)
                if stats["total_nanos"] > elapsed:
                    num_failed += 1
                    print(f"{name} WRONG TIME: {stats['total_nanos']} of {elapsed} ns", flush=True)
                is_equal = stats["num_rows_matched"] == expected["matched_events"] and all(
                    equals(a, e) for a, e in zip(values, expected["values"], strict=True)
                )
                if not is_equal:
                    num_failed += 1
                    print(
                        f"{name} DIFFERENT: {values}, expected {expected['values']};"
                        f" {stats['num_rows_matched']} rows, expected {expected['matched_events']}",
                        flush=True,
                    )
                runs[row_filter].append(stats)
                if output:
                    record = {
                        "query": query["id"],
                        "row_filter": row_filter,
                        "run": run_idx,
                        "batch_rows": args.batch_rows,
                        "max_free_memory": args.max_free_memory,
                        "is_equal": is_equal,
                        "values": values,
                        "elapsed_nanos": elapsed,
                        "monotonic_per_raw": adjusted / elapsed,
                        **stats,
                    }
                    output.write(json.dumps(record) + "\n")
                    output.flush()
        for row_filter, all_stats in runs.items():
            if not all_stats:
                continue
            parts = [
                f"{name.removesuffix('_nanos')}"
                f" {statistics.mean(stats[name] for stats in all_stats) / 1e6:.0f}"
                for name in STAT_NAMES
                if name.endswith("_nanos")
            ]
            stats = all_stats[0]
            print(
                f"{query['id']} {row_filter}: {stats['num_rows_matched']} of"
                f" {stats['num_rows_scanned']} rows; tables {stats['num_schemas_scanned']} read,"
                f" {stats['num_schemas_counted']} counted; values {stats['num_values_viewed']}"
                f" viewed, {stats['num_values_copied']} copied; table bytes"
                f" {stats['num_table_bytes_read']} read, {stats['num_table_bytes_decompressed']}"
                f" decompressed; ms: {', '.join(parts)}",
                flush=True,
            )
    if clock_rates:
        print(f"CLOCK_MONOTONIC / CLOCK_MONOTONIC_RAW: {min(clock_rates):.4f} to {max(clock_rates):.4f}")
    print(f"{num_failed} failed")
    return 1 if num_failed else 0


if __name__ == "__main__":
    sys.exit(main())
