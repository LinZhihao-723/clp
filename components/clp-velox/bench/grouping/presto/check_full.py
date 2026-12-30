#!/usr/bin/env python3
"""Compares complete results, without the queries' LIMIT, with the truth: every row and every value.

Usage: check_full.py <directory full/ of oracle/run.sh> <file.jsonl.gz, lines of ["<query>:<form>", value, ...]>
"""
import gzip
import json
import sys
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "runner"))
from rows import difference, digest, row_key  # noqa: E402

rows = defaultdict(list)
with gzip.open(sys.argv[2], "rt") as f:
    for line in f:
        query, *row = json.loads(line)
        rows[query].append(row)
bad = 0
for query, ours in sorted(rows.items()):
    truth = [json.loads(line) for line in (Path(sys.argv[1]) / f"{query.split(':')[0]}.jsonl").read_text(encoding="utf-8").splitlines()]
    wrong = difference(truth, ours, False)
    bad += wrong is not None
    print(f"{query}: {len(ours)} rows, {wrong or 'all as in the truth'}, sha256 {digest(sorted(ours, key=row_key))[:16]}")
sys.exit(bad != 0)
