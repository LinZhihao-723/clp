# Presto with the CLP connector on the same archives

A Presto cluster over the 66 saved MongoDB archives, for the comparison with our engine (C5 in `../README.md`): MariaDB with the saved metadata, one Java coordinator, and **8 native workers with one CPU and one driver each**. Everything comes from published images; nothing is built.

**State (2026-12-26):** all 16 queries give exactly the expected values, in 4 of 4 runs each. 14 of them need other SQL than `../queries.json`, see "SQL". **The controlled benchmark ran on 2026-12-26,** see "How it was measured".

## Steps

Needed: Docker with Compose, Python 3.10, `curl`, 16 CPUs (or other values below), about 7 GB of free memory, 4.3 GB of disk for the images, and the archives (`ARCHIVES` in `../config.sh`).

```bash
./cluster.sh setup            # checks SHA256SUMS of the archives, pulls the images by digest
./session.sh ./check.py       # starts the cluster, runs and checks all 16 queries, stops the cluster
../runner/session.sh presto-8.jsonl --engine presto    # the benchmark, 7 minutes
./cluster.sh teardown         # removes the volumes and the generated configuration, keeps the images
```

| File | What it does |
| --- | --- |
| `images.env` | The images, by digest |
| `config.sh` | All settings, as environment variables with defaults |
| `cluster.sh` | `setup`, `start`, `stop`, `teardown`, `describe` (settings as JSON), `compose <arguments>`. `start` returns when `/v1/cluster` reports all workers, and fails after 120 s otherwise |
| `compose.yaml`, `worker.yaml` | The services. `cluster.sh` writes the nodes' configuration and one service per worker to `PRESTO_STATE` |
| `session.sh <command>` | Runs a command with the cluster up and always stops the cluster afterwards. |
| `client.py` | `Client.run(sql)`: exact values, wall time and Presto's statistics; every error of the engine is an exception; no retries. Also a command: `client.py A3` or `client.py "SELECT ..."` |
| `check.py` | Runs the queries, compares every value and type, and refuses to run unless exactly 8 workers are active. `--repeat`, `--output` (JSON lines), `--plans` (`EXPLAIN` of each query), `--plain` (without the overrides) |
| `sql-overrides.json` | The SQL that replaces `presto_sql` of `../queries.json`, with the reason |

## Versions

| | |
| --- | --- |
| Connector, both plugins | `ghcr.io/y-scope/clp-plugin-presto-connector@sha256:1ea0704e…`, the tag `0.1.0-SNAPSHOT` on 2026-12-26. The tag moves. The source we read is `cbe063b`; the image doesn't say which revision it was built from |
| Coordinator | `prestodb/presto@sha256:52495a12…` (0.299) |
| Workers | `prestodb/presto-native@sha256:a4bc7ffc…` (0.299) |
| Database | `mariadb@sha256:8a99982d…` (10.11.16) |

`images.env` has the full digests.

## Settings

| Setting | Value | Variable |
| --- | --- | --- |
| Workers | 8 processes, worker *i* pinned to CPU *i* (0 to 7) by `cpuset` | `WORKER_CPUS` |
| Drivers | 1 per worker (`task.max-drivers-per-task`) | fixed |
| Memory of a worker | 512 MB, 4 GB together, no swap | `WORKER_MEMORY` |
| Velox's own limit | 1 GB, the smallest value that Presto accepts (whole GB). The container's 512 MB is the limit that holds | `WORKER_VELOX_MEMORY_GB` |
| Coordinator | 2 GB, heap 1 GB, CPUs 8 to 15 | `COORDINATOR_MEMORY`, `COORDINATOR_HEAP`, `CONTROL_CPUSET` |
| Database | 512 MB, CPUs 8 to 15 | `DATABASE_MEMORY` |
| Port | 58600 on localhost, only the coordinator | `PRESTO_PORT` |

- **No worker can use more than its CPU.** Presto sizes its thread pools by the CPUs that it sees, which is one: the log shows 4 driver threads and 1 thread in each other pool, all on the same CPU. One of the 8 workers also runs the final aggregation of 8 rows.
- **Memory is enough.** After about 80 queries the highest peak of a worker was 434 MB, page cache included, with at most 242 MB of its own memory. The coordinator peaked at 1.8 GB with a heap of 1 GB.

## SQL

A1 and A2 run as in `../queries.json`. The 14 others use a field below `attr` and fail with their original SQL, whichever field it is:

```
NOT_SUPPORTED: Failed to parse type [activeIndexBuilds bigint]. Type not registered.
```

- **Cause: a defect of the connector together with this dataset.** The connector shows `attr` as one nested `ROW` type with all its fields. 36 of them, below `attr.timeStats`, have a space in their name. The coordinator sends the type to the workers without quotes, `row(after activeIndexBuilds bigint,after asserts bigint,…`, and the worker reads `after` as the name and the rest as a type.
- **Override:** `CLP_GET_BIGINT('attr.x')` instead of `attr.x`, and nothing else. It is the connector's own function for reading one field with one type. The meaning is that of our BIGINT columns: missing fields and values of another type are NULL.
- No expected value was changed, and no query needed another change.
- **The override probably makes the queries faster than plain SQL would be.** With `attr.x`, the connector builds all fields of `attr` for every batch of rows (`ClpDataSource::addFieldsRecursively`), whatever the query needs. There is no controlled measurement of this.
- **Don't read `t."$date"` as a value.** `MIN(t."$date")` and `COUNT(t."$date")` give NULL and 0 without an error. `CLP_GET_TIMESTAMP('t.$date')` gives the right values, in all 186,287,600 events. Filters on `t."$date"` are right, because they reach `clp-s` as KQL. No query of the benchmark reads the value. The cause isn't confirmed; probably the worker loses the `$` when it parses the unquoted type.
- With `CLP_GET_TIMESTAMP` in the filter, T1 gives the same result in the same time.

