#!/usr/bin/env python3
"""Computes the tables of the sessions with many queries at once.

Usage: load_report.py <directory of load_all.py>, writes load.md and load.json there. Check them with load_verify.py.

All queries are handed over at the same moment, and every time counts from there. A query without a right answer counts as
one that never ends, so the median and the 95 % value cover all queries that were handed over.
"""
import json
import math
import re
import sys
from collections import Counter
from pathlib import Path

NAMES = {"presto": "Presto", "map": "Map aggregator", "all-pairs": "AllPairs", "direct": "Direct"}
LOADS = {"mixed": "Q1 to Q7", "q1": "Q1 only"}
VERDICTS = ("right", "wrong", "failed", "unfinished")
ARCHIVES = {"0.7.0": 1, "0.8.0": 2}
MIB = 2**20
# Name in load.json: title and digits.
COLUMNS = {
    "result": {"right": ("Right", 0), "wrong": ("Wrong", 0), "failed": ("Failed", 0), "unfinished": ("Unfinished", 0),
               "seconds_until_all_done": ("Until all are done, s", 1), "right_per_second": ("Right per second", 2),
               "median_seconds": ("Median, s", 1), "p95_seconds": ("95 %, s", 1), "slowest_right_seconds": ("Slowest right one, s", 1)},
    "machine": {"workers_cpu_seconds": ("CPU of workers, s", 0), "control_cpu_seconds": ("CPU of the control side, s", 0),
                "clients_cpu_seconds": ("CPU of the clients, s", 1), "workers_busy_share": ("Workers' CPUs busy", 3),
                "largest_worker_mib": ("Fullest worker, MiB", 0), "largest_worker_own_mib": ("of it its own memory", 0),
                "control_mib": ("Control side at once, MiB", 0), "worker_limit_hits": ("Times at the limit", 0),
                "oom_kills": ("Killed", 0), "restarted": ("Containers ended or restarted", 0)},
    "running": {"most_running": ("Most running at once", 0), "hand_over_seconds": ("Handing over, s", 3),
                "open": ("Open at once", 0), "client_processes": ("Client processes", 0),
                "storage_pool": ("Pool of the storage service", 0), "clock_steps": ("Jumps of the wall clock", 0),
                "raw_clock_per_hardware_clock": ("Clock against hardware clock", 5)},
    "database": {"rows_written": ("Rows written", 0), "mib_written": ("MiB written to files", 1), "log_mib_written": ("MiB of redo log", 1),
                 "rows_left": ("Rows left", 0), "row_lock_waits": ("Waits for a row", 0), "allowed_connections": ("Connections allowed", 0),
                 "most_connections": ("Most at once", 0), "most_connections_seen": ("Most in a sample", 0),
                 "most_active_seen": ("Most active in a sample", 0)},
    "connections": {"first": ("At the start", 0), "most": ("Most", 0), "most_active": ("Most active", 0)},
}


def title_of(head: dict) -> str:
    engine = head["engine"]
    name = NAMES.get(engine["variant"] if engine["name"] == "clp-map" else engine["name"], engine["name"])
    name += f", V{ARCHIVES[head['archive_format'].split()[0]]}"
    return name + (f", {head['options']['concurrency']} at once" if engine["name"] == "presto" else "")


def reason_of(query: dict) -> str:
    """The error without the ID of the query, so that equal ones can be counted."""
    return f"{query['verdict']}: " + re.sub(r"\d{8}_\d{6}_\d{5}_\w{5}", "<query>", str(query["error"]))[:200].replace("\n", " ")


def at_rank(times: list[float], count: int, share: float) -> float | None:
    """The time in which this share of all `count` queries was answered right, None if it wasn't."""
    rank = math.ceil(share * count - 1e-9)
    return sorted(times)[rank - 1] if rank <= len(times) else None


def most_at_once(queries: list[dict]) -> int | None:
    known = [q for q in queries if q.get("started") is not None and q["finished"] is not None]
    if not known:
        return None
    events = sorted([(q["started"], 1) for q in known] + [(q["finished"], -1) for q in known])
    most = current = 0
    for _, change in events:
        current += change
        most = max(most, current)
    return most


