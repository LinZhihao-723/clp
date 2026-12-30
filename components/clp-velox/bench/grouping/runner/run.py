#!/usr/bin/env python3
"""Runs the GROUP BY queries on one engine and writes one JSON line per run. Based on the runner of the earlier benchmark.

Starts the engine, runs a warm-up round, the cold rounds (archives dropped from the page cache before every run), the
warm-up rounds of the hot scenario and its measured rounds, checks every value of every run, and stops the engine.
Stops at the first wrong value or error. Start it through session.sh, which sets the environment.

All rows are compared: in their order if the query has an ORDER BY, otherwise sorted. Queries that take more than
--slow-seconds in the first round, and those of --few, run once for warm-up, once cold and three times hot. Their cold run
is at the end of the last cold round, so that their archives are cached again when the hot rounds begin.

Before the engine starts, machine.py checks the clocks and that nothing else runs. Exit code 75: it isn't fit.
"""

import argparse
import ctypes
import dataclasses
import gzip
import importlib
import json
import math
import mmap
import os
import platform
import random
import re
import signal
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters import ADAPTERS  # noqa: E402
from adapters.base import BENCH, EARLIER, EngineError, Resources, cgroup_of, load_queries  # noqa: E402
from machine import NOT_FIT, busy_seconds, check, cpu_list, now, siblings_of  # noqa: E402
from rows import difference  # noqa: E402

PAGE = mmap.PAGESIZE


