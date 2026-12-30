"""The MariaDB containers of a deployment: their settings, old rows, and their state between two measured queries."""

import subprocess
import time
from pathlib import Path

from adapters.base import EngineError

SETTINGS = {"innodb_buffer_pool_size": 2**30, "innodb_log_file_size": 2**30}
DEFAULT_DIRTY_PERCENT = 90
COUNTERS = ("Handler_write", "Handler_update", "Handler_delete", "Innodb_data_written", "Innodb_os_log_written")


def write_settings(package: Path, general_log: bool = True) -> None:
    """Puts SETTINGS into a deployment's copy of the CLP package, for both databases, before it is started.

    MariaDB 10.11.16 can't enlarge the buffer pool while it runs: SET GLOBAL succeeds and changes nothing. CLP's database
    logs each statement with its full text to a file, unless `general_log` is False.
    """
    file = package / "etc/mysql/conf.d/logging.cnf"  # CLP's database reads it
    lines = [f"{k} = {v}" for k, v in SETTINGS.items()] + ([] if general_log else ["general_log = 0"])
    file.write_text(file.read_text().rstrip() + "\n\n[mariadbd]\n" + "\n".join(lines) + "\n")
    file = package / "usr/share/spider-compose/compose.yaml"
    text, option = file.read_text(), '      "--port=${SPIDER_DATABASE_PORT:-3306}",\n'
    if text.count(option) != 1:
        raise EngineError(f"{file} has no options for Spider's database where they were before")
    file.write_text(text.replace(option, option + "".join(f'      "--{k.replace("_", "-")}={v}",\n' for k, v in SETTINGS.items())))


class Database:
    """A database with one table for the pairs of all jobs."""

    name = ""
    table = ""
    job_column = ""
    old_job_id = None
    num_old_rows = 0

    def __init__(self, container: str):
        self.container = container

    def sql(self, text: str) -> list[list[str]]:
        done = subprocess.run(
            ["docker", "exec", "-i", self.container, "sh", "-c",
             'exec mariadb -uroot -p"$MYSQL_ROOT_PASSWORD" --batch --skip-column-names --delimiter=// "$1"', "sh", self.name],
            input=text, capture_output=True, text=True)
        if done.returncode:
            raise EngineError(f"SQL in {self.name}: {done.stderr.strip()}")
        return [line.split("\t") for line in done.stdout.splitlines()]

    def settings(self) -> dict:
        names = ", ".join(f"'{k}'" for k in (*SETTINGS, "general_log"))
        rows = dict(self.sql(f"SHOW GLOBAL VARIABLES WHERE Variable_name IN ({names})"))
        return {"database": self.name, "version": self.sql("SELECT VERSION()")[0][0],
                "general_log": rows.pop("general_log") == "ON", "variables": rows}

    def check_settings(self, general_log: bool) -> None:
        found = self.settings()
        if found["variables"] != {k: str(v) for k, v in SETTINGS.items()} or found["general_log"] != general_log:
            raise EngineError(f"{self.name} has the settings {found}, wanted {SETTINGS} and general_log={general_log}")

    def counters(self) -> dict[str, int]:
        """What the server has written since its start, for all databases and purposes."""
        names = ", ".join(f"'{k}'" for k in COUNTERS)
        return {k: int(v) for k, v in self.sql(f"SHOW GLOBAL STATUS WHERE Variable_name IN ({names})")}

    def count_rows(self, job_id: int) -> int:
        return int(self.sql(f"SELECT COUNT(*) FROM {self.table} WHERE {self.job_column} = {int(job_id)}")[0][0])

    def add_rows(self, job_id: int, count: int, first: int = 1) -> None:
        raise NotImplementedError

    def add_old_rows(self, count: int) -> None:
        """Adds the rows of an old job, since an empty table is a special case for the database."""
        raise NotImplementedError

    def check_old_rows(self) -> None:
        if self.old_job_id is not None and (found := self.count_rows(self.old_job_id)) != self.num_old_rows:
            raise EngineError(f"{self.name} has {found} of the {self.num_old_rows} old rows")

    def delete_job(self, job_id: int) -> int:
        """Deletes the rows of the job in parts, and returns how many there were."""
        if job_id == self.old_job_id:
            raise EngineError(f"job {job_id} is the one with the old rows")
        return int(self.sql(
            f"BEGIN NOT ATOMIC DECLARE deleted, part BIGINT DEFAULT 0;"
            f" REPEAT DELETE FROM {self.table} WHERE {self.job_column} = {int(job_id)} LIMIT 50000; SET part = ROW_COUNT();"
            f" SET deleted = deleted + part; UNTIL part = 0 END REPEAT; SELECT deleted; END")[0][0])

    def wait_until_idle(self, timeout: float = 120) -> float:
        """Returns when all changes are in the data files and the deleted rows are purged, and how long that took."""
        begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        names = "'Innodb_buffer_pool_pages_dirty', 'Innodb_history_list_length', 'Innodb_data_written'"
        last, quiet = None, 0
        self.sql("SET GLOBAL innodb_max_dirty_pages_pct_lwm = 0//SET GLOBAL innodb_max_dirty_pages_pct = 0")
        try:
            while quiet < 2:
                now = {k: int(v) for k, v in self.sql(f"SHOW GLOBAL STATUS WHERE Variable_name IN ({names})")}
                is_quiet = (last is not None and now["Innodb_buffer_pool_pages_dirty"] < 100
                            and now["Innodb_history_list_length"] < 100
                            and now["Innodb_data_written"] - last["Innodb_data_written"] < 2**20)
                quiet, last = quiet + 1 if is_quiet else 0, now
                if time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin > timeout:
                    raise EngineError(f"{self.name} isn't idle after {timeout} s: {now}")
                time.sleep(0.25)
        finally:
            self.sql(f"SET GLOBAL innodb_max_dirty_pages_pct = {DEFAULT_DIRTY_PERCENT}")
        return time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin


