#!/usr/bin/env python3
"""Runs the benchmark's queries on one engine and writes one JSON line per run, in the format of bench/README.md.

Starts the engine, runs a warm-up round, the cold rounds (archives dropped from the page cache before every run), the
warm-up rounds of the hot scenario and its measured rounds, checks every value of every run, and stops the engine.
Stops at the first wrong value or error. Start it through session.sh, which sets the environment.

With --clients N, N clients submit each query at the same moment, in hot rounds only. A line then has the average of
their times as "seconds", and each client's own under "clients".
"""

import argparse
import ctypes
import importlib
import json
import math
import mmap
import os
import platform
import random
import signal
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters import ADAPTERS  # noqa: E402
from adapters.base import BENCH, EngineError, Resources, cgroup_of, load_queries  # noqa: E402
from clients import Clients, CpuLoad  # noqa: E402

PAGE = mmap.PAGESIZE
CLOCKS = {"raw": time.CLOCK_MONOTONIC_RAW, "monotonic": time.CLOCK_MONOTONIC, "realtime": time.CLOCK_REALTIME}


def cpu_list(text: str) -> list[int]:
    out = []
    for part in text.split(","):
        first, _, last = part.partition("-")
        out += range(int(first), int(last or first) + 1)
    return out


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


def now() -> dict[str, float]:
    return {name: time.clock_gettime(clock) for name, clock in CLOCKS.items()}


def difference(expected: list, values: list) -> str | None:
    if len(values) != len(expected):
        return f"{len(values)} values instead of {len(expected)}"
    wrong = [i for i, (e, v) in enumerate(zip(expected, values)) if type(e) is not type(v) or e != v]
    return f"values {wrong} differ, expected {expected}" if wrong else None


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
    begin = now()
    try:
        answer = adapter.run(query, variant, args.timeout)
    except (EngineError, OSError, subprocess.SubprocessError) as e:
        verdict, error = "ERROR", str(e)
    end = now()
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
        wrong = difference(adapter.expected(query, variant), answer.values)
        if not wrong and answer.matched_events not in (None, query.matched_events):
            wrong = f"{answer.matched_events} matched events, expected {query.matched_events}"
        if wrong:
            verdict, error = "MISMATCH", wrong
    line |= {"engine_seconds": answer and answer.engine_seconds, "values": answer and answer.values,
             "matched_events": answer and answer.matched_events, "verdict": verdict, "error": error,
             "details": answer.details if answer else {}}
    return verdict, error


