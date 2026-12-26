"""Checks that the KQL form of each query matches as many events as the oracle's form, with clp-s's own count.

Usage: python3 -I check_kql.py <clp-s> <archives dir> <queries.json> [processes]
"""
import concurrent.futures, json, os, subprocess, sys, time

clp_s, archives_dir, queries = sys.argv[1:4]
processes = int(sys.argv[4]) if len(sys.argv) > 4 else 4
archives = sorted(os.path.join(archives_dir, a) for a in os.listdir(archives_dir))


def count(archive, query):
    command = [clp_s, "s", archive, query["kql"], "--count"]
    if query["time_range_ms"]:
        command += ["--tge", str(query["time_range_ms"]["begin"]), "--tle", str(query["time_range_ms"]["end"])]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"{command}: exit code {done.returncode}: {done.stderr}")
    return sum(json.loads(line)["count"] for line in done.stdout.splitlines())


bad = 0
with concurrent.futures.ThreadPoolExecutor(processes) as pool:
    for query in json.load(open(queries))["queries"]:
        start = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        found = sum(pool.map(lambda archive: count(archive, query), archives))
        seconds = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - start
        same = found == query["expected"]["matched_events"]
        bad += not same
        print(f"{'ok ' if same else 'BAD'} {query['id']}: {found} events, expected {query['expected']['matched_events']}, {seconds:.1f} s", flush=True)
sys.exit(bool(bad))
