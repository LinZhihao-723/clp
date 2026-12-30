"""Rows with integers, text and NULL: their order, their comparison, and the file format of complete results."""

import hashlib
import json


def cell_key(value):
    """NULL first, then numbers, then text by code points, which is the order of its UTF-8 bytes."""
    if value is None:
        return (0, 0)
    return (1, value) if type(value) is int else (2, value)


def row_key(row: list):
    return [cell_key(v) for v in row]


def same(a, b) -> bool:
    return type(a) is type(b) and a == b


def shorten(row, limit: int = 300) -> str:
    text = json.dumps(row, ensure_ascii=False)
    return text if len(text) <= limit else text[:limit] + "..."


def difference(expected: list[list], rows: list[list], is_ordered: bool) -> str | None:
    """What is wrong with the first differing row, or None. Without an order of the query, both sides are sorted."""
    for row in rows:
        for v in row:
            if v is not None and type(v) not in (int, str):
                return f"a value of the type {type(v).__name__} in {shorten(row)}"
    if not is_ordered:
        expected, rows = sorted(expected, key=row_key), sorted(rows, key=row_key)
    for i, (e, r) in enumerate(zip(expected, rows)):
        if len(e) != len(r) or not all(map(same, e, r)):
            wrong = sum(len(a) != len(b) or not all(map(same, a, b)) for a, b in zip(expected, rows))
            return f"row {i}: {shorten(r)} instead of {shorten(e)}, {wrong} rows differ, {len(rows)} rows instead of {len(expected)}"
    if len(rows) != len(expected):
        return f"{len(rows)} rows instead of {len(expected)}"
    return None


def line_of(row: list) -> str:
    return json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n"


def digest(rows: list[list]) -> str:
    """SHA-256 over the lines of all rows. The caller sorts them with `row_key`."""
    out = hashlib.sha256()
    for row in rows:
        out.update(line_of(row).encode())
    return out.hexdigest()