## What the engine does with the queries

`check.py --plans <file>` writes the plans, and `--output <file>` the statistics of each run.

- **Filters are pushed down completely.** No plan has a filter operator left. The scan has the whole condition as KQL, for example F6: `(attr.durationMillis >= 100 AND (NOT attr.reslen: 45 OR attr.numYields > 0))`. So `clp-s` filters the rows here, while our engine lets Velox do it by default.
- **Projection is pushed down:** the scan lists only the fields of the query (also those that only the filter uses).
- **Partial aggregation runs on the workers,** which send one row each.
- **One split per archive, on all 8 workers:** 66 splits, 8 or 9 per worker. T1 has 40 (5 each) and T2 29 (3 or 4 each).
- **Archives are skipped by time range without any configuration,** exactly those that `../dataset/check-presto-metadata.sh` predicted. It works because `t.$date` has the type Timestamp in all archives. The setting `clp.split-filter-config` in the connector's README doesn't exist in its code any more. There is no skipping by other metadata: F7 has matching events in one archive, and still has 66 splits. `clp-s` leaves an archive early when no schema matches.
- **Splits are spread by number, not by size,** and 66 isn't a multiple of 8, so the workers don't finish together.

### Caches

| Cache | Effect |
| --- | --- |
| Results, fragments, plans | None is configured. The CPU time stays the same from run to run, so nothing is reused |
| Velox's data cache | Off (`async-data-cache-enabled=false`). The connector reads the files itself |
| Tables and columns in the coordinator | `clp.metadata-refresh-interval`, 60 s by default and here (`METADATA_REFRESH_SECONDS`). A query after a longer pause reads 383 rows from MariaDB again |
| List of archives | Not cached: every query reads it from MariaDB |
| Page cache | The archives (352 MB) stay in it. It is shared with every other engine on the machine |
| Java's compiler | The coordinator is slower at first. Planning took 66 ms for A1 in a new cluster, and 11 to 27 ms after three rounds |

## Known differences to our engine

- **Rows are filtered by `clp-s`, one at a time** (`ClpQueryRunner::fetchNext`), not by Velox. Values are copied one by one into vectors.
- **Another CLP revision:** the connector builds CLP `d83131f6` according to its source, our engine `649bf0ed`.
- **An archive that can't be opened counts as empty**, without an error (`ClpArchiveCursor::loadSplit`). `setup` checks the checksums for that reason; the check of every value would also show it.

## How it was measured

The controlled session ran on 2026-12-26 with `runner/session.sh <results>.jsonl --engine presto`. All 192 runs gave exactly the expected values. The results are in [REPORT.md](../REPORT.md#1-what-was-compared-and-the-results), the raw lines in [results/](../results).

- **One engine after the other:** our engine first, completely, then Presto. The runner refuses to start if any container is running. Afterwards, A1, F8 and T2 ran on our engine again, to see if the machine had changed in between.
- **Same resources:** 8 workers with one driver or one task at a time, each pinned to its own CPU of 0 to 7, 512 MB each. Everything else and the client run on CPUs 8 to 15. The runner compares the CPUs of every thread with these settings before and after the session, and `activeWorkers` with 8.
- **Same archives,** checked with `SHA256SUMS` before the session and mounted read-only.
- **Same clock and runner:** `CLOCK_MONOTONIC_RAW`, from just before the submission until all values are read.
- **Same rounds:** 1 warm-up round, 3 cold ones, 3 warm-up rounds, 5 hot ones, each in the same shuffled order as for our engine (seed 1).
- **Every value is compared in every run,** also during the warm-up. With a wrong expected value in a test, the session stopped as it should.
- **No idle waiting in the client.** It asks for the next page as soon as it has the last one, and Presto itself holds each request until it has something new. A query takes 5 or 6 requests of about 2 ms each, apart from the waiting. The last two come after the values and only tell the client that nothing follows. They count, because a client can't know it earlier.
- **One connection for all requests,** as in Presto's own clients. Compared with a new connection for each request, this saves 0.4 ms per request. In 30 alternating runs of 5 queries, no difference could be seen in the query times.
- **Say it with the results:** Presto uses `CLP_GET_BIGINT`, and its rows are filtered by `clp-s`. The `clp-s` row filter of our engine is the closer comparison of the engines alone, the Velox filter compares what each does by default.

**Presto can fail when the wall clock steps back.** The clock of the WSL2 machine used here does that by 1.7 s every 30 s. If a step falls into a query, the coordinator can answer `HTTP 500 ... IllegalArgumentException: value is negative` (`StageExecutionInfo.create`), because it computes a negative duration. This happened in 1 of 12 queries with a step, and in none of 228 without one. In earlier trials, 4 other queries failed in the same way, without a record of the clock. So the runner waits until an expected step is over before it starts a query, for both engines alike. No run was repeated or left out. On a machine with a steady clock, it never waits.

## Not checked

- Other numbers of workers, S3, and DOUBLE fields (the dataset has none).
- Cold runs without the cache of the Windows host. The runner drops the archives from Linux' page cache, and the workers then read what they need from the disk (as many bytes as our engine with the `clp-s` row filter), but the host may still have it in memory.
- That the published image was built from `cbe063b`. Its behaviour agrees with that source where we compared it.
- Whether a smaller `node-scheduler.max-splits-per-node` would spread the splits better. All settings of Presto's scheduler are at their defaults.
- Other machines. These steps ran on one machine only.
