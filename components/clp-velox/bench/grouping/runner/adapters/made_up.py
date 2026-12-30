"""No engine: answers our engine's requests from queries.json, in the format of `clp-aggregate`, to test the runner.

FAULT=<kind>:<query> falsifies one answer, see `falsify`. FAULT_AT is the number of the run of that query, from 0.
FAULT_SESSION limits it to sessions whose state directory begins with it. SLOW=<query>:<seconds> makes a query slow.
"""

import json
import os
import random
import time
from pathlib import Path

from adapters.base import BENCH, EngineError, Resources
from adapters.clp_map import VARIANTS, ClpMapAdapter

DEFAULTS = {"query": "*", "group_by": []}


def normal(request: dict) -> str:
    return json.dumps({k: v for k, v in (DEFAULTS | request).items() if k not in ("engine", "timeout_secs", "result", "merge")}, sort_keys=True)


def falsify(kind: str, answer: dict) -> None:
    rows = answer["rows"]
    if kind == "count":
        rows[-1][-1] = str(int(rows[-1][-1] or 0) + 1)
    elif kind == "key":
        rows[0][0] = (rows[0][0] or "") + "x"
    elif kind == "missing":
        del rows[len(rows) // 2]
    elif kind == "extra":
        rows.append(list(rows[0]))
    elif kind == "swapped":
        rows[0], rows[1] = rows[1], rows[0]
    elif kind == "empty-for-null":
        next(row for row in rows if None in row)[next(row for row in rows if None in row).index(None)] = ""
    elif kind == "zero-for-null":
        next(row for row in rows if row[-1] is None)[-1] = "0"
    elif kind == "type":
        answer["columns"][-1]["type"] = "varchar"
    elif kind == "status":
        answer |= {"status": "failed", "error": "made up"}
    else:
        raise ValueError(kind)


class MadeUpAdapter(ClpMapAdapter):
    name = "made-up"
    variants = [*VARIANTS, "default"]

    def start(self, resources: Resources, state: Path) -> None:
        requests = [json.loads(line) for line in (BENCH / "runner/requests.jsonl").read_text().splitlines()]
        queries = {q["id"]: q for q in json.loads((BENCH / "queries.json").read_text())["queries"]}
        self.answers = {normal(r["request"]): queries[r["id"]] for r in requests}
        self.fault, _, self.fault_query = os.environ.get("FAULT", "").partition(":")
        if not state.name.startswith(os.environ.get("FAULT_SESSION", "")):
            self.fault = self.fault_query = ""
        self.slow_query, _, self.slow_seconds = os.environ.get("SLOW", ":0").partition(":")
        self.fault_at, self.runs, self.cleaned = int(os.environ.get("FAULT_AT", "0")), {}, 0

    def _ask(self, request: dict) -> dict:
        if (query := self.answers.get(normal(request))) is None:
            raise EngineError(f"there is no such request: {request}")
        names = [*request["group_by"], *request["aggregates"]]
        rows = [[None if v is None else str(v) for v in row] for row in query["expected"]["rows"]]
        if not query["order_by"]:
            rows.reverse()
        answer = {"format": 1, "status": "succeeded", "error": None, "spider_job_id": "1", "num_archives": 66,
                  "columns": [{"name": n, "type": t} for n, t in zip(names, query["types"], strict=True)], "rows": rows,
                  "times_us": {"resolve": 1, "select": 2, "submit": 3, "run": 4, "read": random.randrange(1, 9999), "query": 9},
                  "poll_interval_ms": 1}
        time.sleep(random.uniform(0, 0.002) + (float(self.slow_seconds) if query["id"] == self.slow_query else 0))
        number = self.runs[query["id"]] = self.runs.get(query["id"], -1) + 1
        if self.fault_query == query["id"] and number == self.fault_at:
            falsify(self.fault, answer)
        answer = json.loads(json.dumps(answer))
        if answer["status"] != "succeeded":
            raise EngineError(f"{answer['status']}: {answer['error']}")
        return answer

    def run(self, query, variant: str, timeout: float):
        return super().run(query, "map" if variant == "default" else variant, timeout)

    def check_workers(self) -> int:
        return 0

    def describe(self) -> dict:
        return {}

    def cached_files(self) -> list[Path]:
        return [BENCH / "queries.json"]

    def processes(self) -> dict[str, list]:
        return {"workers": [], "control": []}

    def collect(self, query, answer, clock: dict) -> None:
        answer.details |= {"read_ms": answer.details["times_us"]["read"] / 1e3, "stored_rows": random.randrange(1000),
                           "num_pairs_of_tasks": random.randrange(1000), "library": {"total_ms": random.uniform(1, 100)},
                           "breakdown_ms": {"last_task_to_job_end": random.uniform(0, 9)}}

    def clean_up(self, query, variant: str) -> None:
        self.cleaned += 1

    def stop(self) -> None:
        print(f"cleaned up {self.cleaned} times")
