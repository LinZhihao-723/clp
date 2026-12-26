#!/usr/bin/env python3
"""Prints the tables of a benchmark as Markdown. All times are averages of the measured runs.

Usage: report.py [--library check_library.jsonl] <results.jsonl or directory of all.sh...>
"""

import argparse
import json
import math
from collections import defaultdict
from pathlib import Path

STEPS = ("open", "table", "filter", "column", "aggregation")
STEP_NAMES = {"open": "open", "table": "tables", "filter": "filter", "column": "vectors", "aggregation": "aggregation"}


def mean(values: list[float]) -> float:
    return math.fsum(values) / len(values)


def ms(value: float | None) -> str:
    if value is None:
        return ""
    return f"{value:,.0f}" if value >= 100 else f"{value:.1f}"


def print_table(header: list[str], rows: list[list[str]]) -> None:
    print("| " + " | ".join(header) + " |")
    print("| " + " | ".join(["---"] * len(header)) + " |")
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def spread_note(seconds: list[float]) -> str:
    if max(seconds) <= 1.1 * min(seconds):
        return ""
    return f"runs {ms(min(seconds) * 1e3)} to {ms(max(seconds) * 1e3)}"


def order_key(query: str) -> tuple:
    order = ["A1", "A2", "A3", "A4", "A5", "A6", "F1", "F2", "F6", "F7", "F8", "V1", "T1", "T2", "E1", "M1"]
    base = query.split(":")[0]
    return (order.index(base) if base in order else len(order), query)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--library", type=Path)
    parser.add_argument("results", type=Path, nargs="*")
    args = parser.parse_args()
    paths = []
    for path in args.results:
        paths += sorted(path.glob("*.jsonl")) if path.is_dir() else [path]
    for path in [p for p in paths if p.name == "library.jsonl"]:
        paths.remove(path)
        args.library = path
    runs = [json.loads(line) for path in paths for line in path.open()]
    if bad := [r for r in runs if r["verdict"] != "ok"]:
        raise SystemExit(f"{len(bad)} runs are wrong or failed, the first: {bad[0]['query']} {bad[0]['error']}")
    groups = defaultdict(list)
    for r in runs:
        if r["phase"] == "measured":
            groups[(r["session"], r["engine"]["name"], r["resources"]["workers"], r["variant"], r["scenario"],
                    r["form"], r["query"])].append(r)

    print(f"{len(runs)} runs with warm-up, all values as expected. Times in ms.\n")
    for session, engine, workers, tested in sorted({(r["session"], r["engine"]["name"], r["resources"]["workers"],
                                                     r["engine"]["tested"]) for r in runs}):
        print(f"### {session}: {engine}{'' if tested else ' (UNTESTED ADAPTER)'}, {workers} workers\n")
        mine = {k[3:]: v for k, v in groups.items() if k[0] == session}
        if engine != "clp-velox":
            rows = [[q, f, v, s, ms(mean([r["seconds"] for r in g]) * 1e3), str(len(g)),
                     spread_note([r["seconds"] for r in g])]
                    for (v, s, f, q), g in sorted(mine.items(), key=lambda i: (i[0][0], i[0][1], order_key(i[0][3])))]
            print_table(["Query", "Form", "Variant", "Cache", "End to end", "Runs", "Note"], rows)
            continue
        hot = {k: v for k, v in mine.items() if k[1] == "hot"}
        rows, parts_rows = [], []
        for (variant, _, form, query), g in sorted(hot.items(), key=lambda i: (order_key(i[0][3]), i[0][0] != "velox")):
            library = {k: mean([r["details"]["library"][k] for r in g]) for k in g[0]["details"]["library"]}
            seconds = [r["seconds"] for r in g]
            total = mean(seconds) * 1e3
            cold = mine.get((variant, "cold", form, query))
            steps = [library[f"{s}_ms"] for s in STEPS]
            rows.append([query, variant, ms(total), ms(mean([r["seconds"] for r in cold]) * 1e3) if cold else "",
                         ms(library["total_ms"]), ms(library["total_ms"] / workers), ms(library["longest_ms"]),
                         ms(total - library["total_ms"] / workers), *map(ms, steps),
                         ms(library["total_ms"] - sum(steps)), spread_note(seconds)])
            parts = [r["details"]["breakdown_ms"] for r in g if r["details"]["breakdown_ms"]]
            if parts:
                averages = {k: mean([p[k] for p in parts]) for k in parts[0]}
                client = sum(averages[k] for k in ("resolve_types", "select_archives", "submit", "start_job_and_poll",
                                                   "read_values", "client_pipe"))
                parts_rows.append([query, variant, ms(sum(averages.values())), ms(client),
                                   *(ms(averages[k]) for k in ("wait_for_first_task", "start_task", "library",
                                                               "task_outside_library", "report", "wait_for_next_task",
                                                               "idle_at_end"))])
        if rows:
            print("End to end (hot, and cold where measured) and the library's part. The library's steps are sums over"
                  " all tasks; `/ workers` is their share of the elapsed time.\n")
            print_table(["Query", "Row filter", "End to end", "Cold", "Library sum", "Library / workers", "Longest task",
                         "Outside of the library", *(STEP_NAMES[s] for s in STEPS), "rest", "Note"], rows)
            print("Where the end-to-end time goes, averaged over the workers. The parts add up to it. Without the runs"
                  " in which the wall clock jumped, so the first column can differ a little from the table above.\n")
            print_table(["Query", "Row filter", "End to end", "Client", "Wait for first task", "Start tasks", "Library",
                         "Task outside of library", "Report", "Wait for next task", "Idle at the end"], parts_rows)
        elif mine:
            print_table(["Query", "Row filter", "Cold"], [
                [q, v, ms(mean([r["seconds"] for r in g]) * 1e3)] for (v, _, _, q), g in sorted(mine.items())])

    counts = sorted({key[2] for key in groups if key[0].startswith("scaling-")})
    if len(counts) > 1:
        print("### Scaling\n")
        scaling = defaultdict(dict)
        for (session, _, workers, variant, scenario, _, query), g in groups.items():
            if session.startswith("scaling-") and scenario == "hot":
                scaling[(query, variant)][workers] = (
                    mean([r["seconds"] for r in g]) * 1e3, mean([r["details"]["library"]["total_ms"] for r in g]))
        rows = []
        for (query, variant), by_count in sorted(scaling.items(), key=lambda i: (order_key(i[0][0]), i[0][1] != "velox")):
            base = by_count[counts[0]]
            rows.append([query, variant, *(ms(by_count[c][0]) for c in counts),
                         *(f"{base[0] / by_count[c][0]:.1f}" for c in counts[1:]), *(ms(by_count[c][1]) for c in counts)])
        print("End to end, the speed-up against the smallest number of workers, and the sum of the library's times.\n")
        print_table(["Query", "Row filter", *(f"{c} workers" for c in counts), *(f"Speed-up {c}" for c in counts[1:]),
                     *(f"Library sum, {c}" for c in counts)], rows)

    memory = [r for r in runs if r["phase"] == "measured" and r["memory_bytes"]["workers_peak"]]
    if memory:
        print("### Memory\n")
        rows = []
        for key in sorted({(r["resources"]["workers"], r["variant"], r["scenario"]) for r in memory}):
            g = [r["memory_bytes"] for r in memory
                 if (r["resources"]["workers"], r["variant"], r["scenario"]) == key]
            rows.append([str(key[0]), key[1], key[2], *(f"{max(m[k] for m in g) / 2**20:,.0f}"
                                                        for k in ("largest_worker_peak", "workers_peak", "peak"))])
        print("Largest resident memory of any measured run, in MiB.\n")
        print_table(["Workers", "Row filter", "Cache", "One worker", "All workers together", "All processes"], rows)

    if args.library:
        print("### The library alone: one thread, no Spider, page cache warm\n")
        groups = defaultdict(list)
        for line in args.library.open():
            r = json.loads(line)
            if not r["is_equal"]:
                raise SystemExit(f"{r['query']} is wrong in {args.library}")
            groups[(r["query"], r["row_filter"])].append(r)
        rows = []
        for (query, row_filter), g in sorted(groups.items(), key=lambda i: (order_key(i[0][0]), i[0][1] != "velox")):
            total = mean([r["total_nanos"] for r in g]) / 1e6
            steps = [mean([r[f"{s}_nanos"] for r in g]) / 1e6 for s in STEPS]
            rows.append([query, row_filter, ms(total), *map(ms, steps), ms(total - sum(steps)), str(len(g)),
                         spread_note([r["total_nanos"] / 1e9 for r in g])])
        print_table(["Query", "Row filter", "Total", *(STEP_NAMES[s] for s in STEPS), "rest", "Runs", "Note"], rows)


if __name__ == "__main__":
    main()
