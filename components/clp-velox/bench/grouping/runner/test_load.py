#!/usr/bin/env python3
"""Tests load.py, load_all.py, load_report.py and load_verify.py without an engine. Takes three minutes.

Usage in bash: . ../config.sh && python3 test_load.py
"""
import json
import multiprocessing
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import load as load_module  # noqa: E402
from adapters.base import BENCH, load_queries  # noqa: E402

ENVIRONMENT = dict(os.environ)
QUERIES = {q.id: q for q in load_queries(BENCH / "queries.json", [])}


def run(script: str, *args, faults: str = "", expected: int = 0) -> str:
    done = subprocess.run([HERE / script, *map(str, args)], capture_output=True, text=True, env=ENVIRONMENT | {"LOAD_FAULTS": faults})
    assert done.returncode == expected, f"{script} {args}: {done.returncode}\n{done.stdout}{done.stderr}"
    return done.stdout + done.stderr


def session(path: Path, *args, faults: str = "", expected: int = 0) -> tuple[dict, list[dict]]:
    run("load.sh", path, "--engine", "made-up", "--check-seconds", "0", "--tolerate", "all", *args, faults=faults, expected=expected)
    if expected:
        return {}, []
    lines = [json.loads(line) for line in path.read_text().splitlines()]
    return lines[0], [line for line in lines if line["kind"] == "query"]


def test_faults(directory: Path) -> None:
    # With clp-aggregate, a fault belongs to a process, with the shared client to a query.
    kinds = ["count", "key", "missing", "extra", "type", "status", "end", "garbage", "hang"]
    faults = ",".join(f"{kind}:{i * 5}" for i, kind in enumerate(kinds))
    _, queries = session(directory / "faults-1.jsonl", "--queries", "56", "--limit-seconds", "2", "--client", "clp-aggregate",
                         faults=faults)
    found = {q["client"]: q["verdict"] for q in queries if q["verdict"] != "right"}
    wanted = dict(zip(range(0, 45, 5), ["wrong"] * 5 + ["failed"] * 3 + ["unfinished"]))
    # The processes get their queries in the order in which they connect. Q2 has no key, so there its number is spoiled.
    if next(q["query"] for q in queries if q["client"] == 5) == "Q2":
        wanted[5] = "failed"
    assert found == wanted, found
    assert Counter(q["query"] for q in queries) == {f"Q{i}": 8 for i in range(1, 8)}
    print(f"mistakes: {dict(Counter(q['verdict'] for q in queries))}")
    _, queries = session(directory / "few-1.jsonl", "--queries", "60", "--open", "7", "--client", "clp-aggregate",
                         "--limit-seconds", "60", faults="end:3")
    assert len({q["client"] for q in queries}) == 7 and Counter(q["verdict"] for q in queries) == {"right": 59, "failed": 1}
    session(directory / "unready.jsonl", "--queries", "5", faults="unready:2", expected=1)
    assert not (directory / "unready.jsonl").exists()
    faults = ",".join(f"{kind}:{i * 5}" for i, kind in enumerate(k for k in kinds if k != "end"))
    _, queries = session(directory / "shared-1.jsonl", "--queries", "1000", "--limit-seconds", "5", faults=faults)
    found = {q["number"]: q["verdict"] for q in queries if q["verdict"] != "right"}
    assert found == dict(zip(range(0, 40, 5), ["wrong"] * 5 + ["failed"] * 2 + ["unfinished"])), found
    assert Counter(q["client"] for q in queries) == dict.fromkeys(range(8), 125)
    _, queries = session(directory / "shared-2.jsonl", "--queries", "60", "--open", "10", "--processes", "3",
                         "--limit-seconds", "60", faults="end:40")
    lost = [q for q in queries if q["verdict"] == "failed"]
    assert {q["client"] for q in lost} == {lost[0]["client"]} and 1 <= len(lost) <= 4, lost
    assert all(q["verdict"] in ("right", "failed") for q in queries) and len(queries) == 60
    print("1,000 queries over 8 processes, and a process that ends with several of them: ok")
    print("fewer clients than queries, a client that doesn't connect: ok")


