#!/usr/bin/env python3
"""Computes every number of report.py again from the raw results, with SQL and without its code, and compares.

Usage: verify.py <directory of all.py>. Exit code 1 if a number differs, is missing, or has no counterpart.

It reads the printed tables too, and checks what the report takes for granted: that the rows of all runs are those of
queries.json, and that each session ran what its name says.
"""
import json
import math
import sqlite3
import statistics
import sys
from pathlib import Path

directory = Path(sys.argv[1])
db = sqlite3.connect(":memory:")
db.execute("CREATE TABLE raw (file TEXT, body TEXT)")
for file in directory.iterdir():
    if file.suffix == ".jsonl":
        with file.open() as f:
            db.executemany("INSERT INTO raw VALUES (?, ?)", ((file.stem, line) for line in f))
db.executescript("""
CREATE TABLE run AS SELECT file,
    json_extract(body, '$.session') AS session, json_extract(body, '$.query') AS query,
    json_extract(body, '$.scenario') || ' ' || json_extract(body, '$.phase') AS kind, json_extract(body, '$.variant') AS variant,
    json_extract(body, '$.seconds') AS seconds, json_extract(body, '$.verdict') AS verdict,
    json_extract(body, '$.resources.workers') AS workers, json_extract(body, '$.engine.name') AS engine,
    json_extract(body, '$.dataset.archive_format') AS format, json_extract(body, '$.is_trial') AS is_trial,
    json_extract(body, '$.machine_check.clock.raw_per_rtc') AS clock, json_extract(body, '$.cached_share') AS cached,
    json_extract(body, '$.worker_cgroups.largest_peak_since_start_bytes') AS peak,
    json_extract(body, '$.worker_cgroups.limit_hits') AS hits, json_extract(body, '$.worker_cgroups.oom_kills') AS kills,
    json_extract(body, '$.worker_cgroups.disk_read_bytes') AS disk,
    json_extract(body, '$.cpu_busy_seconds.other_threads_of_worker_cores') AS other,
    json_extract(body, '$.details.library.total_ms') AS library, json_extract(body, '$.details.read_ms') AS reading,
    json_extract(body, '$.details.breakdown_ms.last_task_to_job_end') AS ending,
    json_extract(body, '$.details.num_pairs_of_tasks') AS pairs, json_extract(body, '$.details.stored_rows') AS stored,
    json_extract(body, '$.num_rows') AS num_rows, json_extract(body, '$.rows') AS first_rows,
    json_extract(body, '$.engine.settings.databases[0].variables.innodb_buffer_pool_size') AS pool,
    json_extract(body, '$.engine.settings.databases[1].general_log') AS general_log
FROM raw;
ALTER TABLE run ADD COLUMN version TEXT;
""")
for (session,) in db.execute("SELECT DISTINCT session FROM run").fetchall():
    db.execute("UPDATE run SET version = ? WHERE session = ?", (session[:session.rindex("-")], session))

problems: list[str] = []
again: dict[tuple, float | None] = {}

# The runs themselves.
for file, session, verdict in db.execute("SELECT DISTINCT file, session, verdict FROM run"):
    if file != session or verdict != "ok":
        problems.append(f"{file}: session {session}, verdict {verdict}")
truth = {q["id"]: q for q in json.loads((Path(__file__).resolve().parent.parent / "queries.json").read_text())["queries"]}
for session, query, num_rows, first_rows in db.execute("SELECT session, query, num_rows, first_rows FROM run"):
    expected, rows = truth[query]["expected"]["rows"], json.loads(first_rows)
    is_right = rows == expected[:20] if truth[query]["order_by"] else {json.dumps(r) for r in rows} <= {json.dumps(r) for r in expected}
    if num_rows != len(expected) or len(rows) != min(20, num_rows) or not is_right:
        problems.append(f"{session} {query}: wrong rows")
