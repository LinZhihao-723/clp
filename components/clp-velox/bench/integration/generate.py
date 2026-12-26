#!/usr/bin/env python3
"""Generates small logs with floating point fields, and the exact results of queries over them.

  python3 -I generate.py <new directory> [seed]

Writes <i>.jsonl, one file per archive to be, and queries.json. The results come from the text of the logs, with exact
integers and fractions, and neither from CLP nor from Velox. `where` is the same filter for ndjson-oracle, which
cross_check.py uses as a second opinion.
"""
import fractions
import json
import math
import pathlib
import random
import sys

NUM_ARCHIVES = 20
NUM_EVENTS = 1500
FIRST_MS = 1_700_000_000_000
ARCHIVE_MS = 1_000_000
INT64_MAX = 2**63 - 1

# Values that only some archives have, to steer what the archives' partial results add up to.
SPECIAL = {
    "special.inf": {0: ["1e308", "1e308"], 1: ["-1e308", "-1e308"]},
    "special.fits": {2: [str(INT64_MAX - 1), "1"], 3: [str(-(2**63))], 9: ["5"]},
    "special.late": {4: ["-5"], 5: [str(INT64_MAX), "1"]},
    "special.total": {6: [str(INT64_MAX)], 8: ["1"]},
    "special.zero": {0: ["-0.0"], 1: ["0.0"]},
    "special.one": {7: ["41", "1"]},
    "special.cancel": {i: [["1e16", "1.0", "-1e16", "0.1"][i % 4]] for i in range(NUM_ARCHIVES)},
}


def events(archive: int, rng: random.Random):
    """Yields the lines of one archive. Numbers are written as text, since their form decides how clp-s stores them."""
    extra = [(name.split(".")[1], text) for name, archives in SPECIAL.items() for text in archives.get(archive, [])]
    for row in range(NUM_EVENTS):
        fields = [f'"t":{FIRST_MS + archive * ARCHIVE_MS + row}',
                  f'"level":"{rng.choice(["INFO", "INFO", "INFO", "WARN", "ERROR"])}"',
                  f'"msg":"user {rng.randrange(50)} logged {rng.choice(["in", "out"])} after {rng.random():.3f} s"']
        if rng.random() < 0.8:
            fields.append(f'"i":{rng.randint(-10**12, 10**12)}')
        if rng.random() < 0.7:
            fields.append(f'"f":{rng.choice([-1, 1]) * rng.uniform(1, 10) * 10.0 ** rng.randint(-30, 30)!r}')
        if rng.random() < 0.3:
            fields.append(f'"formatted":{rng.uniform(-10, 10):.2f}{rng.choice(["e3", "E+05", "e-07"])}')
        if rng.random() < 0.2:
            fields.append(f'"digits":{rng.randint(-999, 999)}.{rng.randrange(10**25):025d}')
        if rng.random() < 0.5:
            fields.append(f'"nested":{{"deep":{{"v":{rng.randint(0, 9999)}}},"with.dot":{row}}}')
        # One type per archive, and in every fifth archive both.
        is_float = rng.random() < 0.5 if archive % 5 == 0 else archive % 2 == 1
        fields.append(f'"mixed":{rng.randint(-50, 50)}' + (".25" if is_float else ""))
        fields.append(f'"text_or_null":{rng.choice(["null", chr(34) + "7" + chr(34)])}')
        if row % 100 == 50 and extra:
            name, text = extra.pop(0)
            fields.append(f'"special":{{"{name}":{text}}}')
        yield "{" + ",".join(fields) + "}"
    assert not extra


def lookup(event: dict, path: str):
    for key in path.replace("\\.", "\0").split("."):
        if not isinstance(event, dict) or key.replace("\0", ".") not in event:
            return None
        event = event[key.replace("\0", ".")]
    return event


