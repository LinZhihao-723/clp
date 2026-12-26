#!/usr/bin/env python3
"""Runs the same work on each CPU alone, and on several CPUs at once. Shows if the CPUs of the workers are alike.

Usage: cpu_speed.py [CPU lists to run at once, default: 0-3 0-7 0-15]
"""

import json
import multiprocessing
import os
import sys
import time
import zlib

DATA = bytes(range(256)) * 4096


def work(cpu: int, barrier=None, results=None) -> float:
    os.sched_setaffinity(0, {cpu})
    if barrier:
        barrier.wait()
    best = float("inf")
    for _ in range(3):
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        for _ in range(40):
            zlib.crc32(zlib.compress(DATA, 1))
        best = min(best, time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin)
    if results is not None:
        results[cpu] = best
    return best


def main() -> None:
    cpus = sorted(os.sched_getaffinity(0))
    out = {"alone_ms": {cpu: round(work(cpu) * 1e3, 1) for cpu in cpus}}
    for text in sys.argv[1:] or ["0-3", "0-7", "0-15"]:
        first, _, last = text.partition("-")
        group = range(int(first), int(last or first) + 1)
        barrier, results = multiprocessing.Barrier(len(group)), multiprocessing.Manager().dict()
        processes = [multiprocessing.Process(target=work, args=(cpu, barrier, results)) for cpu in group]
        for process in processes:
            process.start()
        for process in processes:
            process.join()
        out[f"at_once_{text}_ms"] = {cpu: round(results[cpu] * 1e3, 1) for cpu in group}
    print(json.dumps(out))


if __name__ == "__main__":
    main()
