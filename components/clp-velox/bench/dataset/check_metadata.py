"""Checks the metadata of the archives. Usage: python3 -I check_metadata.py <checks dir> <archives dir> <queries.json>"""
import csv, json, os, sys

checks, archives_dir, queries = sys.argv[1:4]
dataset = json.load(open(queries))["dataset"]
read = lambda name: list(csv.reader(open(os.path.join(checks, name)), delimiter="\t", quoting=csv.QUOTE_NONE))
archives, columns, failed = read("archives.tsv"), read("columns.tsv"), []


def check(what, found, expected):
    print(f"{'ok  ' if found == expected else 'BAD '} {what}: {found}" + ("" if found == expected else f", expected {expected}"))
    if found != expected:
        failed.append(what)


ids = [a[0] for a in archives]
check("datasets of the archives", {a[1] for a in archives}, {dataset["name"]})
check("events", sum(int(a[6]) for a in archives), dataset["events"])
check("first timestamp", min(int(a[2]) for a in archives), dataset["begin_ms"])
check("last timestamp", max(int(a[3]) for a in archives), dataset["end_ms"])
check("archives on disk and not in the database, or the reverse", set(os.listdir(archives_dir)) ^ set(ids), set())
check("repeated archives", len(ids) - len(set(ids)), 0)
sizes = sum(os.path.getsize(os.path.join(archives_dir, i)) for i in ids)
check("bytes on disk", sizes, sum(int(a[5]) for a in archives))
# The types that ClpSchemaTree.java of the Presto connector maps to a Presto type; it throws for others.
supported = {0, 1, 2, 3, 4, 6, 7, 8, 12, 13, 14}
mine = [(c[1], int(c[2])) for c in columns if c[0] == dataset["name"]]
check("columns with a type that the Presto connector can't map", [c for c in mine if c[1] not in supported], [])
check("types of the timestamp key", [t for name, t in mine if name == dataset["timestamp_key"]], [14])
wanted = {a["column"] for q in json.load(open(queries))["queries"] for a in q["aggregates"] if a["column"]}
check("aggregated columns without an integer type", sorted(w for w in wanted if (w, 0) not in mine), [])
print(f"{len(archives)} archives, {sizes} bytes, {len(mine)} columns")
sys.exit(bool(failed))
