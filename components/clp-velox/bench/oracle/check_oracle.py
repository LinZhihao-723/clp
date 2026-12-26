"""Checks the results of ndjson-oracle with a second, independent implementation.

Python's json module parses the events and SQLite evaluates the filters and the aggregates. It is
slow, so it is meant for a sample.

Usage: python3 -I check_oracle.py [--queries FILE --results FILE] [--profile FILE] <ndjson file>...

--queries  the queries file that ndjson-oracle read
--results  what ndjson-oracle printed for the same input
--profile  the profile that ndjson-oracle wrote for the same input
"""
import argparse, collections, datetime, json, re, sqlite3, sys

KEYWORDS = {"AND", "OR", "NOT", "LIKE", "IS", "NULL"}
TOKEN = re.compile(r"\s*('[^']*'|[()]|[<>=!]+|[^\s()'<>=!]+)")


def leaves(value, path=""):
    if isinstance(value, dict):
        for key, child in value.items():
            key = key.replace("\\", "\\\\").replace(".", "\\.")
            yield from leaves(child, f"{path}.{key}" if path else key)
    elif isinstance(value, list):
        for child in value:
            yield from leaves(child, path + "[]")
    else:
        yield path, value


def epoch_ms(text):
    moment = datetime.datetime.fromisoformat(text)
    return (moment - datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)) // datetime.timedelta(milliseconds=1)


def quote_columns(where, columns):
    """Turns the oracle's filter into SQL by quoting the field names."""
    out = []
    for token in TOKEN.findall(where):
        is_name = token[0].isalpha() or token[0] == "@"
        if is_name and token not in KEYWORDS:
            columns.add(token)
            token = f'"{token}"'
        out.append(token)
    return " ".join(out)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--queries")
    parser.add_argument("--results")
    parser.add_argument("--profile")
    parser.add_argument("files", nargs="+")
    args = parser.parse_args()

    columns, queries = {"@t.$date"}, []
    if args.queries:
        for line in open(args.queries):
            if line.strip():
                query = json.loads(line)
                query["sql"] = quote_columns(query["where"], columns) if query.get("where") else "1"
                columns.update(query["fields"])
                queries.append(query)
    columns = sorted(columns)
    db = sqlite3.connect(":memory:")
    db.execute("PRAGMA case_sensitive_like = ON")
    db.execute("CREATE TABLE events (" + ", ".join(f'"{c}"' for c in columns) + ")")
    insert = f"INSERT INTO events VALUES ({', '.join('?' * len(columns))})"

    numbers = {}
    events = 0
    for name in args.files:
        rows = []
        for line in open(name, encoding="utf-8", newline="\n"):
            event = json.loads(line)
            events += 1
            flat = {}
            for path, value in leaves(event):
                flat[path] = value
                if type(value) in (int, float):
                    s = numbers.get((path, type(value).__name__))
                    if s is None:
                        numbers[path, type(value).__name__] = [1, value, value, value]
                    else:
                        s[0] += 1
                        s[1] += value
                        s[2] = min(s[2], value)
                        s[3] = max(s[3], value)
            row = []
            for c in columns:
                if c[0] == "@":
                    row.append(epoch_ms(flat[c[1:]]))
                else:
                    row.append(flat.get(c))
            rows.append(row)
            if len(rows) == 10000:
                db.executemany(insert, rows)
                rows = []
        db.executemany(insert, rows)

    problems = []
    def expect(what, ours, theirs):
        if ours != theirs:
            problems.append(f"{what}: check {ours}, oracle {theirs}")

    checked = 0
    if args.results:
        results = json.load(open(args.results))
        expect("events", events, results["summary"]["events"])
        for query, result in zip(queries, results["queries"], strict=True):
            for field in query["fields"]:
                # Only integers are aggregated, as in a BIGINT column. The others are counted apart.
                c = f"CASE TYPEOF(\"{field}\") WHEN 'integer' THEN \"{field}\" END"
                others = db.execute(f"SELECT COUNT(\"{field}\") - COUNT({c}) FROM events WHERE {query['sql']}").fetchone()[0]
                # Two halves, because SQLite's SUM fails outside of int64.
                n, high, low, least, most = db.execute(
                    f"SELECT COUNT({c}), SUM({c} >> 31), SUM({c} & 2147483647), MIN({c}), MAX({c})"
                    f" FROM events WHERE {query['sql']}").fetchone()
                total = None if n == 0 else high * 2**31 + low
                theirs = result["fields"][field]
                expect(f"{query['id']} {field}", [n, total, least, most],
                       [theirs["count"]] + [None if theirs[k] is None else int(theirs[k]) for k in ("sum", "min", "max")])
                expect(f"{query['id']} {field}, other types", others, theirs.get("non_numeric", 0) + theirs.get("float", {"count": 0})["count"])
                checked += 5
            rows = db.execute(f"SELECT COUNT(*) FROM events WHERE {query['sql']}").fetchone()[0]
            expect(f"{query['id']} rows", rows, result["rows"])
            checked += 1
    if args.profile:
        theirs = {}
        for path, p in json.load(open(args.profile))["paths"].items():
            n = p.get("numbers")
            if n and n["count"]:
                theirs[path, "int"] = [n["count"], int(n["sum"]), int(n["min"]), int(n["max"])]
            if n and "float" in n:
                f = n["float"]
                theirs[path, "float"] = [f["count"], f["sum"], f["min"], f["max"]]
        for key in sorted(numbers.keys() | theirs.keys()):
            expect(f"{key}", numbers.get(key), theirs.get(key))
            checked += 4
    if not args.results and not args.profile:
        for (path, kind), (n, total, least, most) in sorted(numbers.items(), key=lambda x: -x[1][0]):
            print(f"{path}\t{kind}\t{n / events:.6f}\t{n}\t{total}\t{least}\t{most}")
    print(f"{events} events, {checked} numbers checked, {len(problems)} differences")
    print("\n".join(problems))
    sys.exit(1 if problems else 0)


main()
