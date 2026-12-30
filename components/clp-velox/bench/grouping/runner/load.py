#!/usr/bin/env python3
"""Hands many queries to one engine at once and records each of them. Start it through load.sh, which sets the environment.

Starts the engine, runs each query once alone (it has to be right), then hands over all queries at the same moment. All
clients are connected before that. Nothing is repeated: an error counts as failed, an answer with a wrong row as wrong,
and what has no answer after --limit-seconds as unfinished. Meanwhile it samples memory and CPU of all containers.

The output has one JSON line for the session, one for each query with its complete answer, and one for each sample. The
settings, the truth and the engines are those of run.py.

The open queries of our engine share the connections of a few processes, see ../load-client. With --client clp-aggregate
each has a process of its own, with 1 connection to CLP's database and 16 to Spider. Then CLP's database allows more
connections, and Spider's storage service more open files. The settings of the databases and of the storage service, and
the connections in use by user, are in the results. --mariadb and --storage-pool change them, for all variants alike.
"""

import argparse
import json
import multiprocessing
import os
import random
import re
import signal
import subprocess
import sys
import threading
import time
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters import clp_map  # noqa: E402
from adapters.base import BENCH, EARLIER, EngineError, Resources, docker, load_queries  # noqa: E402
from adapters.clp_map import VARIANTS, ClpMapAdapter, request_of, rows_of  # noqa: E402
from adapters.database import SETTINGS  # noqa: E402
from adapters.presto import PRESTO, PrestoAdapter  # noqa: E402
from load_clients import CONTAINER as CLIENTS_CONTAINER  # noqa: E402
from machine import NOT_FIT, busy_seconds, check, cpu_list, now, siblings_of  # noqa: E402
from rows import difference  # noqa: E402
from run import ClockSteps, cached_share, machine  # noqa: E402

LOADS = {"mixed": ["Q1", "Q2", "Q3", "Q4", "Q5", "Q6", "Q7"], "q1": ["Q1"]}
OPEN_FILES = 1 << 20
CGROUPS = Path("/sys/fs/cgroup/system.slice")
VARIABLES = ("max_connections", "thread_handling", "thread_cache_size", "table_open_cache", "innodb_flush_log_at_trx_commit",
             "sync_binlog", "log_bin", "innodb_io_capacity", "innodb_io_capacity_max", "innodb_flush_method", "innodb_doublewrite",
             "innodb_log_buffer_size", "innodb_autoinc_lock_mode", "innodb_flush_neighbors", "innodb_read_io_threads",
             "innodb_write_io_threads", "innodb_purge_threads", "tx_isolation", "general_log", "performance_schema")
DATABASE_STATUS = ("Max_used_connections", "Connection_errors_max_connections", "Innodb_row_lock_waits", "Innodb_row_lock_time",
                   "Innodb_deadlocks")


def raw() -> float:
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


def plan_of(load: str, count: int, seed: int) -> list[str]:
    """The queries of a load in equal parts, shuffled. If the parts can't be equal, the first queries have one more."""
    ids = [LOADS[load][i % len(LOADS[load])] for i in range(count)]
    random.Random(seed).shuffle(ids)
    return ids


# How a query ended: right, wrong, failed or unfinished.

def verdict_of(query, types: list[str], rows: list[list]) -> tuple[str, str | None]:
    wrong = None if types == query.types else f"types {types} instead of {query.types}"
    wrong = wrong or difference(query.rows, rows, query.is_ordered)
    return ("wrong", wrong) if wrong else ("right", None)


def judge_clp(query, record: dict) -> dict:
    """Adds the verdict, the error and what the answer says about the job to a record of load_clients.py."""
    out = record | {"verdict": "failed", "error": None, "job_id": None, "times_us": None}
    if record["finished"] is None:
        return out | {"verdict": "unfinished", "error": "no answer"}
    if record["ended"] or record["answer"] is None:
        return out | {"error": "the client ended"}
    try:
        answer = json.loads(record["answer"])
        out |= {"job_id": answer.get("spider_job_id"), "times_us": answer.get("times_us")}
        if answer["status"] != "succeeded":
            is_late = "didn't finish within" in str(answer["error"])
            return out | {"verdict": "unfinished" if is_late else "failed", "error": f"{answer['status']}: {answer['error']}"}
        types, rows = rows_of(answer)
    except (ValueError, KeyError, TypeError, EngineError) as e:
        return out | {"error": f"unusable answer: {e!r}"}
    verdict, error = verdict_of(query, types, rows)
    return out | {"verdict": verdict, "error": error}


