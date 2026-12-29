#!/usr/bin/env python3
"""Generates random queries over the logs of generate.py, and more logs with values at the limits of the types.

  python3 -I random_queries.py <new directory> [number of queries] [seed]

Writes logs/extra-<i>.jsonl and queries.json, in the format of bench/queries.json but without expected values: the queries
are for comparing engines with each other. Some can't be answered, and then all engines must refuse them.
"""
import json
import pathlib
import random
import sys

FIRST_MS = 1_700_000_000_000
INT64_MAX = 2**63 - 1
COLUMNS = {
    "i": "bigint", "f": "double", "formatted": "double", "digits": "double", "nested.deep.v": "bigint",
    "nested.with\\.dot": "bigint", "mixed": "bigint double", "special.inf": "double", "special.fits": "bigint",
    "special.late": "bigint", "special.total": "bigint", "special.zero": "double", "special.one": "bigint",
    "special.cancel": "double", "t": "timestamp", "b": "bigint", "limit": "bigint", "limit_f": "double", "zero": "double",
    "rare": "bigint double", "missing": "bigint double", "text": "bigint", "row": "bigint"}
FILTERED = [c for c in COLUMNS if c not in ("text", "b")]
LIMITS = [INT64_MAX, INT64_MAX - 1, -(2**63), -(2**63) + 1, 2**53, 2**53 + 1, 2**53 - 1, -(2**53) - 1, 0, 1, -1]
LIMITS_F = ["1.7976931348623157e308", "-1.7976931348623157e308", "5e-324", "-5e-324", "0.0", "-0.0", "9007199254740993.0",
            "9.223372036854775807e18", "0.1", "-0.5", "2.5"]


def extra_logs(directory: pathlib.Path, rng: random.Random) -> None:
    """Tables longer than a batch, booleans, columns with several types, and the largest and smallest numbers."""
    for archive, num_rows in enumerate((1, 40, 8191, 8192, 8193, 20_000, 70_000, 3000)):
        with (directory / f"extra-{archive}.jsonl").open("w") as out:
            for row in range(num_rows):
                fields = [f'"t":{FIRST_MS + archive * 7_000_000 + row}', f'"row":{row}',
                          f'"b":{rng.choice(["true", "false"])}', f'"i":{rng.randint(-1000, 1000)}',
                          f'"zero":{rng.choice(["0.0", "-0.0"])}']
                if archive % 2:
                    fields.append(f'"f":{rng.choice([-1, 1]) * rng.uniform(0, 100)!r}')
                if archive in (1, 7):
                    fields += [f'"limit":{rng.choice(LIMITS)}', f'"limit_f":{rng.choice(LIMITS_F)}',
                               f'"text":{rng.choice([chr(34) + "7" + chr(34), "7", "null", "[1]"])}',
                               f'"mixed":{rng.choice(["1", "1.5", "-2", "-0.0", "true", chr(34) + "x" + chr(34)])}']
                elif row % 4096 == 4095:
                    fields.append(f'"rare":{rng.choice(["1", "2.5"])}')
                out.write("{" + ",".join(fields) + "}\n")


def literal(rng: random.Random, column: str) -> str:
    if rng.random() < 0.15:
        return rng.choice([str(v) for v in LIMITS] + LIMITS_F + ["1e30", "-1e30", "9223372036854775808", "3.0"])
    if column == "t":
        return str(FIRST_MS + rng.randint(-1, 20) * 1_000_000 + rng.randint(-2, 1501))
    if column == "i":
        return str(rng.choice([rng.randint(-10**12, 10**12), rng.randint(-1000, 1000), rng.uniform(-900, 900)]))
    if column == "f":
        return repr(rng.choice([-1, 1]) * rng.uniform(1, 10) * 10.0 ** rng.randint(-30, 30))
    if column in ("nested.deep.v", "nested.with\\.dot", "row"):
        return str(rng.randint(-10, 10000))
    return str(rng.choice([rng.randint(-60, 60), round(rng.uniform(-60, 60), 2), 0, "0.0", "-0.0"]))


def condition(rng: random.Random, depth: int) -> str:
    kind = rng.random()
    if depth and kind < 0.55:
        operator = rng.choice([" AND ", " OR "])
        return "(" + operator.join(condition(rng, depth - 1) for _ in range(rng.randint(2, 3))) + ")"
    if depth and kind < 0.7:
        return "NOT " + condition(rng, depth - 1)
    if kind < 0.76:
        return f"b: {rng.choice(['true', 'false'])}"
    if kind < 0.775:
        return rng.choice(['level: "ERROR"', "text: 7", "*: 7", "b > 0", "level < 5"])
    column = rng.choice(FILTERED)
    if kind < 0.84:
        return f"{column}: *"
    operator = rng.choice([":", ">", ">=", "<", "<="])
    return f"{column}{operator if operator == ':' else ' ' + operator} {literal(rng, column)}"


def main() -> None:
    directory = pathlib.Path(sys.argv[1])
    num_queries = int(sys.argv[2]) if len(sys.argv) > 2 else 800
    rng = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
    (directory / "logs").mkdir(parents=True)
    extra_logs(directory / "logs", rng)
    queries = []
    for number in range(num_queries):
        aggregates = []
        for _ in range(rng.choice([1, 1, 2, 3, 4, 8])):
            column = rng.choice(list(COLUMNS))
            column_type = rng.choice(COLUMNS[column].split())
            function = rng.choice(["count", "min", "max"] + ["sum"] * (column_type != "timestamp"))
            aggregates.append({"function": "count", "column": None, "column_type": None} if rng.random() < 0.15 else
                              {"function": function, "column": column, "column_type": column_type.upper()})
        unique = [a for i, a in enumerate(aggregates) if a not in aggregates[:i]]
        begin, end = sorted(FIRST_MS + rng.randint(-1, 50) * 1_000_000 + rng.randint(0, 1500) for _ in range(2))
        time_range = None if rng.random() < 0.7 else {
            "begin": rng.choice([None, begin]), "end": rng.choice([None, end])}
        queries.append({"id": f"R{number}", "kql": "*" if rng.random() < 0.1 else condition(rng, rng.randint(0, 3)),
                        "time_range_ms": time_range, "aggregates": unique})
    (directory / "queries.json").write_text(json.dumps({"queries": queries}, indent=1) + "\n")
    print(f"{num_queries} queries in {directory}")


if __name__ == "__main__":
    main()
