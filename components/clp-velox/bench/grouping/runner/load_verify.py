#!/usr/bin/env python3
"""Computes every number of load_report.py again from the raw results, with SQL and without its code, and compares.

Usage: load_verify.py <directory of load_all.py>. Exit code 1 if a number differs, is missing, or has no counterpart.

It also judges every answer again from its raw text, compares the queries with the wanted mix, checks that each query
appears once, and that the workers' logs have 66 finished tasks and the right number of events for each right answer.
"""
import json
import math
import random
import sqlite3
import sys
from collections import Counter
from pathlib import Path

directory = Path(sys.argv[1])
truth = {q["id"]: q for q in json.loads((Path(__file__).resolve().parent.parent / "queries.json").read_text())["queries"]}
problems: list[str] = []
errors: dict[str, Counter] = {}  # verdict and error, without spaces and the query's ID
db = sqlite3.connect(":memory:")
db.executescript("""
CREATE TABLE head (session TEXT, body TEXT);
CREATE TABLE query (session TEXT, number INT, id TEXT, verdict TEXT, mine TEXT, started REAL, finished REAL);
CREATE TABLE sample (session TEXT, container TEXT, at REAL, memory REAL, own REAL, cpu REAL);
CREATE TABLE cluster (session TEXT, running INT);
CREATE TABLE connection (session TEXT, at REAL, base TEXT, user TEXT, number INT, active INT);
CREATE TABLE threads (session TEXT, base TEXT, number INT, active INT);
""")


def text_rows(rows, types) -> list:
    return [tuple(None if v is None else str(v) if t == "bigint" else "=" + v for v, t in zip(row, types, strict=True))
            for row in rows]


def judge(session: str, line: dict, limit: float, start: float) -> str:
    """The verdict from the raw answer. Numbers are compared as decimal text."""
    if line["finished"] is None:
        return "unfinished"
    if "answer" in line:
        try:
            answer = json.loads(line["answer"] or "")
        except ValueError:
            return "failed"
        if answer.get("status") != "succeeded":
            return "unfinished" if "didn't finish within" in (answer.get("error") or "") else "failed"
        types, rows = [c["type"] for c in answer["columns"]], answer["rows"]
    else:
        if line["types"] is None:
            return "unfinished" if "no result after" in (line["error"] or "") else "failed"
        types, rows = line["types"], line["rows"]
    if line["finished"] > start + limit:
        return "unfinished"
    query = truth[line["query"]]
    if types != query["types"]:
        return "wrong"
    found, wanted = text_rows(rows, types), text_rows(query["expected"]["rows"], types)
    return "right" if (found == wanted if query["order_by"] else Counter(found) == Counter(wanted)) else "wrong"


for file in sorted(directory.glob("*.jsonl")):
    session, ids, numbers = file.stem, [], []
    with file.open() as f:
        head = json.loads(next(f))
        if "times" not in head:
            continue
        options, start = head["options"], head["times"]["start"]
        db.execute("INSERT INTO head VALUES (?, ?)", (session, json.dumps(head)))
        for line in map(json.loads, f):
            if line["kind"] == "sample":
                db.executemany("INSERT INTO sample VALUES (?, ?, ?, ?, ?, ?)",
                               ((session, n, line["raw"], *v) for n, v in line["containers"].items()))
                for base, found in (line.get("cluster") or {}).get("connections", {}).items():
                    db.execute("INSERT INTO threads VALUES (?, ?, ?, ?)",
                               (session, base, found["threads_connected"], found["threads_running"]))
                    db.executemany("INSERT INTO connection VALUES (?, ?, ?, ?, ?, ?)",
                                   ((session, line["raw"], base, user, *values) for user, values in found["by"].items()))
                if running := (line.get("cluster") or {}).get("runningQueries"):
                    db.execute("INSERT INTO cluster VALUES (?, ?)", (session, running))
                continue
            mine = judge(session, line, options["limit_seconds"], start)
            if mine != line["verdict"]:
                problems.append(f"{session}: query {line['number']} is {mine}, not {line['verdict']}")
            if mine == "right" and line.get("tasks_in_logs") is not None and (
                    line["tasks_in_logs"], line["matched_events"]) != (66, truth[line["query"]]["expected"]["matched_events"]):
                problems.append(f"{session}: query {line['number']} has {line['tasks_in_logs']} tasks and"
                                f" {line['matched_events']} events in the logs")
            if mine != "right":
                error = " ".join("<query>" if len(w) == 27 and w[8] == w[15] == w[21] == "_" else w
                                 for w in (line["error"] or "None").replace("\n", " ").replace(":", " : ").split(" "))
                errors.setdefault(session, Counter())[mine, "".join(error.split())[:100]] += 1
            ids.append(line["query"])
            numbers.append(line["number"])
            db.execute("INSERT INTO query VALUES (?, ?, ?, ?, ?, ?, ?)",
                       (session, line["number"], line["query"], line["verdict"], mine, line.get("started"), line["finished"]))
    names = [f"Q{i}" for i in range(1, 8)] if options["load"] == "mixed" else ["Q1"]
    wanted = [names[i % len(names)] for i in range(options["queries"])]
    random.Random(options["seed"]).shuffle(wanted)
    if ids != wanted or numbers != list(range(options["queries"])):
        problems.append(f"{session}: its queries aren't those of the load")
    if head["session"] != session:
        problems.append(f"{file.name} is the session {head['session']}")

