#!/usr/bin/env python3
"""Tests all.py, report.py and verify.py with made-up answers: a wrong value, a stop, a kill, other containers, wrong tables.

Usage: test_all.py. Needs no engine and no Docker, but the archives, and takes about a minute.
"""
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ALL = 8  # sessions


def python(script: str, *args, **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, HERE / script, *map(str, args)], capture_output=True, text=True, **kwargs)


def expect(done: subprocess.CompletedProcess, code: int, text: str = "") -> None:
    assert done.returncode == code and text in done.stdout + done.stderr, (done.returncode, done.stdout + done.stderr)


with tempfile.TemporaryDirectory() as d:
    directory = Path(d)
    docker = directory / "bin/docker"
    docker.parent.mkdir()
    docker.write_text(f'#!/bin/sh\n[ "$1 $2" = "ps --format" ] && cat {directory}/containers 2>/dev/null\nexit 0\n')
    docker.chmod(0o755)
    environment = os.environ | {"PATH": f"{docker.parent}:{os.environ['PATH']}", "BENCH_WORK": d}
    options = ["--made-up", "--runner", "--check-seconds 0"]

    def run(out: Path, *args, **more) -> subprocess.CompletedProcess:
        return python("all.py", out, *options, *args, env=environment | more)

    def states(out: Path) -> dict[str, str]:
        return {k: v["status"] for k, v in json.loads((out / "state.json").read_text()).items()}

    # A wrong value in one session.
    out = directory / "wrong"
    fault = {"FAULT": "count:Q5", "FAULT_SESSION": "presto-v1-1.1", "FAULT_AT": "3"}
    expect(run(out, **fault), 1, "failed: presto-v1-1")
    assert [k for k, v in states(out).items() if v != "ok"] == ["presto-v1-1"] and len(states(out)) == ALL
    assert not (out / "presto-v1-1.jsonl").exists() and (out / "attempts/presto-v1-1.1.jsonl").exists()
    before = (out / "map-v2-1.jsonl").read_bytes()
    expect(python("report.py", out), 0, "Session presto-v1-1 isn't in the tables")
    expect(python("verify.py", out), 0, " 0 problems")
    expect(run(out), 1, "presto-v1-1: failed before, skipped")
    expect(run(out, "--again"), 0, "8 of 8 sessions ok")
    assert (out / "map-v2-1.jsonl").read_bytes() == before
    print("wrong value, other sessions go on, repeated with --again: ok")

    # The report, with a slow query, and tables that were changed.
    out = directory / "slow"
    options[-1] = "--check-seconds 1 --tolerate nobody --slow-seconds 0.1"  # others may use the machine now
    expect(run(out, SLOW="Q8:0.15"), 0)
    expect(python("report.py", out), 0)
    expect(python("verify.py", out), 0, " 0 problems")
    options[-1] = "--check-seconds 0"
    data, text = (out / "tables.json").read_text(), (out / "tables.md").read_text()
    numbers = list(re.finditer(r"(?<=[ (])\d+\.\d{2,}(?=[ ,)])", text))
    for match in numbers[:: max(len(numbers) // 15, 1)]:
        digit = str((int(match.group()[-1]) + 3) % 10)
        (out / "tables.md").write_text(text[:match.end() - 1] + digit + text[match.end():])
        expect(python("verify.py", out), 1, "printed")
    row = next(line for line in text.splitlines() if line.startswith("| Q3"))
    (out / "tables.md").write_text(text.replace(row + "\n", "", 1))
    expect(python("verify.py", out), 1, "isn't printed")
    (out / "tables.md").write_text(text)
    changed = json.loads(data)
    changed["times"]["hot"]["map-v2"]["Q4"]["average"] *= 1.000001
    (out / "tables.json").write_text(json.dumps(changed))
    expect(python("verify.py", out), 1, "map-v2 / Q4 / average")
    (out / "tables.json").write_text(data)
    lines = (out / "direct-v2-1.jsonl").read_text().splitlines(keepends=True)
    (out / "direct-v2-1.jsonl").write_text("".join(lines[:-1]))
    expect(python("verify.py", out), 1, "direct-v2")
    bad = json.loads(lines[-1])
    bad["rows"][0][-1] = 7
    (out / "direct-v2-1.jsonl").write_text("".join([*lines[:-1], json.dumps(bad) + "\n"]))
    expect(python("verify.py", out), 1, "wrong rows")
    print("report and check agree, 15 changed numbers, a missing row, a missing run and a wrong row are noticed: ok")

    # A stop and a kill in the middle of a session.
    for how in (signal.SIGTERM, signal.SIGKILL):
        out = directory / how.name
        process = subprocess.Popen([sys.executable, HERE / "all.py", out, *options], stdout=subprocess.PIPE, text=True,
                                   env=environment | {"SLOW": "Q3:0.3"})
        while not (out / "attempts/map-v2-2.1.jsonl").exists():
            time.sleep(0.02)
        process.send_signal(how)
        output = process.communicate(timeout=60)[0]
        if how == signal.SIGTERM:
            assert process.returncode == 130 and "start again to go on" in output, output
            assert "cleaned up" in (out / "attempts/map-v2-2.1.log").read_text(), "the engine wasn't stopped"
        assert states(out)["map-v2-2"] in ("interrupted", "running") and len(states(out)) == 3
        expect(run(out), 0, "8 of 8 sessions ok")
        attempts = {k: v["attempts"] for k, v in json.loads((out / "state.json").read_text()).items()}
        assert attempts.pop("map-v2-2") == 2 and set(attempts.values()) == {1}, attempts
        expect(python("report.py", out), 0)
        expect(python("verify.py", out), 0, " 0 problems")
        print(f"{how.name} and going on: ok")

    # Other containers.
    out = directory / "others"
    (directory / "containers").write_text("somebody\n")
    expect(run(out), 75, "containers are running: somebody")
    assert not (out / "state.json").exists()
    print("other containers: ok")

    # A busy machine.
    (directory / "containers").unlink()
    burners = [subprocess.Popen(["sh", "-c", "while :; do :; done"]) for _ in range(3)]
    try:
        expect(python("machine.py", "--seconds", 3), 75, "other programs use")
    finally:
        for burner in burners:
            burner.kill()
    print("busy machine: ok")