class FakePresto(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    kinds: list[str] = []
    lock = threading.Lock()

    def answer(self, value, status: int = 200) -> None:
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:
        sql = self.rfile.read(int(self.headers["Content-Length"])).decode()
        query = next(q for q in QUERIES.values() if q.presto_sql == sql)
        with self.lock:
            kind = self.kinds.pop() if self.kinds else "right"
            name = f"20261229_000000_{len(self.server.pages):05}_abcde"
            self.server.pages[name] = None
        pages = self.server.pages
        rows = [list(r) for r in query.rows]
        if kind == "wrong":
            rows[0][-1] = (rows[0][-1] or 0) + 1
        final = {"id": name, "stats": {"state": "FINISHED", "queuedTimeMillis": 5, "elapsedTimeMillis": 9},
                 "columns": [{"name": "c", "type": t} for t in query.types], "data": rows}
        if kind == "error":
            final = {"id": name, "error": {"errorName": "MADE_UP", "message": "no"}, "stats": {"state": "FAILED"}}
        pages[name] = (kind, final)
        if kind == "http":
            return self.answer({}, 500)
        self.answer({"id": name, "nextUri": f"http://127.0.0.1:{self.server.server_port}/{name}", "stats": {"state": "QUEUED"}})

    def do_GET(self) -> None:
        if self.path == "/v1/cluster":
            return self.answer({"activeWorkers": 8})
        name = self.path.strip("/")
        kind, final = self.server.pages[name]
        time.sleep(0.1)
        if kind == "hang":
            return self.answer({"id": name, "nextUri": f"http://127.0.0.1:{self.server.server_port}/{name}", "stats": {"state": "RUNNING"}})
        self.answer(final)

    def do_DELETE(self) -> None:
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_) -> None:
        pass


def test_presto_clients() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakePresto)
    server.pages, server.daemon_threads = {}, True
    FakePresto.kinds = ["wrong", "error", "http", "hang", "hang"]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    sys.path.append(str(load_module.PRESTO))
    import client
    client.DEFAULT_URL = f"http://127.0.0.1:{server.server_port}"
    ours, theirs = multiprocessing.Pipe()
    planned = [QUERIES[i] for i in load_module.plan_of("mixed", 30, 1)]
    thread = threading.Thread(target=load_module.presto_clients, args=([(i, q.presto_sql) for i, q in enumerate(planned)], 1.5, theirs))
    thread.start()
    assert ours.recv() == "connected"
    ours.send(load_module.raw() + 0.1)
    records, _ = ours.recv()
    thread.join()
    verdicts = Counter(load_module.judge_presto(planned[r["number"]], r)["verdict"] for r in records)
    assert verdicts == {"right": 25, "wrong": 1, "failed": 2, "unfinished": 2}, verdicts
    server.shutdown()
    print(f"Presto's clients: {dict(verdicts)}")


def test_settings(directory: Path) -> None:
    """The changed files of a deployment, and the questions to a database, with a program instead of docker."""
    package = directory / "deployment/package"
    (package / "etc/mysql/conf.d").mkdir(parents=True)
    (package / "etc/mysql/conf.d/logging.cnf").write_text("[mariadbd]\n")
    compose = "services:\n  spider-storage:\n    image: >-\n      x\n"
    (package / "compose.clp-spider.yaml").write_text(compose)
    (package.parent / "clp-config.yaml").write_text("a: 1\nspider: {host: localhost, port: 1}\n")
    load_module.with_changes(lambda package, **_: None, 32, None)(package, general_log=True)
    assert "spider: {storage: {db_max_connections: 32}, host: localhost" in (package.parent / "clp-config.yaml").read_text()
    assert (package / "compose.clp-spider.yaml").read_text() == compose
    load_module.with_changes(lambda package, **_: None, None, 1100)(package)
    assert "max_connections = 1100" in (package / "etc/mysql/conf.d/logging.cnf").read_text()
    assert "  spider-storage:\n    ulimits: {nofile: {soft: 1048576" in (package / "compose.clp-spider.yaml").read_text()

    fake = directory / "bin/docker"
    fake.parent.mkdir()
    fake.write_text("#!/bin/sh\nwhile read -r line; do printf 'by\\tspider-user\\t172.18.0.5\\t60\\t7\\n"
                    "by\\tspider-user\\tstorage-1.net\\t4\\t1\\nby\\troot\\tlocalhost\\t1\\t0\\n"
                    "Threads_connected\\t66\\nThreads_running\\t9\\nend\\n'; done\n")
    fake.chmod(0o755)
    path = os.environ["PATH"]
    os.environ["PATH"] = f"{fake.parent}:{path}"
    watch = load_module.ConnectionWatch(type("Database", (), {"name": "spider-db", "container": "x"}))
    os.environ["PATH"] = path
    places = {"172.18.0.5": "spider-storage", "storage-1": "spider-storage", "localhost": "localhost"}
    for _ in range(2):
        assert watch.read(places) == {"by": {"spider-user from spider-storage": [64, 8], "root from localhost": [1, 0]},
                                      "threads_connected": 65, "threads_running": 8}
    watch.stop()
    print("settings of a deployment, connections by user: ok")


