#!/usr/bin/env python3
"""Runs all sessions of the benchmark one after the other, without supervision.

Usage: BUILD=<directory of build-images.sh> TAG=<tag> SPIDER_TAG=<tag> all.py <directory for the results> [options]

- Refuses to start (exit code 75) if other containers run or the machine is busy. Before each session it checks again, and
  waits up to --wait-minutes. Then it stops.
- A session ends at its first wrong value or error, and the next one begins. Its runs stay in attempts/.
- Start it again with the same directory after a stop: finished and failed sessions are skipped, an interrupted one starts
  from its beginning. --again repeats failed ones.
- SIGINT or SIGTERM stops the engine and ends. state.json has the state of each session. The engines' files and logs are
  in $BENCH_WORK/sessions/all-<name of the directory>.

The archives are ARCHIVES_V1 and ARCHIVES_V2. A lock in $BENCH_WORK keeps two sessions from running at the same time.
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
from machine import NOT_FIT, check  # noqa: E402

V1, V2 = "ARCHIVES_V1", "ARCHIVES_V2"  # variables of ../config.sh
MAP, DIRECT, ALL_PAIRS = (["--engine", "clp-map", "--variants", v] for v in ("map", "direct", "all-pairs"))
MANY_KEYS = ["Q8", "Q9"]
# Name, archives, arguments of run.py, environment. A name is <version>-<number of the session of this version>.
SESSIONS = [
    ("map-v2-1", V2, MAP, {}),
    ("presto-v1-1", V1, ["--engine", "presto"], {}),
    ("map-v2-2", V2, MAP, {}),
    ("presto-v1-2", V1, ["--engine", "presto"], {}),
    ("direct-v2-1", V2, DIRECT, {}),
    ("all-pairs-v2-1", V2, ALL_PAIRS + MANY_KEYS, {}),
    ("map-v2-defaults-1", V2, MAP + MANY_KEYS, {"DATABASE_DEFAULTS": "1"}),
    ("all-pairs-v2-defaults-1", V2, ALL_PAIRS + MANY_KEYS, {"DATABASE_DEFAULTS": "1"}),
]
stopped = False


def say(text: str) -> None:
    print(f"[{datetime.now():%F %T}] {text}", flush=True)


def config() -> dict[str, str]:
    """The environment that session.sh gives to run.py."""
    text = subprocess.run(["bash", "-c", f'set -a; . "{HERE.parent}/config.sh"; . "$EARLIER/integration/env.sh"; env -0'],
                          capture_output=True, check=True).stdout.decode()
    return dict(entry.split("=", 1) for entry in text.split("\0") if entry)


class State:
    def __init__(self, path: Path):
        self.path = path
        self.sessions = json.loads(path.read_text()) if path.exists() else {}

    def set(self, name: str, **values) -> None:
        self.sessions.setdefault(name, {"attempts": 0}).update(values)
        part = self.path.with_suffix(".part")
        part.write_text(json.dumps(self.sessions, indent=1) + "\n")
        part.replace(self.path)


def remove_leftovers(engines: Path, environment: dict[str, str]) -> None:
    """Stops what an interrupted session left behind: only the Presto project and the deployments of these sessions."""
    earlier = Path(environment["EARLIER"])
    projects = subprocess.run(["docker", "ps", "-a", "--format", '{{.Label "com.docker.compose.project"}}'],
                              capture_output=True, text=True, check=True).stdout.split()
    if environment["PRESTO_PROJECT"] in projects:
        say("removing a Presto cluster of an interrupted session")
        subprocess.run([earlier / "presto/cluster.sh", "stop"], env=environment, stdout=subprocess.DEVNULL, check=False)
    for state in engines.glob("*/"):
        file = state / "deployment/var/log/instance-id"
        if file.exists() and f"clp-package-{file.read_text().strip()}" in projects:
            say(f"removing the deployment in {state}")
            subprocess.run([earlier / "integration/teardown.sh", state], env=environment, check=False)


def fitness(seconds: float) -> list[str]:
    running = subprocess.run(["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True,
                             check=True).stdout.split()
    problems = [f"containers are running: {', '.join(sorted(running))}"] if running else []
    if not problems and seconds:
        problems = check(seconds, [int(c) for c in os.environ.get("WORKER_CPUS", "0 2 4 6 8 10 12 14").split()])["problems"]
    return problems


def missing_parts(sessions: list, environment: dict[str, str]) -> list[str]:
    out = [environment[v] for v in sorted({s[1] for s in sessions}) if not (Path(environment[v]) / "SHA256SUMS").exists()]
    if any("clp-map" in s[2] for s in sessions):
        names = [k for k in ("BUILD", "TAG", "SPIDER_TAG") if not os.environ.get(k)]
        if names:
            return out + [f"the variables {', '.join(names)}"]
        build = Path(os.environ["BUILD"])
        out += [str(build / n) for n in ("package", "binaries.sha256", "sources.txt") if not (build / n).exists()]
        images = [f"clp-spider-worker-velox:{os.environ['TAG']}",
                  *(f"spider-{s}:{os.environ['SPIDER_TAG']}" for s in ("storage", "scheduler"))]
        out += [f"image {i}" for i in images if subprocess.run(["docker", "image", "inspect", i], capture_output=True).returncode]
    return out


def lock_of(engines: Path) -> Path:
    engines.mkdir(parents=True, exist_ok=True)
    return engines.parent.parent / "lock"


def run_session(name: str, archives: str, arguments: list[str], extra: dict, args, state: State, engines: Path) -> str:
    """Returns ok, failed, not fit or interrupted."""
    number = state.sessions.get(name, {}).get("attempts", 0) + 1
    attempt = args.directory / "attempts" / f"{name}.{number}"
    engine_state = engines / f"{attempt.name}-{datetime.now():%Y%m%d%H%M%S}"
    state.set(name, attempts=number, status="running", log=f"{attempt.name}.log")
    environment = os.environ | {"ARCHIVES": archives, "STATE": str(engine_state)} | extra
    output = attempt.with_name(attempt.name + ".jsonl")
    command = [str(HERE / "session.sh"), str(output), "--session", name, *args.runner, *arguments]
    if args.made_up:
        command += ["--engine", "made-up"] + (["--variants", "default"] if "presto" in arguments else [])
    with lock_of(engines).open("a") as lock, attempt.with_name(attempt.name + ".log").open("w") as log:
        fcntl.flock(lock, fcntl.LOCK_EX)
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        # The session holds the lock too, in case that this process is killed.
        process = subprocess.Popen(command, stdout=log, stderr=log, env=environment, start_new_session=True,
                                   pass_fds=[lock.fileno()])
        asked_at = None
        while process.poll() is None:
            took = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin
            if asked_at is None and (stopped or took > args.session_minutes * 60):
                asked_at = took
                say(f"stopping {name}: {'signal' if stopped else 'it takes too long'}")
                # Only run.py, which stops the engine then. The shells around it wait for it.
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
    if stopped:
        state.set(name, status="interrupted")
        return "interrupted"
    if process.returncode == NOT_FIT:
        state.set(name, status="not fit")
        return "not fit"
    lines = attempt.with_name(attempt.name + ".log").read_text().strip().splitlines()
    reasons = [line for line in lines if "MISMATCH" in line or "ERROR" in line or line.startswith("FAILED")]
    state.set(name, status="failed", minutes=minutes, reason=(reasons or lines or ["no output"])[0][:500])
    return "failed"


def main() -> int:
    global stopped
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--only", help="comma-separated sessions, default: all")
    parser.add_argument("--list", action="store_true", help="show the sessions and their state, and end")
    parser.add_argument("--again", action="store_true", help="repeat failed sessions")
    parser.add_argument("--wait-minutes", type=float, default=30, help="how long to wait for a quiet machine before a session")
    parser.add_argument("--session-minutes", type=float, default=240, help="a session that takes longer is stopped and fails")
    parser.add_argument("--trial", action="store_true", help="test: also beside other containers, on a busy machine")
    parser.add_argument("--made-up", action="store_true", help="test: made-up answers instead of the engines")
    parser.add_argument("--runner", default="", help="more arguments for run.py, for tests, e.g. '--cold 1 --hot 1'")
    args = parser.parse_args()
    args.directory, args.runner = args.directory.resolve(), args.runner.split()
    sessions = [s for s in SESSIONS if not args.only or s[0] in args.only.split(",")]
    if args.only and len(sessions) != len(set(args.only.split(","))):
        raise SystemExit(f"--only can have {', '.join(s[0] for s in SESSIONS)}")
    state = State(args.directory / "state.json")
    if args.list:
        for name, *_ in sessions:
            print(name, json.dumps(state.sessions.get(name)))
        return 0
    environment = config()
    if not args.made_up and (missing := missing_parts(sessions, environment)):
        raise SystemExit(f"missing: {'; '.join(missing)}")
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
    engines = Path(environment["BENCH_WORK"]) / "sessions" / f"all-{args.directory.name}"  # large files
    os.environ["WORKER_CPUS"] = environment["WORKER_CPUS"]
    remove_leftovers(engines, environment)
    check_seconds = 0 if args.made_up else 10
    if args.trial:
        args.runner += ["--tolerate", "all"]
    if problems := [] if args.trial else fitness(check_seconds):
        say(f"not started: {'; '.join(problems)}")
        return NOT_FIT
    done = {"ok"} if args.again else {"ok", "failed"}
    for name, archives, arguments, extra in sessions:
        if (status := state.sessions.get(name, {}).get("status")) in done:
            say(f"{name}: {status} before, skipped")
            continue
        waiting_since = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        while True:
            problems = [] if stopped or args.trial else fitness(check_seconds)
            if not problems and not stopped:
                say(f"{name}: start")
                result = run_session(name, environment[archives], arguments, extra, args, state, engines)
                remove_leftovers(engines, environment)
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
