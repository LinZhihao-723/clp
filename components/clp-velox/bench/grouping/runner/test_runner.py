#!/usr/bin/env python3
"""Tests the runner without an engine: requests, all rows, and that each kind of wrong answer stops the session.

Usage in bash: . ../config.sh && python3 test_runner.py. Takes a few seconds.
"""
import json
import os
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from adapters.base import Answer, EngineError, Resources  # noqa: E402
from adapters.clp_map import COMPLETED, STARTED, STATS, ClpMapAdapter  # noqa: E402
from rows import difference  # noqa: E402

same = [[None, 1], ["", 2], ["a", None], ["é", 2**63 - 1]]
assert difference(same, same[::-1], False) is None
assert difference(same, same[::-1], True)
assert difference([[None]], [[""]], False) and difference([[None]], [[0]], False) and difference([[0]], [[False]], False)
assert difference([[1]], [["1"]], False) and difference([[1]], [[1.0]], False) and difference([["a"]], [["a "]], False)
assert difference([], [[1]], False) and difference([[1]], [], False) and difference([[1, 2]], [[1]], False)
assert difference([["a", 1], ["a", 1]], [["a", 1]], False)
print("comparison: ok")

for script, wanted in (("printf '{\"a\":'; sleep 0.3; echo 1}", b'{"a":1}\n'), ("printf x; sleep 5", "didn't answer"), ("printf x", "ended")):
    adapter = ClpMapAdapter()
    adapter.client = subprocess.Popen(["sh", "-c", script], stdout=subprocess.PIPE)
    try:
        assert adapter._read_line(1) == wanted
    except EngineError as e:
        assert type(wanted) is str and wanted in str(e), e
    adapter.client.kill()
print("client that is slow, hangs or ends: ok")


class Logs(ClpMapAdapter):
    """Two workers, three tasks and the storage service, with the lines that the programs log. The wall clock is 1 % too fast."""

    def __init__(self, without: str = ""):
        self.resources, self.services = Resources([0, 2], "16-31", "512m"), {"spider-worker": ["w0", "w1"], "spider-storage": ["s"]}
        self.databases, self.is_direct = [], False
        self.counters, self.lines = [], {"w0": [], "w1": [], "s": []}
        self.spider_database = self.clp_database = type("NoDatabase", (), {"count_rows": lambda *_: 5})()
        self.add("s", 0, "Job started.", job_id="Id { raw: 7, tag }")
        for task, (worker, begin) in enumerate((("w0", 10), ("w1", 20), ("w0", 110))):
            stats = dict.fromkeys(STATS, 1) | {"total_nanos": 50_000_000, "num_rows_matched": 100, "num_pairs": 4}
            spider = {"job_id": "Id { raw: 7, tag }", "task_id": f"Index({task})"}
            own = {"job_id": "7", "task_id": str(task), "archive_uuid": f"a{task}", "engine": "datafusion"}
            self.add(worker, begin, "Received a new task assignment from the scheduler.", **spider)
            self.add(worker, begin + 1, "Task executor acquired for execution.", **spider)
            self.add(worker, begin + 2, STARTED, **own)
            self.add(worker, begin + 62, COMPLETED, **own, **stats, max_free_memory=0)
            self.add(worker, begin + 63, "Task completed successfully.", **spider)
            self.add("s", begin + 70, "Task instance succeeded.", **spider, job_state="Running")
        self.add("s", 230, "Handled an event of the job's aggregator maps.", job_id="Id { raw: 7, tag }", job_state="Succeeded")
        self.lines = {c: "\n".join(line for line in lines if not without or without not in line) for c, lines in self.lines.items()}

    def add(self, container: str, ms: float, message: str, **fields) -> None:
        seconds = 59.9 + ms * 1.01 / 1e3
        when = f"2026-12-29T10:{30 + int(seconds // 60)}:{seconds % 60:09.6f}Z"
        self.lines[container].append(json.dumps({"timestamp": when, "level": "INFO", "fields": {"message": message, **fields}},
                                                separators=(",", ":")))

    def _log(self, container: str, tail="all") -> str:
        return self.lines[container]


os.environ["MAX_FREE_MEMORY"] = ""
clock = {"seconds": 0.3, "realtime_per_raw": 1.01, "monotonic_per_raw": 1.01}
times = {"resolve": 1000, "select": 2000, "submit": 3000, "run": 240_000, "read": 40_000, "query": 290_000}


def collect(without: str = "") -> Answer:
    answer = Answer([], [], 0.29, None, {"spider_job_id": "7", "num_archives": 3, "times_us": times, "engine": "datafusion"})
    Logs(without).collect(None, answer, clock)
    return answer


