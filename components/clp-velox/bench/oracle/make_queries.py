"""Connects bench/queries.json with the oracle.

python3 -I make_queries.py oracle-input <queries.json>                 prints the oracle's queries file
python3 -I make_queries.py fill <queries.json> <oracle result.json>    writes the expected results into queries.json

`fill` refuses to replace a different expected result. Set UPDATE=1 after changing a query.
"""
import json, os, sys


def columns(query):
    return sorted({a["column"] for a in query["aggregates"] if a["column"]})


def expected(query, result):
    """One value per aggregate, in the order of the query. NULL is null."""
    values = []
    for a in query["aggregates"]:
        if a["column"] is None:
            values.append(result["rows"])
        else:
            values.append(result["fields"][a["column"]][a["function"]])
    if not all(v is None or type(v) is int for v in values):
        raise SystemExit(f"{query['id']}: a value outside of int64: {values}")
    return {"matched_events": result["rows"], "values": values}


command, path = sys.argv[1:3]
doc = json.load(open(path))
if command == "oracle-input":
    for q in doc["queries"]:
        print(json.dumps({"id": q["id"], "where": q["oracle_where"], "fields": columns(q)}))
elif command == "fill":
    out = json.load(open(sys.argv[3]))
    summary = out["summary"]
    d = doc["dataset"]
    for ours, theirs in (("events", "events"), ("begin_ms", "begin_ms"), ("end_ms", "end_ms")):
        if d[ours] != summary[theirs]:
            raise SystemExit(f"{ours}: queries.json has {d[ours]}, the oracle {summary[theirs]}")
    results = {r["id"]: r for r in out["queries"]}
    for q in doc["queries"]:
        if results[q["id"]]["where"] != q["oracle_where"]:
            raise SystemExit(f"{q['id']}: the oracle ran another filter")
        new = expected(q, results[q["id"]])
        if q.get("expected", new) != new and os.environ.get("UPDATE") != "1":
            raise SystemExit(f"{q['id']}: queries.json expects {q['expected']}, the oracle found {new}")
        q["expected"] = new
    lines = json.dumps(doc, indent=2, ensure_ascii=False) + "\n"
    with open(path + ".tmp", "w") as f:
        f.write(lines)
    os.replace(path + ".tmp", path)
else:
    raise SystemExit(__doc__)
