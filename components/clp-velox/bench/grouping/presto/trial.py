#!/usr/bin/env python3
"""Runs the SQL forms of forms.json on a running Presto cluster: plan, times, rows, memory. Started by trial.sh.

One plan and one warm-up run per form, then --repeat rounds in which the forms run in a shuffled order. An error is
recorded and the trial goes on, unless a worker is lost. --only Q8:plan,Q9 selects forms. --full FILE.jsonl.gz runs each
selected form once more without its ORDER BY and LIMIT and writes all rows, for the comparison with the truth.
"""

import argparse
import gzip
import json
import os
import random
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
EARLIER = Path(os.environ["EARLIER"])
sys.path[:0] = [str(EARLIER / "runner"), str(EARLIER / "presto")]
from adapters.base import container_pids, containers  # noqa: E402
from check import details  # noqa: E402
from client import DEFAULT_URL, Client, PrestoError  # noqa: E402
from run import ClockSteps, MemorySampler, WorkerCgroups  # noqa: E402


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--only", default="")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--full", type=Path)
    parser.add_argument("--output", type=Path, required=True, help="new directory")
    args = parser.parse_args()
    args.output.mkdir(parents=True)
    wanted = [w.split(":") for w in args.only.split(",") if w]
    forms = [(q, f, sql) for q, by_name in json.loads((HERE / "forms.json").read_text())["queries"].items()
             for f, sql in by_name.items() if not wanted or [q] in wanted or [q, f] in wanted]
    services = containers(os.environ["PRESTO_PROJECT"])
    workers = [ids[0] for name, ids in sorted(services.items()) if name.startswith("worker-")]
    pids = {"workers": [container_pids(c) for c in workers],
            "control": [p for name, ids in services.items() if not name.startswith("worker-") for c in ids
                        for p in container_pids(c)]}
    client, steps, longest = Client(DEFAULT_URL, 300), ClockSteps(), {}
    results = (args.output / "runs.jsonl").open("x")

    def run(query: str, form: str, sql: str, phase: str, number: int):
        waited = steps.wait(1.2 * longest.get((query, form), 4) + 0.2)
        cgroups, memory = WorkerCgroups(pids["workers"]), MemorySampler(pids)
        line, result = {"query": query, "form": form, "phase": phase, "round": number, "sql": sql,
                        "waited_for_clock_step_seconds": round(waited, 3)}, None
        try:
            result = client.run(sql)
            longest[query, form] = max(result.seconds, longest.get((query, form), 0))
            line |= {"seconds": result.seconds, "engine_seconds": result.engine_seconds, "types": [t for _, t in result.columns],
                     "num_rows": len(result.rows), "rows": result.rows if len(result.rows) <= 1000 else None, "error": None}
        except PrestoError as e:
            line |= {"seconds": None, "error": str(e)}
        line["memory_bytes"], line["worker_cgroups"] = memory.stop(), cgroups.stop()
        if result:
            line["details"] = details(client.info(result.query_id))
        line["active_workers"] = client.active_workers()
        results.write(json.dumps(line, default=str) + "\n")
        results.flush()
        counts = line["worker_cgroups"]
        print(f"{phase:8} {number} {query} {form:14} {line['seconds'] or 0:7.3f} s  {line.get('num_rows')} rows"
              f"  largest worker peak {line['memory_bytes']['largest_worker_peak'] / 2**20:.0f} MiB,"
              f" container {counts.get('largest_peak_since_start_bytes', 0) / 2**20:.0f} MiB,"
              f" limit hits {counts.get('limit_hits')}, OOM {counts.get('oom_kills')}  {line['error'] or ''}", flush=True)
        if counts.get("lost_workers") or counts.get("oom_kills") or line["active_workers"] != len(workers):
            raise SystemExit("a worker was lost")
        return result

    with (args.output / "plans.txt").open("x") as plans:
        for query, form, sql in forms:
            try:
                plan = client.run("EXPLAIN (TYPE DISTRIBUTED) " + sql).rows[0][0]
            except PrestoError as e:
                plan = f"ERROR {e}"
            print(f"== {query} {form}: {sql}\n{plan}\n", file=plans, flush=True)
    for query, form, sql in forms:
        run(query, form, sql, "warm-up", 0)
    rng = random.Random(args.seed)
    for number in range(args.repeat):
        for query, form, sql in rng.sample(forms, len(forms)):
            run(query, form, sql, "measured", number)
    if args.full:
        with gzip.open(args.full, "xt", compresslevel=1) as f:
            for query, form, sql in forms:
                everything = re.sub(r" ORDER BY .* LIMIT \d+$", "", sql)
                result = run(query, form, everything, "full", 0)
                if result:
                    f.writelines(json.dumps([f"{query}:{form}", *row]) + "\n" for row in result.rows)
    return 0


if __name__ == "__main__":
    sys.exit(main())
