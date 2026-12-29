#!/usr/bin/env python3
"""Runs aggregations end to end through the deployment of setup.sh and compares every value with an oracle.

  python3 check.py <directory of setup.sh> [part...]

Parts, all by default and in this order: running, generated, mongodb, storage, damage, stop, kill, restart. The last
five change the deployment for a moment, and `kill` waits up to 2 minutes for Spider to give up on a lost worker.
Exits with 1 if a check failed. Details go to <directory>/check.jsonl.
"""
import collections
import concurrent.futures
import hashlib
import itertools
import json
import math
import os
import pathlib
import struct
import subprocess
import sys
import time

BENCH = pathlib.Path(__file__).resolve().parent.parent
WORK = pathlib.Path(sys.argv[1]).resolve()
BUILD = pathlib.Path((WORK / "build-directory").read_text().strip())
ARCHIVES = WORK / "deployment/var/data/archives"
PROJECT = "clp-package-" + (WORK / "deployment/var/log/instance-id").read_text().strip()
LIBRARIES = {name: f"/opt/clp/lib/{name}" for name in ("libclp_velox.so", "libclp_columns.so")
             if name in (BUILD / "binaries.sha256").read_text()}
# What aggregates and what filters the rows. Builds from before clp-columns only have Velox.
ENGINES = [("velox", "velox"), ("velox", "clp-s")]
if "libclp_columns.so" in LIBRARIES:
    ENGINES += [("datafusion", "velox"), ("loop", "velox")]
# Those that can run every query on numbers. The loop only knows the forms of the benchmark's queries.
FULL_ENGINES = [engine for engine, row_filter in ENGINES if row_filter == "velox" and engine != "loop"]
TDL_PACKAGE = "/opt/spider/packages/clp/libclp.so"
num_checks = num_failed = 0
details = (WORK / "check.jsonl").open("a")


def docker(*args: str, check: bool = True, stdin: str | None = None) -> str:
    return subprocess.run(["docker", *args], check=check, capture_output=True, text=True, input=stdin).stdout


def containers(service: str, *options: str) -> list[str]:
    return docker("ps", "-q", "--no-trunc", *options, "--filter", f"label=com.docker.compose.project={PROJECT}",
                  "--filter", f"label=com.docker.compose.service={service}").split()


def check(name: str, is_ok: bool, detail="") -> bool:
    global num_checks, num_failed
    num_checks += 1
    num_failed += not is_ok
    print(f"{'ok    ' if is_ok else 'FAILED'} {name}" + (f": {detail}" if detail != "" else ""), flush=True)
    return is_ok