formats: dict[str, set] = {"v1": set(), "v2": set()}
for version, engine, variant, form, pool, general_log in db.execute(
        "SELECT DISTINCT version, engine, variant, format, pool, general_log FROM run"):
    formats["v2" if "-v2" in version else "v1"].add(form)
    if engine == "made-up":
        continue
    what, _, rest = version.partition("-v")
    found = engine == "presto" and variant == "default" if what == "presto" else engine == "clp-map" and variant == what
    if engine == "clp-map":
        found = found and (pool == str(2**30)) == ("defaults" not in rest) and bool(general_log) == (what != "direct")
    if not found:
        problems.append(f"{version} ran {engine} {variant} with a buffer pool of {pool}, general log {general_log}")
if any(len(f) > 1 for f in formats.values()) or formats["v1"] & formats["v2"]:
    problems.append(f"archive formats {formats}")
for version, query, kind, sessions, runs in db.execute(
        "SELECT version, query, kind, COUNT(DISTINCT session), COUNT(*) FROM run WHERE kind LIKE '% measured' GROUP BY 1, 2, 3"):
    if runs / sessions not in {"hot measured": (5, 3), "cold measured": (3, 1)}[kind]:
        problems.append(f"{version} {query} {kind}: {runs} runs in {sessions} sessions")

# The numbers of tables.json.
for version, query, kind, mean, low, high, runs in db.execute(
        "SELECT version, query, kind, AVG(seconds), MIN(seconds), MAX(seconds), COUNT(*) FROM run"
        " WHERE kind IN ('hot measured', 'cold measured') GROUP BY version, query, kind"):
    key = ("times", kind.split()[0], version, query)
    again |= {(*key, "average"): mean, (*key, "fastest"): low, (*key, "slowest"): high, (*key, "runs"): runs}
ratios: dict[tuple, list] = {}
for kind, version, query, ratio in db.execute("""
        WITH mean AS (SELECT kind, version, query, AVG(seconds) AS s FROM run WHERE kind LIKE '%measured' GROUP BY 1, 2, 3)
        SELECT a.kind, a.version, a.query, p.s / a.s FROM mean a JOIN mean p USING (kind, query)
        WHERE p.version = 'presto-v1' AND a.version <> 'presto-v1'"""):
    again["ratios", kind.split()[0], version, query] = ratio
    ratios.setdefault((kind.split()[0], version), []).append(ratio)
for (scenario, version), values in ratios.items():
    again["ratios", scenario, version, "geometric mean"] = statistics.geometric_mean(values)
for version, query, *values in db.execute(
        "SELECT version, query, AVG(library / workers), AVG(ending), AVG(reading), AVG(seconds) * 1000, AVG(pairs), AVG(stored)"
        " FROM run WHERE kind = 'hot measured' AND library IS NOT NULL GROUP BY version, query"):
    names = ("library_per_worker", "last_task_to_job_end", "read", "end_to_end", "pairs_of_tasks", "stored_rows")
    again |= {("parts", version, query, n): v for n, v in zip(names, values, strict=True)}
for session, *values in db.execute("""
        SELECT r.session, COUNT(*), MAX(is_trial), (SELECT SUM(m) FROM (SELECT AVG(seconds) AS m FROM run h
                WHERE h.session = r.session AND h.kind = 'hot measured' GROUP BY h.query)),
            MAX(clock), MAX(peak) / 1048576.0, COALESCE(SUM(hits), 0), COALESCE(SUM(kills), 0),
            COALESCE(MAX(CASE kind WHEN 'hot measured' THEN disk END), 0) / 1048576.0,
            MAX(CASE kind WHEN 'cold measured' THEN cached END), SUM(other) / SUM(seconds * workers)
        FROM run r GROUP BY r.session"""):
    names = ("runs", "is_trial", "sum_of_hot_averages", "raw_clock_per_hardware_clock", "largest_worker_container_mib",
             "times_at_memory_limit", "killed", "largest_disk_read_of_a_hot_run_mib", "largest_cached_share_before_a_cold_run",
             "busy_share_of_the_workers_other_threads")
    again |= {("sessions", session, n): v for n, v in zip(names, values, strict=True)}


