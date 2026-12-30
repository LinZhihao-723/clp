#!/usr/bin/env python3
"""Computes the tables of the report from the raw results.

Usage: report.py <directory of all.py>, writes tables.md and tables.json there. Or: report.py <results.jsonl>..., prints only.

A time is the average of all measured runs of all sessions of a version, with the fastest and the slowest run. Check the
result with verify.py, which computes everything again with other code.
"""
import json
import math
import re
import sys
from collections import defaultdict
from pathlib import Path

VERSIONS = {"presto-v1": "Presto, V1", "map-v2": "Map aggregator, V2", "map-v1": "Map aggregator, V1", "direct-v2": "Direct, V2",
            "all-pairs-v2": "AllPairs, V2", "map-v2-defaults": "Map aggregator, V2, database defaults",
            "all-pairs-v2-defaults": "AllPairs, V2, database defaults"}
# Milliseconds of our engine, averages of the hot runs: title, and where the runs have it.
PARTS = {"library_per_worker": ("Library, per worker", lambda r: r["details"]["library"]["total_ms"] / workers_of(r)),
         "last_task_to_job_end": ("Last task to end of job", lambda r: (r["details"]["breakdown_ms"] or {}).get("last_task_to_job_end")),
         "read": ("Reading the result", lambda r: r["details"]["read_ms"]),
         "end_to_end": ("End to end", lambda r: r["seconds"] * 1e3),
         "pairs_of_tasks": ("Pairs from the tasks", lambda r: r["details"]["num_pairs_of_tasks"]),
         "stored_rows": ("Rows left in the table", lambda r: r["details"]["stored_rows"])}
MIB = 2**20


def workers_of(run: dict) -> int:
    return run["resources"]["workers"]


def average(values: list[float]) -> float:
    return math.fsum(values) / len(values)


def summary(values: list[float]) -> dict:
    return {"average": average(values), "fastest": min(values), "slowest": max(values), "runs": len(values)}


def load(paths: list[Path]) -> list[dict]:
    runs = []
    for path in paths:
        for line in path.read_text().splitlines():
            run = json.loads(line)
            if run["verdict"] != "ok":
                raise SystemExit(f"{path}: {run['query']} is wrong or failed: {run['error']}")
            run["version"] = re.sub(r"-\d+$", "", run["session"])
            runs.append(run)
    return runs


def compute(runs: list[dict]) -> dict:
    out = {"times": defaultdict(dict), "ratios": defaultdict(dict), "sessions": {}, "parts": defaultdict(dict)}
    groups = defaultdict(list)
    for run in runs:
        if run["phase"] == "measured":
            groups[run["scenario"], run["version"], run["query"]].append(run)
    for (scenario, version, query), group in sorted(groups.items()):
        out["times"][scenario].setdefault(version, {})[query] = summary([r["seconds"] for r in group])
        if scenario == "hot" and "library" in group[0]["details"]:
            parts = {}
            for name, (_, read) in PARTS.items():
                values = [v for v in map(read, group) if v is not None]
                parts[name] = average(values) if values else None
            out["parts"][version][query] = parts
    for scenario, versions in out["times"].items():
        presto = versions.get("presto-v1", {})
        for version, queries in versions.items():
            common = {q: presto[q]["average"] / t["average"] for q, t in queries.items() if q in presto}
            if version != "presto-v1" and common:
                out["ratios"][scenario][version] = common | {
                    "geometric mean": math.exp(math.fsum(map(math.log, common.values())) / len(common))}
    sessions = defaultdict(list)
    for run in runs:
        sessions[run["session"]].append(run)
    for session, group in sessions.items():
        hot = [r for r in group if (r["scenario"], r["phase"]) == ("hot", "measured")]
        cold = [r for r in group if (r["scenario"], r["phase"]) == ("cold", "measured")]
        by_query = defaultdict(list)
        for r in hot:
            by_query[r["query"]].append(r["seconds"])
        counts = [r["worker_cgroups"] for r in group if r["worker_cgroups"]]
        check = group[0]["machine_check"]
        out["sessions"][session] = {
            "runs": len(group), "is_trial": group[0]["is_trial"],
            "sum_of_hot_averages": math.fsum(average(v) for v in by_query.values()) if hot else None,
            "raw_clock_per_hardware_clock": check and check["clock"]["raw_per_rtc"],
            "largest_worker_container_mib": max(c["largest_peak_since_start_bytes"] for c in counts) / MIB if counts else None,
            "times_at_memory_limit": sum(c["limit_hits"] for c in counts), "killed": sum(c["oom_kills"] for c in counts),
            "largest_disk_read_of_a_hot_run_mib": max((r["worker_cgroups"]["disk_read_bytes"] for r in hot if r["worker_cgroups"]),
                                                      default=0) / MIB,
            "largest_cached_share_before_a_cold_run": max((r["cached_share"] for r in cold), default=None),
            "busy_share_of_the_workers_other_threads": math.fsum(r["cpu_busy_seconds"]["other_threads_of_worker_cores"] for r in group)
            / math.fsum(r["seconds"] * workers_of(r) for r in group)}
    return json.loads(json.dumps(out))