def run_clients(clients: Clients, adapter, query, variant: str, args, line: dict, longest: dict) -> tuple[str, str | None]:
    """Runs the query with all clients at once and adds the results to `line`. Returns the verdict and the error."""
    processes = adapter.processes()
    cgroups, memory, load = WorkerCgroups(processes["workers"]), MemorySampler(processes), CpuLoad(cpu_list(args.control_cpus))
    begin = now()
    runs = clients.run(query, variant, args.timeout)
    end = now()
    line["control_cpu_load"] = load.stop()
    line["memory_bytes"] = memory.stop()
    line["worker_cgroups"] = cgroups.stop()
    took = {k: end[k] - begin[k] for k in end}
    rates = {f"{k}_per_raw": took[k] / took["raw"] for k in ("monotonic", "realtime")}
    longest[query.id, variant] = max(took["raw"], longest.get((query.id, variant), 0))
    problems, out = [], []
    for number, run in enumerate(runs):
        answer, error = run.answer, run.error
        if answer:
            try:
                adapter.collect(query, answer, rates | {"seconds": run.seconds})
            except EngineError as e:
                error = str(e)
            wrong = difference(adapter.expected(query, variant), answer.values)
            if not wrong and answer.matched_events not in (None, query.matched_events):
                wrong = f"{answer.matched_events} matched events, expected {query.matched_events}"
            error = error or (wrong and f"MISMATCH: {wrong}")
        if error:
            problems.append(f"client {number}: {error}")
        out.append({"seconds": run.seconds, "start_lag_seconds": run.start_lag_seconds,
                    "engine_seconds": answer and answer.engine_seconds, "values": answer and answer.values,
                    "matched_events": answer and answer.matched_events, "error": error,
                    "details": answer.details if answer else {}})
    seconds = [r.seconds for r in runs]
    verdict = "ok" if not problems else "MISMATCH" if any("MISMATCH" in p for p in problems) else "ERROR"
    line |= rates | {"seconds": math.fsum(seconds) / len(seconds), "fastest_seconds": min(seconds),
                     "all_done_seconds": max(seconds), "clients": out, "verdict": verdict,
                     "error": "; ".join(problems) or None}
    return verdict, line["error"]


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine", choices=ADAPTERS, default="clp-velox")
    parser.add_argument("--variants", help="comma-separated, e.g. velox,datafusion,loop. Default: those of the engine's adapter")
    parser.add_argument("--forms", default="full", help="comma-separated: full, count, extremum")
    parser.add_argument("--worker-cpus", default="0-7", help="one worker for each CPU, pinned to it")
    parser.add_argument("--control-cpus", default="8-15")
    parser.add_argument("--worker-memory", default="512m")
    parser.add_argument("--cold", type=int, default=3, help="measured cold rounds")
    parser.add_argument("--warm-up", type=int, default=3, help="rounds before the hot ones")
    parser.add_argument("--hot", type=int, default=5, help="measured hot rounds")
    parser.add_argument("--clients", type=int, default=1, help="more than 1: so many submit the same query at once, hot only")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=600)
    parser.add_argument("--queries-file", type=Path, default=BENCH / "queries.json")
    parser.add_argument("--state", type=Path, required=True, help="new directory for the engine's files")
    parser.add_argument("--output", type=Path, required=True, help="new file for the results")
    parser.add_argument("ids", nargs="*", help="query IDs, default: all")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.clients > 1:
        args.cold = 0
    if args.output.exists() or args.state.exists():
        raise SystemExit(f"{args.output} or {args.state} exists")
    module, name = ADAPTERS[args.engine]
    adapter = getattr(importlib.import_module(module), name)()
    variants = args.variants.split(",") if args.variants else adapter.default_variants or adapter.variants
    if unknown := set(variants) - set(adapter.variants):
        raise SystemExit(f"unknown variants: {sorted(unknown)}")
    queries = load_queries(args.queries_file, args.forms.split(","), args.ids)
    resources = Resources(cpu_list(args.worker_cpus), args.control_cpus, args.worker_memory)
    os.sched_setaffinity(0, cpu_list(args.control_cpus))
    checksums = subprocess.run(["sha256sum", "SHA256SUMS"], cwd=os.environ["ARCHIVES"], capture_output=True, text=True,
                               check=True).stdout.split()[0]
    running = subprocess.run(["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True,
                             check=True).stdout.split()
    if running:
        raise SystemExit(f"other containers are running: {running}")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.state.mkdir(parents=True)
    rng = random.Random(args.seed)
    session = args.output.stem
    plan = [("cold", "warm-up", 0)] if args.cold else []
    plan += [("cold", "measured", r) for r in range(args.cold)]
    plan += [("hot", "warm-up", r) for r in range(args.warm_up)] + [("hot", "measured", r) for r in range(args.hot)]
    code, clients = 0, None
    clock_steps, longest = ClockSteps(), {}
    session_begin = now()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # so that the engine is stopped
    try:
        adapter.start(resources, args.state.resolve())
        registered = adapter.check_workers()
        files = adapter.cached_files()
        if args.clients > 1:
            adapter.num_clients = args.clients
            clients = Clients(adapter, args.clients)
        header = {
            "format": 1, "session": session,
            "engine": {"name": adapter.name, "adapter": Path(sys.modules[module].__file__).name,
                       "tested": adapter.tested, **adapter.describe()},
            "machine": machine(), "resources": resources.to_json() | {"registered_workers": registered},
            "num_clients": args.clients,
            "dataset": {"name": os.environ["DATASET"], "checksums_sha256": checksums, "archives": 0}}
        archives = Path(os.environ["ARCHIVES"]) / "archives" / os.environ["DATASET"]
        header["dataset"]["archives"] = len(list(archives.iterdir()))
        header["dataset"]["archive_format"] = subprocess.run(
            [sys.executable, "-I", str(BENCH / "dataset/archive_version.py"), str(archives)], capture_output=True, text=True,
            check=True).stdout.strip()
        print(f"{adapter.name} is ready: {registered} workers registered, load {os.getloadavg()[0]:.2f}", flush=True)
        with args.output.open("x") as output:
            for number, (scenario, phase, round_index) in enumerate(plan):
                order = rng.sample(queries, len(queries))
                for position, query in enumerate(order):
                    usable = [v for v in variants if adapter.supports(query, v)]
                    usable = in_order_of_round(usable, number + queries.index(query))
                    for variant in usable:
                        is_cold = scenario == "cold" and phase == "measured"
                        waited = clock_steps.wait(1.2 * longest.get((query.id, variant), 4) + 0.2)
                        if is_cold:
                            adapter.clear_internal_caches()
                            evict(files)
                        line = header | {
                            "time_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
                            "query": query.id, "form": query.form, "variant": variant, "scenario": scenario,
                            "phase": phase, "round": round_index, "position": position, "seed": args.seed,
                            "cached_share": round(cached_share(files), 4),
                            "waited_for_clock_step_seconds": round(waited, 3)}
                        if clients:
                            verdict, error = run_clients(clients, adapter, query, variant, args, line, longest)
                        else:
                            verdict, error = run_one(adapter, query, variant, args, line, longest)
                        output.write(json.dumps(line) + "\n")
                        output.flush()
                        if verdict != "ok":
                            print(f"{query.id} {variant} {scenario} {phase} {round_index}: {verdict}: {error}", flush=True)
                            raise EngineError("measuring stops at the first wrong or failed run")
                print(f"{scenario} {phase} {round_index}: {len(order)} queries ok", flush=True)
        adapter.check_workers()
        print("all values as expected")
    except EngineError as e:
        print(f"FAILED: {e}", flush=True)
        code = 1
    finally:
        if clients:
            clients.stop()
        adapter.stop()
        end = now()
        print(f"session of {end['raw'] - session_begin['raw']:.0f} s, CLOCK_MONOTONIC / CLOCK_MONOTONIC_RAW:"
              f" {(end['monotonic'] - session_begin['monotonic']) / (end['raw'] - session_begin['raw']):.4f}", flush=True)
    return code


if __name__ == "__main__":
    sys.exit(main())