def aggregate(spec: str, selected: list[list[dict]]) -> dict:
    """Returns the exact value of an aggregate over the selected events of each archive, or why there is none."""
    function, argument = spec[:-1].split("(")
    if argument == "*":
        return {"value": sum(map(len, selected))}
    path, _, kind = argument.rpartition(":")
    python_type = float if kind == "double" else int
    per_archive = [[value for value in (lookup(event, path) for event in archive) if type(value) is python_type]
                   for archive in selected]
    if kind == "timestamp":
        per_archive = [[value * 1_000_000 for value in archive] for archive in per_archive]
    values = [value for archive in per_archive for value in archive]
    if function == "count":
        return {"value": len(values)}
    if not values:
        return {"value": None}
    if function != "sum":
        # Spider orders -0.0 below 0.0.
        return {"value": (min if function == "min" else max)(values, key=lambda v: (v, math.copysign(1, v)))}
    if python_type is int:
        for archive in per_archive:
            total = 0
            for value in archive:
                total += value
                if not -(2**63) <= total <= INT64_MAX:
                    return {"error": "NUMERIC_OVERFLOW"}
        total = sum(values)
        return {"value": total} if -(2**63) <= total <= INT64_MAX else {"error": "is outside the range of a 64-bit integer"}
    sums = [sum(map(fractions.Fraction, archive)) for archive in per_archive]
    limit = fractions.Fraction(sys.float_info.max)
    infinities = {total > 0 for total in sums if abs(total) > limit}
    if infinities:
        return {"value": math.nan if len(infinities) == 2 else math.inf if True in infinities else -math.inf}
    tolerance = (len(values) - 1) * fractions.Fraction(1, 2**53) * sum(abs(fractions.Fraction(v)) for v in values)
    return {"value": float(sum(sums)), "tolerance": float(tolerance * fractions.Fraction(101, 100))}


def four(column: str) -> list[str]:
    return [f"{function}({column})" for function in ("count", "sum", "min", "max")]


def is_number(value) -> bool:
    return type(value) in (int, float)


