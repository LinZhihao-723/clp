"""Our engine: `clp-aggregate --stdin` in a CLP deployment, with Spider workers that load libclp_velox.so, or
libclp_columns.so for the variants `datafusion` and `loop`.

Needs BUILD, the directory of bench/integration/build-images.sh, and the settings of bench/config.sh and
bench/integration/env.sh in the environment (session.sh sets them).
"""

import json
import os
import re
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from adapters.base import BENCH, Adapter, Answer, EngineError, Resources, container_pids, containers, docker, images_of

POLL_INTERVAL_MS = 1
OTHER_ENGINES = ("datafusion", "loop")
STATS = ("total_nanos", "open_nanos", "table_nanos", "filter_nanos", "column_nanos", "aggregation_nanos",
         "num_schemas_matched", "num_schemas_scanned", "num_schemas_counted", "num_rows_scanned", "num_rows_matched",
         "num_batches", "num_values_viewed", "num_values_copied", "num_table_bytes_decompressed",
         "num_table_bytes_read")
STARTED = "CLP archive aggregation task started."
COMPLETED = "CLP archive aggregation task completed successfully."
# The messages that give the time line of a task, and their names in the results.
EVENTS = {"Received a new task assignment from the scheduler.": "received", "Task executor acquired for execution.": "acquired",
          STARTED: "started", COMPLETED: "completed", "Task completed successfully.": "ended",
          "Task instance succeeded.": "stored"}
EVENT_NAMES = tuple(EVENTS.values())


def run_script(script: Path, *args: str, stdin: str | None = None) -> str:
    done = subprocess.run([str(script), *args], capture_output=True, text=True, input=stdin)
    if done.returncode:
        raise EngineError(f"{script.name} {' '.join(args)}: {(done.stdout + done.stderr)[-3000:]}")
    return done.stdout


def seconds_of(timestamp: str) -> float:
    """Seconds of the day of a log line's timestamp. Durations across midnight are handled by `since`."""
    hours, minutes, seconds = timestamp[11:].rstrip("Z").split(":")
    return int(hours) * 3600 + int(minutes) * 60 + float(seconds)


def since(begin: float, end: float) -> float:
    return (end - begin + 43200) % 86400 - 43200


