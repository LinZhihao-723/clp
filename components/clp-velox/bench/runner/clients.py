"""Several clients that submit the same query at the same moment, each a process with its own connection to the engine."""

import multiprocessing
import time
from dataclasses import dataclass

from adapters.base import Adapter, Answer, EngineError, Query

LEAD_SECONDS = 0.05  # between handing out the query and the common start


@dataclass
class ClientRun:
    seconds: float  # from the common start to this client's final values
    start_lag_seconds: float  # how much later than the common start it submitted
    answer: Answer | None
    error: str | None


def _now() -> float:
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


def _serve(adapter: Adapter, pipe) -> None:
    try:
        adapter.connect()
        pipe.send("ready")
    except Exception as e:
        pipe.send(f"{type(e).__name__}: {e}")
        return
    while request := pipe.recv():
        query, variant, timeout, start = request
        while (left := start - _now()) > 0:
            if left > 0.001:
                time.sleep(left - 0.0005)
        begin, answer, error = _now(), None, None
        try:
            answer = adapter.run(query, variant, timeout)
        except Exception as e:
            error = f"{type(e).__name__}: {e}"
        pipe.send(ClientRun(_now() - start, begin - start, answer, error))
    adapter.disconnect()


class Clients:
    def __init__(self, adapter: Adapter, count: int):
        context = multiprocessing.get_context("fork")  # the children get the started adapter
        self.pipes, self.processes = [], []
        for _ in range(count):
            ours, theirs = context.Pipe()
            process = context.Process(target=_serve, args=(adapter, theirs), daemon=True)
            process.start()
            theirs.close()
            self.pipes.append(ours)
            self.processes.append(process)
        states = [self._receive(p, 60) for p in self.pipes]
        if any(s != "ready" for s in states):
            raise EngineError(f"not all clients are connected: {states}")

    @staticmethod
    def _receive(pipe, timeout: float):
        if not pipe.poll(timeout):
            raise EngineError(f"a client didn't answer within {timeout} s")
        try:
            return pipe.recv()
        except EOFError as e:
            raise EngineError("a client ended") from e

    def run(self, query: Query, variant: str, timeout: float) -> list[ClientRun]:
        start = _now() + LEAD_SECONDS
        for pipe in self.pipes:
            pipe.send((query, variant, timeout, start))
        return [self._receive(p, timeout + 30) for p in self.pipes]

    def stop(self) -> None:
        for pipe in self.pipes:
            try:
                pipe.send(None)
            except OSError:
                pass
        deadline = time.monotonic() + 10
        for process in self.processes:
            process.join(max(0, deadline - time.monotonic()))
            if process.is_alive():
                process.kill()  # after a failure, it can still wait for the engine


class CpuLoad:
    """The busy share of each of the given CPUs since the start, by /proc/stat."""

    def __init__(self, cpus: list[int]):
        self.cpus = cpus
        self.before = self._read()

    def _read(self) -> dict[int, tuple[int, int]]:
        out = {}
        with open("/proc/stat") as f:
            for line in f:
                name, *ticks = line.split()
                if name.startswith("cpu") and name != "cpu" and int(name[3:]) in self.cpus:
                    ticks = list(map(int, ticks[:8]))
                    out[int(name[3:])] = (sum(ticks), ticks[3] + ticks[4])
        return out

    def stop(self) -> list[float]:
        after = self._read()
        return [round(1 - (after[c][1] - self.before[c][1]) / max(1, after[c][0] - self.before[c][0]), 3) for c in self.cpus]