again: dict[tuple, object] = {}
for session, body in db.execute("SELECT session, body FROM head").fetchall():
    head = json.loads(body)

    def one(sql: str, *values):
        return db.execute(sql, values).fetchone()[0]

    options, start = head["options"], head["times"]["start"]
    count = one("SELECT COUNT(*) FROM query WHERE session = ?", session)
    result = {v: one("SELECT COUNT(*) FROM query WHERE session = ? AND mine = ?", session, v)
              for v in ("right", "wrong", "failed", "unfinished")}
    last = one("SELECT MAX(finished) - ? FROM query WHERE session = ?", start, session)
    span = options["limit_seconds"] if result["unfinished"] else last

    def share(percent: int):
        rows = db.execute("SELECT finished - ? FROM (SELECT finished, ROW_NUMBER() OVER (ORDER BY finished) AS r FROM query"
                          " WHERE session = ? AND mine = 'right') WHERE r = (? * ? + 99) / 100", (start, session, percent, count))
        return next((r[0] for r in rows), None)

    engine, variant = head["engine"]["name"], head["engine"]["variant"]
    title = {"presto": "Presto", "made-up": "made-up"}.get(engine) or {
        "map": "Map aggregator", "all-pairs": "AllPairs", "direct": "Direct"}[variant]
    title += ", V1" if head["archive_format"].startswith("0.7.") else ", V2"
    title += f", {options['concurrency']} at once" if engine == "presto" else ""
    values = {
        ("options", "load"): options["load"], ("options", "queries"): count, ("options", "limit_seconds"): options["limit_seconds"],
        ("options", "is_trial"): bool(options["tolerate"]) or not options["check_seconds"],
        ("options", "is_complete"): result["right"] == count, ("options", "title"): title,
        **{("result", v): n for v, n in result.items()},
        ("result", "seconds_until_all_done"): None if result["unfinished"] else last,
        ("result", "right_per_second"): result["right"] / span, ("result", "median_seconds"): share(50),
        ("result", "p95_seconds"): share(95), ("result", "slowest_right_seconds"):
            one("SELECT MAX(finished) - ? FROM query WHERE session = ? AND mine = 'right'", start, session)}
    before, after, workers = head["containers"]["before"], head["containers"]["after"], head["workers"]
    cpu = {}
    for name in before:
        sampled = one("SELECT MAX(cpu) FROM sample WHERE session = ? AND container = ?", session, name)
        end = max([v for v in (sampled, (after[name] or {}).get("cpu_us")) if v is not None], default=None)
        cpu[name] = None if end is None or before[name] is None else (end - before[name]["cpu_us"]) / 1e6
        memory = db.execute("SELECT MAX(memory) / 1048576.0, MAX(own) / 1048576.0 FROM sample WHERE session = ? AND container = ?",
                            (session, name)).fetchone()
        values |= {("containers", name, "peak_mib"): memory[0] or 0, ("containers", name, "peak_own_mib"): memory[1] or 0,
                   ("containers", name, "cpu_seconds"): cpu[name]}
    control = sorted(set(before) - set(workers) - {"clients"})

    def total(names) -> float | None:
        parts = [cpu[n] for n in names]
        return None if not parts or None in parts else math.fsum(parts)

    def biggest(column: str) -> float:
        marks = ",".join("?" * len(workers))
        return one(f"SELECT MAX({column}) / 1048576.0 FROM sample WHERE session = ? AND container IN ({marks})", session,
                   *workers) or 0 if workers else 0

    def change(counter: str, names) -> int:
        return sum(after[n][counter] - before[n][counter] for n in names if after[n] and before[n])

    if engine == "presto":
        most = one("SELECT MAX(running) FROM cluster WHERE session = ?", session) or 0
    else:  # The most queries that ran at the start of one of them.
        most = one("""SELECT MAX(n) FROM (SELECT (SELECT COUNT(*) FROM query b WHERE b.session = a.session
                          AND b.started <= a.started AND b.finished > a.started) AS n
                      FROM query a WHERE a.session = ? AND a.started IS NOT NULL AND a.finished IS NOT NULL)""", session)
    check = head["machine_check"]
    marks = ",".join("?" * len(control))
    values |= {
        ("machine", "workers_cpu_seconds"): total(workers), ("machine", "control_cpu_seconds"): total(control),
        ("machine", "clients_cpu_seconds"): cpu["clients"] if "clients" in cpu else head["times"]["own_cpu_seconds"],
        ("machine", "workers_busy_share"): head["cpu_busy_seconds"]["workers"] / (head["times"]["end"] - start)
            / len(head["options"]["worker_cpus"].split(",")),
        ("machine", "largest_worker_mib"): biggest("memory"), ("machine", "largest_worker_own_mib"): biggest("own"),
        ("machine", "control_mib"): one(f"SELECT MAX(m) / 1048576.0 FROM (SELECT SUM(memory) AS m FROM sample WHERE session = ?"
                                        f" AND container IN ({marks}) GROUP BY at)", session, *control) or 0 if control else 0,
        ("machine", "worker_limit_hits"): change("limit_hits", workers), ("machine", "oom_kills"): change("oom_kills", before),
        ("machine", "restarted"): len(head["restarted"]),
        ("running", "most_running"): most, ("running", "hand_over_seconds"): head["times"]["handed_over"] - start,
        ("running", "open"): options["open"],
        ("running", "client_processes"): head["clients"]["processes"], ("running", "storage_pool"): head["settings"].get("storage_pool"), ("running", "clock_steps"): len(head["clock_steps"]),
        ("running", "raw_clock_per_hardware_clock"): check["clock"]["raw_per_rtc"] if check else None}
    for name, d in head["database"].items():
        values |= {("database", name, k): v for k, v in (
            ("rows_written", d["Handler_write"]), ("mib_written", d["Innodb_data_written"] / 1048576),
            ("log_mib_written", d["Innodb_os_log_written"] / 1048576), ("rows_left", head["rows_left"][name]),
            ("most_connections", d["Max_used_connections"]), ("row_lock_waits", d["Innodb_row_lock_waits"]),
            ("allowed_connections", int(head["settings"]["mariadb"][name]["max_connections"])),
            ("most_connections_seen", one("SELECT MAX(number) FROM threads WHERE session = ? AND base = ?", session, name)),
            ("most_active_seen", one("SELECT MAX(active) FROM threads WHERE session = ? AND base = ?", session, name)))}
        for user, most, active, first in db.execute(
                "SELECT user, MAX(number), MAX(active), COALESCE(SUM(CASE at WHEN (SELECT MIN(raw.at) FROM connection raw WHERE"
                " raw.session = c.session AND raw.base = c.base) THEN number END), 0) FROM connection c"
                " WHERE session = ? AND base = ? GROUP BY user", (session, name)):
            values |= {("connections", name, user, "first"): first, ("connections", name, user, "most"): most,
                       ("connections", name, user, "most_active"): active}
    if engine == "clp-map" and head["rows_left"].get("clp-db" if variant == "direct" else "spider-db") is None:
        problems.append(f"{session}: the rows left in the database are unknown")
    again |= {(session, *key): value for key, value in values.items()}