def summary(head: dict, queries: list[dict], samples: list[dict]) -> dict:
    start, workers = head["times"]["start"], set(head["workers"])
    before, after = head["containers"]["before"], head["containers"]["after"]
    right = [q["finished"] - start for q in queries if q["verdict"] == "right"]
    is_complete = len(right) == len(queries)
    ends = [q["finished"] - start for q in queries if q["finished"] is not None]
    # With unfinished queries, the time that all of them had.
    is_cut = any(q["verdict"] == "unfinished" for q in queries)
    span = head["options"]["limit_seconds"] if is_cut else max(ends, default=None)

    def used(names) -> float | None:
        # A container that ended or restarted has no difference, its last sample is the best that is known.
        total = 0.0
        for name in names:
            last = max((s["containers"][name][2] for s in samples if name in s["containers"]), default=None)
            end = after[name]["cpu_us"] if after.get(name) else last
            if end is None or not before.get(name):
                return None
            total += max(end, last or 0) - before[name]["cpu_us"]
        return total / 1e6

    control = [n for n in before if n not in workers and n != "clients"]
    seen = [s["containers"] for s in samples]
    events = {k: sum(after[n][k] - before[n][k] for n in names if after.get(n) and before.get(n))
              for k, names in (("limit_hits", workers), ("oom_kills", before))}
    seen_by_database = {name: [s["cluster"]["connections"][name] for s in samples if "connections" in (s["cluster"] or {})]
                        for name in head["database"]}

    def connections(name: str) -> dict:
        found = seen_by_database[name]
        users = sorted({u for f in found for u in f["by"]})
        return {u: {"first": found[0]["by"].get(u, [0, 0])[0], "most": max(f["by"].get(u, [0, 0])[0] for f in found),
                    "most_active": max(f["by"].get(u, [0, 0])[1] for f in found)} for u in users}

    out = {
        "options": {k: head["options"][k] for k in ("load", "queries", "limit_seconds")} | {
            "is_trial": head["is_trial"], "is_complete": is_complete, "title": title_of(head)},
        "reasons": Counter(reason_of(q) for q in queries if q["verdict"] != "right"),
        "result": {v: sum(q["verdict"] == v for q in queries) for v in VERDICTS} | {
            "seconds_until_all_done": None if is_cut else max(ends),
            "right_per_second": len(right) / span if span else None,
            "median_seconds": at_rank(right, len(queries), 0.5), "p95_seconds": at_rank(right, len(queries), 0.95),
            "slowest_right_seconds": max(right, default=None)},
        "machine": {
            "workers_cpu_seconds": used(workers) if workers else None, "control_cpu_seconds": used(control) if control else None,
            "clients_cpu_seconds": used(["clients"]) if "clients" in before else head["times"]["own_cpu_seconds"],
            "workers_busy_share": head["cpu_busy_seconds"]["workers"] / (
                (head["times"]["end"] - start) * head["resources"]["workers"]),
            "largest_worker_mib": max((c[n][0] for c in seen for n in workers if n in c), default=0) / MIB,
            "largest_worker_own_mib": max((c[n][1] for c in seen for n in workers if n in c), default=0) / MIB,
            "control_mib": max((sum(c[n][0] for n in control if n in c) for c in seen), default=0) / MIB,
            "worker_limit_hits": events["limit_hits"], "oom_kills": events["oom_kills"], "restarted": len(head["restarted"])},
        "running": {"most_running": max((s["cluster"].get("runningQueries", 0) for s in samples), default=None)
                    if head["engine"]["name"] == "presto" else most_at_once(queries),
                    "hand_over_seconds": head["times"]["handed_over"] - start, "open": head["options"]["open"],
                    "client_processes": head["clients"]["processes"], "storage_pool": head["settings"].get("storage_pool"),
                    "clock_steps": len(head["clock_steps"]),
                    "raw_clock_per_hardware_clock": head["machine_check"] and head["machine_check"]["clock"]["raw_per_rtc"]},
        "containers": {n: {"peak_mib": max((c[n][0] for c in seen if n in c), default=0) / MIB,
                           "peak_own_mib": max((c[n][1] for c in seen if n in c), default=0) / MIB, "cpu_seconds": used([n])}
                       for n in sorted(before)},
        "database": {name: {"rows_written": d["Handler_write"], "mib_written": d["Innodb_data_written"] / MIB,
                            "log_mib_written": d["Innodb_os_log_written"] / MIB, "rows_left": head["rows_left"][name],
                            "row_lock_waits": d["Innodb_row_lock_waits"],
                            "allowed_connections": int(head["settings"]["mariadb"][name]["max_connections"]),
                            "most_connections": d["Max_used_connections"],
                            "most_connections_seen": max((f["threads_connected"] for f in seen_by_database[name]), default=None),
                            "most_active_seen": max((f["threads_running"] for f in seen_by_database[name]), default=None)}
                     for name, d in head["database"].items()},
        "connections": {name: connections(name) for name in head["database"]}}
    return out


