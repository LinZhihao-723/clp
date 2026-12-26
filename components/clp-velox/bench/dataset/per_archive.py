"""Exact results per archive.

python3 -I per_archive.py add <queries.json> <archive>                 oracle's result on stdin, prints one line
python3 -I per_archive.py check <queries.json> <per-archive.jsonl> [archives.tsv]
    Combines the lines and compares them with the expected results, and the events with the metadata.
"""
import csv, json, sys

command, queries = sys.argv[1], json.load(open(sys.argv[2]))["queries"]
if command == "add":
    out = json.load(sys.stdin)
    results = {r["id"]: r for r in out["queries"]}
    line = {"archive": sys.argv[3], "events": out["summary"]["events"],
            "begin_ms": out["summary"]["begin_ms"], "end_ms": out["summary"]["end_ms"], "queries": {}}
    for q in queries:
        r = results[q["id"]]
        line["queries"][q["id"]] = {"matched_events": r["rows"], "values": [
            r["rows"] if a["column"] is None else r["fields"][a["column"]][a["function"]] for a in q["aggregates"]]}
    print(json.dumps(line))
    sys.exit()

lines = [json.loads(line) for line in open(sys.argv[3])]
bad = 0
combine = {"count": sum, "sum": sum, "min": min, "max": max}
for q in queries:
    values = []
    for i, a in enumerate(q["aggregates"]):
        parts = [v for v in (line["queries"][q["id"]]["values"][i] for line in lines) if v is not None]
        values.append(combine[a["function"]](parts) if parts else None)
    found = {"matched_events": sum(line["queries"][q["id"]]["matched_events"] for line in lines), "values": values}
    used = sum(line["queries"][q["id"]]["matched_events"] > 0 for line in lines)
    same = found == q["expected"]
    bad += not same
    print(f"{'ok ' if same else 'BAD'} {q['id']} {q['name']}: {found}, matches in {used} of {len(lines)} archives")
if len(sys.argv) > 4:
    rows = {r[0]: r for r in csv.reader(open(sys.argv[4]), delimiter="\t")}
    different = [l["archive"] for l in lines if [l["events"], l["begin_ms"], l["end_ms"]] !=
                 [int(rows[l["archive"]][i]) for i in (6, 2, 3)]]
    bad += bool(different) or len(rows) != len(lines)
    print(f"events and time range of each archive as in the metadata: {'no, ' + str(different) if different else 'yes'}")
print(f"{len(lines)} archives, {sum(l['events'] for l in lines)} events, {bad} problems")
sys.exit(bool(bad))