def leaves(node, path=()):
    if isinstance(node, dict):
        for key, value in node.items():
            yield from leaves(value, (*path, key))
    else:
        yield path, node


report = json.loads((directory / "load.json").read_text())
for session, values in report.items():
    told = Counter()
    for reason, count in values.pop("reasons").items():
        verdict, _, error = reason.partition(": ")
        told[verdict, "".join(error.split())[:100]] += count
        if f"- {session}, {count} times {reason}" not in (directory / "load.md").read_text().splitlines():
            problems.append(f"{session}: {reason!r} isn't printed")
    if told != errors.get(session, Counter()):
        problems.append(f"{session}: other errors than reported: {errors.get(session)} instead of {told}")
reported = dict(leaves(report))
for key in sorted(reported.keys() ^ again.keys()):
    problems.append(f"{' / '.join(key)}: only in {'the report' if key in reported else 'the check'}")
for key in reported.keys() & again.keys():
    a, b = reported[key], again[key]
    is_number = type(a) in (int, float) and type(b) in (int, float)
    if not (math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-9) if is_number else a == b):
        problems.append(f"{' / '.join(key)}: {a} in the report, {b} here")

# The printed tables. Each cell has to be the number from here, rounded, below the right title.
TITLES = {
    "Right": "right", "Wrong": "wrong", "Failed": "failed", "Unfinished": "unfinished", "Until all are done, s": "seconds_until_all_done",
    "Right per second": "right_per_second", "Median, s": "median_seconds", "95 %, s": "p95_seconds",
    "Slowest right one, s": "slowest_right_seconds", "CPU of workers, s": "workers_cpu_seconds",
    "CPU of the control side, s": "control_cpu_seconds", "CPU of the clients, s": "clients_cpu_seconds",
    "Workers' CPUs busy": "workers_busy_share", "Fullest worker, MiB": "largest_worker_mib", "of it its own memory": "largest_worker_own_mib",
    "Control side at once, MiB": "control_mib", "Times at the limit": "worker_limit_hits", "Killed": "oom_kills",
    "Containers ended or restarted": "restarted", "Most running at once": "most_running", "Handing over, s": "hand_over_seconds",
    "Open at once": "open", "Client processes": "client_processes", "Pool of the storage service": "storage_pool",
    "Connections allowed": "allowed_connections", "Most at once": "most_connections", "Most in a sample": "most_connections_seen",
    "Most active in a sample": "most_active_seen", "At the start": "first", "Most": "most", "Most active": "most_active",
    "Jumps of the wall clock": "clock_steps", "Clock against hardware clock": "raw_clock_per_hardware_clock",
    "Rows written": "rows_written", "MiB written to files": "mib_written", "MiB of redo log": "log_mib_written", "Rows left": "rows_left",
    "Waits for a row": "row_lock_waits", "Most memory, MiB": "peak_mib", "of it its own": "peak_own_mib",
    "CPU, s": "cpu_seconds"}
