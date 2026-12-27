#!/usr/bin/env python3
"""Runs the queries on a running cluster and compares every value with the expected one. Exit code 1 if any differs.

Usage: check.py [--plain] [--workers 8] [--repeat N] [--output results.jsonl] [--plans plans.txt] [query IDs...]

--plain ignores sql-overrides.json. The times are from single runs without any preparation: a check, not a benchmark.
"""

import argparse
import json
import re
import sys

from client import DEFAULT_URL, Client, PrestoError, load_overrides, load_queries, sql_of


def verdict(query: dict, result) -> str:
    expected = query["expected"]["values"]
    if len(result.rows) != 1:
        return f"MISMATCH: {len(result.rows)} rows"
    row = result.rows[0]
    if len(row) != len(expected):
        return f"MISMATCH: {len(row)} columns"
    types = [t for _, t in result.columns]
    if any(t != "bigint" for t in types):
        return f"MISMATCH: types {types}"
    if any(type(a) is not type(b) or a != b for a, b in zip(row, expected)):
        return f"MISMATCH: expected {expected}"
    return "ok"


def millis(duration: str) -> float:
    number, unit = re.fullmatch(r"([0-9.]+)([a-zA-Zµ]+)", duration).groups()
    factors = {"ns": 1e-6, "us": 1e-3, "µs": 1e-3, "ms": 1, "s": 1e3, "m": 6e4, "h": 3.6e6, "d": 8.64e7}
    return round(float(number) * factors[unit], 3)


def scan_stage(info: dict) -> dict | None:
    """The stage that reads the archives: the one without another stage below it."""
    stage = info.get("outputStage")
    while stage and stage.get("subStages"):
        stage = stage["subStages"][0]
    return stage


def details(info: dict) -> dict:
    stats = info["queryStats"]
    out = {
        k: millis(str(stats[k]))
        for k in ("elapsedTime", "queuedTime", "dispatchingTime", "semanticAnalyzingTime", "totalPlanningTime", "executionTime",
                  "totalCpuTime", "totalScheduledTime")
        if k in stats
    }
    out = {f"{k}_ms": v for k, v in out.items()}
    if scheduler := stats.get("runtimeStats", {}).get("createSchedulerTimeNanos"):
        out["createSchedulerTime_ms"] = round(scheduler["sum"] / 1e6, 3)
    stage = scan_stage(info)
    if stage:
        run = stage["latestAttemptExecutionInfo"]
        out["splits"] = run["stats"]["completedSplits"]
        out["scanned_rows"] = run["stats"]["rawInputPositions"]
        out["splits_per_worker"] = {t["nodeId"]: t["stats"]["completedSplits"] for t in run["tasks"]}
        out["scan_drivers"] = sum(o["totalDrivers"] for o in run["stats"]["operatorSummaries"]
                                  if o["operatorType"] == "TableScanOperator")
    return out


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", default=DEFAULT_URL)
    parser.add_argument("--plain", action="store_true")
    parser.add_argument("--workers", type=int, default=8)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--output")
    parser.add_argument("--plans")
    parser.add_argument("ids", nargs="*")
    args = parser.parse_args()
    client = Client(args.url)
    overrides = {} if args.plain else load_overrides()
    queries = [q for q in load_queries() if not args.ids or q["id"] in args.ids]
    if missing := set(args.ids) - {q["id"] for q in queries}:
        sys.exit(f"unknown queries: {sorted(missing)}")
    if (active := client.active_workers()) != args.workers:
        sys.exit(f"{active} active workers instead of {args.workers}")
    output = open(args.output, "a") if args.output else None
    plans = open(args.plans, "a") if args.plans else None
    bad = 0
    for number in range(args.repeat):
        for query in queries:
            sql = sql_of(query, overrides)
            line = {"query": query["id"], "run": number, "override": query["id"] in overrides, "sql": sql}
            try:
                result = client.run(sql)
                line |= {"verdict": verdict(query, result), "values": result.rows[0] if result.rows else None,
                         "seconds": round(result.seconds, 4), "engine_seconds": result.engine_seconds}
                line["details"] = details(client.info(result.query_id))
                if plans and number == 0:
                    plan = client.run("EXPLAIN (TYPE DISTRIBUTED) " + sql).rows[0][0]
                    print(f"== {query['id']}: {sql}\n{plan}", file=plans, flush=True)
            except PrestoError as e:
                line |= {"verdict": "ERROR", "error": str(e)}
            bad += line["verdict"] != "ok"
            time = f"{line['seconds']:8.3f} s" if "seconds" in line else " " * 10
            print(f"{query['id']:3} {time}  {line['verdict']}  {line.get('error') or line.get('values')}", flush=True)
            if output:
                print(json.dumps(line, default=str), file=output, flush=True)
    if (active := client.active_workers()) != args.workers:
        sys.exit(f"{active} active workers at the end instead of {args.workers}")
    print(f"{len(queries) * args.repeat - bad} of {len(queries) * args.repeat} runs as expected")
    sys.exit(bad != 0)


if __name__ == "__main__":
    main()
