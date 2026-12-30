"""Computes the results of all queries from the oracle's groups, and fills them into queries.json.

Usage: python3 truth.py <output directory of run.sh> <queries.json>

Writes <output>/full/<query>.jsonl: every row without the query's LIMIT, sorted by its values, NULL first. Refuses to
replace a different expected result, unless UPDATE=1.
"""
import json, os, sys
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "runner"))
from rows import digest, line_of, row_key

out, path = Path(sys.argv[1]), Path(sys.argv[2])
summary = json.loads((out / "summary.json").read_text())
doc = json.loads(path.read_text())
for name in ("events", "begin_ms", "end_ms"):
    if summary["summary"][name] != doc["dataset"][name]:
        raise SystemExit(f"{name}: {summary['summary'][name]} instead of {doc['dataset'][name]}")
if summary["summary"]["unparsable_lines"]:
    raise SystemExit("unparsable lines")
for q in summary["queries"]:
    print(f"{q['id']}: {q['rows']} events, {q['groups']} groups, {q['other_keys']} keys that aren't strings")


def groups(name):
    """(keys, events, sums) of each group. A sum is None if no value is there."""
    with (out / "groups" / f"{name}.jsonl").open() as f:
        for line in f:
            keys, rows, *sums = json.loads(line)
            yield keys, rows, [s for _, s in sums]


def matching(name):
    return next(q["rows"] for q in summary["queries"] if q["id"] == name)


def contexts_per_message():
    counts = defaultdict(int)
    for (ctx, msg), _, _ in groups("ctx-msg"):
        counts[msg] += ctx is not None
    return [[msg, n] for msg, n in counts.items()]


ids = [[k, n] for (k,), n, _ in groups("filter-id") if k is not None]
full = {
    "Q1": [[k, n] for (k,), n, _ in groups("msg-slow")],
    "Q2": [[sum(k is not None for (k,), _, _ in groups("msg"))]],
    "Q3": [[k, d] for (k,), _, (d,) in groups("ctx")],
    "Q4": [[*k, n] for k, n, _ in groups("ctx-msg")],
    "Q5": [[k, n] for (k,), n, _ in groups("msg")],
    "Q6": contexts_per_message(),
    "Q7": [[k, n, d, r] for (k,), n, (d, r) in groups("ns")],
    "Q8": ids,
    "Q9": [[len(ids)]],
}
with_id = sum(n for _, n in ids)
matched = {"Q1": matching("msg-slow"), "Q8": with_id, "Q9": with_id}
(out / "full").mkdir(exist_ok=True)
for q in doc["queries"]:
    rows = sorted(full[q["id"]], key=row_key)
    if not all(v is None or type(v) is str or type(v) is int and -2**63 <= v < 2**63 for row in rows for v in row):
        raise SystemExit(f"{q['id']}: a value outside of int64")
    with (out / "full" / f"{q['id']}.jsonl").open("w", encoding="utf-8") as f:
        f.writelines(map(line_of, rows))
    new = {"matched_events": matched.get(q["id"], doc["dataset"]["events"]), "num_rows_without_limit": len(rows),
           "sha256_without_limit": digest(rows)}
    if q["limit"]:
        # The only order in this benchmark: the count, descending, then the key.
        assert q["order_by"] == [{"output": 1, "descending": True}, {"output": 0, "descending": False}]
        assert all(row[0] is not None for row in rows)  # engines put NULL at different ends
        rows = sorted(rows, key=lambda row: (-row[1], row[0]))
        cut = rows[q["limit"] - 1:q["limit"] + 1]
        new["is_tie_at_limit"] = len(cut) == 2 and cut[0][1] == cut[1][1]
        rows = rows[:q["limit"]]
    new["rows"] = rows
    if q.get("expected", new) != new and os.environ.get("UPDATE") != "1":
        raise SystemExit(f"{q['id']}: queries.json has another expected result")
    q["expected"] = new
    print(f"{q['id']}: {new['matched_events']} events, {new['num_rows_without_limit']} rows, {len(rows)} after the limit,"
          f" sha256 {new['sha256_without_limit'][:16]}")
text = json.dumps({k: v for k, v in doc.items() if k != "queries"}, indent=2, ensure_ascii=False)[:-2]
text += ',\n  "queries": [\n'
for i, q in enumerate(doc["queries"]):
    fields = [f"      {json.dumps(k)}: {json.dumps(v, ensure_ascii=False)}" for k, v in q.items() if k != "expected"]
    expected = [f"        {json.dumps(k)}: {json.dumps(v)}" for k, v in q["expected"].items() if k != "rows"]
    rows = ",\n".join("          " + json.dumps(row, ensure_ascii=False) for row in q["expected"]["rows"])
    fields.append('      "expected": {\n' + ",\n".join(expected) + ',\n        "rows": [\n' + rows + "\n        ]\n      }")
    text += "    {\n" + ",\n".join(fields) + "\n    }" + (",\n" if i + 1 < len(doc["queries"]) else "\n")
text += "  ]\n}\n"
assert json.loads(text) == doc
temporary = path.with_suffix(".tmp")
temporary.write_text(text, encoding="utf-8")
os.replace(temporary, path)
