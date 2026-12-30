#!/usr/bin/env python3
"""Runs the sessions with 1,000 queries at once, one after the other and without supervision.

Usage: BUILD=<directory of build-images.sh> TAG=<tag> SPIDER_TAG=<tag> load_all.py <directory for the results> [options]

Each session has a new engine and new databases, and 16 workers with 2 GB of memory each: on the CPUs 0 to 15, unless
--worker-cpus says otherwise. Spider's scheduler may have 1,024 active jobs, and --active measures the map aggregator with
other numbers. Presto runs 4 queries of the mix at once, or 8 of Q1.

Like all.py: it refuses to start beside other containers or on a busy machine (exit code 75), waits up to --wait-minutes
before each session, and goes on after a stop with the same command. A session fails if the engine or a warm-up query
fails. Wrong, failed and unfinished queries don't end it, they are in the report.
"""
import argparse
import fcntl
import json
import os
import shutil
import signal
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from all import V1, V2, State, config, fitness, lock_of, missing_parts, remove_leftovers, say  # noqa: E402
from load_clients import CONTAINER as CLIENTS_CONTAINER  # noqa: E402
from machine import NOT_FIT, cpu_list  # noqa: E402

CONCURRENCY = {"mixed": 4, "q1": 8}  # of Presto, the fastest of 1, 2, 4, 8 and 16 without an error
PRESTO = ["--engine", "presto"]
MAP, DIRECT = (["--engine", "clp-map", "--variant", v] for v in ("map", "direct"))
stopped = False


def sessions_of(args) -> list[tuple[str, str, list[str], dict[str, str]]]:
    def ours(version: str, arguments: list[str], active: int) -> list[tuple]:
        return [(f"{version}-{load}-active-{active}", V2, [*arguments, "--load", load],
                 {"SPIDER_SCHEDULER": f"active_job_list_capacity: {active}"}) for load in args.loads]

    sessions = [s for active in args.active for s in ours("map-v2", MAP, active)]
    sessions += [(f"presto-v1-{load}-1", V1, [*PRESTO, "--load", load, "--concurrency", str(CONCURRENCY[load])], {})
                 for load in args.loads]
    sessions += ours("direct-v2", DIRECT, 1024)
    chosen = [s for s in sessions if not args.only or s[0] in args.only.split(",")]
    if args.only and len(chosen) != len(set(args.only.split(","))):
        raise SystemExit(f"--only can have {', '.join(s[0] for s in sessions)}")
    return chosen


def run_session(name: str, archives: str, arguments: list[str], extra: dict, args, state: State, engines: Path) -> str:
    number = state.sessions.get(name, {}).get("attempts", 0) + 1
    attempt = args.directory / "attempts" / f"{name}.{number}"
    engine_state = engines / f"{attempt.name}-{datetime.now():%Y%m%d%H%M%S}"
    state.set(name, attempts=number, status="running", log=f"{attempt.name}.log", arguments=arguments)
    output = attempt.with_name(attempt.name + ".jsonl")
    command = [str(HERE / "load.sh"), str(output), "--session", name, "--queries", str(args.queries), "--limit-seconds",
               str(args.limit_seconds), "--worker-memory", "2g", *arguments, *args.runner]
    with lock_of(engines).open("a") as lock, attempt.with_name(attempt.name + ".log").open("w") as log:
        fcntl.flock(lock, fcntl.LOCK_EX)
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        process = subprocess.Popen(command, stdout=log, stderr=log, start_new_session=True, pass_fds=[lock.fileno()],
                                   env=os.environ | {"ARCHIVES": archives, "STATE": str(engine_state)} | extra)
        asked_at = None
        while process.poll() is None:
            took = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin
            if asked_at is None and (stopped or took > args.limit_seconds + 1800):
                asked_at = took
                say(f"stopping {name}: {'signal' if stopped else 'it takes too long'}")
                pid = engine_state / "pid"
                os.kill(int(pid.read_text()), signal.SIGTERM) if pid.exists() else os.killpg(process.pid, signal.SIGTERM)
            elif asked_at is not None and took > asked_at + 300:
                os.killpg(process.pid, signal.SIGKILL)
            time.sleep(0.2)
    minutes = round((time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin) / 60, 1)
    if process.returncode == 0:
        output.rename(args.directory / f"{name}.jsonl")
        state.set(name, status="ok", minutes=minutes)
        return "ok"
    if stopped or process.returncode == NOT_FIT:
        result = "interrupted" if stopped else "not fit"
        state.set(name, status=result)
        return result
    lines = attempt.with_name(attempt.name + ".log").read_text().strip().splitlines()
    reasons = [line for line in lines if line.startswith("FAILED")]
    state.set(name, status="failed", minutes=minutes, reason=(reasons or lines or ["no output"])[-1][:500])
    return "failed"