def judge_presto(query, record: dict) -> dict:
    out = record | {"job_id": record.get("query_id"), "verdict": "failed"}
    if record["error"]:
        return out | {"verdict": "unfinished" if "no result after" in record["error"] else "failed"}
    verdict, error = verdict_of(query, record["types"], record["rows"])
    return out | {"verdict": verdict, "error": error}


# Containers.

def read_cgroup(container: str) -> dict[str, int] | None:
    path = CGROUPS / f"docker-{container}.scope"
    try:
        def table(name: str) -> dict[str, int]:
            return {k: int(v) for k, v in (line.split() for line in (path / name).read_text().splitlines())}
        stat, events = table("memory.stat"), table("memory.events")
        return {"memory": int((path / "memory.current").read_text()), "anonymous": stat["anon"],
                "cpu_us": table("cpu.stat")["usage_usec"], "limit_hits": events["max"], "oom_kills": events["oom_kill"],
                "major_faults": stat["pgmajfault"], "peak": int((path / "memory.peak").read_text())}
    except (OSError, ValueError):
        return None  # it ended


def state_of(containers: dict[str, str]) -> dict[str, str]:
    lines = docker("inspect", "--format", "{{.State.Running}} {{.State.OOMKilled}} {{.RestartCount}} {{.State.StartedAt}}",
                   *containers.values()).splitlines()
    return dict(zip(containers, lines, strict=True))


class Sampler:
    """Reads memory and CPU time of all containers every `interval` seconds, and the state of the cluster."""

    def __init__(self, engine, interval: float):
        self.engine, self.interval = engine, interval
        self.samples: list[dict] = []
        self.done = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        while True:
            when = now()
            sample = {"raw": when["raw"], "realtime": when["realtime"], "containers": {}}
            for name in self.engine.containers:
                if values := self.engine.read(name):
                    sample["containers"][name] = [values["memory"], values["anonymous"], values["cpu_us"]]
            try:
                sample["cluster"] = self.engine.cluster_state()
            except Exception as e:
                sample["cluster"] = {"error": repr(e)}
            self.samples.append(sample)
            if self.done.wait(self.interval):
                return

    def stop(self) -> list[dict]:
        self.done.set()
        self.thread.join()
        return self.samples


