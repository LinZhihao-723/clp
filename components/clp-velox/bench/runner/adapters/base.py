"""What the runner and the adapters share: the interface of an adapter, the queries, and helpers for Docker."""

import json
import subprocess
from dataclasses import dataclass, field, replace
from pathlib import Path

BENCH = Path(__file__).resolve().parent.parent.parent


class EngineError(Exception):
    """The engine failed, or its answer isn't complete. Never turned into NULL or 0."""


@dataclass(frozen=True)
class Resources:
    worker_cpus: list[int]  # one worker for each, pinned to it
    control_cpus: str  # everything of the engine that isn't a worker, as Docker's --cpuset-cpus
    worker_memory: str  # limit of each worker, as Docker's --memory

    def to_json(self) -> dict:
        return {"workers": len(self.worker_cpus), "worker_cpus": self.worker_cpus,
                "cpuset": ",".join(map(str, self.worker_cpus)), "control_cpuset": self.control_cpus,
                "worker_memory_limit": self.worker_memory}


@dataclass(frozen=True)
class Query:
    id: str  # with the form behind a colon, unless the form is "full"
    base_id: str
    form: str  # full, count (only COUNT(*)) or extremum (only the first MAX or MIN)
    kql: str
    time_range_ms: dict | None
    aggregates: list[dict]
    aggregate_indices: list[int] | None  # the kept aggregates of the full form, None for the added COUNT(*)
    presto_sql: str
    expected: list
    matched_events: int


@dataclass
class Answer:
    values: list
    engine_seconds: float | None = None
    matched_events: int | None = None
    details: dict = field(default_factory=dict)


class Adapter:
    name = ""
    tested = False
    variants = ["default"]  # e.g. the two row filters. The runner alternates them
    default_variants: list[str] | None = None  # those without --variants, None for all
    num_clients = 1  # how many clients run at once

    def start(self, resources: Resources, state: Path) -> None:
        """Returns when a query can run. `state` is a new directory for everything that the engine writes."""
        raise NotImplementedError

    def describe(self) -> dict:
        """Revisions, images and settings, for "engine" of the results. Called after start."""
        raise NotImplementedError

    def check_workers(self) -> int:
        """Returns the number of workers that are registered and alive, and fails if it isn't as configured."""
        raise NotImplementedError

    def cached_files(self) -> list[Path]:
        """The archives, to drop them from the page cache before a cold run."""
        raise NotImplementedError

    def clear_internal_caches(self) -> None:
        """Called before a cold run. Must fail if the engine caches data of its own that can't be cleared."""
        raise NotImplementedError

    def processes(self) -> dict[str, list]:
        """The PIDs of the engine: "workers" has a list for each worker, and "control" is one list for the rest."""
        raise NotImplementedError

    def supports(self, query: Query, variant: str) -> bool:
        return True

    def expected(self, query: Query, variant: str) -> list:
        return query.expected

    def run(self, query: Query, variant: str, timeout: float) -> Answer:
        """Submits the query and returns once all values are read. The runner takes the time around it. No retries."""
        raise NotImplementedError

    def connect(self) -> None:
        """Opens a connection of its own for `run`, in a process that was forked from the one that started the engine."""
        raise NotImplementedError

    def disconnect(self) -> None:
        """Closes the connection of `connect`."""

    def collect(self, query: Query, answer: Answer, clock: dict) -> None:
        """Adds details after the time was taken, e.g. from logs. `clock` has "realtime_per_raw" of the run."""

    def stop(self) -> None:
        raise NotImplementedError


def load_queries(path: Path, forms: list[str], ids: list[str]) -> list[Query]:
    queries, seen = [], set()
    base = json.loads(path.read_text())["queries"]
    if unknown := set(ids) - {q["id"] for q in base}:
        raise SystemExit(f"unknown queries: {sorted(unknown)}")
    for q in base:
        if ids and q["id"] not in ids:
            continue
        full = Query(q["id"], q["id"], "full", q["kql"], q["time_range_ms"], q["aggregates"], None, q["presto_sql"],
                     q["expected"]["values"], q["expected"]["matched_events"])
        for form in forms:
            if form == "full":
                queries.append(full)
            elif form == "count":
                # Queries that only differ in their aggregates have the same count.
                key = json.dumps([q["kql"], q["time_range_ms"]])
                if key not in seen:
                    seen.add(key)
                    count = {"function": "count", "column": None, "column_type": None}
                    queries.append(replace(full, id=f"{full.id}:count", form=form, aggregates=[count],
                                           aggregate_indices=None, expected=[full.matched_events]))
            elif form == "extremum":
                functions = [a["function"] for a in full.aggregates]
                index = next((functions.index(f) for f in ("max", "min") if f in functions), None)
                if index is not None:
                    queries.append(replace(full, id=f"{full.id}:extremum", form=form,
                                           aggregates=[full.aggregates[index]], aggregate_indices=[index],
                                           expected=[full.expected[index]]))
    return queries


def sql_of_form(query: Query, sql: str) -> str:
    """Keeps only the aggregates of the query's form in the SQL of the full form."""
    if query.form == "full":
        return sql
    select, rest = sql.split(" FROM ", 1)
    if query.form == "count":
        return f"SELECT COUNT(*) FROM {rest}"
    parts, depth, begin = [], 0, len("SELECT ")
    for i, c in enumerate(select):
        depth += (c == "(") - (c == ")")
        if c == "," and depth == 0:
            parts.append(select[begin:i].strip())
            begin = i + 1
    parts.append(select[begin:].strip())
    return f"SELECT {', '.join(parts[i] for i in query.aggregate_indices)} FROM {rest}"


def docker(*args: str) -> str:
    done = subprocess.run(["docker", *args], capture_output=True, text=True)
    if done.returncode:
        raise EngineError(f"docker {' '.join(args)}: {done.stderr.strip()}")
    return done.stdout


def containers(project: str) -> dict[str, list[str]]:
    """The running containers of a Compose project by service, ordered by their number."""
    out: dict[str, list[tuple[int, str]]] = {}
    lines = docker("ps", "--no-trunc", "--filter", f"label=com.docker.compose.project={project}", "--format",
                   '{{.Label "com.docker.compose.service"}} {{.Label "com.docker.compose.container-number"}} {{.ID}}')
    for line in lines.splitlines():
        service, number, container = line.split()
        out.setdefault(service, []).append((int(number), container))
    return {service: [c for _, c in sorted(ids)] for service, ids in out.items()}


def container_pids(container: str) -> list[int]:
    path = Path(f"/sys/fs/cgroup/system.slice/docker-{container}.scope")
    return [int(pid) for f in path.glob("**/cgroup.procs") for pid in f.read_text().split()]


def cgroup_of(pid: int) -> Path:
    return Path("/sys/fs/cgroup" + Path(f"/proc/{pid}/cgroup").read_text().split("::", 1)[1].strip())


def images_of(services: dict[str, list[str]]) -> dict[str, str]:
    return {service: docker("inspect", "--format", "{{.Image}}", ids[0]).strip() for service, ids in services.items()}