def main() -> int:
    global stopped
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--queries", type=int, default=1000)
    parser.add_argument("--loads", default="mixed,q1")
    parser.add_argument("--active", default="1024", help="comma-separated, how many jobs of the map aggregator may be active")
    parser.add_argument("--limit-seconds", type=int, default=3600, help="for each load, then it is reported as partial")
    parser.add_argument("--worker-cpus", default="0-15", help="one worker for each, for both engines")
    parser.add_argument("--only", help="comma-separated sessions, default: all")
    parser.add_argument("--list", action="store_true", help="show the sessions and their state, and end")
    parser.add_argument("--again", action="store_true", help="repeat failed sessions")
    parser.add_argument("--wait-minutes", type=float, default=30)
    parser.add_argument("--trial", action="store_true", help="test: also beside other containers, on a busy machine")
    parser.add_argument("--made-up", action="store_true", help="test: made-up answers instead of the engines")
    parser.add_argument("--runner", default="", help="more arguments for load.py")
    args = parser.parse_args()
    args.directory, args.runner, args.loads = args.directory.resolve(), args.runner.split(), args.loads.split(",")
    args.active = [int(n) for n in args.active.split(",")]
    sessions = sessions_of(args)
    state = State(args.directory / "load-state.json")
    if args.list:
        for name, *_ in sessions:
            print(name, json.dumps(state.sessions.get(name)))
        return 0
    os.environ["WORKER_CPUS"] = " ".join(map(str, cpu_list(args.worker_cpus)))
    environment = config()
    if not args.made_up and (missing := missing_parts(sessions, environment)):
        raise SystemExit(f"missing: {'; '.join(missing)}")
    is_shared = "clp-aggregate" not in args.runner
    if not args.made_up and is_shared and any("clp-map" in s[2] for s in sessions) and not (
            Path(os.environ["BUILD"]) / "load-client").exists():
        raise SystemExit("missing: load-client in BUILD, see ../load-client/build.sh")
    (args.directory / "attempts").mkdir(parents=True, exist_ok=True)
    own = (args.directory / "all.lock").open("a")
    try:
        fcntl.flock(own, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit(f"already running in {args.directory}") from None

    def stop(*_) -> None:
        global stopped
        stopped = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    engines = Path(environment["BENCH_WORK"]) / "sessions" / f"load-{args.directory.name}"

    def clean() -> None:
        if not args.made_up:
            subprocess.run(["docker", "rm", "--force", CLIENTS_CONTAINER], capture_output=True)
            remove_leftovers(engines, environment)

    clean()
    is_tolerant = args.trial or args.made_up
    if is_tolerant:
        args.runner += ["--tolerate", "all"]
    if problems := [] if is_tolerant else fitness(10):
        say(f"not started: {'; '.join(problems)}")
        return NOT_FIT
    done = {"ok"} if args.again else {"ok", "failed"}
    for name, archives, arguments, extra in sessions:
        if (status := state.sessions.get(name, {}).get("status")) in done:
            say(f"{name}: {status} before, skipped")
            continue
        if args.made_up:
            arguments = [*arguments, "--engine", "made-up", "--check-seconds", "0"]
        waiting_since = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        while True:
            problems = [] if stopped or is_tolerant else fitness(10)
            if not problems and not stopped:
                say(f"{name}: start")
                result = run_session(name, environment[archives], arguments, extra, args, state, engines)
                clean()
                for package in engines.glob(f"{name}.*/deployment/package"):
                    shutil.rmtree(package, ignore_errors=True)
                say(f"{name}: {result}" + (f": {state.sessions[name]['reason']}" if result == "failed" else ""))
                if result in ("ok", "failed"):
                    break
                problems = ["see its log"]
            if stopped:
                say("stopped, start again to go on")
                return 130
            if time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - waiting_since > args.wait_minutes * 60:
                say(f"the machine isn't fit for {name}: {'; '.join(problems)}. Start again to go on")
                return NOT_FIT
            say(f"{name} waits: {'; '.join(problems)}")
            for _ in range(30):
                if not stopped:
                    time.sleep(1)
    failed = [s[0] for s in sessions if state.sessions[s[0]]["status"] != "ok"]
    say(f"done, {len(sessions) - len(failed)} of {len(sessions)} sessions ok" + (f", failed: {', '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