class Client:
    """One `clp-aggregate --stdin` process in the query coordinator's container."""

    def __init__(self, dataset: str):
        self.log = (WORK / "client.log").open("a")
        self.process = subprocess.Popen(
            ["docker", "exec", "-i", containers("query-coordinator")[0], "/opt/clp/bin/clp-aggregate", "--config",
             "/etc/clp-config.yaml", "--dataset", dataset, "--stdin"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log, text=True)
        ready = json.loads(self.process.stdout.readline())
        if ready["status"] != "ready":
            raise RuntimeError(ready)

    def send(self, aggregates: list[str], query="*", begin_ts=None, end_ts=None, ignore_case=False, timeout_secs=300,
             row_filter="velox", engine="velox"):
        self.process.stdin.write(json.dumps({
            "aggregates": aggregates, "query": query, "begin_ts": begin_ts, "end_ts": end_ts,
            "ignore_case": ignore_case, "timeout_secs": timeout_secs, "row_filter": row_filter,
            **({"engine": engine} if engine != "velox" else {})}) + "\n")
        self.process.stdin.flush()

    def receive(self) -> dict:
        answer = json.loads(self.process.stdout.readline())
        details.write(json.dumps(answer) + "\n")
        details.flush()
        return answer

    def run(self, *args, **kwargs) -> dict:
        self.send(*args, **kwargs)
        return self.receive()

    def close(self) -> int:
        self.process.stdin.close()
        code = self.process.wait(timeout=30)
        self.log.close()
        return code


def differences(answer: dict, expected: list[dict]) -> list[str]:
    """`expected` has the form of generate.py. Returns what differs from it."""
    errors = [part["error"] for part in expected if "error" in part]
    if errors:
        is_ok = answer["status"] == "failed" and "results" not in answer and errors[0] in answer["error"]
        return [] if is_ok else [f"expected an error with {errors[0]!r}, got {answer}"]
    if answer["status"] != "succeeded":
        return [f"{answer['status']}: {answer['error']}"]
    problems = []
    if len(answer["results"]) != len(expected):
        problems.append(f"{len(answer['results'])} results instead of {len(expected)}")
    for result, part in zip(answer["results"], expected):
        want, got = part["value"], result["value"]
        if want is None or got is None:
            is_ok = want is got
        elif isinstance(want, float):
            value = float(got)
            if math.isnan(want):
                is_ok = got == "NaN"
            elif math.isinf(want):
                is_ok = value == want
            elif "tolerance" in part:
                is_ok = abs(value - want) <= part["tolerance"]
            else:
                is_ok = struct.pack("d", value) == struct.pack("d", want)
        else:
            is_ok = got == str(want)
        if not is_ok:
            problems.append(f"{result['function']}({result['column']}) is {got}, expected {want!r}")
    return problems


def generated_queries() -> list[dict]:
    return json.loads((WORK / "logs/queries.json").read_text())


def mongodb_queries() -> list[dict]:
    queries = []
    for query in json.loads((BENCH / "queries.json").read_text())["queries"]:
        time_range = query["time_range_ms"] or {}
        queries.append({
            "id": query["id"], "query": query["kql"],
            "aggregates": [f"{a['function']}({a['column']}:{a['column_type'].lower()})" if a["column"] else "count(*)"
                           for a in query["aggregates"]],
            "begin_ts": time_range.get("begin"), "end_ts": time_range.get("end"),
            "expected": [{"value": value} for value in query["expected"]["values"]]})
    return queries


def options(query: dict) -> dict:
    return {key: query[key] for key in ("aggregates", "query", "begin_ts", "end_ts", "ignore_case", "row_filter")
            if key in query}


def is_refused(answer: dict, reason: str = "") -> bool:
    return answer["status"] == "failed" and "results" not in answer and f"UNSUPPORTED: {reason}" in answer["error"]


def is_string_filter_refused(answer: dict, engine: str) -> bool:
    return is_refused(answer, "Velox can only filter numbers" if engine == "velox" else "only numbers, booleans and")


def name_of(engine: str, row_filter: str) -> str:
    return f"filtered by {row_filter}" if engine == "velox" else f"by {engine}"


def task_events(job_id: str, workers: list[str]) -> dict[str, collections.Counter]:
    """Counts the log lines of a job's tasks in each worker: started, completed and failed."""
    events = {}
    for worker in workers:
        counts: collections.Counter = collections.Counter()
        log = subprocess.run(["docker", "logs", worker], capture_output=True, text=True, check=False)
        for line in (log.stdout + log.stderr).splitlines():
            if "CLP archive aggregation task" not in line:
                continue
            record = json.loads(line[line.index("{"):])
            fields = record["fields"]
            if str(fields["job_id"]) != job_id:
                continue
            for word in ("started", "completed", "failed"):
                if word in fields["message"]:
                    counts[word] += 1
                    if word != "failed":
                        counts[word, fields["archive_uuid"]] += 1
            counts["rows"] += fields.get("num_rows_matched", 0)
        events[worker] = counts
    return events


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


# Prints "<pid> <how> <sha256> <path>" of the running programs and of our mapped libraries, read through /proc, so that
# it is the file that runs and not the one that has its name now.
PROBE = r"""
for p in /proc/[0-9]*; do
  exe=$(readlink $p/exe) || continue
  case "$exe" in *spider-*|/opt/clp/bin/*) echo "${p#/proc/} runs $(sha256sum < $p/exe | cut -d' ' -f1) $exe";; esac
  for m in $(grep -oE '/[^ ]*/(libclp|libclp_velox|libclp_columns)\.so' $p/maps 2>/dev/null | sort -u); do
    echo "${p#/proc/} maps $(sha256sum < $p/root$m | cut -d' ' -f1) $m"
  done
done
true
"""


def probe(container: str) -> list[tuple[str, str, str, str]]:
    return [tuple(line.split(maxsplit=3)) for line in docker("exec", container, "sh", "-c", PROBE).splitlines()]


def warm_up(client: Client) -> None:
    for engine in FULL_ENGINES:
        for _ in range(3):
            client.run(["count(*)"], engine=engine)


def part_running() -> None:
    client = Client("generated")
    warm_up(client)
    built = dict(reversed(line.split()) for line in (BUILD / "binaries.sha256").read_text().splitlines())
    images = dict(line.split() for line in (BUILD / "images.txt").read_text().splitlines())
    release = "rust-targets/release/"
    wanted = {"clp-aggregate": built[release + "clp-aggregate"], "query-coordinator": built[release + "query-coordinator"],
              "libclp.so": built[release + "libclp_tdl_package.so"],
              **{name: built[f"{name[3:-3].replace('_', '-')}/{name}"] for name in LIBRARIES}}
    for service in ("storage", "scheduler", "worker"):
        image = next(name for name in images if name.startswith(f"spider-{service}:"))
        for name in {"worker": ("spider-execution-manager", "spider-task-executor")}.get(service, (f"spider-{service}",)):
            wanted[name] = docker("run", "--rm", "--entrypoint", "sha256sum", image, f"/usr/local/bin/{name}").split()[0]

    seen = collections.defaultdict(set)
    num_loaded = collections.Counter()
    for service in ("query-coordinator", "spider-storage", "spider-scheduler", "spider-worker"):
        for container in containers(service):
            for _, how, digest, path in probe(container):
                name = path.rsplit("/", 1)[1]
                if name in wanted:
                    seen[name].add(digest)
                    num_loaded[name] += 1
    for name, digest in wanted.items():
        check(f"every running {name} is the one that was built", seen[name] == {digest},
              digest[:16] if seen[name] == {digest} else f"{seen[name]} instead of {digest}")
    for name, path in LIBRARIES.items():
        print(f"       {num_loaded[name]} task executors in {len(containers('spider-worker'))} workers have loaded {path}")
        linked = [line for line in docker("exec", containers("spider-worker")[0], "ldd", path).splitlines()
                  if "not found" in line]
        check(f"{name} finds all of its dependencies in the worker", not linked, linked or "")
    check("the client ends when its input ends", client.close() == 0)


def part_generated() -> None:
    client = Client("generated")
    num_refused = 0
    for query in generated_queries():
        for engine, row_filter in ENGINES:
            name = f"generated {query['id']}, {name_of(engine, row_filter)}"
            answer = client.run(**options(query) | {"row_filter": row_filter, "engine": engine})
            if row_filter == "velox" and "row_filter" in query:
                check(f"{name}, is refused", is_string_filter_refused(answer, engine), answer["error"])
                continue
            if engine == "loop" and is_refused(answer):
                num_refused += 1
                continue
            problems = differences(answer, query["expected"])
            if answer["num_archives"] != query["num_archives"]:
                problems.append(f"{answer['num_archives']} archives instead of {query['num_archives']}")
            shown = [result["value"] for result in answer["results"]] if "results" in answer else answer["error"][-60:]
            check(name, not problems, problems or shown)

    print(f"       the loop refused {num_refused} more queries, as it may")

    query = next(q for q in generated_queries() if q["id"] == "sum-that-depends-on-the-order")
    for engine in FULL_ENGINES:
        sums = collections.Counter()
        problems = []
        for _ in range(20):
            answer = client.run(**options(query), engine=engine)
            problems += differences(answer, query["expected"])
            sums[answer["results"][1]["value"]] += 1
        check(f"20 runs of a sum that depends on the order are within the tolerance, by {engine}", not problems,
              problems or dict(sums))
    answer = client.run(["sum(mixed)"])
    check("a column of two types needs its type", "several types" in (answer["error"] or ""), answer["error"])
    for engine in FULL_ENGINES:
        answer = client.run(["count(*)"], query='level < "WARN"', engine=engine)
        check(f"a comparison that no column type supports is refused by {engine}, as in a search",
              answer["status"] == "failed" and "INVALID_QUERY" in answer["error"], answer["error"])
    if "loop" in dict(ENGINES):
        answer = client.run(["count(*)"], row_filter="clp-s", engine="datafusion")
        check("only Velox can use the filter of clp-s",
              answer["status"] == "failed" and "can't filter the rows with `clp-s`" in answer["error"], answer["error"])
    client.close()

    selected = [q for q in generated_queries() if q["num_archives"] == 20 and "error" not in q["expected"][0]]

    def work(offset: int) -> list[str]:
        client = Client("generated")
        problems = []
        for i in range(2 * len(selected)):
            query = selected[(i * (offset + 1) + offset) % len(selected)]
            # In turns, so that each executor uses all libraries.
            engine = "velox" if "row_filter" in query else FULL_ENGINES[(i + offset) % len(FULL_ENGINES)]
            problems += [f"{query['id']}, {engine}: {text}"
                         for text in differences(client.run(**options(query), engine=engine), query["expected"])]
        client.close()
        return problems

    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        problems = [text for result in pool.map(work, range(6)) for text in result]
    check(f"{6 * 2 * len(selected)} queries of 6 clients at the same time", not problems, problems[:5] or "")


def has_mongodb() -> bool:
    if (ARCHIVES / "mongodb").is_dir():
        return True
    print("       skipped, since the deployment has no MongoDB archives")
    return False


def part_mongodb() -> None:
    if not has_mongodb():
        return
    client = Client("mongodb")
    for engine, row_filter in ENGINES * 2:
        for query in mongodb_queries():
            answer = client.run(**options(query) | {"row_filter": row_filter, "engine": engine})
            if row_filter == "velox" and '"' in query["query"]:
                check(f"mongodb {query['id']} with strings is refused by {engine}", is_string_filter_refused(answer, engine),
                      answer["error"])
                continue
            problems = differences(answer, query["expected"])
            values = [result["value"] for result in answer.get("results", [])]
            check(f"mongodb {query['id']}, {name_of(engine, row_filter)}", not problems,
                  problems or f"{answer['num_archives']} archives, {answer['times_us']['query'] / 1e6:.2f} s, {values}")
    client.close()


def decode(data: bytes, position: int = 0):
    """Decodes one value of MessagePack, as far as Spider's aggregators use it. Returns it and the next position."""
    kind = data[position]
    position += 1
    if kind < 0x80:
        return kind, position
    if kind >= 0xE0:
        return kind - 256, position
    formats = {0xCA: ">f", 0xCB: ">d", 0xCC: ">B", 0xCD: ">H", 0xCE: ">I", 0xCF: ">Q", 0xD0: ">b", 0xD1: ">h",
               0xD2: ">i", 0xD3: ">q"}
    if kind in formats:
        size = struct.calcsize(formats[kind])
        return struct.unpack_from(formats[kind], data, position)[0], position + size
    if kind in (0xC0, 0xC2, 0xC3):
        return {0xC0: None, 0xC2: False, 0xC3: True}[kind], position
    if 0xA0 <= kind < 0xC0 or kind in (0xD9, 0xC4, 0xC5, 0xC6):
        if kind < 0xC0:
            size = kind - 0xA0
        else:
            width = {0xD9: 1, 0xC4: 1, 0xC5: 2, 0xC6: 4}[kind]
            size = int.from_bytes(data[position:position + width], "big")
            position += width
        text = data[position:position + size]
        return text.decode() if kind not in (0xC4, 0xC5, 0xC6) else text, position + size
    if 0x90 <= kind < 0xA0 or kind == 0xDC:
        size = kind - 0x90
        if kind == 0xDC:
            size = int.from_bytes(data[position:position + 2], "big")
            position += 2
        items = []
        for _ in range(size):
            item, position = decode(data, position)
            items.append(item)
        return items, position
    if 0x80 <= kind < 0x90:
        items = {}
        for _ in range(kind - 0x80):
            key, position = decode(data, position)
            items[key], position = decode(data, position)
        return items, position
    raise ValueError(f"MessagePack type {kind:#x}")


def spider_sql(statement: str) -> list[list[str]]:
    output = docker("exec", "-i", containers("spider-database")[0], "sh", "-c",
                    'MYSQL_PWD="$MYSQL_PASSWORD" exec mariadb -u"$MYSQL_USER" --batch --skip-column-names "$MYSQL_DATABASE"',
                    stdin=statement)
    return [line.split("\t") for line in output.splitlines()]


def has_saved(answer: dict) -> tuple[bool, list]:
    """Returns whether the row of the answer's job in Spider's database has the answer's values, and the row's values."""
    [[state]] = spider_sql(
        f"SELECT HEX(serialized_aggregator_state) FROM jobs WHERE id = {int(answer['spider_job_id'])};")
    persisted, _ = decode(bytes.fromhex(state))
    # Per aggregator: [operation, [{type: value}, count]]. Integers have 128 bits, so that their sum can't overflow early.
    # Spider with run-time updates puts the first aggregator's ID in front, which is 0 for a job without a parent.
    is_root = len(persisted) == 2 or persisted[0] == 0
    saved = []
    for _, [cell, *_] in persisted[-2]:
        [value] = cell.values()
        saved.append(int.from_bytes(value, "big", signed=True) if isinstance(value, bytes) else value)
    wanted = [type(value)(result["value"]) for value, result in zip(saved, answer["results"], strict=True)]
    return is_root and not persisted[-1] and saved == wanted, saved


def part_storage() -> None:
    for engine in FULL_ENGINES:
        check_storage(engine)


def check_storage(engine: str) -> None:
    """Shows that no task and not the client combines the archives' values, but the storage service."""
    print(f"       by {engine}")
    client = Client("generated")
    query = next(q for q in generated_queries() if q["id"] == "eight-over-everything")
    answer = client.run(**options(query), engine=engine)
    client.close()
    check("the query has the right values", not differences(answer, query["expected"]))
    job_id = answer["spider_job_id"]
    [[state, parent, children]] = spider_sql(
        f"SELECT state, parent_id, (SELECT COUNT(*) FROM jobs WHERE parent_id = {int(job_id)})"
        f" FROM jobs WHERE id = {int(job_id)};")
    print(f"       job {job_id}: {state}, parent {parent}, {children} children")
    is_ok, saved = has_saved(answer)
    check("spider-storage has saved the final values of all aggregators in the job's row", is_ok, saved)

    workers = containers("spider-worker")
    events = task_events(job_id, workers)
    completed = sum(counts["completed"] for counts in events.values())
    archives = [key[1] for counts in events.values() for key in counts if key[0] == "completed" and len(key) == 2]
    check("the job has one task per archive and no other", completed == answer["num_archives"] == len(set(archives)),
          f"{completed} tasks for {answer['num_archives']} archives")
    rows = [counts["rows"] for counts in events.values()]
    check("the tasks saw all events together, and no worker saw all of them",
          sum(rows) == int(answer["results"][0]["value"]) and max(rows) < sum(rows), f"{rows}, together {sum(rows)}")


def replace(path: pathlib.Path, content: bytes | None) -> bytes:
    """Replaces an archive by other content, or removes it, without writing to a file that others may link to."""
    old = path.read_bytes()
    path.unlink()
    if content is not None:
        path.write_bytes(content)
    return old


def executors(worker: str) -> set[str]:
    return {pid for pid, how, _, path in probe(worker) if path.endswith("/spider-task-executor") and how == "runs"}


def part_damage() -> None:
    client = Client("generated")
    query = next(q for q in generated_queries() if q["id"] == "eight-over-everything")
    paths = sorted((ARCHIVES / "generated").iterdir())
    path = paths[7]
    size = path.stat().st_size
    original = path.read_bytes()
    cases = [("missing", None), ("empty", b""), ("cut in half", original[:size // 2]),
             ("without its last byte", original[:-1]), ("overwritten at its start", b"\xff" * 64 + original[64:]),
             ("with 200 zeros in its middle", original[:size // 2] + bytes(200) + original[size // 2 + 200:])]
    for (name, content), engine in itertools.product(cases, FULL_ENGINES):
        replace(path, content)
        try:
            answer = client.run(**options(query), engine=engine)
        finally:
            path.unlink(missing_ok=True)
            path.write_bytes(original)
        error = answer["error"] or ""
        check(f"an archive that is {name} fails the query by {engine} and is named",
              answer["status"] == "failed" and "results" not in answer and path.name in error and "ARCHIVE_READ" in error
              and " src/clp_s/" in error,
              error[-110:] if error else answer)
        check(f"the next query after it is right",
              not differences(client.run(**options(query), engine=engine), query["expected"]))

    damaged_archives = BENCH / "integration/damaged-archives"
    crashing = sorted(damaged_archives.glob("crash-*"))
    if damaged_archives.exists():
        check("the archives that end the executor are there", len(crashing) == 2, f"{len(crashing)} archives")
    else:
        print("       skipped the archives that end the executor, since integration/damaged-archives doesn't exist")
    # The second archive is damaged in a part that every engine reads.
    runs = [(damaged, "velox") for damaged in crashing]
    runs += [(damaged, engine) for damaged in crashing if "schema-tree" in damaged.name for engine in FULL_ENGINES[1:]]
    for damaged, engine in runs:
        before = {worker: executors(worker) for worker in containers("spider-worker")}
        replace(path, damaged.read_bytes())
        start = time.monotonic()
        try:
            answer = client.run(["count(*)"], 's: "value 1*" OR a: v2', row_filter="clp-s") if engine == "velox" else \
                client.run(["count(*)"], engine=engine)
        finally:
            path.unlink(missing_ok=True)
            path.write_bytes(original)
        seconds = time.monotonic() - start
        check(f"{damaged.name}, which ends the executor with a segmentation fault, fails the query by {engine}",
              answer["status"] == "failed" and "results" not in answer, f"after {seconds:.1f} s: {answer['error']}")
        warm_up(client)
        after = {worker: executors(worker) for worker in containers("spider-worker")}
        check("all workers survived it, and have new executors where it ran",
              after.keys() == before.keys() and before != after and all(after.values()),
              f"{sum(before[w] != after[w] for w in before)} of {len(before)} workers have another executor")
        check(f"the next query after it is right", not differences(client.run(**options(query)), query["expected"]))
    client.close()


def part_stop() -> None:
    """A query ends at its timeout or at a signal, also while a service doesn't answer."""
    query = next(q for q in generated_queries() if q["id"] == "eight-over-everything")

    def usable(name: str) -> None:
        client = Client("generated")
        check(f"{name}: the next query is right", not differences(client.run(**options(query)), query["expected"]))
        client.close()

    def stop(name: str, service: str, limits: tuple[float, float], error: str, dataset: str, arguments: dict,
             delay: float | None) -> None:
        """Pauses the service before the query, or `delay` seconds after its start."""
        client = Client(dataset)
        [container] = containers(service)
        if delay is None:
            docker("pause", container)
        start = time.monotonic()
        try:
            client.send(**arguments)
            if delay is not None:
                time.sleep(delay)
                docker("pause", container)
            answer = client.receive()
            seconds = time.monotonic() - start
        finally:
            docker("unpause", container)
        client.close()
        check(name, answer["status"] == "failed" and "results" not in answer and limits[0] <= seconds <= limits[1]
              and answer["error"] == error.format(answer["spider_job_id"]), f"after {seconds:.1f} s: {answer['error']}")
        usable(name)

    timed_out = "the aggregation didn't finish within 2 seconds"
    may_run = "; the Spider job {} may still run, since its end wasn't confirmed"
    arguments = options(query) | {"timeout_secs": 2}
    stop("timeout while the database doesn't answer", "database", (2, 4), timed_out, "generated", arguments, None)
    stop("timeout while Spider doesn't accept the job", "spider-storage", (2, 4), timed_out, "generated", arguments, None)
    if not has_mongodb():
        return
    mongodb_query = options(next(q for q in mongodb_queries() if q["id"] == "A2"))
    stop("timeout while Spider doesn't answer for a running job", "spider-storage", (12, 15), timed_out + may_run, "mongodb",
         mongodb_query | {"timeout_secs": 2}, 0.5)

    [coordinator], [storage] = containers("query-coordinator"), containers("spider-storage")
    for name, is_paused, limits, error in [
            ("SIGTERM during a job", False, (0, 9), "the aggregation was interrupted"),
            ("SIGINT while Spider doesn't answer", True, (10, 13), "the aggregation was interrupted" + may_run)]:
        aggregates = [part for aggregate in mongodb_query["aggregates"] for part in ("--aggregate", aggregate)]
        process = subprocess.Popen(
            ["docker", "exec", coordinator, "/opt/clp/bin/clp-aggregate", "--config", "/etc/clp-config.yaml", "--dataset",
             "mongodb", "--query", mongodb_query["query"], *aggregates],
            stdout=subprocess.PIPE, stderr=(WORK / "client.log").open("a"), text=True)
        try:
            time.sleep(0.6)
            if is_paused:
                docker("pause", storage)
            docker("exec", coordinator, "sh", "-c",
                   "for p in /proc/[0-9]*; do [ \"$(readlink $p/exe)\" = /opt/clp/bin/clp-aggregate ] && "
                   f"kill -{name.split()[0][3:]} ${{p#/proc/}}; done; true")
            start = time.monotonic()
            answer = json.loads(process.communicate(timeout=60)[0])
            seconds = time.monotonic() - start
        finally:
            if is_paused:
                docker("unpause", storage)
        check(name, (process.returncode, answer["status"]) == (130, "cancelled") and limits[0] <= seconds <= limits[1]
              and answer["error"] == error.format(answer["spider_job_id"]), f"after {seconds:.1f} s: {answer['error']}")
        usable(name)


def interrupt(name: str, disturb, attempts: int = 6) -> dict | None:
    """Runs a query over all MongoDB archives and calls `disturb()` during its job until that hits a running task.

    `disturb` returns a function that tells, for a job, whether it did, and a text. The values must be right in every
    attempt. Returns the answer of the attempt that hit one."""
    query = next(q for q in mongodb_queries() if q["id"] == "A2")
    for attempt in range(attempts):
        client = Client("mongodb")
        client.send(**options(query))
        time.sleep(0.25 + 0.1 * attempt)
        start = time.monotonic()
        inspect = disturb()
        answer = client.receive()
        seconds = time.monotonic() - start
        client.close()
        problems = differences(answer, query["expected"])
        did_hit, text = inspect(answer["spider_job_id"])
        if not check(f"{name}: the values are right", not problems, problems or f"{seconds:.1f} s later, {text}"):
            return None
        if did_hit:
            return answer
    check(f"{name}: it hit a running task", False, f"not in {attempts} attempts")
    return None


def lost_tasks(worker: str):
    """Returns a function that tells how many tasks of a job started in the worker, but neither completed nor failed."""
    def count(job_id: str) -> tuple[bool, str]:
        events = task_events(job_id, containers("spider-worker", "-a"))
        counts = events[worker]
        lost = counts["started"] - counts["completed"] - counts["failed"]
        repeated = sum(sum(c["started", archive] for c in events.values()) > 1
                       for archive in {key[1] for c in events.values() for key in c if len(key) == 2})
        return lost > 0, (f"{lost} task was running in it, {repeated} archives were started more than once, "
                          f"{sum(c['completed'] for c in events.values())} tasks completed")
    return count


def part_kill() -> None:
    if not has_mongodb():
        return

    def kill_executor():
        worker = containers("spider-worker")[0]
        [docker("exec", worker, "sh", "-c", f"kill -9 {pid}") for pid in executors(worker)]
        return lost_tasks(worker)

    interrupt("an executor is killed", kill_executor)

    killed = []

    def kill_worker():
        worker = containers("spider-worker")[0]
        docker("kill", worker)
        killed.append(worker)
        return lost_tasks(worker)

    try:
        interrupt("a worker's container is killed", kill_worker)
    finally:
        for worker in killed:
            docker("start", worker)

    # The worker comes back after Spider has given its task to another one. Its late result must not count, whether the
    # worker still reports it or first learns that Spider has given up on it.
    paused = []

    def pause_worker():
        worker = containers("spider-worker", "--filter", "status=running")[1]
        docker("pause", worker)
        paused.append(worker)
        return lost_tasks(worker)

    try:
        answer = interrupt("a worker stands still until Spider gives up on it", pause_worker)
    finally:
        for worker in paused:
            docker("unpause", worker)
    time.sleep(15)
    log = subprocess.run(["docker", "logs", "--since", "20s", paused[-1]], capture_output=True, text=True, check=False)
    log = log.stdout + log.stderr
    outcome = "its report was refused" if "Dropping the report" in log else "it sent no report"
    check("it learns that Spider has given up on it, and the job's saved values stay the same",
          "marked dead" in log and answer is not None and has_saved(answer)[0], outcome)
    query = next(q for q in mongodb_queries() if q["id"] == "A3")
    client = Client("mongodb")
    check("the workers are usable afterwards", not differences(client.run(**options(query)), query["expected"]),
          f"{len(containers('spider-worker'))} workers")
    client.close()


def part_restart() -> None:
    if not has_mongodb():
        return

    def restart(service: str, *signal: str):
        def disturb():
            [container] = containers(service)
            docker(*signal, container)
            if signal[0] == "kill":
                docker("start", container)

            def count(job_id: str) -> tuple[bool, str]:
                events = task_events(job_id, containers("spider-worker"))
                completions = collections.Counter()
                for counts in events.values():
                    completions.update({key[1]: n for key, n in counts.items() if len(key) == 2 and key[0] == "completed"})
                repeated = sum(n > 1 for n in completions.values())
                return service != "spider-storage" or repeated > 0, (
                    f"{sum(completions.values())} tasks completed for {len(completions)} archives, "
                    f"{repeated} archives more than once")
            return count
        return disturb

    interrupt("the storage service is restarted", restart("spider-storage", "restart"))
    interrupt("the storage service is killed and started", restart("spider-storage", "kill"))
    interrupt("the scheduler is restarted", restart("spider-scheduler", "restart"), 1)
    client = Client("generated")
    query = next(q for q in generated_queries() if q["id"] == "eight-over-everything")
    check("the deployment is usable afterwards", not differences(client.run(**options(query)), query["expected"]))
    client.close()


PARTS = {"running": part_running, "generated": part_generated, "mongodb": part_mongodb, "storage": part_storage,
         "damage": part_damage, "stop": part_stop, "kill": part_kill, "restart": part_restart}


def main() -> int:
    parts = sys.argv[2:] or list(PARTS)
    for name in parts:
        print(f"== {name}", flush=True)
        start = time.monotonic()
        PARTS[name]()
        print(f"       {name} took {time.monotonic() - start:.0f} s", flush=True)
    print(f"{num_checks} checks, {num_failed} failed")
    return 1 if num_failed else 0


if __name__ == "__main__":
    sys.exit(main())
