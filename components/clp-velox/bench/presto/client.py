#!/usr/bin/env python3
"""Sends SQL to a Presto coordinator over HTTP and returns exact values and times. Needs only Python's own library.

Usage: client.py [--url URL] <SQL or the ID of a query in queries.json>
"""

import argparse
import http.client
import json
import os
import time
from dataclasses import dataclass, field
from decimal import Decimal
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
QUERIES = HERE.parent / "queries.json"
OVERRIDES = HERE / "sql-overrides.json"
DEFAULT_URL = f"http://127.0.0.1:{os.environ.get('PRESTO_PORT', '58600')}"


class PrestoError(Exception):
    """The engine reported an error, or its answer isn't complete."""


@dataclass
class Result:
    query_id: str
    columns: list[tuple[str, str]]
    rows: list[list[Any]]
    seconds: float
    stats: dict = field(repr=False)

    @property
    def engine_seconds(self) -> float:
        return self.stats["elapsedTimeMillis"] / 1000


class Client:
    def __init__(self, url: str = DEFAULT_URL, timeout: float = 300) -> None:
        self.url = url
        self.timeout = timeout
        # One connection for all requests, as Presto's own clients do it.
        self._connection: http.client.HTTPConnection | None = None
        self._last_used = 0.0

    def run(self, sql: str, session: dict[str, str] | None = None) -> Result:
        """Runs one statement. The time is from just before it is submitted until all rows are read. No retries.

        There is no pause between two requests: Presto itself holds each one until it has something new, up to 1 s.
        """
        headers = {
            "X-Presto-User": "bench",
            "X-Presto-Source": "clp-bench",
            "X-Presto-Catalog": "clp",
            "X-Presto-Schema": "default",
            "X-Presto-Time-Zone": "UTC",
        }
        if session:
            headers["X-Presto-Session"] = ",".join(f"{k}={v}" for k, v in session.items())
        columns: list[tuple[str, str]] = []
        rows: list[list[Any]] = []
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        page = self._json("POST", self.url + "/v1/statement", headers, sql.encode())
        while True:
            if "error" in page:
                e = page["error"]
                raise PrestoError(f"{page['id']}: {e.get('errorName')}: {e.get('message')}")
            columns = [(c["name"], c["type"]) for c in page["columns"]] if page.get("columns") else columns
            rows += page.get("data") or []
            if "nextUri" not in page:
                break
            if time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin > self.timeout:
                self._open("DELETE", page["nextUri"], headers)
                raise PrestoError(f"{page['id']}: no result after {self.timeout} s")
            page = self._json("GET", page["nextUri"], headers)
        seconds = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin
        if page["stats"]["state"] != "FINISHED":
            raise PrestoError(f"{page['id']}: ended as {page['stats']['state']}")
        return Result(page["id"], columns, rows, seconds, page["stats"])

    def info(self, query_id: str) -> dict:
        """Everything that the coordinator knows about a finished query."""
        return self._json("GET", f"{self.url}/v1/query/{query_id}", {"X-Presto-User": "bench"})

    def active_workers(self) -> int:
        return self._json("GET", self.url + "/v1/cluster", {})["activeWorkers"]

    def _json(self, method: str, url: str, headers: dict[str, str], body: bytes | None = None) -> dict:
        # Integers stay integers in Python's JSON, whatever their size. Decimal keeps other numbers as they were sent.
        return json.loads(self._open(method, url, headers, body), parse_float=Decimal)

    def _open(self, method: str, url: str, headers: dict[str, str], body: bytes | None = None) -> bytes:
        parts = urlsplit(url)
        now = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        # The coordinator closes connections that are idle for long.
        if self._connection and now - self._last_used > 30:
            self.close()
        try:
            if not self._connection:
                self._connection = http.client.HTTPConnection(parts.hostname, parts.port, timeout=self.timeout)
            self._connection.request(method, parts.path + (f"?{parts.query}" if parts.query else ""), body, headers)
            response = self._connection.getresponse()
            content = response.read()
        except (OSError, http.client.HTTPException) as e:
            self.close()
            raise PrestoError(f"{url}: {e!r}") from e
        self._last_used = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        if response.status >= 400:
            raise PrestoError(f"HTTP {response.status} from {url}: {content[:500]!r}")
        return content

    def close(self) -> None:
        if self._connection:
            self._connection.close()
            self._connection = None


def load_queries() -> list[dict]:
    return json.loads(QUERIES.read_text())["queries"]


def load_overrides() -> dict[str, dict]:
    return json.loads(OVERRIDES.read_text())["overrides"] if OVERRIDES.exists() else {}


def sql_of(query: dict, overrides: dict[str, dict]) -> str:
    return overrides.get(query["id"], query)["presto_sql"]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default=DEFAULT_URL)
    parser.add_argument("sql")
    args = parser.parse_args()
    by_id = {q["id"]: q for q in load_queries()}
    sql = sql_of(by_id[args.sql], load_overrides()) if args.sql in by_id else args.sql
    result = Client(args.url).run(sql)
    print(json.dumps([c[0] + " " + c[1] for c in result.columns]))
    for row in result.rows:
        print(json.dumps(row, default=str))
    print(f"{result.seconds:.3f} s, {result.engine_seconds:.3f} s by Presto's clock, query {result.query_id}")


if __name__ == "__main__":
    main()