class ClpVeloxAdapter(Adapter):
    name = "clp-velox"
    tested = True
    # What filters the rows of Velox, or what filters and aggregates instead of Velox.
    variants = ["velox", "clp-s", "datafusion", "loop"]
    default_variants = ["velox", "clp-s"]  # images from before the other engines only know these

    def start(self, resources: Resources, state: Path) -> None:
        self.resources, self.state, self.client = resources, state, None
        self.deployment = state / "deployment"
        self.build = Path(os.environ["BUILD"]).resolve()
        archives = Path(os.environ["ARCHIVES"])
        script = BENCH / "dataset/deployment.sh"
        os.environ |= {"INGEST_WORKERS": str(len(resources.worker_cpus)), "CLP_PACKAGE": str(self.build / "package")}
        subprocess.run(["sha256sum", "--check", "--quiet", "SHA256SUMS"], cwd=archives, check=True)
        (state / "logs").mkdir()
        run_script(script, "new", str(self.deployment), str(state / "logs"))
        (state / "start.log").write_text(run_script(script, "start", str(self.deployment)))
        self.project = run_script(script, "project", str(self.deployment)).strip()
        self.services = containers(self.project)
        workers = self.services["spider-worker"]
        if len(workers) != len(resources.worker_cpus):
            raise EngineError(f"{len(workers)} worker containers instead of {len(resources.worker_cpus)}")
        for service, ids in self.services.items():
            if service != "spider-worker":
                docker("update", "--cpuset-cpus", resources.control_cpus, *ids)
        for cpu, container in zip(resources.worker_cpus, workers):
            docker("update", "--cpuset-cpus", str(cpu), "--memory", resources.worker_memory, "--memory-swap",
                   resources.worker_memory, container)
        # The processes size their thread pools by the CPUs that they see when they start.
        docker("restart", *workers)
        print(run_script(archives / "load.sh", "deployment", str(self.deployment / "var/data/archives"),
                         run_script(script, "database", str(self.deployment)).strip()), end="", flush=True)
        for _ in range(60):
            if len(self._registered()) == len(workers):
                break
            time.sleep(1)
        self.check_workers()
        self.connect()

    def connect(self) -> None:
        self.client_log = (self.state / "client.log").open("a")
        self.client = subprocess.Popen(
            ["docker", "exec", "-i", self.services["query-coordinator"][0], "/opt/clp/bin/clp-aggregate", "--config",
             "/etc/clp-config.yaml", "--dataset", os.environ["DATASET"], "--poll-interval-ms", str(POLL_INTERVAL_MS),
             "--stdin"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.client_log, text=True)
        line = self.client.stdout.readline()
        if not line or json.loads(line)["status"] != "ready":
            raise EngineError(f"the client isn't ready: {line!r}")

    def disconnect(self) -> None:
        self.client.stdin.close()
        self.client.wait(timeout=30)
        self.client_log.close()

    @staticmethod
    def _log(container: str, tail: int | str = "all") -> str:
        done = subprocess.run(["docker", "logs", "--tail", str(tail), container], stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True)
        if done.returncode:
            raise EngineError(f"docker logs {container}: {done.stdout[-1000:]}")
        return done.stdout

    def _registered(self) -> dict[str, int]:
        """The ID of the execution manager in each running worker container since its last start."""
        out = {}
        for container in self.services["spider-worker"]:
            running = docker("inspect", "--format", "{{.State.Running}}", container).strip()
            log = self._log(container).rsplit("Shutting down execution manager.", 1)[-1]
            ids = re.findall(r'Execution manager registered with storage\.","em_id":"Id \{ raw: (\d+)', log)
            if running == "true" and ids:
                out[container] = int(ids[-1])
        return out

    def check_workers(self) -> int:
        registered = self._registered()
        if len(set(registered.values())) != len(self.resources.worker_cpus):
            raise EngineError(f"{len(registered)} registered workers instead of {len(self.resources.worker_cpus)}")
        self.execution_managers = registered
        for cpu, container in zip(self.resources.worker_cpus, self.services["spider-worker"]):
            for pid in container_pids(container):
                if os.sched_getaffinity(pid) != {cpu}:
                    raise EngineError(f"process {pid} of a worker runs on {os.sched_getaffinity(pid)}, not on CPU {cpu}")
        return len(registered)

    def describe(self) -> dict:
        binaries = dict(reversed(line.split()) for line in (self.build / "binaries.sha256").read_text().splitlines())
        head = subprocess.run(["git", "-C", str(BENCH), "rev-parse", "HEAD"], capture_output=True, text=True).stdout
        return {"revisions": {"clp": head.strip(), "spider": os.environ.get("SPIDER_REVISION")},
                "images": images_of(self.services), "binaries_sha256": binaries,
                "settings": {"poll_interval_ms": POLL_INTERVAL_MS, "client": "clp-aggregate --stdin",
                             "tasks_per_worker": 1}}

    def cached_files(self) -> list[Path]:
        return [p for p in (self.deployment / "var/data/archives").rglob("*") if p.is_file()]

    def clear_internal_caches(self) -> None:
        pass  # Neither the executors nor the library keep anything of an archive.

    def processes(self) -> dict[str, list]:
        return {"workers": [container_pids(c) for c in self.services["spider-worker"]],
                "control": [p for s, ids in self.services.items() if s != "spider-worker" for c in ids
                            for p in container_pids(c)]}

    def run(self, query, variant: str, timeout: float) -> Answer:
        time_range = query.time_range_ms or {}
        self.client.stdin.write(json.dumps({
            "aggregates": [f"{a['function']}({a['column']}:{a['column_type'].lower()})" if a["column"] else "count(*)"
                           for a in query.aggregates],
            "query": query.kql, "begin_ts": time_range.get("begin"), "end_ts": time_range.get("end"),
            "timeout_secs": int(timeout),
            **({"engine": variant} if variant in OTHER_ENGINES else {"row_filter": variant})}) + "\n")
        self.client.stdin.flush()
        line = self.client.stdout.readline()
        if not line:
            raise EngineError("the client ended")
        answer = json.loads(line)
        if answer["status"] != "succeeded":
            raise EngineError(f"{answer['status']}: {answer['error']}")
        values = []
        for result in answer["results"]:
            if result["type"] != "bigint":
                raise EngineError(f"unexpected type {result['type']}")
            values.append(None if result["value"] is None else int(result["value"]))
        return Answer(values, answer["times_us"]["query"] / 1e6, None,
                      {k: answer[k] for k in ("spider_job_id", "num_archives", "times_us", "poll_interval_ms")}
                      | {"engine": variant if variant in OTHER_ENGINES else "velox"})

    def _job_lines(self, container: str, job_id: str, tail: int) -> list[tuple[float, dict]]:
        keys = (f'"job_id":"{job_id}"', f'"job_id":"Id {{ raw: {job_id},')
        out = []
        for line in self._log(container, tail).splitlines():
            if keys[0] in line or keys[1] in line:
                entry = json.loads(line)
                out.append((seconds_of(entry["timestamp"]), entry["fields"]))
        return out

    def collect(self, query, answer: Answer, clock: dict) -> None:
        details = answer.details
        job_id, num_archives = details["spider_job_id"], details["num_archives"]
        # Storage logs a line for each poll of a client.
        tail = (20 * num_archives + 2000) * self.num_clients
        storage_tail = tail + int(3000 * self.num_clients * (answer.engine_seconds + 1))
        workers = self.services["spider-worker"]
        targets = [(c, tail) for c in workers] + [(self.services["spider-storage"][0], storage_tail)]
        for attempt in range(100):
            with ThreadPoolExecutor(len(targets)) as pool:
                logs = list(pool.map(lambda t: self._job_lines(t[0], job_id, t[1]), targets))
            num_stored = sum(f["message"] == "Task instance succeeded." for _, f in logs[-1])
            num_ended = sum(EVENTS.get(f["message"]) == "ended" for log in logs[:-1] for _, f in log)
            if num_stored >= num_archives and num_ended >= num_archives:
                break
            time.sleep(0.05)
        tasks: dict[str, dict] = {}
        num_started, job_started = 0, None
        for index, log in enumerate(logs):
            for when, fields in log:
                message = fields["message"]
                if message == "Job started.":
                    job_started = when
                if message not in EVENTS:
                    continue
                task = tasks.setdefault(re.sub(r"\D", "", fields["task_id"]), {})
                if EVENTS[message] in task:
                    raise EngineError(f"job {job_id}: task {fields['task_id']} has two lines {message!r}")
                task[EVENTS[message]] = when
                num_started += message == STARTED
                if message == COMPLETED:
                    task |= {name: fields[name] for name in STATS} | {
                        "engine": fields.get("engine", "velox"),
                        "max_free_memory": fields["max_free_memory"], "archive": fields["archive_uuid"], "worker": index}
        complete = [t for t in tasks.values() if "archive" in t and all(e in t for e in EVENT_NAMES)]
        archives = {t["archive"] for t in complete}
        if not (len(tasks) == len(complete) == len(archives) == num_started == num_archives) or job_started is None:
            raise EngineError(f"job {job_id} has {num_archives} archives, but the logs have {len(tasks)} tasks,"
                              f" {num_started} starts and {len(complete)} complete tasks of {len(archives)} archives")

        if engines := {t["engine"] for t in complete} - {details["engine"]}:
            raise EngineError(f"job {job_id}: tasks ran with {engines} instead of {details['engine']}")
        limits = {t["max_free_memory"] for t in complete}
        wanted = os.environ["MAX_FREE_MEMORY"]
        if len(limits) != 1 or (wanted and limits != {int(wanted)}):
            raise EngineError(f"job {job_id}: the workers use max_free_memory {limits}, wanted {wanted or 'the default'}")
        details["max_free_memory"] = limits.pop()
        details["job_started_second_of_day"] = job_started  # by the wall clock, as in the logs

        rate = clock["realtime_per_raw"]
        for task in complete:
            for name in EVENT_NAMES:
                task[name] = since(job_started, task[name]) / rate
        def total(name: str) -> float | int:
            value = sum(t[name] for t in complete)
            return value / 1e6 if name.endswith("_nanos") else value

        answer.matched_events = sum(t["num_rows_matched"] for t in complete)
        details["library"] = {
            **{name.replace("_nanos", "_ms"): total(name) for name in STATS},
            "longest_ms": max(t["total_nanos"] for t in complete) / 1e6, "num_tasks": len(complete)}
        # The logs have the wall clock. If it jumped during the run, the time line can't be used.
        is_steady = abs(rate - clock["monotonic_per_raw"]) < 0.002
        details["breakdown_ms"] = self._breakdown(complete, details["times_us"], clock["seconds"]) if is_steady else None
        fields = ("archive", "worker", *(f"{e}_us" for e in EVENT_NAMES), *STATS)
        details["per_archive_fields"] = fields
        details["per_archive"] = [
            [t["archive"], t["worker"], *(round(t[e] * 1e6) for e in EVENT_NAMES), *(t[s] for s in STATS)]
            for t in sorted(complete, key=lambda t: t["received"])]

    def _breakdown(self, tasks: list[dict], times_us: dict, seconds: float) -> dict:
        """Where the end-to-end time went. The parts add up to it. Those of the job are averages over the workers."""
        num_workers = len(self.resources.worker_cpus)
        job_end = max(t["stored"] for t in tasks)
        parts = dict.fromkeys(("wait_for_first_task", "start_task", "library", "task_outside_library", "report",
                               "wait_for_next_task", "idle_at_end"), 0.0)
        for worker in range(num_workers):
            now = 0.0
            for i, task in enumerate(sorted((t for t in tasks if t["worker"] == worker), key=lambda t: t["received"])):
                library = task["total_nanos"] / 1e9
                parts["wait_for_next_task" if i else "wait_for_first_task"] += task["received"] - now
                parts["start_task"] += task["started"] - task["received"]
                parts["library"] += library
                parts["task_outside_library"] += task["completed"] - task["started"] - library
                parts["report"] += task["stored"] - task["completed"]
                now = task["stored"]
            parts["idle_at_end"] += job_end - now
        out = {name: value / num_workers * 1e3 for name, value in parts.items()}
        client = {k: (v or 0) / 1e3 for k, v in times_us.items()}
        out |= {"resolve_types": client["resolve"], "select_archives": client["select"], "submit": client["submit"],
                "start_job_and_poll": client["run"] - job_end * 1e3, "read_values": client["read"]}
        out["client_pipe"] = seconds * 1e3 - client["resolve"] - client["select"] - client["submit"] - client["run"] \
            - client["read"]
        return {k: round(v, 3) for k, v in out.items()}

    def stop(self) -> None:
        if getattr(self, "client", None):
            self.disconnect()
        if getattr(self, "deployment", None) and self.deployment.exists():
            print(run_script(BENCH / "integration/teardown.sh", str(self.state)), end="", flush=True)
