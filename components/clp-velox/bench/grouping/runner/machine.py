#!/usr/bin/env python3
"""Checks the machine before a session: the clocks, whether anything else runs, and the speed of the workers' CPUs.

Usage: machine.py [--seconds 60] [--worker-cpus 0,2,4,6,8,10,12,14]. Prints JSON. Exit code 75: not fit for measuring.

The runner times with CLOCK_MONOTONIC_RAW. It is compared with the hardware clock, which the host keeps, because the
wall clock is corrected in between and can be wrong by more than half a percent for a while.
"""
import argparse
import json
import multiprocessing
import os
import sys
import time
import zlib
from pathlib import Path

CLOCKS = {"raw": time.CLOCK_MONOTONIC_RAW, "monotonic": time.CLOCK_MONOTONIC, "realtime": time.CLOCK_REALTIME}
RTC = Path("/sys/class/rtc/rtc0/since_epoch")
MAX_RAW_ERROR = 0.001
MAX_BUSY_CPUS = 1.0
NOT_FIT = 75
DATA = bytes(range(256)) * 4096


def cpu_list(text: str) -> list[int]:
    out = []
    for part in text.split(","):
        first, _, last = part.partition("-")
        out += range(int(first), int(last or first) + 1)
    return out


def now() -> dict[str, float]:
    return {name: time.clock_gettime(clock) for name, clock in CLOCKS.items()}


def siblings_of(cpus: list[int]) -> list[int]:
    """The other threads of the CPUs' cores."""
    path = "/sys/devices/system/cpu/cpu{}/topology/thread_siblings_list"
    return sorted({s for cpu in cpus for s in cpu_list(Path(path.format(cpu)).read_text().strip())} - set(cpus))


def busy_seconds() -> dict[int, float]:
    """The time that each CPU has worked since the start of the machine."""
    out = {}
    for line in Path("/proc/stat").read_text().splitlines():
        name, *fields = line.split()
        if name.startswith("cpu") and name != "cpu":
            user, nice, system, _, _, irq, softirq, steal = map(int, fields[:8])
            out[int(name[3:])] = (user + nice + system + irq + softirq + steal) / os.sysconf("SC_CLK_TCK")
    return out


def rtc_edge() -> tuple[int, dict[str, float]]:
    before = RTC.read_text()
    while (after := RTC.read_text()) == before:
        time.sleep(0.001)
    return int(after), now()


def _work(cpu: int, barrier, results) -> None:
    os.sched_setaffinity(0, {cpu})
    best = float("inf")
    for _ in range(5):
        barrier.wait()
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        for _ in range(40):
            zlib.crc32(zlib.compress(DATA, 1))
        best = min(best, time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin)
    results[cpu] = best


def speed(cpus: list[int]) -> dict[int, float]:
    """Milliseconds for the same work on all of the CPUs at once, the best of 5."""
    with multiprocessing.Manager() as manager:
        barrier, results = multiprocessing.Barrier(len(cpus)), manager.dict()
        processes = [multiprocessing.Process(target=_work, args=(cpu, barrier, results)) for cpu in cpus]
        for process in processes:
            process.start()
        for process in processes:
            process.join()
        return {cpu: round(results[cpu] * 1e3, 1) for cpu in cpus}


def check(seconds: float, worker_cpus: list[int]) -> dict:
    """`problems` is empty if the machine is fit for a session."""
    problems = []
    rtc_begin, begin = rtc_edge()
    busy_begin = busy_seconds()
    time.sleep(seconds)
    busy_end, idle_end = busy_seconds(), now()
    rtc_end, end = rtc_edge()
    took = {name: end[name] - begin[name] for name in CLOCKS}
    clock = {"seconds": took["raw"], "raw_per_rtc": took["raw"] / (rtc_end - rtc_begin),
             "monotonic_per_raw": took["monotonic"] / took["raw"], "realtime_per_raw": took["realtime"] / took["raw"]}
    if abs(clock["raw_per_rtc"] - 1) > MAX_RAW_ERROR + 0.005 / took["raw"]:
        problems.append(f"CLOCK_MONOTONIC_RAW runs at {clock['raw_per_rtc']:.4f} of the hardware clock's speed")
    busy = sum(busy_end.values()) - sum(busy_begin.values())
    busy /= idle_end["raw"] - begin["raw"]
    if busy > MAX_BUSY_CPUS:
        problems.append(f"other programs use {busy:.1f} CPUs")
    return {"clock": {k: round(v, 6) for k, v in clock.items()}, "busy_cpus": round(busy, 3),
            "worker_cpu_ms": speed(worker_cpus), "problems": problems}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--seconds", type=float, default=60)
    parser.add_argument("--worker-cpus", default=os.environ.get("WORKER_CPUS", "0 2 4 6 8 10 12 14").replace(" ", ","))
    args = parser.parse_args()
    result = check(args.seconds, cpu_list(args.worker_cpus))
    print(json.dumps(result))
    sys.exit(NOT_FIT if result["problems"] else 0)


if __name__ == "__main__":
    main()