def test_verify(directory: Path) -> None:
    def verify(where: Path) -> int:
        done = subprocess.run([HERE / "load_verify.py", where], capture_output=True, text=True)
        assert done.returncode in (0, 1) and "Traceback" not in done.stderr, done.stderr
        return done.returncode

    base = directory / "base"
    base.mkdir()
    for name in ("faults-1", "few-1"):
        shutil.copy(directory / f"{name}.jsonl", base)
    run("load_report.py", base)
    assert verify(base) == 0, run("load_verify.py", base)

    def leaves(node, path=()):
        if isinstance(node, dict):
            for key, value in node.items():
                yield from leaves(value, (*path, key))
        else:
            yield path, node

    numbers = missed = 0
    for path, value in list(leaves(json.loads((base / "load.json").read_text()))):
        data = json.loads((base / "load.json").read_text())
        place = data
        for key in path[:-1]:
            place = place[key]
        place[path[-1]] = value + 1 if type(value) in (int, float) else "x"
        other = directory / "changed"
        shutil.copytree(base, other)
        (other / "load.json").write_text(json.dumps(data))
        numbers += 1
        missed += verify(other) == 0
        shutil.rmtree(other)
    assert not missed, f"{missed} of {numbers} changed numbers weren't noticed"

    def changed_raw(change) -> int:
        """Changes the raw lines of a session, computes the report again, and verifies."""
        other = directory / "changed"
        shutil.copytree(base, other)
        file = other / "few-1.jsonl"
        lines = change([json.loads(line) for line in file.read_text().splitlines()])
        file.write_text("".join(json.dumps(line) + "\n" for line in lines))
        run("load_report.py", other)
        code = verify(other)
        shutil.rmtree(other)
        return code

    def wrong_but_told_right(lines):
        line = next(line for line in lines if line.get("query") == "Q4" and line["verdict"] == "right")
        answer = json.loads(line["answer"])
        answer["rows"][7][-1] = str(int(answer["rows"][7][-1]) + 1)
        line["answer"] = json.dumps(answer)
        return lines

    def swapped(lines):
        line = next(line for line in lines if line.get("query") == "Q5" and line["verdict"] == "right")
        answer = json.loads(line["answer"])
        answer["rows"][:2] = answer["rows"][1::-1]
        line["answer"] = json.dumps(answer)
        return lines

    def failed_but_told_right(lines):
        next(line for line in lines if line.get("verdict") == "failed")["verdict"] = "right"
        return lines

    def missing_task(lines):
        next(line for line in lines if line.get("verdict") == "right").update(tasks_in_logs=65, matched_events=1)
        return lines

    changes = {"nothing": lambda lines: lines, "a wrong row": wrong_but_told_right, "two rows swapped": swapped,
               "a failure told as right": failed_but_told_right, "a lost query": lambda lines: lines[:5] + lines[6:],
               "a query twice": lambda lines: lines[:5] + lines[4:], "a missing task": missing_task}
    codes = {name: changed_raw(change) for name, change in changes.items()}
    assert codes == {name: int(name != "nothing") for name in changes}, codes
    text = (base / "load.md").read_text()
    cells = [line for line in text.splitlines() if line.startswith("| few-1: ")]
    for line in cells:
        parts = line.split(" | ")
        parts[2] = "777"
        (base / "load.md").write_text(text.replace(line, " | ".join(parts)))
        assert verify(base) == 1, line
    print(f"load_verify.py notices {numbers} changed numbers, {len(cells)} changed cells and {len(changes) - 1} kinds of changed raw results")


def test_all(directory: Path) -> None:
    results = directory / "all"
    options = (results, "--made-up", "--queries", "40", "--limit-seconds", "20", "--active", "16,1024")
    process = subprocess.Popen([HERE / "load_all.py", *map(str, options)], env=ENVIRONMENT, stdout=subprocess.DEVNULL)
    while not (results / "map-v2-q1-active-16.jsonl").exists():
        time.sleep(0.05)
    process.terminate()
    assert process.wait() == 130
    output = run("load_all.py", *options)
    assert "map-v2-q1-active-16: ok before, skipped" in output and "done, 8 of 8 sessions ok" in output, output
    run("load_report.py", results)
    run("load_verify.py", results)
    head = json.loads((results / "map-v2-q1-active-16.jsonl").open().readline())
    assert head["options"]["spider_scheduler"] == "active_job_list_capacity: 16" and head["resources"]["worker_memory_limit"] == "2g"
    print("load_all.py, stopped and started again: ok")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as name:
        directory = Path(name)
        ENVIRONMENT |= {"BENCH_WORK": str(directory / "work")}
        test_faults(directory)
        test_presto_clients()
        test_settings(directory)
        test_verify(directory)
        test_all(directory)