printed: set[tuple] = set()
kind, header = [], []
for line in (directory / "load.md").read_text().splitlines():
    if line.startswith("<!-- "):
        kind, header = line[5:-4].split(), []
    if not line.startswith("| ") or line.startswith("| ---"):
        continue
    cells = [c.strip() for c in line[1:-1].split("|")]
    if not header:
        header = cells
        continue
    session, _, rest = cells[0].partition(": ")
    place = tuple(rest.split(", ", 1)) if kind[0] == "connections" else (rest,)
    if kind[0] not in ("database", "containers", "connections"):
        if again.get((session, "options", "title")) != rest or again.get((session, "options", "load")) != kind[1]:
            problems.append(f"printed as {cells[0]} in {' '.join(kind)}")
    for title, text in zip(header[1:], cells[1:], strict=True):
        key = (session, kind[0], *(place if kind[0] in ("database", "containers", "connections") else ()), TITLES[title])
        value = again.get(key)
        printed.add(key)
        if (text == "none") != (value is None) or value is not None and (
                abs(float(text) - value) > 0.5000001 * 10**-len(text.partition(".")[2])):
            problems.append(f"printed {' / '.join(key)}: {text!r}, but it is {value}")
for key in again:
    if key[1] != "options" and key not in printed:
        problems.append(f"{' / '.join(key)} isn't printed")
text = (directory / "load.md").read_text()
for key, value in again.items():
    if key[1:] == ("options", "is_complete") and value == (f"**{key[0]} is partial:**" in text):
        problems.append(f"{key[0]} is {'' if value else 'not '}complete, but the report says otherwise")
num_answers = db.execute('SELECT COUNT(*) FROM query').fetchone()[0]
print(f"{num_answers} answers judged again,"
      f" {len(again)} numbers computed again, {len(printed)} printed ones read, {len(problems)} problems")
for problem in problems[:50]:
    print(problem)
sys.exit(bool(problems))