def leaves(node, path=()):
    if isinstance(node, dict):
        for key, value in node.items():
            yield from leaves(value, (*path, key))
    else:
        yield path, node


reported = dict(leaves(json.loads((directory / "tables.json").read_text())))
for key in sorted(reported.keys() ^ again.keys()):
    problems.append(f"{' / '.join(key)}: only in {'the report' if key in reported else 'the check'}")
for key in reported.keys() & again.keys():
    a, b = reported[key], again[key]
    if (a is None) != (b is None) or a is not None and not math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-12):
        problems.append(f"{' / '.join(key)}: {a} in the report, {b} here")

# The printed tables. Each cell has to be the number from here, rounded.
TITLES = {"Presto, V1": "presto-v1", "Map aggregator, V2": "map-v2", "Map aggregator, V1": "map-v1", "Direct, V2": "direct-v2",
          "AllPairs, V2": "all-pairs-v2", "Map aggregator, V2, database defaults": "map-v2-defaults",
          "AllPairs, V2, database defaults": "all-pairs-v2-defaults"}
printed: set[tuple] = set()


def compare(key: tuple, text: str) -> None:
    value = again.get(key)
    if key in printed:
        problems.append(f"printed twice: {' / '.join(key)}")
    printed.add(key)
    digits = len(text.partition(".")[2])
    if (text == "") != (value is None) or text and abs(float(text) - value) > 0.5000001 * 10**-digits:
        problems.append(f"printed {' / '.join(key)}: {text!r}, but it is {value}")


kind, header = [], []
for line in (directory / "tables.md").read_text().splitlines():
    if line.startswith("<!-- "):
        kind, header = line[5:-4].split(), []
    if not line.startswith("| ") or line.startswith("| ---"):
        continue
    cells = [c.strip() for c in line[1:-1].split("|")]
    if not header:
        header = cells
        continue
    for title, cell in zip(header[1:], cells[1:], strict=True):
        if kind[0] == "times":
            key = ("times", kind[1], TITLES[title], cells[0])
            numbers = cell.replace("(", "").replace(")", "").replace(",", "").replace(" to ", " ").split()
            names = ("average", "fastest", "slowest", "runs")
            if not cell and (*key, "average") not in again:
                continue
            for name, text in zip(names, numbers, strict=True):
                compare((*key, name), text)
        elif kind[0] == "ratios":
            compare(("ratios", kind[1], TITLES[title], cells[0]), cell)
        elif kind[0] in ("parts", "sessions"):
            position = header.index(title) - 1
            if kind[0] == "parts":
                name = ("library_per_worker", "last_task_to_job_end", "read", "end_to_end", "pairs_of_tasks", "stored_rows")[position]
                key = ("parts", kind[1], cells[0], name)
            else:
                name = ("runs", "sum_of_hot_averages", "raw_clock_per_hardware_clock", "largest_worker_container_mib",
                        "times_at_memory_limit", "killed", "largest_disk_read_of_a_hot_run_mib",
                        "largest_cached_share_before_a_cold_run", "busy_share_of_the_workers_other_threads")[position]
                key = ("sessions", cells[0].removesuffix(" (trial)"), name)
            compare(key, cell)
        else:
            problems.append(f"unknown table {kind}")
for key, value in again.items():
    if value is not None and key[-1] != "is_trial" and key not in printed:
        problems.append(f"{' / '.join(key)} isn't printed")
print(f"{len(again)} numbers computed again, {sum(again.get(k) is not None for k in printed)} printed ones read, {len(problems)} problems")
for problem in problems[:50]:
    print(problem)
sys.exit(bool(problems))