class ConnectionWatch:
    """Asks a database over one connection how many others it has, by user and by where they come from."""

    QUERY = ("SELECT 'by', user, SUBSTRING_INDEX(host, ':', 1), COUNT(*), SUM(command NOT IN ('Sleep', 'Daemon')) FROM"
             " information_schema.processlist WHERE id <> CONNECTION_ID() GROUP BY 2, 3;"
             " SHOW GLOBAL STATUS WHERE Variable_name IN ('Threads_connected', 'Threads_running'); SELECT 'end';\n")

    def __init__(self, database):
        self.name = database.name
        self.process = subprocess.Popen(
            ["docker", "exec", "-i", database.container, "sh", "-c",
             'exec mariadb -uroot -p"$MYSQL_ROOT_PASSWORD" --batch --unbuffered --skip-column-names'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def read(self, places: dict[str, str]) -> dict:
        self.process.stdin.write(self.QUERY)
        self.process.stdin.flush()
        out = {"by": {}}
        while (line := self.process.stdout.readline().rstrip("\n")) != "end":
            if not line:
                raise EngineError(f"no answer from {self.name}")
            kind, *values = line.split("\t")
            if kind != "by":
                out[kind.lower()] = int(values[0]) - 1  # without this one
                continue
            user, place, count, active = values
            # A host is an address, or the name of the container with that of its network.
            key = f"{user} from {places.get(place.partition('.')[0], places.get(place, place))}"
            known = out["by"].get(key, [0, 0])
            out["by"][key] = [known[0] + int(count), known[1] + int(active)]
        return out

    def stop(self) -> None:
        self.process.stdin.close()
        self.process.wait(timeout=10)


# Our engine.

def with_changes(write_settings, storage_pool: int | None, max_connections: int | None):
    """Sets the pool of the storage service. If there is a `max_connections`, CLP's database allows as many instead of 151,
    and Spider's storage service opens as many files as it wants instead of 1,024."""
    def write(package: Path, **arguments) -> None:
        write_settings(package, **arguments)
        if storage_pool:
            file = package.parent / "clp-config.yaml"
            text = file.read_text()
            if text.count("\nspider: {") != 1:
                raise EngineError(f"{file} has no spider where it was before")
            file.write_text(text.replace("\nspider: {", f"\nspider: {{storage: {{db_max_connections: {storage_pool}}}, "))
        if not max_connections:
            return
        file = package / "etc/mysql/conf.d/logging.cnf"
        file.write_text(file.read_text() + f"max_connections = {max_connections}\n")
        file = package / "compose.clp-spider.yaml"
        text, place = file.read_text(), "  spider-storage:\n    image: >-\n"
        if text.count(place) != 1:
            raise EngineError(f"{file} has no spider-storage where it was before")
        limits = f"    ulimits: {{nofile: {{soft: {OPEN_FILES}, hard: {OPEN_FILES}}}}}\n"
        file.write_text(text.replace(place, place.replace("    image", limits + "    image")))
    return write


class ClpLoad:
    def __init__(self, args, resources: Resources):
        self.args, self.adapter, self.process = args, ClpMapAdapter(), None
        self.variant = args.variant
        self.adapter.selected = [self.variant]

    def start(self, resources: Resources, state: Path) -> None:
        # One process for each open query needs more than the limits as delivered.
        many = self.args.processes + 100 if self.args.client == "clp-aggregate" and not self.args.default_limits else None
        clp_map.write_settings = with_changes(clp_map.write_settings, self.args.storage_pool, many)
        SETTINGS.update(self.args.mariadb)
        if self.args.client == "shared" and not (Path(os.environ["BUILD"]) / "load-client").exists():
            raise EngineError("BUILD has no load-client, see load-client/build.sh")
        self.state = state
        self.adapter.start(resources, state)
        self.containers = {f"{s}-{i}" if len(ids) > 1 else s: c for s, ids in self.adapter.services.items()
                           for i, c in enumerate(ids)}
        self.workers = [n for n in self.containers if n.startswith("spider-worker-")]

    def warm_up(self, queries: list) -> None:
        for query in queries:
            answer = self.adapter.run(query, self.variant, 600)
            verdict, error = verdict_of(query, answer.types, answer.rows)
            if verdict != "right":
                raise EngineError(f"{query.id} alone is wrong: {error}")
            self.adapter.clean_up(query, self.variant)

    def client_command(self) -> list[str]:
        """The clients run in a container of their own, so that their memory and CPU time can be told apart."""
        coordinator = self.adapter.services["query-coordinator"][0]
        info = json.loads(docker("inspect", coordinator))[0]
        network = next(iter(info["NetworkSettings"]["Networks"]))
        variables, directory = self.state / "clients.env", self.state / "clients"
        directory.mkdir()
        variables.touch(mode=0o600)
        variables.write_text("".join(f"{e}\n" for e in info["Config"]["Env"]) + "TOKIO_WORKER_THREADS=1\n")
        program = ["/load-client"] if self.args.client == "shared" else ["/opt/clp/bin/clp-aggregate", "--stdin"]
        mounted = ["--volume", f"{Path(os.environ['BUILD']).resolve()}/load-client:/load-client:ro"] \
            if self.args.client == "shared" else []
        return ["docker", "run", "--rm", "--interactive", "--name", CLIENTS_CONTAINER, "--network", network, *mounted,
                "--volumes-from", coordinator, "--env-file", str(variables), "--user", f"{os.getuid()}:{os.getgid()}",
                "--volume", f"{BENCH}/runner/load_clients.py:/load_clients.py:ro", "--volume", f"{directory}:/load",
                "--ulimit", f"nofile={OPEN_FILES}", "--pids-limit", "-1", "--cpuset-cpus", self.args.control_cpus,
                "--entrypoint", "python3", info["Image"], "-I", "/load_clients.py", *self.client_options(),
                "--log", "/load/clients.log", "--", *program, "--config", "/etc/clp-config.yaml",
                "--dataset", os.environ["DATASET"], "--poll-interval-ms", str(self.args.poll_interval_ms)]

    def client_options(self) -> list[str]:
        return ["--processes", str(self.args.processes), "--open", str(self.args.open),
                *(["--shared"] if self.args.client == "shared" else [])]

    def connect(self) -> dict:
        self.process = subprocess.Popen(self.client_command(), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        state = json.loads(self.process.stdout.readline() or "{}")
        if not state:
            raise EngineError("the clients didn't start")
        if self.args.engine == "clp-map":
            self.containers["clients"] = docker("inspect", "--format", "{{.Id}}", CLIENTS_CONTAINER).strip()
            self.watch_connections()
        return state

    def watch_connections(self) -> None:
        self.places = {"localhost": "localhost"}
        for name, info in zip(self.containers, json.loads(docker("inspect", *self.containers.values())), strict=True):
            for network in info["NetworkSettings"]["Networks"].values():
                addresses = {network["IPAddress"], info["Name"].strip("/"), *(network.get("Aliases") or [])}
                self.places |= {a: re.sub(r"-\d+$", "", name) for a in addresses if a}
        self.watches = [ConnectionWatch(d) for d in self.adapter.databases]

    def read(self, name: str) -> dict[str, int] | None:
        return read_cgroup(self.containers[name])

    def cluster_state(self) -> dict:
        with ThreadPoolExecutor() as pool:
            found = pool.map(lambda w: w.read(self.places), self.watches)
            return {"connections": dict(zip((w.name for w in self.watches), found, strict=True))}

    def settings(self) -> dict:
        """What decides how many connections there can be, as the services have it and not as it was wanted."""
        names = ", ".join(f"'{v}'" for v in VARIABLES)
        storage = docker("exec", self.adapter.services["spider-storage"][0], "cat", "/etc/spider/storage.yaml")
        return {"storage_config": storage, "storage_pool": int(re.search(r"max_connections: (\d+)", storage).group(1)),
                "mariadb": {d.name: dict(d.sql(f"SHOW GLOBAL VARIABLES WHERE Variable_name IN ({names})"))
                            for d in self.adapter.databases}}

    def restart_maximum(self) -> None:
        for database in self.adapter.databases:
            database.sql("FLUSH STATUS")

    def run(self, queries: list) -> tuple[dict, list[dict]]:
        limit = self.args.limit_seconds
        extra = VARIANTS[self.variant] | {"timeout_secs": max(1, int(limit))}
        self.process.stdin.write(json.dumps({"queries": [json.dumps(request_of(q) | extra) for q in queries],
                                             "give_up_seconds": limit + 60}) + "\n")
        self.process.stdin.flush()
        line = self.process.stdout.readline()
        if not line:
            raise EngineError("the clients ended")
        return json.loads(line), [json.loads(self.process.stdout.readline()) for _ in queries]

    judge = staticmethod(judge_clp)

    def disconnect(self) -> dict:
        self.process.stdin.close()
        last = self.process.stdout.readline()
        self.process.wait(timeout=120)
        return json.loads(last or "{}")

    def counters(self) -> dict:
        names = ", ".join(f"'{n}'" for n in DATABASE_STATUS)
        return {d.name: d.counters() | {k: int(v) for k, v in d.sql(f"SHOW GLOBAL STATUS WHERE Variable_name IN ({names})")}
                for d in self.adapter.databases}

    def after(self, records: list[dict], samples: list[dict]) -> dict:
        """What the jobs left in the databases, and from the workers' logs the start and the events of each job."""
        rows = {d.name: int(d.sql(f"SELECT COUNT(*) FROM {d.table}")[0][0]) - d.num_old_rows for d in self.adapter.databases}
        started, tasks, matched = {}, Counter(), Counter()
        with ThreadPoolExecutor() as pool:
            for log in pool.map(self.adapter._log, self.adapter.services["spider-worker"]):
                for line in log.splitlines():
                    is_start = "Received a new task assignment from the scheduler." in line
                    if not is_start and clp_map.COMPLETED not in line:
                        continue
                    job = re.search(r'"job_id":"(?:Id \{ raw: )?(\d+)', line).group(1)
                    if is_start:
                        when = datetime.fromisoformat(re.search(r'"timestamp":"([^"]+)Z"', line).group(1)[:26]).replace(
                            tzinfo=timezone.utc).timestamp()
                        started[job] = min(started.get(job, when), when)
                    else:
                        tasks[job] += 1
                        matched[job] += json.loads(line)["fields"]["num_rows_matched"]
        for record in records:
            job = record["job_id"]
            # The logs have the wall clock, which can jump. The nearest sample has both clocks.
            nearest = min(samples, key=lambda s: abs(s["realtime"] - started[job]), default=None) if job in started else None
            record["started"] = nearest and started[job] - nearest["realtime"] + nearest["raw"]
            record |= {"tasks_in_logs": tasks[job] if job else None, "matched_events": matched[job] if job else None}
        return {"rows_left": rows}

    def stop(self) -> None:
        for watch in getattr(self, "watches", []):
            watch.stop()
        subprocess.run(["docker", "rm", "--force", CLIENTS_CONTAINER], capture_output=True)
        self.adapter.stop()


class MadeUpLoad(ClpLoad):
    """Real clients' program and judgement, but made-up answers, containers and databases."""

    def start(self, resources: Resources, state: Path) -> None:
        self.state = state
        self.containers = dict.fromkeys(["spider-worker-0", "spider-worker-1", "spider-storage", "database", "clients"], "")
        self.workers, self.steps = ["spider-worker-0", "spider-worker-1"], Counter()

    def read(self, name: str) -> dict[str, int]:
        self.steps[name] += random.randrange(1, 1000)
        return {"memory": random.randrange(2**28), "anonymous": random.randrange(2**27), "cpu_us": self.steps[name],
                "limit_hits": 3, "oom_kills": 0, "major_faults": 0, "peak": 2**28}

    def cluster_state(self) -> dict:
        users = ("spider-user from spider-storage", "clp-user from clients")
        by = {u: [random.randrange(50, 99), random.randrange(50)] for u in random.sample(users, random.randint(1, 2))}
        total = [sum(v) for v in zip(*by.values())]
        return {"connections": {"spider-db": {"by": by, "threads_connected": total[0], "threads_running": total[1]}}}

    def settings(self) -> dict:
        return {"storage_config": "", "storage_pool": 64, "mariadb": {"spider-db": {"max_connections": "151"}}}

    def restart_maximum(self) -> None:
        pass

    def warm_up(self, queries: list) -> None:
        pass

    def client_command(self) -> list[str]:
        here = BENCH / "runner"
        return [sys.executable, str(here / "load_clients.py"), *self.client_options(), "--log",
                str(self.state / "clients.log"), "--start-seconds", "30", "--", sys.executable, str(here / "load_made_up.py"),
                *(["--shared"] if self.args.client == "shared" else [])]

    def counters(self) -> dict:
        self.steps["database"] += 1
        return {"spider-db": dict.fromkeys(("Handler_write", "Innodb_data_written", "Innodb_os_log_written", *DATABASE_STATUS),
                                           self.steps["database"] * 1000)}

    def after(self, records: list[dict], samples: list[dict]) -> dict:
        return {"rows_left": {"spider-db": 7}}

    def stop(self) -> None:
        if self.process and self.process.poll() is None:
            self.process.terminate()


# Presto.

class QueueingPresto(PrestoAdapter):
    """Runs at most `concurrency` queries at once and queues the others, with Presto's own setting."""

    concurrency = 1

    def _cluster(self, command: str) -> str:
        if command != "start":
            return super()._cluster(command)
        config = Path(os.environ["PRESTO_STATE"]) / "coordinator/config.properties"
        config.write_text(config.read_text() + f"query.max-concurrent-queries={self.concurrency}\n"
                                               "query.max-queued-queries=100000\n")
        done = subprocess.run([str(PRESTO / "cluster.sh"), "compose", "up", "--detach", "--quiet-pull"], capture_output=True,
                              text=True, env=self.environment)
        from client import DEFAULT_URL, Client, PrestoError
        for _ in range(120 if done.returncode == 0 else 0):
            try:
                if Client(DEFAULT_URL, 5).active_workers() == len(self.resources.worker_cpus):
                    return done.stdout
            except (PrestoError, ValueError, KeyError):
                pass
            time.sleep(1)
        raise EngineError(f"Presto didn't start: {done.stderr[-2000:]}")


def presto_clients(queries: list[tuple[int, str]], limit: float, pipe) -> None:
    """A process with one thread and one connection for each of its queries."""
    from client import DEFAULT_URL, Client, PrestoError
    records, connected = [], threading.Semaphore(0)
    go, start = threading.Event(), [0.0]

    def run(number: int, sql: str) -> None:
        client = Client(DEFAULT_URL, limit)
        record = {"number": number, "client": number, "handed_over": None, "finished": None, "error": None, "types": None,
                  "rows": None, "query_id": None, "queued_ms": None, "engine_seconds": None}
        try:
            client.active_workers()
        except PrestoError as e:
            record["error"] = f"not connected before the start: {e}"
        connected.release()
        go.wait()
        while (left := start[0] - raw()) > 0:
            time.sleep(left)
        record["handed_over"] = raw()
        if not record["error"]:
            try:
                result = client.run(sql)
                record |= {"types": [t for _, t in result.columns], "rows": result.rows, "query_id": result.query_id,
                           "queued_ms": result.stats["queuedTimeMillis"], "engine_seconds": result.engine_seconds}
            except Exception as e:
                record["error"] = str(e) if isinstance(e, PrestoError) else repr(e)
        record["finished"] = raw()
        records.append(record)
        client.close()

    threading.stack_size(256 * 1024)
    threads = [threading.Thread(target=run, args=q) for q in queries]
    for thread in threads:
        thread.start()
    for _ in threads:
        connected.acquire()
    pipe.send("connected")
    start[0] = pipe.recv()
    cpu = time.process_time()
    go.set()
    for thread in threads:
        thread.join()
    pipe.send((records, time.process_time() - cpu))


class PrestoLoad:
    PROCESSES = 8

    def __init__(self, args, resources: Resources):
        self.args, self.adapter, self.variant = args, QueueingPresto(), "default"
        self.adapter.concurrency = args.concurrency

    def start(self, resources: Resources, state: Path) -> None:
        self.adapter.start(resources, state)
        self.containers = {s: ids[0] for s, ids in self.adapter.services.items()}
        self.workers = [f"worker-{i}" for i in range(len(resources.worker_cpus))]

    def warm_up(self, queries: list) -> None:
        for query in queries:
            answer = self.adapter.run(query, "default", 600)
            verdict, error = verdict_of(query, answer.types, answer.rows)
            if verdict != "right":
                raise EngineError(f"{query.id} alone is wrong: {error}")

    def connect(self) -> dict:
        begin, context = raw(), multiprocessing.get_context("fork")
        self.pipes, self.processes = [], []
        numbered = list(enumerate(q.presto_sql for q in self.args.planned))
        for i in range(self.PROCESSES):
            ours, theirs = context.Pipe()
            process = context.Process(target=presto_clients, args=(numbered[i::self.PROCESSES], self.args.limit_seconds, theirs),
                                      daemon=True)
            process.start()
            self.pipes.append(ours)
            self.processes.append(process)
        for pipe in self.pipes:
            if not pipe.poll(120) or pipe.recv() != "connected":
                raise EngineError("the clients didn't connect")
        return {"processes": len(self.processes), "ready": len(self.processes), "broken": 0, "reasons": [], "seconds": raw() - begin}

    def read(self, name: str) -> dict[str, int] | None:
        return read_cgroup(self.containers[name])

    def settings(self) -> dict:
        return {}

    def restart_maximum(self) -> None:
        pass

    def cluster_state(self) -> dict:
        state = self.adapter.client._json("GET", self.adapter.client.url + "/v1/cluster", {})
        return {k: state[k] for k in ("runningQueries", "queuedQueries", "blockedQueries", "activeWorkers")}

    def run(self, queries: list) -> tuple[dict, list[dict]]:
        start = raw() + 0.5
        for pipe in self.pipes:
            pipe.send(start)
        records, cpu = [], 0.0
        for pipe in self.pipes:
            if not pipe.poll(self.args.limit_seconds + 120):
                raise EngineError("a process with clients hangs")
            part, seconds = pipe.recv()
            records += part
            cpu += seconds
        for record in records:
            if record["queued_ms"] is not None:
                record["started"] = record["handed_over"] + record["queued_ms"] / 1e3
        return {"start": start, "handed_over": max(r["handed_over"] for r in records), "end": raw(),
                "own_cpu_seconds": cpu}, sorted(records, key=lambda r: r["number"])

    judge = staticmethod(judge_presto)

    def disconnect(self) -> dict:
        for process in self.processes:
            process.join(10)
        return {}

    def counters(self) -> dict:
        return {}

    def after(self, records: list[dict], samples: list[dict]) -> dict:
        return {"rows_left": {}}

    def stop(self) -> None:
        self.adapter.stop()


ENGINES = {"clp-map": ClpLoad, "presto": PrestoLoad, "made-up": MadeUpLoad}


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine", choices=ENGINES, required=True)
    parser.add_argument("--variant", choices=VARIANTS, default="map", help="of our engine")
    parser.add_argument("--load", choices=LOADS, default="mixed", help="mixed: Q1 to Q7 in equal parts. q1: only Q1")
    parser.add_argument("--queries", type=int, default=1000)
    parser.add_argument("--open", type=int, help="our engine: open at once, the others wait outside. Default: all queries")
    parser.add_argument("--client", choices=("shared", "clp-aggregate"), default="shared", help="our engine, see above")
    parser.add_argument("--processes", type=int, default=8, help="of the shared client")
    parser.add_argument("--storage-pool", type=int, help="connections in the pool of Spider's storage service, 64 as delivered")
    parser.add_argument("--mariadb", action="append", default=[], metavar="NAME=VALUE", help="a setting for both databases")
    parser.add_argument("--concurrency", type=int, default=1, help="Presto: how many run at once, the others wait in its queue")
    parser.add_argument("--poll-interval-ms", type=int, default=250, help="our engine: how often each client asks for its job")
    parser.add_argument("--limit-seconds", type=float, default=3600)
    parser.add_argument("--sample-seconds", type=float, default=0.5)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--connect-only", action="store_true", help="hand over nothing, only see how many clients connect")
    parser.add_argument("--default-limits", action="store_true", help="clp-aggregate: connections and files as delivered")
    parser.add_argument("--worker-cpus", default=os.environ["WORKER_CPUS"].replace(" ", ","))
    parser.add_argument("--control-cpus", default=os.environ["CONTROL_CPUSET"])
    parser.add_argument("--worker-memory", default="512m")
    parser.add_argument("--check-seconds", type=float, default=60, help="how long machine.py checks the clocks, 0: not at all")
    parser.add_argument("--tolerate", default="", help="containers that may run besides, or all, for trials only")
    parser.add_argument("--session", help="name of the session. Default: that of the output file")
    parser.add_argument("--state", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.open = min(args.open or args.queries, args.queries)
    args.processes = args.open if args.client == "clp-aggregate" else min(args.processes, args.open)
    args.mariadb = {k: int(v) if v.isdigit() else v for k, v in (setting.split("=", 1) for setting in args.mariadb)}
    return args


def main() -> int:
    args = parse_args()
    if args.output.exists() or args.state.exists():
        raise SystemExit(f"{args.output} or {args.state} exists")
    by_id = {q.id: q for q in load_queries(BENCH / "queries.json", LOADS[args.load])}
    planned = args.planned = [by_id[i] for i in plan_of(args.load, args.queries, args.seed)]
    resources = Resources(cpu_list(args.worker_cpus), args.control_cpus, args.worker_memory)
    siblings = siblings_of(resources.worker_cpus)
    if shared := set(siblings + resources.worker_cpus) & set(cpu_list(args.control_cpus)):
        raise SystemExit(f"the CPUs {sorted(shared)} for the rest are on cores of the workers")
    os.sched_setaffinity(0, cpu_list(args.control_cpus))
    running = subprocess.run(["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True,
                             check=True).stdout.split()
    if (others := set(running) - set(args.tolerate.split(","))) and args.tolerate != "all":
        print(f"other containers are running: {sorted(others)}")
        return NOT_FIT
    fitness = check(args.check_seconds, resources.worker_cpus) if args.check_seconds else None
    print(f"machine: {json.dumps(fitness)}", flush=True)
    is_trial = bool(args.tolerate) or not args.check_seconds
    if fitness and fitness["problems"] and not is_trial:
        print("; ".join(fitness["problems"]))
        return NOT_FIT
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.state.mkdir(parents=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    (args.state / "pid").write_text(str(os.getpid()))
    engine = ENGINES[args.engine](args, resources)
    clock_steps, code = ClockSteps(), 0
    try:
        engine.start(resources, args.state.resolve())
        if args.engine != "made-up":
            engine.adapter.check_workers()
        archives = Path(os.environ["ARCHIVES"]) / "archives" / os.environ["DATASET"]
        archive_format = subprocess.run([sys.executable, "-I", str(EARLIER / "dataset/archive_version.py"), str(archives)],
                                        capture_output=True, text=True, check=True).stdout.strip()
        header = {"kind": "session", "format": 1, "session": args.session or args.output.stem, "is_trial": is_trial,
                  "time_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"), "machine_check": fitness,
                  "machine": machine(), "other_containers": running, "resources": resources.to_json(),
                  "archive_format": archive_format, "num_archives": len(list(archives.iterdir())),
                  "options": {k: v for k, v in vars(args).items() if k not in ("planned", "state", "output", "session")}
                  | {"spider_scheduler": os.environ.get("SPIDER_SCHEDULER", "")},
                  "engine": {"name": args.engine, "variant": engine.variant}
                  | (engine.adapter.describe() if args.engine != "made-up" else {})}
        engine.warm_up(list(by_id.values()))
        print(f"{args.engine} is ready", flush=True)
        engine.restart_maximum()  # from here on, the connections of the clients and of the load count
        clients = engine.connect()
        print(f"clients: {json.dumps(clients)}", flush=True)
        if args.connect_only:
            state = {n: engine.read(n) for n in engine.containers}
            header |= {"clients": clients, "idle": state, "database": engine.counters(), "settings": engine.settings(),
                       "cluster": engine.cluster_state()}
            args.output.write_text(json.dumps(header, default=str) + "\n")
            for name in ("clients", "spider-storage", "database"):
                print(name, f"{state[name]['anonymous'] / 2**20:.0f} MiB of its own" if state.get(name) else "ended")
            print(json.dumps(header["cluster"]))
            engine.disconnect()
            return 0
        if clients["ready"] < clients["processes"]:
            raise EngineError(f"only {clients['ready']} of {clients['processes']} clients are connected: {clients['reasons']}")

        files = [p for p in archives.rglob("*") if p.is_file()]
        header |= {"clients": clients, "cached_share": round(cached_share(files), 4), "settings": engine.settings()}
        states = state_of(engine.containers) if args.engine != "made-up" else {}
        counters, busy = engine.counters(), busy_seconds()
        before = {n: engine.read(n) for n in engine.containers}
        sampler = Sampler(engine, args.sample_seconds)
        steps = len(clock_steps.steps)
        times, records = engine.run(planned)
        samples = sampler.stop()
        after = {n: engine.read(n) for n in engine.containers}
        busy = {cpu: value - busy[cpu] for cpu, value in busy_seconds().items()}
        records = [engine.judge(query, record) | {"kind": "query", "query": query.id}
                   for query, record in zip(planned, records, strict=True)]
        for record in records:
            # The limit is the same moment for both engines, however late they notice it.
            if record["verdict"] == "right" and record["finished"] - times["start"] > args.limit_seconds:
                record |= {"verdict": "unfinished", "error": "answered after the time limit"}
        counters_after = engine.counters()
        states_after = state_of(engine.containers) if args.engine != "made-up" else {}
        header |= {
            "times": times, "clients_at_end": engine.disconnect(), "containers": {"before": before, "after": after},
            "restarted": sorted(n for n in states if states[n] != states_after[n]), "workers": engine.workers,
            "clock_steps": [s for s in clock_steps.steps[steps:] if s <= times["end"]],
            "cpu_busy_seconds": {name: round(sum(busy[c] for c in cpus), 2) for name, cpus in (
                ("workers", resources.worker_cpus), ("other_threads_of_worker_cores", siblings),
                ("control", cpu_list(args.control_cpus)))},
            "database": {n: {k: v - (0 if k == "Max_used_connections" else counters[n][k]) for k, v in values.items()}
                         for n, values in counters_after.items()}}
        header |= engine.after(records, samples)
        with args.output.open("x") as output:
            for line in (header, *records, *({"kind": "sample"} | s for s in samples)):
                output.write(json.dumps(line, default=str) + "\n")
        counts = Counter(r["verdict"] for r in records)
        last = max((r["finished"] for r in records if r["verdict"] == "right"), default=times["start"])
        print(f"{len(records)} queries: {dict(counts)}, last right answer after {last - times['start']:.2f} s", flush=True)
        reasons = defaultdict(int)
        for record in records:
            if record["verdict"] != "right":
                reasons[record["verdict"], str(record["error"])[-200:]] += 1
        for (verdict, error), count in sorted(reasons.items(), key=lambda r: -r[1])[:10]:
            print(f"{count} {verdict}: {error}", flush=True)
        if header["restarted"]:
            print(f"ended or restarted: {header['restarted']}", flush=True)
    except EngineError as e:
        print(f"FAILED: {e}", flush=True)
        code = 1
    finally:
        engine.stop()
    return code


if __name__ == "__main__":
    sys.exit(main())
