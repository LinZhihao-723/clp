"""Presto with the CLP connector, on the cluster of the earlier benchmark, `$EARLIER/presto`. The SQL is in queries.json."""

import json
import os
import subprocess
import sys
from pathlib import Path

from adapters.base import (EARLIER, Adapter, Answer, EngineError, Resources, cgroup_of, container_pids, containers, docker,
                           images_of)
from machine import cpu_list

PRESTO = EARLIER / "presto"
sys.path.append(str(PRESTO))


class PrestoAdapter(Adapter):
    name = "presto"
    tested = True
    variants = ["default"]

    def start(self, resources: Resources, state: Path) -> None:
        from client import DEFAULT_URL, Client
        self.resources = resources
        self.environment = os.environ | {"WORKER_CPUS": " ".join(map(str, resources.worker_cpus)),
                                         "CONTROL_CPUSET": resources.control_cpus,
                                         "WORKER_MEMORY": resources.worker_memory}
        self.project = os.environ["PRESTO_PROJECT"]
        self._cluster("setup")  # also checks SHA256SUMS
        self._cluster("start")
        self.services = containers(self.project)
        self.workers = [self.services[f"worker-{i}"][0] for i in range(len(resources.worker_cpus))]
        self.started_at = self._started_at()
        self.client = Client(DEFAULT_URL)

    def _cluster(self, command: str) -> str:
        done = subprocess.run([str(PRESTO / "cluster.sh"), command], capture_output=True, text=True, env=self.environment)
        if done.returncode:
            raise EngineError(f"cluster.sh {command}: {(done.stdout + done.stderr)[-3000:]}")
        return done.stdout

    def _started_at(self) -> str:
        return docker("inspect", "--format", "{{.State.Running}} {{.State.StartedAt}}",
                      *(c for ids in self.services.values() for c in ids))

    def check_workers(self) -> int:
        active = self.client.active_workers()
        if active != len(self.resources.worker_cpus):
            raise EngineError(f"{active} active workers instead of {len(self.resources.worker_cpus)}")
        if self._started_at() != self.started_at:
            raise EngineError("a container was restarted")
        groups = [(c, {cpu}) for c, cpu in zip(self.workers, self.resources.worker_cpus)]
        control = set(cpu_list(self.resources.control_cpus))
        groups += [(c, control) for ids in self.services.values() for c in ids if c not in self.workers]
        for container, cpus in groups:
            for pid in container_pids(container):
                for thread in Path(f"/proc/{pid}/task").iterdir():
                    try:
                        affinity = os.sched_getaffinity(int(thread.name))
                    except ProcessLookupError:
                        continue
                    if not affinity <= cpus:
                        raise EngineError(f"thread {thread.name} of {container} runs on {affinity}, not on {cpus}")
        return active

    def describe(self) -> dict:
        return {"revisions": {}, "images": images_of(self.services), "settings": json.loads(self._cluster("describe"))}

    def cached_files(self) -> list[Path]:
        return [p for p in (Path(os.environ["ARCHIVES"]) / "archives").rglob("*") if p.is_file()]

    def clear_internal_caches(self) -> None:
        pass  # Velox's data cache is off. Only names and types of columns are cached, see its README.

    def processes(self) -> dict[str, list]:
        return {"workers": [container_pids(c) for c in self.workers],
                "control": [p for ids in self.services.values() for c in ids if c not in self.workers
                            for p in container_pids(c)]}

    def run(self, query, variant: str, timeout: float) -> Answer:
        from client import PrestoError
        self.client.timeout = timeout
        try:
            result = self.client.run(query.presto_sql)
        except PrestoError as e:
            raise EngineError(str(e)) from e
        return Answer([t for _, t in result.columns], result.rows, result.engine_seconds, None,
                      {"query_id": result.query_id, "sql": query.presto_sql})

    def collect(self, query, answer: Answer, clock: dict) -> None:
        from check import details
        answer.details |= details(self.client.info(answer.details["query_id"]))
        coordinator = cgroup_of(container_pids(self.services["coordinator"][0])[0])
        events = dict(line.split() for line in (coordinator / "memory.events").read_text().splitlines())
        # Since the start of the coordinator.
        answer.details["coordinator"] = {"limit_hits": int(events["max"]), "oom_kills": int(events["oom_kill"]),
                                         "peak_bytes": int((coordinator / "memory.peak").read_text())}

    def stop(self) -> None:
        if getattr(self, "environment", None):
            self._cluster("stop")
