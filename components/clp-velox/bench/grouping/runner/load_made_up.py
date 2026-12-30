#!/usr/bin/env python3
"""No engine, to test load.py: answers like `clp-aggregate --stdin` from queries.json, or like ../load-client with --shared.

LOAD_FAULTS=<kind>:<number>,... falsifies an answer: a kind of `falsify` in adapters/made_up.py, or `hang` (no answer),
`end` (the process ends), `garbage` (no JSON), `unready` (doesn't connect). The number is that of the process and means
its first answer. With --shared it is that of the query, and for `unready` that of the process.
"""
import json
import os
import random
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from adapters.made_up import falsify, normal  # noqa: E402

client, is_shared = os.environ["LOAD_CLIENT"], "--shared" in sys.argv
faults = dict(reversed(f.split(":")) for f in os.environ.get("LOAD_FAULTS", "").split(",") if f)
if faults.get(client) == "unready":
    sys.exit("made up")
queries = {q["id"]: q for q in json.loads((HERE.parent / "queries.json").read_text())["queries"]}
known = {normal(r["request"]): queries[r["id"]] for r in map(json.loads, (HERE / "requests.jsonl").read_text().splitlines())}
lock = threading.Lock()


def say(text: str) -> None:
    with lock:
        print(text, flush=True)


def answer(line: str, number: str, fault: str | None) -> None:
    request = json.loads(line)
    query = known[normal(request)]
    time.sleep(random.uniform(0, 0.3))
    rows = [[None if v is None else str(v) for v in row] for row in query["expected"]["rows"]]
    names = [*request.get("group_by", []), *request["aggregates"]]
    out = {"format": 1, "status": "succeeded", "error": None, "spider_job_id": number, "num_archives": 66,
           "columns": [{"name": n, "type": t} for n, t in zip(names, query["types"], strict=True)], "rows": rows,
           "times_us": {"query": 9}, "poll_interval_ms": 1}
    if fault == "hang":
        time.sleep(3600)
    elif fault == "end":
        os._exit(1)
    elif fault and fault != "garbage":
        falsify(fault, out)
    text = "not JSON" if fault == "garbage" else json.dumps(out)
    say(f"{number} {text}" if is_shared else text)


say(json.dumps({"format": 1, "status": "ready"}))
for line in sys.stdin:
    if is_shared:
        number, _, request = line.partition(" ")
        threading.Thread(target=answer, args=(request, number, faults.get(number)), daemon=True).start()
    else:
        answer(line, client, faults.pop(client, None))