details = (answer := collect()).details
parts = details["breakdown_ms"]
assert answer.matched_events == 300 and details["num_pairs_of_tasks"] == 12 and details["stored_rows"] == 5
assert abs(details["library"]["total_ms"] - 150) < 1e-6 and details["read_ms"] == 40
assert abs(parts["last_task_to_job_end"] - 50) < 0.01 and abs(parts["library"] - 75) < 0.01, parts
assert abs(sum(parts.values()) - 300) < 0.05, sum(parts.values())
for without, wanted in (("Handled an event", "didn't log the end"), ("a1", "complete tasks"), ("Job started.", "complete tasks")):
    try:
        collect(without)
        raise SystemExit(f"logs without {without!r} weren't noticed")
    except EngineError as e:
        assert wanted in str(e), e
print("logs of our engine, and missing lines: ok")

FAULTS = ["", "count:Q1", "count:Q2", "count:Q4", "count:Q9", "key:Q6", "missing:Q4", "extra:Q3", "swapped:Q5", "swapped:Q8",
          "empty-for-null:Q7", "zero-for-null:Q3", "type:Q2", "status:Q7"]
RUN = ["--engine", "made-up", "--check-seconds", "0"]
with tempfile.TemporaryDirectory() as directory:
    # No engine is used, so containers of other people don't matter here.
    fake = Path(directory) / "bin/docker"
    fake.parent.mkdir()
    fake.write_text("#!/bin/sh\n")
    fake.chmod(0o755)
    for i, fault in enumerate(FAULTS):
        out = Path(directory) / f"{i}.jsonl"
        environment = os.environ | {"PATH": f"{fake.parent}:{os.environ['PATH']}", "BENCH_WORK": directory, "FAULT": fault,
                                    "FAULT_AT": "2" if i % 2 else "0"}
        done = subprocess.run([HERE / "session.sh", out, *RUN, "--few", "Q8,Q9"], env=environment,
                              capture_output=True, text=True)
        lines = [json.loads(line) for line in out.read_text().splitlines()]
        bad = [line for line in lines if line["verdict"] != "ok"]
        if not fault:
            assert done.returncode == 0 and not bad, done.stdout + done.stderr
            runs = Counter((line["query"], line["scenario"], line["phase"]) for line in lines)
            for q in ("Q1", "Q8"):
                print(q, {f"{s} {p}": n for (query, s, p), n in runs.items() if query == q})
            assert len(lines) == 7 * 12 + 2 * 5 and f"cleaned up {len(lines)} times" in done.stdout
        else:
            assert done.returncode == 1 and len(bad) == 1 and lines[-1] is bad[0], done.stdout + done.stderr
            assert bad[0]["query"] == fault.split(":")[1]
        print(f"{fault or 'no fault'}: {len(lines)} runs, {bad[0]['verdict'] + ': ' + bad[0]['error'] if bad else 'all ok'}")
    # The same for a query that turns out to be slow. Its cold run is the last one of the last cold round.
    for cold, expected in ((3, 7 * 12 + 2 * 12 - 7), (0, 8 * 8 + 4)):
        out = Path(directory) / f"slow-{cold}.jsonl"
        subprocess.run([HERE / "session.sh", out, *RUN, "--slow-seconds", "0.1", "--cold", str(cold)], check=True,
                       env=environment | {"FAULT": "", "SLOW": "Q8:0.2"}, capture_output=True)
        lines = [json.loads(line) for line in out.read_text().splitlines()]
        slow = [(line["scenario"], line["phase"], line["round"]) for line in lines if line["query"] == "Q8"]
        assert len(lines) == expected, len(lines)
        hot = [("hot", "measured", i) for i in range(3)]
        assert slow == ([("cold", "warm-up", 0), ("cold", "measured", 2)] if cold else [("hot", "warm-up", 0)]) + hot, slow
        if cold:
            assert [line["query"] for line in lines if (line["scenario"], line["phase"]) == ("cold", "measured")][-1] == "Q8"
    print("slow query: ok")
    done = subprocess.run([HERE / "session.sh", Path(directory) / "x.jsonl", *RUN, "--control-cpus", "8-15"], env=environment,
                          capture_output=True, text=True)
    assert done.returncode and "are on cores of the workers" in done.stderr, done.stderr
    fake.write_text("#!/bin/sh\necho somebody\n")
    done = subprocess.run([HERE / "session.sh", Path(directory) / "y.jsonl", *RUN], env=environment, capture_output=True, text=True)
    assert done.returncode == 75 and "somebody" in done.stdout, done.stdout
    print("wrong CPUs and other containers: ok")
