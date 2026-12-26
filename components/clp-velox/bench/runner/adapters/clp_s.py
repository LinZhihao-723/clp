"""The comparisons C1 to C4 of bench/README.md: one `clp-s` process per archive, as many at a time as there are workers.

Each worker's processes are pinned to its CPU. Needs CLP_S, the clp-s binary, ARCHIVES, DATASET, and the built oracle.
"""

import hashlib
import json
import os
import queue
import shutil
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from adapters.base import BENCH, Adapter, Answer, EngineError, Resources

ORACLE = BENCH / "oracle/target/release/ndjson-oracle"


class ClpSAdapter(Adapter):
    name = "clp-s"
    tested = True
    variants = ["count", "extremum", "projection", "decompress"]  # C1 to C4

    def start(self, resources: Resources, state: Path) -> None:
        self.resources, self.state = resources, state
        self.clp_s = os.environ["CLP_S"]
        (state / "decompressed").mkdir()
        archives = Path(os.environ["ARCHIVES"])
        subprocess.run(["sha256sum", "--check", "--quiet", "SHA256SUMS"], cwd=archives, check=True)
        self.archives = sorted((archives / "archives" / os.environ["DATASET"]).iterdir())
        if not ORACLE.exists():
            raise EngineError(f"{ORACLE} isn't built, see bench/oracle/run.sh")

    def describe(self) -> dict:
        return {"revisions": {}, "images": {},
                "binaries_sha256": {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in (Path(self.clp_s), ORACLE)},
                "settings": {"processes": len(self.resources.worker_cpus), "oracle_threads": 1}}

    def check_workers(self) -> int:
        return len(self.resources.worker_cpus)

    def cached_files(self) -> list[Path]:
        return [p for a in self.archives for p in ([a] if a.is_file() else a.rglob("*")) if p.is_file()]

    def clear_internal_caches(self) -> None:
        pass  # Each archive has a process of its own.

    def processes(self) -> dict[str, list]:
        return {"workers": [], "control": []}

    def supports(self, query, variant: str) -> bool:
        return query.form == {"count": "count", "extremum": "extremum"}.get(variant, "full")

    def run(self, query, variant: str, timeout: float) -> Answer:
        cpus: queue.SimpleQueue = queue.SimpleQueue()
        for cpu in self.resources.worker_cpus:
            cpus.put(cpu)
        oracle_queries = self.state / "oracle-queries.jsonl"
        if variant in ("projection", "decompress"):
            columns = sorted({a["column"] for a in query.aggregates if a["column"]})
            # clp-s has already filtered the projected events.
            where = None if variant == "projection" else self._oracle_where(query)
            oracle_queries.write_text(json.dumps({"id": query.id, "where": where, "fields": columns}) + "\n")

        def one(archive: Path) -> list:
            cpu = cpus.get()
            try:
                return getattr(self, "_" + variant)(["taskset", "-c", str(cpu)], archive, query, oracle_queries, timeout)
            finally:
                cpus.put(cpu)

        with ThreadPoolExecutor(len(self.resources.worker_cpus)) as pool:
            partials = list(pool.map(one, self.archives))
        values = []
        for aggregate, column in zip(query.aggregates, zip(*partials)):
            present = [v for v in column if v is not None]
            combine = {"count": sum, "sum": sum, "min": min, "max": max}[aggregate["function"]]
            values.append(combine(present) if present else None)
        return Answer(values, details={"num_archives": len(self.archives)})

    def _search(self, archive: Path, query) -> list[str]:
        command = [self.clp_s, "s", str(archive), query.kql]
        if query.time_range_ms:
            command += ["--tge", str(query.time_range_ms["begin"]), "--tle", str(query.time_range_ms["end"])]
        return command

    @staticmethod
    def _output(command: list[str], timeout: float) -> str:
        done = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
        if done.returncode:
            raise EngineError(f"{command}: exit code {done.returncode}: {done.stderr[-1000:]}")
        return done.stdout

    def _count(self, pin, archive, query, _, timeout) -> list:
        lines = self._output([*pin, *self._search(archive, query), "--count"], timeout).splitlines()
        return [sum(json.loads(line)["count"] for line in lines)]

    def _extremum(self, pin, archive, query, _, timeout) -> list:
        function, column = query.aggregates[0]["function"], query.aggregates[0]["column"]
        lines = self._output([*pin, *self._search(archive, query), f"--{function}", column], timeout).splitlines()
        values = [json.loads(line)[function] for line in lines]
        return [(max if function == "max" else min)(values) if values else None]

    def _projection(self, pin, archive, query, oracle_queries, timeout) -> list:
        columns = sorted({a["column"] for a in query.aggregates if a["column"]}) or ["id"]
        search = subprocess.Popen([*pin, *self._search(archive, query), "--projection", *columns],
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            return self._oracle(pin, search.stdout, oracle_queries, query, timeout)
        finally:
            search.stdout.close()
            if search.wait(timeout=timeout):
                raise EngineError(f"clp-s failed on {archive}: {search.stderr.read()[-1000:]!r}")

    def _decompress(self, pin, archive, query, oracle_queries, timeout) -> list:
        out = self.state / "decompressed" / archive.name
        try:
            self._output([*pin, self.clp_s, "x", str(archive), str(out)], timeout)
            files = sorted(p for p in out.rglob("*") if p.is_file())
            if len(files) != 1:
                raise EngineError(f"{archive} gave {len(files)} files")
            with files[0].open("rb") as text:
                return self._oracle(pin, text, oracle_queries, query, timeout)
        finally:
            shutil.rmtree(out, ignore_errors=True)

    def _oracle(self, pin, text, oracle_queries: Path, query, timeout: float) -> list:
        done = subprocess.run([*pin, str(ORACLE), "--raw", "--threads", "1", "--queries", str(oracle_queries)],
                              stdin=text, capture_output=True, text=True, timeout=timeout)
        if done.returncode:
            raise EngineError(f"the oracle failed: {done.stderr[-1000:]}")
        result = json.loads(done.stdout)["queries"][0]
        return [result["fields"][a["column"]][a["function"]] if a["column"] else result["rows"]
                for a in query.aggregates]

    @staticmethod
    def _oracle_where(query) -> str | None:
        queries = json.loads((BENCH / "queries.json").read_text())["queries"]
        return next(q["oracle_where"] for q in queries if q["id"] == query.base_id)

    def stop(self) -> None:
        shutil.rmtree(self.state / "decompressed", ignore_errors=True)