class SpiderDatabase(Database):
    """The tables of spider-storage/src/db/mariadb/schema.rs."""

    name = "spider-db"
    table = "unique_counts"
    job_column = "job_id"

    def add_rows(self, job_id: int, count: int, first: int = 1) -> None:
        self.sql(f"INSERT INTO unique_counts (job_id, idx, k, contributor_id, n) SELECT {int(job_id)}, 0,"
                 f" CONCAT('old row ', MD5(seq)), {int(job_id)}, 1 FROM seq_{int(first)}_to_{int(first) + count - 1}")

    def add_old_rows(self, count: int) -> None:
        """Spider's cleaner deletes all pairs of a job that isn't in `jobs`. So they get a succeeded one with a final map.

        Its end is far in the future, so that deleting expired jobs never finds it.
        """
        self.old_job_id = int(self.sql(
            "BEGIN NOT ATOMIC DECLARE job BIGINT UNSIGNED; START TRANSACTION;"
            " INSERT INTO jobs (resource_group_id, state, compressed_serialized_task_graph, compressed_serialized_job_inputs,"
            " ended_at) SELECT MIN(id), 'Succeeded', '', '', '2037-12-31 00:00:00' FROM resource_groups;"
            " SET job = LAST_INSERT_ID();"
            " INSERT INTO aggregators (job_id, idx, operation, value_type, is_final) VALUES (job, 0, 'map_sum', 'int64', TRUE);"
            " COMMIT; SELECT job; END")[0][0])
        self.num_old_rows = count
        self.add_rows(self.old_job_id, count)

    def delete_job(self, job_id: int) -> int:
        """Deletes the job's aggregators first, so that nobody sees a part of its pairs as a result."""
        if job_id != self.old_job_id:
            self.sql(f"DELETE FROM aggregators WHERE job_id = {int(job_id)}")
        return super().delete_job(job_id)


class ClpDatabase(Database):
    """`group_maps` has the pairs of "Direct", see create_group_maps_table_statement in clp-db/src/schema.rs."""

    name = "clp-db"
    table = "group_maps"
    job_column = "spider_id"
    OLD_JOB_ID = 2**62  # Spider counts its jobs from 1

    def add_rows(self, job_id: int, count: int, first: int = 1) -> None:
        self.sql(f"INSERT INTO group_maps (spider_id, map_index, `key`, archive_uuid, number) SELECT {int(job_id)}, 0,"
                 f" CONCAT('old row ', MD5(seq)), UNHEX(MD5('old')), 1 FROM seq_{int(first)}_to_{int(first) + count - 1}")

    def add_old_rows(self, count: int) -> None:
        self.old_job_id, self.num_old_rows = self.OLD_JOB_ID, count
        self.add_rows(self.old_job_id, count)