def cached_share(files: list[Path]) -> float:
    """The share of the files' pages in the page cache."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
    libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p]
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    cached = total = 0
    for path in files:
        size = path.stat().st_size
        if not size:
            continue
        fd = os.open(path, os.O_RDONLY)
        try:
            address = libc.mmap(None, size, mmap.PROT_READ, mmap.MAP_SHARED, fd, 0)
            if address == ctypes.c_void_p(-1).value:
                raise OSError(ctypes.get_errno(), f"mmap of {path}")
            pages = ctypes.create_string_buffer(math.ceil(size / PAGE))
            if libc.mincore(address, size, pages):
                raise OSError(ctypes.get_errno(), f"mincore of {path}")
            libc.munmap(address, size)
        finally:
            os.close(fd)
        total += len(pages)
        cached += sum(b & 1 for b in pages.raw)
    return cached / total


def evict(files: list[Path]) -> None:
    for path in files:
        fd = os.open(path, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)


class MemorySampler:
    """Sums the resident memory of the engine's processes every 0.1 s, and reads the exact peak of each worker's processes."""

    def __init__(self, processes: dict[str, list]):
        self.workers = processes["workers"]
        self.groups = {"workers": [pid for pids in self.workers for pid in pids], "control": processes["control"]}
        self.samples = []
        self.idle = [sum(map(self._anonymous, pids)) for pids in self.workers]
        self.done = threading.Event()
        for pid in self.groups["workers"]:
            try:
                Path(f"/proc/{pid}/clear_refs").write_text("5")  # restarts the peak at the current value
            except OSError:
                pass
        self.thread = threading.Thread(target=self._sample, daemon=True)
        self.thread.start()

    @staticmethod
    def _resident(pid: int) -> int:
        try:
            return int(Path(f"/proc/{pid}/statm").read_text().split()[1]) * PAGE
        except (OSError, IndexError):
            return 0

    @staticmethod
    def _anonymous(pid: int) -> int:
        try:
            return int(Path(f"/proc/{pid}/status").read_text().split("RssAnon:")[1].split()[0]) * 1024
        except (OSError, IndexError):
            return 0

    def _sample(self) -> None:
        while True:
            self.samples.append({group: sum(map(self._resident, pids)) for group, pids in self.groups.items()})
            if self.done.wait(0.1):
                return

    def stop(self) -> dict:
        self.done.set()
        self.thread.join()
        peaks = []
        for pids in self.workers:
            peaks.append(0)
            for pid in pids:
                try:
                    status = Path(f"/proc/{pid}/status").read_text()
                    peaks[-1] += int(status.split("VmHWM:")[1].split()[0]) * 1024
                except (OSError, IndexError):
                    pass
        totals = [sum(s.values()) for s in self.samples]
        workers = [s["workers"] for s in self.samples]
        return {"peak": max(totals), "average": round(sum(totals) / len(totals)), "workers_peak": max(workers),
                "largest_worker_peak": max(peaks, default=None),
                "largest_idle_worker_anonymous": max(self.idle, default=None)}


class ClockSteps:
    """Notices steps of the wall clock, and predicts the next one if they come at regular intervals.

    Under WSL2 the wall clock can step back by more than a second twice a minute. Presto computes durations from it, and
    fails a query with "value is negative" if a step falls into the wrong moment. So no run starts when a step is due.
    """

    def __init__(self):
        self.steps: list[float] = []  # by CLOCK_MONOTONIC_RAW
        threading.Thread(target=self._watch, daemon=True).start()

    def _watch(self) -> None:
        last = now()
        while True:
            time.sleep(0.02)
            current = now()
            if abs((current["realtime"] - last["realtime"]) - (current["monotonic"] - last["monotonic"])) > 0.1:
                self.steps.append(current["raw"])
            last = current

    def wait(self, seconds: float) -> float:
        """Returns when no step is expected in the next `seconds`, and how long that took."""
        begin = now()["raw"]
        while len(self.steps) == 1 and now()["raw"] < self.steps[0] + 60:
            time.sleep(0.02)  # the interval is only known after the second step
        known = len(self.steps)
        if known < 2:
            return now()["raw"] - begin
        begin_check = now()["raw"]
        interval = self.steps[-1] - self.steps[-2]
        due = self.steps[-1] + interval
        while begin_check > due + 1 and interval > 10:
            due += interval
        if begin_check > due + 1 or begin_check + seconds < due - 0.5:
            return begin_check - begin
        while len(self.steps) == known and now()["raw"] < due + 1:
            time.sleep(0.02)
        return now()["raw"] - begin


class WorkerCgroups:
    """What the kernel counts for the container of each worker: CPU time, throttling, and reclaim at the memory limit."""

    def __init__(self, workers: list[list[int]]):
        self.paths = [cgroup_of(pids[0]) for pids in workers if pids]
        self.before = [self._read(p) for p in self.paths]

    @staticmethod
    def _read(path: Path) -> dict[str, int]:
        def table(name: str) -> dict[str, int]:
            return {k: int(v) for k, v in (line.split() for line in (path / name).read_text().splitlines())}

        cpu, events, memory = table("cpu.stat"), table("memory.events"), table("memory.stat")
        reads = [int(field[7:]) for field in (path / "io.stat").read_text().split() if field.startswith("rbytes=")]
        return {"cpu_us": cpu["usage_usec"], "throttled_us": cpu.get("throttled_usec", 0), "limit_hits": events["max"],
                "oom_kills": events["oom_kill"], "reclaimed_pages": memory["pgsteal"],
                "refaulted_pages": memory["workingset_refault_file"] + memory["workingset_refault_anon"],
                "major_faults": memory["pgmajfault"], "disk_read_bytes": sum(reads)}

    def stop(self) -> dict | None:
        """The increase since the start: the CPU time of each worker, the sum over all workers for the rest."""
        if not self.paths:
            return None
        if lost := sum(not p.exists() for p in self.paths):
            return {"lost_workers": lost}
        change = [{k: v - b[k] for k, v in self._read(p).items()} for p, b in zip(self.paths, self.before)]
        peaks = [int((p / "memory.peak").read_text()) for p in self.paths]
        return {"cpu_ms": [round(c["cpu_us"] / 1e3, 1) for c in change],
                **{k: sum(c[k] for c in change) for k in change[0] if k != "cpu_us"},
                "limit_bytes": [int(v) if v != "max" else None
                                for v in ((p / "memory.max").read_text().strip() for p in self.paths)],
                "largest_peak_since_start_bytes": max(peaks)}


def in_order_of_round(variants: list[str], number: int) -> list[str]:
    """Two variants run as A, B in one round and as B, A in the next. Three use all six orders in six rounds."""
    if len(variants) < 3:
        return variants[::-1] if number % 2 else variants
    begin = number % len(variants)
    rotated = variants[begin:] + variants[:begin]
    return rotated[::-1] if number // len(variants) % 2 else rotated


def machine() -> dict:
    cpu = next(line.split(":")[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
               if line.startswith("model name"))
    release = platform.release()
    return {"cpu": cpu, "cpus": os.cpu_count(), "kernel": release,
            "memory_bytes": os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"),
            "virtualization": "wsl2" if "microsoft" in release.lower() else None}


def run_one(adapter, query, variant: str, args, line: dict, longest: dict) -> tuple[str, str | None]:
    """Runs the query once and adds the results to `line`. Returns the verdict and the error."""
    verdict, error, answer = "ok", None, None
    processes = adapter.processes()
    cgroups = WorkerCgroups(processes["workers"])
    memory = MemorySampler(processes)
    busy = busy_seconds()
    begin = now()
    try:
        answer = adapter.run(query, variant, args.timeout)
    except (EngineError, OSError, subprocess.SubprocessError) as e:
        verdict, error = "ERROR", str(e)
    end = now()
    busy = {cpu: after - busy[cpu] for cpu, after in busy_seconds().items()}
    line["cpu_busy_seconds"] = {name: round(sum(busy[cpu] for cpu in cpus), 2) for name, cpus in args.cpu_groups.items()}
    line["memory_bytes"] = memory.stop()
    line["worker_cgroups"] = cgroups.stop()
    took = {k: end[k] - begin[k] for k in end}
    rates = {f"{k}_per_raw": took[k] / took["raw"] for k in ("monotonic", "realtime")}
    line["seconds"] = took["raw"]
    longest[query.id, variant] = max(took["raw"], longest.get((query.id, variant), 0))
    line["monotonic_per_raw"] = rates["monotonic_per_raw"]
    line["realtime_per_raw"] = rates["realtime_per_raw"]
    if answer:
        try:
            adapter.collect(query, answer, rates | {"seconds": took["raw"]})
        except EngineError as e:
            verdict, error = "ERROR", str(e)
        wrong = None if answer.types == query.types else f"types {answer.types} instead of {query.types}"
        wrong = wrong or difference(query.rows, answer.rows, query.is_ordered)
        if not wrong and answer.matched_events not in (None, query.matched_events):
            wrong = f"{answer.matched_events} matched events, expected {query.matched_events}"
        if wrong:
            verdict, error = "MISMATCH", wrong
    line |= {"engine_seconds": answer and answer.engine_seconds, "num_rows": answer and len(answer.rows),
             "rows": answer and answer.rows[:20],
             "matched_events": answer and answer.matched_events, "verdict": verdict, "error": error,
             "details": answer.details if answer else {}}
    return verdict, error


def write_full(adapter, queries: list, variants: list[str], args) -> None:
    with gzip.open(args.full, "xt", compresslevel=1) as f:
        for query in queries:
            everything = dataclasses.replace(query, order_by=[], limit=None,
                                             presto_sql=re.sub(r" ORDER BY .* LIMIT \d+$", "", query.presto_sql))
            for variant in variants:
                answer = adapter.run(everything, variant, args.timeout)
                f.writelines(json.dumps([f"{query.id}:{variant}", *row]) + "\n" for row in answer.rows)
                adapter.clean_up(query, variant)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine", choices=ADAPTERS, required=True)
    parser.add_argument("--variants", help="comma-separated, e.g. map,direct. Default: those of the engine's adapter")
    parser.add_argument("--worker-cpus", default=os.environ["WORKER_CPUS"].replace(" ", ","),
                        help="one worker for each CPU, pinned to it")
    parser.add_argument("--control-cpus", default=os.environ["CONTROL_CPUSET"])
    parser.add_argument("--worker-memory", default="512m")
    parser.add_argument("--cold", type=int, default=3, help="measured cold rounds")
    parser.add_argument("--warm-up", type=int, default=3, help="rounds before the hot ones")
    parser.add_argument("--hot", type=int, default=5, help="measured hot rounds")
    parser.add_argument("--few", default="", help="comma-separated queries that run 1 time for warm-up, 1 cold and 3 hot")
    parser.add_argument("--slow-seconds", type=float, default=20, help="the same for queries whose first run takes longer")
    parser.add_argument("--check-seconds", type=float, default=60, help="how long machine.py checks the clocks, 0: not at all")
    parser.add_argument("--full", type=Path, help="new file (.jsonl.gz): first run each query once without its ORDER BY and"
                        " LIMIT and write all rows, for presto/check_full.py")
    parser.add_argument("--tolerate", default="", help="comma-separated containers, or all, that may run besides, on a machine that"
                        " may be busy, for trials only")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=600)
    parser.add_argument("--queries-file", type=Path, default=BENCH / "queries.json")
    parser.add_argument("--session", help="name of the session in the results. Default: that of the output file")
    parser.add_argument("--state", type=Path, required=True, help="new directory for the engine's files")
    parser.add_argument("--output", type=Path, required=True, help="new file for the results")
    parser.add_argument("ids", nargs="*", help="query IDs, default: all")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.output.exists() or args.state.exists():
        raise SystemExit(f"{args.output} or {args.state} exists")
    module, name = ADAPTERS[args.engine]
    adapter = getattr(importlib.import_module(module), name)()
    variants = args.variants.split(",") if args.variants else adapter.default_variants or adapter.variants
    if unknown := set(variants) - set(adapter.variants):
        raise SystemExit(f"unknown variants: {sorted(unknown)}")
    adapter.selected = variants
    queries = load_queries(args.queries_file, args.ids)
    few = set(filter(None, args.few.split(",")))
    if unknown := few - {q.id for q in queries}:
        raise SystemExit(f"unknown queries in --few: {sorted(unknown)}")
    resources = Resources(cpu_list(args.worker_cpus), args.control_cpus, args.worker_memory)
    siblings = siblings_of(resources.worker_cpus)
    if shared := set(siblings + resources.worker_cpus) & set(cpu_list(args.control_cpus)):
        raise SystemExit(f"the CPUs {sorted(shared)} for the rest are on cores of the workers")
    args.cpu_groups = {"workers": resources.worker_cpus, "other_threads_of_worker_cores": siblings,
                       "control": cpu_list(args.control_cpus)}
    os.sched_setaffinity(0, cpu_list(args.control_cpus))
    checksums = subprocess.run(["sha256sum", "SHA256SUMS"], cwd=os.environ["ARCHIVES"], capture_output=True, text=True,
                               check=True).stdout.split()[0]
    running = subprocess.run(["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True,
                             check=True).stdout.split()
    if (others := set(running) - set(args.tolerate.split(","))) and args.tolerate != "all":
        print(f"other containers are running: {sorted(others)}")
        return NOT_FIT
    is_trial = bool(args.tolerate) or not args.check_seconds
    fitness = check(args.check_seconds, resources.worker_cpus) if args.check_seconds else None
    print(f"machine: {json.dumps(fitness)}", flush=True)
    if fitness and fitness["problems"] and not is_trial:
        print("; ".join(fitness["problems"]))
        return NOT_FIT
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.state.mkdir(parents=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # so that the engine is stopped
    (args.state / "pid").write_text(str(os.getpid()))
    rng = random.Random(args.seed)
    session = args.session or args.output.stem
    plan = [("cold", "warm-up", 0)] if args.cold else []
    plan += [("cold", "measured", r) for r in range(args.cold)]
    plan += [("hot", "warm-up", r) for r in range(args.warm_up)] + [("hot", "measured", r) for r in range(args.hot)]
    code = 0
    clock_steps, longest = ClockSteps(), {}
    slow = {(q.id, v) for q in queries for v in variants if q.id in few}

    def is_wanted(query, variant: str, scenario: str, phase: str, number: int) -> bool:
        if (query.id, variant) not in slow:
            return True
        if phase == "warm-up":
            return number == 0 and (scenario == "cold" or not args.cold)
        return number == args.cold - 1 if scenario == "cold" else number < 3

    session_begin = now()
    try:
        adapter.start(resources, args.state.resolve())
        registered = adapter.check_workers()
        files = adapter.cached_files()
        header = {
            "format": 3, "session": session, "is_trial": is_trial, "machine_check": fitness,
            "engine": {"name": adapter.name, "adapter": Path(sys.modules[module].__file__).name,
                       "tested": adapter.tested, **adapter.describe()},
            "other_containers": running, "machine": machine(), "resources": resources.to_json() | {"registered_workers": registered},
            "dataset": {"name": os.environ["DATASET"], "checksums_sha256": checksums, "archives": 0}}
        archives = Path(os.environ["ARCHIVES"]) / "archives" / os.environ["DATASET"]
        header["dataset"]["archives"] = len(list(archives.iterdir()))
        header["dataset"]["archive_format"] = subprocess.run(
            [sys.executable, "-I", str(EARLIER / "dataset/archive_version.py"), str(archives)], capture_output=True, text=True,
            check=True).stdout.strip()
        if args.full:
            write_full(adapter, queries, variants, args)
        print(f"{adapter.name} is ready: {registered} workers registered, load {os.getloadavg()[0]:.2f}", flush=True)
        with args.output.open("x") as output:
            for number, (scenario, phase, round_index) in enumerate(plan):
                order = rng.sample(queries, len(queries))
                if scenario == "cold" and phase == "measured":
                    order.sort(key=lambda q: any(i == q.id for i, _ in slow))
                num_runs = 0
                for position, query in enumerate(order):
                    usable = [v for v in variants if adapter.supports(query, v)
                              and is_wanted(query, v, scenario, phase, round_index)]
                    usable = in_order_of_round(usable, number + queries.index(query))
                    for variant in usable:
                        is_cold = scenario == "cold" and phase == "measured"
                        waited = clock_steps.wait(1.2 * longest.get((query.id, variant), 4) + 0.2)
                        if is_cold:
                            adapter.clear_internal_caches()
                            evict(files)
                        line = header | {
                            "time_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
                            "query": query.id, "variant": variant, "scenario": scenario,
                            "phase": phase, "round": round_index, "position": position, "seed": args.seed,
                            "cached_share": round(cached_share(files), 4),
                            "waited_for_clock_step_seconds": round(waited, 3)}
                        verdict, error = run_one(adapter, query, variant, args, line, longest)
                        output.write(json.dumps(line) + "\n")
                        output.flush()
                        if verdict != "ok":
                            print(f"{query.id} {variant} {scenario} {phase} {round_index}: {verdict}: {error}", flush=True)
                            raise EngineError("measuring stops at the first wrong or failed run")
                        # Not measured: rows that a query leaves in a database would slow down the next one.
                        adapter.clean_up(query, variant)
                        num_runs += 1
                print(f"{scenario} {phase} {round_index}: {num_runs} runs ok", flush=True)
                if number == 0:
                    slow |= {key for key, seconds in longest.items() if seconds > args.slow_seconds}
                    print(f"with 1 warm-up, 1 cold and 3 hot runs: {sorted(slow)}", flush=True)
        adapter.check_workers()
        print("all values as expected")
    except EngineError as e:
        print(f"FAILED: {e}", flush=True)
        code = 1
    finally:
        adapter.stop()
        end = now()
        print(f"session of {end['raw'] - session_begin['raw']:.0f} s, CLOCK_MONOTONIC / CLOCK_MONOTONIC_RAW:"
              f" {(end['monotonic'] - session_begin['monotonic']) / (end['raw'] - session_begin['raw']):.4f}", flush=True)
    return code


if __name__ == "__main__":
    sys.exit(main())
