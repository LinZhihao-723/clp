#!/usr/bin/env python3
"""Tests adapters/database.py on a MariaDB of its own: settings, old rows, counting and deleting a large job.

Usage: test_database.py --storage <spider-storage program> [--schema <clp-db/src/schema.rs>] [--rows 1632795] [--package <CLP package>]

The real storage service of Spider creates the tables, and its cleaner has to leave the old rows alone, also after a
restart, while it deletes pairs without a job. Needs config.sh and the image mariadb:10.11.16. Takes about 2 minutes.
"""
import argparse
import os
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

import sys
sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters.base import EngineError, docker  # noqa: E402
from adapters.database import SETTINGS, ClpDatabase, SpiderDatabase, write_settings  # noqa: E402

parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--storage", type=Path, required=True)
parser.add_argument("--schema", type=Path)
parser.add_argument("--rows", type=int, default=1632795)
parser.add_argument("--package", type=Path)
args = parser.parse_args()
NAME, PORT, STORAGE_PORT, OLD = "mapbench-database-test", 33971, 33972, 300000
IMAGE = "mariadb:10.11.16"

if args.package:
    for general_log in (True, False):
        with tempfile.TemporaryDirectory() as d:
            names = ("etc/mysql/conf.d/logging.cnf", "usr/share/spider-compose/compose.yaml")
            for name in names:
                (Path(d) / name).parent.mkdir(parents=True)
                shutil.copy(args.package / name, Path(d) / name)
            write_settings(Path(d), general_log)
            # The server's own view of the file, with all defaults.
            read = docker("run", "--rm", "--pull", "never", "--volume", f"{d}/{names[0]}:/etc/mysql/conf.d/logging.cnf:ro",
                          IMAGE, "mariadbd", "--verbose", "--help")
            seen = {k.replace("-", "_"): v for k, v in re.findall(r"^([a-z][a-z-]+)\s+(\S+)$", read, re.MULTILINE)}
            assert all(seen[k] == str(v) for k, v in SETTINGS.items()), seen
            assert seen["general_log"] == ("TRUE" if general_log else "FALSE"), seen["general_log"]
            text = (Path(d) / names[1]).read_text()
            assert all(f'"--{k.replace("_", "-")}={v}"' in text for k, v in SETTINGS.items())
            print(f"package with general_log={general_log}: ok")


def wait_for(what: str, condition, timeout: float = 60) -> float:
    begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
    while not condition():
        if time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin > timeout:
            raise SystemExit(f"{what}: not after {timeout} s")
        time.sleep(0.2)
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin


def start_storage(directory: Path) -> subprocess.Popen:
    config = directory / "storage.yaml"
    config.write_text(f"""host: "127.0.0.1"
port: {STORAGE_PORT}
runtime:
  db: {{host: "127.0.0.1", port: {PORT}, name: "spider-db", max_connections: 8}}
  job_cache_gc: {{gc_interval_sec: 1, terminated_job_retention_sec: 1}}
""")
    log = (directory / "storage.log").open("a")
    process = subprocess.Popen([args.storage, "--config", config], stdout=log, stderr=log, env=os.environ | {
        "SPIDER_STORAGE_DB_USERNAME": "root", "SPIDER_STORAGE_DB_PASSWORD": "test", "RUST_LOG": "INFO"})

    def is_up() -> bool:
        if process.poll() is not None:
            raise SystemExit((directory / "storage.log").read_text()[-3000:])
        return subprocess.run(["bash", "-c", f"</dev/tcp/127.0.0.1/{STORAGE_PORT}"], capture_output=True).returncode == 0

    wait_for("spider-storage", is_up)
    return process


docker("run", "--detach", "--name", NAME, "--memory", "2g", "--cpuset-cpus", os.environ["CONTROL_CPUSET"], "--pull", "never",
       "--volume", f"{NAME}:/var/lib/mysql", "--publish", f"127.0.0.1:{PORT}:3306", "--env", "MYSQL_ROOT_PASSWORD=test",
       "--env", "MYSQL_DATABASE=spider-db", IMAGE, *(f"--{k.replace('_', '-')}={v}" for k, v in SETTINGS.items()))
storage = None
try:
    wait_for("MariaDB", lambda: subprocess.run(["docker", "exec", NAME, "healthcheck.sh", "--connect", "--innodb_initialized"],
                                               capture_output=True).returncode == 0)
    spider, clp = SpiderDatabase(NAME), ClpDatabase(NAME)
    spider.check_settings(general_log=False)
    try:
        spider.check_settings(general_log=True)
        raise SystemExit("a wrong setting wasn't noticed")
    except EngineError:
        print(spider.settings())
    databases = [spider]
    with tempfile.TemporaryDirectory() as d:
        storage = start_storage(Path(d))
        spider.sql("INSERT INTO resource_groups (external_id, password) VALUES ('test', '')")
        if args.schema:
            text = args.schema.read_text()
            create = re.search(r'"(CREATE TABLE IF NOT EXISTS `\{GROUP_MAPS_TABLE_NAME\}` .*?)"', text, re.DOTALL).group(1)
            spider.sql("CREATE DATABASE `clp-db`")
            clp.sql(create.replace("{GROUP_MAPS_TABLE_NAME}", "group_maps"))
            databases.append(clp)
        for database in databases:
            database.add_old_rows(OLD)
            print(f"{database.name}: old rows added, idle after {database.wait_until_idle():.1f} s")
            for job in (10**6, 10**6 + 1):
                before = database.counters()
                database.add_rows(job, args.rows)
                assert database.count_rows(job) == args.rows
                written = database.counters()["Handler_write"] - before["Handler_write"]
                assert args.rows <= written < args.rows + 1000, written
                begin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
                deleted = database.delete_job(job)
                took = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - begin
                print(f"{database.name} job {job}: {deleted} rows deleted in {took:.1f} s, idle after"
                      f" {database.wait_until_idle():.1f} s more")
                assert deleted == args.rows
            assert database.delete_job(99) == 0
            print(f"{database.name}: nothing to do, idle after {database.wait_until_idle():.1f} s")
            database.check_old_rows()
            try:
                database.delete_job(database.old_job_id)
                raise SystemExit("the old rows could be deleted")
            except EngineError:
                pass
        spider.add_rows(10**6 + 2, 1000)  # without a job
        for number in (1, 2):
            storage.terminate()
            assert storage.wait(60) == 0
            storage = start_storage(Path(d))
            took = wait_for("the cleaner", lambda: spider.count_rows(10**6 + 2) == 0)
            time.sleep(5)
            spider.check_old_rows()
            assert spider.sql("SELECT COUNT(*), MIN(job_id) FROM final_unique_counts") == [[str(OLD), str(spider.old_job_id)]]
            print(f"start {number} of the storage service: {'pairs without a job are gone' if number == 1 else 'nothing to clean'}"
                  f" after {took:.1f} s, all old rows are left and final")
        spider.sql(f"DELETE FROM unique_counts WHERE job_id = {spider.old_job_id} LIMIT 1")
        try:
            spider.check_old_rows()
            raise SystemExit("a lost old row wasn't noticed")
        except EngineError as e:
            print(f"noticed: {e}")
finally:
    if storage and storage.poll() is None:
        storage.terminate()
        storage.wait(60)
    docker("rm", "--force", "--volumes", NAME)
    docker("volume", "rm", NAME)
print("all ok")
