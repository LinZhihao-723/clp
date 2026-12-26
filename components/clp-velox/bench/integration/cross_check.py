#!/usr/bin/env python3
"""Compares the expected results of generate.py with those of the benchmark's oracle.

  python3 -I cross_check.py <directory of generate.py> <ndjson-oracle>
"""
import json
import math
import pathlib
import subprocess
import sys


def main() -> int:
    directory = pathlib.Path(sys.argv[1])
    queries = json.loads((directory / "queries.json").read_text())
    lines = "".join(path.read_text() for path in sorted(directory.glob("*.jsonl")))
    requests = []
    for query in queries:
        where = [query["where"]] if query["where"] else []
        where += [f"t >= {query['begin_ts']}"] if "begin_ts" in query else []
        where += [f"t <= {query['end_ts']}"] if "end_ts" in query else []
        columns = {spec[spec.index("(") + 1:-1].rpartition(":")[0] for spec in query["aggregates"]}
        # The oracle can't address a key with a dot.
        requests.append({"id": query["id"], "where": " AND ".join(f"({part})" for part in where) or None,
                         "fields": sorted(column for column in columns if column and "\\" not in column)})
    (directory / "oracle-queries.txt").write_text("".join(json.dumps(request) + "\n" for request in requests))
    output = subprocess.run([sys.argv[2], "--raw", "--queries", str(directory / "oracle-queries.txt")],
                            input=lines, capture_output=True, text=True, check=True).stdout
    results = {result["id"]: result for result in json.loads(output)["queries"]}

    num_values = num_failed = num_skipped = 0
    for query in queries:
        result = results[query["id"]]
        for spec, expected in zip(query["aggregates"], query["expected"]):
            function, argument = spec[:-1].split("(")
            path, _, kind = argument.rpartition(":")
            if argument == "*":
                actual = result["rows"]
            elif "\\" in path or "error" in expected:
                num_skipped += 1
                continue
            else:
                field = result["fields"][path]
                field = field.get("float", {"count": 0}) if kind == "double" else field
                actual = field.get(function)
            value = expected["value"]
            if kind == "timestamp" and function != "count" and actual is not None:
                actual *= 1_000_000
            if isinstance(value, float) and not math.isfinite(value):
                # The oracle adds in the order of the logs, and JSON has no infinity.
                is_ok = actual is None
            elif isinstance(value, float) and actual is not None:
                # serde_json parses numbers with many digits up to one unit in the last place off.
                is_ok = abs(actual - value) <= expected.get("tolerance", 0) + math.ulp(value)
            else:
                is_ok = actual == value
            num_values += 1
            num_failed += not is_ok
            if not is_ok:
                print(f"DIFFERENT {query['id']} {spec}: {value!r}, ndjson-oracle {actual!r}")
    print(f"{num_values} values compared, {num_failed} different, {num_skipped} that ndjson-oracle can't compute")
    return 1 if num_failed else 0


if __name__ == "__main__":
    sys.exit(main())