def seconds(t: dict | None) -> str:
    return f"{t['average']:.3f} ({t['fastest']:.3f} to {t['slowest']:.3f}, {t['runs']})" if t else ""


def table(name: str, title: str, columns: list[str], rows: list[list[str]]) -> str:
    lines = [f"**{title}**\n", f"<!-- {name} -->", "| " + " | ".join(columns) + " |", "|" + " --- |" * len(columns)]
    return "\n".join(lines + ["| " + " | ".join(row) + " |" for row in rows]) + "\n"


def number(value, digits: int) -> str:
    return "" if value is None else f"{value:.{digits}f}"


def render(data: dict) -> str:
    out = []
    order = {v: i for i, v in enumerate(VERSIONS)}
    for scenario in ("hot", "cold"):
        versions = sorted(data["times"].get(scenario, {}), key=lambda v: (order.get(v, 99), v))
        if not versions:
            continue
        times = data["times"][scenario]
        queries = sorted({q for v in versions for q in times[v]})
        out.append(table(f"times {scenario}", f"End to end, {scenario}, seconds: average (fastest to slowest, runs)",
                         ["Query"] + [VERSIONS.get(v, v) for v in versions],
                         [[q] + [seconds(times[v].get(q)) for v in versions] for q in queries]))
        ratios = data["ratios"].get(scenario, {})
        versions = [v for v in versions if v in ratios]
        if versions:
            out.append(table(f"ratios {scenario}", f"How many times as fast as Presto, {scenario}. Below 1: slower."
                             " Geometric means only compare columns with the same queries",
                             ["Query"] + [VERSIONS.get(v, v) for v in versions],
                             [[q] + [number(ratios[v].get(q), 2) for v in versions] for q in [*queries, "geometric mean"]]))
    for version in sorted(data["parts"], key=lambda v: (order.get(v, 99), v)):
        parts = data["parts"][version]
        out.append(table(f"parts {version}", f"{VERSIONS.get(version, version)}: averages of the hot runs, times in ms",
                         ["Query"] + [title for title, _ in PARTS.values()],
                         [[q] + [number(parts[q][name], 0 if name in ("pairs_of_tasks", "stored_rows") else 1) for name in PARTS]
                          for q in sorted(parts)]))
    names = {"runs": ("Runs, all right", 0), "sum_of_hot_averages": ("Sum of the queries' hot averages, s", 3),
             "raw_clock_per_hardware_clock": ("Clock against hardware clock", 5),
             "largest_worker_container_mib": ("Fullest worker, MiB", 0), "times_at_memory_limit": ("Times at the limit", 0),
             "killed": ("Killed", 0), "largest_disk_read_of_a_hot_run_mib": ("Most read from disk in a hot run, MiB", 1),
             "largest_cached_share_before_a_cold_run": ("Most cached before a cold run", 4),
             "busy_share_of_the_workers_other_threads": ("Load on the workers' second threads", 3)}
    out.append(table("sessions", "Sessions", ["Session"] + [title for title, _ in names.values()],
                     [[s + (" (trial)" if values["is_trial"] else "")] + [number(values[k], d) for k, (_, d) in names.items()]
                      for s, values in sorted(data["sessions"].items())]))
    return "\n".join(out)


def main() -> None:
    if len(sys.argv) < 2 or sys.argv[1].startswith("-"):
        raise SystemExit(__doc__)
    directory = Path(sys.argv[1])
    if not directory.is_dir():
        print(render(compute(load([Path(p) for p in sys.argv[1:]]))))
        return
    data = compute(load(sorted(directory.glob("*.jsonl"))))
    text = render(data)
    file = directory / "state.json"
    states = json.loads(file.read_text()) if file.exists() else {}
    for name, state in states.items():
        if state["status"] != "ok":
            text = f"**Session {name} isn't in the tables:** {state['status']}, {state.get('reason', '')}\n\n" + text
    if any(s["is_trial"] for s in data["sessions"].values()):
        text = "**These are trials, not final numbers.**\n\n" + text
    (directory / "tables.json").write_text(json.dumps(data, indent=1) + "\n")
    (directory / "tables.md").write_text(text)
    print(text)


if __name__ == "__main__":
    main()