def queries() -> list[dict]:
    """Each query: ID, aggregates, KQL, the filter in Python, the filter for ndjson-oracle, and other options."""
    def query(query_id, aggregates, kql="*", matches=lambda e: True, where=None, **options):
        return {"id": query_id, "aggregates": aggregates, "query": kql, "matches": matches, "where": where, **options}

    def positive(event):
        return is_number(event.get("i")) and event["i"] > 0

    everything = ["count(*)", "sum(i:bigint)", "min(i:bigint)", "max(i:bigint)", "sum(f:double)", "min(f:double)",
                  "max(f:double)", "max(t:timestamp)"]
    result = [
        query("integers", ["count(*)", *four("i:bigint")]),
        query("doubles", four("f:double")),
        query("formatted-doubles", four("formatted:double")),
        query("doubles-with-many-digits", four("digits:double")),
        query("nested", four("nested.deep.v:bigint") + four("nested.with\\.dot:bigint")),
        query("mixed-types", four("mixed:bigint") + four("mixed:double")),
        query("timestamps", ["count(t:timestamp)", "min(t:timestamp)", "max(t:timestamp)"]),
        query("one-archive-has-it", ["count(*)", *four("special.one:bigint")]),
        query("eight-over-everything", everything),
        query("level", everything, "level: ERROR", lambda e: e["level"] == "ERROR", "level = 'ERROR'"),
        query("level-other-case", everything, "level: error", lambda e: False, "level = 'error'"),
        query("level-ignore-case", everything, "level: error", lambda e: e["level"] == "ERROR", "level = 'ERROR'",
              ignore_case=True),
        query("wildcard", everything, 'msg: "user 1* logged in*"',
              lambda e: e["msg"].startswith("user 1") and " logged in" in e["msg"], "msg LIKE 'user 1% logged in%'"),
        query("integer-range", everything, "i > 0", positive, "i > 0"),
        query("double-range", everything, "f < -1.5", lambda e: is_number(e.get("f")) and e["f"] < -1.5, "f < -1.5"),
        # As in SQL, and as in a search with clp-s: NOT doesn't match the events without the column.
        query("not-of-a-comparison", everything, "level: WARN AND NOT i > 0",
              lambda e: e["level"] == "WARN" and "i" in e and not positive(e), "level = 'WARN' AND NOT i > 0"),
        query("not-of-the-column", everything, "level: WARN AND NOT i: *",
              lambda e: e["level"] == "WARN" and "i" not in e, "level = 'WARN' AND i IS NULL"),
        query("not-of-a-comparison-of-numbers", everything, "NOT i > 0", lambda e: "i" in e and not positive(e), "NOT i > 0"),
        query("not-of-a-column-of-numbers", everything, "NOT i: *", lambda e: "i" not in e, "i IS NULL"),
        query("filter-on-mixed-types", everything, "mixed > 10.5 OR (NOT mixed >= -20 AND f: *)",
              lambda e: is_number(e.get("mixed")) and (e["mixed"] > 10.5 or (e["mixed"] < -20 and "f" in e)),
              "mixed > 10.5 OR (mixed < -20 AND f IS NOT NULL)"),
        query("time-range-and-numbers", everything, "i > 0 AND (f < 0 OR mixed < 0)",
              lambda e: positive(e) and ((is_number(e.get("f")) and e["f"] < 0) or e.get("mixed", 0) < 0),
              "i > 0 AND (f < 0 OR mixed < 0)", begin_ts=FIRST_MS + 11 * ARCHIVE_MS + 1499),
        query("no-event-matches", everything, "i > 9000000000000", lambda e: False, "i > 9000000000000"),
        query("column-that-the-filter-excludes", ["count(*)", *four("special.one:bigint")], "special.zero: *",
              lambda e: "zero" in e.get("special", {}), "special.zero IS NOT NULL"),
        query("time-range", everything, begin_ts=FIRST_MS + 3 * ARCHIVE_MS + 700, end_ts=FIRST_MS + 6 * ARCHIVE_MS + 20),
        query("time-range-and-filter", everything, "level: INFO", lambda e: e["level"] == "INFO", "level = 'INFO'",
              begin_ts=FIRST_MS + 11 * ARCHIVE_MS + 1499),
        query("one-event", everything, begin_ts=FIRST_MS + 5 * ARCHIVE_MS + 3, end_ts=FIRST_MS + 5 * ARCHIVE_MS + 3),
        query("no-archive", everything, begin_ts=1, end_ts=2),
        query("sums-near-the-limits-that-fit", four("special.fits:bigint")),
        query("overflow-in-one-archive", ["sum(special.late:bigint)"]),
        query("overflow-of-the-total", ["sum(special.total:bigint)"]),
        query("overflow-only-of-one-aggregate", ["count(*)", "sum(special.total:bigint)", "max(special.total:bigint)"]),
        query("infinity-and-negative-infinity", four("special.inf:double")),
        query("infinity", ["sum(special.inf:double)"], end_ts=FIRST_MS + NUM_EVENTS),
        query("signed-zeros", ["min(special.zero:double)", "max(special.zero:double)"]),
        query("sum-that-depends-on-the-order", four("special.cancel:double")),
    ]
    assert len({q["id"] for q in result}) == len(result)
    return result


def main() -> None:
    directory = pathlib.Path(sys.argv[1])
    directory.mkdir(parents=True)
    rng = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 20261225)
    logs = []
    for archive in range(NUM_ARCHIVES):
        lines = list(events(archive, rng))
        (directory / f"{archive:02}.jsonl").write_text("\n".join(lines) + "\n")
        logs.append([json.loads(line) for line in lines])

    document = []
    for query in queries():
        matches = query.pop("matches")
        begin, end = query.get("begin_ts", 0), query.get("end_ts", math.inf)
        selected = [[event for event in log if begin <= event["t"] <= end and matches(event)] for log in logs]
        # Velox doesn't filter strings.
        if "level" in query["query"] or "msg" in query["query"]:
            query["row_filter"] = "clp-s"
        query["num_archives"] = sum(log[0]["t"] <= end and log[-1]["t"] >= begin for log in logs)
        query["expected"] = [aggregate(spec, selected) for spec in query["aggregates"]]
        document.append(query)
    (directory / "queries.json").write_text(json.dumps(document, indent=1) + "\n")
    print(f"{NUM_ARCHIVES} files with {NUM_EVENTS} events each, {len(document)} queries in {directory}")


if __name__ == "__main__":
    main()