def load(path: Path) -> tuple[dict, list[dict], list[dict]]:
    with path.open() as f:
        lines = [json.loads(line) for line in f]
    return lines[0], [r for r in lines if r["kind"] == "query"], [r for r in lines if r["kind"] == "sample"]


def cell(value, digits: int) -> str:
    return "none" if value is None else f"{value:.{digits}f}"


def table(name: str, title: str, first: str, columns: dict, rows: list[tuple[str, dict]]) -> str:
    lines = [f"**{title}**\n", f"<!-- {name} -->", "| " + " | ".join([first] + [t for t, _ in columns.values()]) + " |",
             "|" + " --- |" * (len(columns) + 1)]
    lines += ["| " + " | ".join([label] + [cell(values[c], d) for c, (_, d) in columns.items()]) + " |" for label, values in rows]
    return "\n".join(lines) + "\n"


def render(data: dict) -> str:
    out = []
    if any(s["options"]["is_trial"] for s in data.values()):
        out.append("**These are trials, not final numbers.**\n")
    for session, s in data.items():
        if not s["options"]["is_complete"]:
            r, o = s["result"], s["options"]
            out.append(f"**{session} is partial:** {r['right']} of {o['queries']} right, {r['wrong']} wrong, {r['failed']} failed,"
                       f" {r['unfinished']} without an answer after {o['limit_seconds']:.0f} s.\n")
            out += [f"- {session}, {count} times {reason}" for reason, count in sorted(s["reasons"].items())] + [""]
    for what, title in (("result", "Results"), ("machine", "Machine"), ("running", "How it ran")):
        for load_name, load_title in LOADS.items():
            rows = [(f"{n}: {s['options']['title']}", s[what]) for n, s in data.items() if s["options"]["load"] == load_name]
            if rows:
                out.append(table(f"{what} {load_name}", f"{title}, {load_title}", "Session", COLUMNS[what], rows))
    rows = [(f"{n}: {d}", v) for n, s in data.items() for d, v in s["database"].items()]
    if rows:
        out.append(table("database", "Databases", "Session", COLUMNS["database"], rows))
    rows = [(f"{n}: {d}, {u}", v) for n, s in data.items() for d, users in s["connections"].items() for u, v in users.items()]
    if rows:
        out.append(table("connections", "Connections to the databases in the samples, without the one that asks", "Session",
                         COLUMNS["connections"], rows))
    columns = {"peak_mib": ("Most memory, MiB", 0), "peak_own_mib": ("of it its own", 0), "cpu_seconds": ("CPU, s", 1)}
    rows = [(f"{n}: {c}", v) for n, s in data.items() for c, v in s["containers"].items()]
    if rows:
        out.append(table("containers", "Containers", "Session", columns, rows))
    return "\n".join(out)


def main() -> None:
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        raise SystemExit(__doc__)
    directory, data = Path(sys.argv[1]), {}
    for path in sorted(directory.glob("*.jsonl")):
        head, queries, samples = load(path)
        if "times" in head:  # not with --connect-only
            data[path.stem] = summary(head, queries, samples)
    data = json.loads(json.dumps(data))
    text = render(data)
    (directory / "load.json").write_text(json.dumps(data, indent=1) + "\n")
    (directory / "load.md").write_text(text)
    print(text)


if __name__ == "__main__":
    main()
