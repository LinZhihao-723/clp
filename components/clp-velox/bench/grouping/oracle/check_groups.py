"""Checks the groups of ndjson-oracle with a second, independent implementation: Python's json module and dictionaries.

Usage: python3 -I check_groups.py <groups.jsonl> <directory of --groups> <ndjson file>...

Also run without files of its own: `check_groups.py --hard-cases <ndjson-oracle>` runs the oracle on a few made-up
events with NULL, "", numbers and objects as keys, and compares the result with groups written by hand.
"""
import json, re, subprocess, sys, tempfile
from collections import defaultdict
from pathlib import Path

HARD = r"""
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"x","b":"y","n":1}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"x","b":"y","n":-3}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"x","b":"y"}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"xy","b":"","n":5}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"","b":"xy","n":"7"}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":null,"b":"xy","n":null}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"b":"xy","n":2}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":7,"b":"xy","n":2}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":{"c":"x"},"b":"xy","n":0}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"\u0000\u00e9\"\n","b":"\ud83d\ude00","n":9223372036854775807}
{"t":{"$date":"2023-03-21T23:34:54.576-04:00"},"a":"\u0000\u00e9\"\n","b":"\ud83d\ude00","n":9223372036854775807}
""".strip() + "\n"
HARD_EXPECTED = [
    [[None, "xy"], 4, [3, 4]],
    [["", "xy"], 1, [0, None]],
    [["\0é\"\n", "\U0001f600"], 2, [2, "18446744073709551614"]],
    [["x", "y"], 3, [2, -2]],
    [["xy", ""], 1, [1, 5]],
]


def field(event, path):
    for name in path.split("."):
        if not isinstance(event, dict):
            return None
        event = event.get(name)
    return event


def hard_cases(oracle):
    with tempfile.TemporaryDirectory() as d:
        queries = Path(d) / "q.jsonl"
        queries.write_text(json.dumps({"id": "h", "where": None, "group": ["a", "b"], "fields": ["n"]}) + "\n")
        out = subprocess.run([oracle, "--raw", "--threads", "2", "--queries", queries, "--groups", d], input=HARD.encode(),
                             stdout=subprocess.PIPE, check=True).stdout
        groups = [json.loads(line) for line in (Path(d) / "h.jsonl").read_text().splitlines()]
    result = json.loads(out)["queries"][0]
    if groups != HARD_EXPECTED or result["other_keys"] != 2 or result["groups"] != 5:
        raise SystemExit(f"hard cases differ: {groups} {result}")
    print("hard cases as written by hand")


def main():
    if sys.argv[1] == "--hard-cases":
        return hard_cases(sys.argv[2])
    queries = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
    ours = [defaultdict(lambda q=q: [0, [[0, 0] for _ in q["fields"]]]) for q in queries]
    events = 0
    for name in sys.argv[3:]:
        for line in open(name, encoding="utf-8", newline="\n"):
            event = json.loads(line)
            events += 1
            for query, groups in zip(queries, ours):
                if query["where"]:
                    name_, limit = re.fullmatch(r"(\S+) > (\d+)", query["where"]).groups()
                    value = field(event, name_)
                    if type(value) is not int or value <= int(limit):
                        continue
                keys = [field(event, k) for k in query["group"]]
                group = groups[tuple(k if isinstance(k, str) else None for k in keys)]
                group[0] += 1
                for total, f in zip(group[1], query["fields"]):
                    value = field(event, f)
                    if type(value) is int:
                        total[0] += 1
                        total[1] += value
    differences = 0
    for query, groups in zip(queries, ours):
        theirs = {}
        for line in open(Path(sys.argv[2]) / f"{query['id']}.jsonl"):
            keys, rows, *sums = json.loads(line)
            assert tuple(keys) not in theirs
            theirs[tuple(keys)] = [rows, [[n, int(s or 0)] for n, s in sums]]
        wrong = [k for k in groups.keys() | theirs.keys() if groups.get(k) != theirs.get(k)]
        differences += len(wrong)
        print(f"{query['id']}: {len(theirs)} groups, {len(wrong)} differ {wrong[:3]}")
    print(f"{events} events, {differences} differences")
    sys.exit(differences != 0)


main()
