# Benchmark: numeric aggregations on CLP archives, Spider with Velox against Presto with the CLP connector

This document describes both setups so that you can check that the Presto side is set up fairly, and repeat both sides. If you know the connector, start with [section 7.4](#74-please-check).

Paths are relative to the root of the CLP repository. All scripts of this benchmark are in `components/clp-velox/bench`.

| Code | Where |
| --- | --- |
| CLP with the aggregation and the benchmark | Branch [`velox-aggregation-benchmark`](https://github.com/LinZhihao-723/clp/tree/velox-aggregation-benchmark) of `LinZhihao-723/clp`, based on `649bf0ed`. This document is part of it, as `components/clp-velox/bench/REPORT.md` |
| Spider with aggregators | Branch [`task-graph-aggregators`](https://github.com/LinZhihao-723/spider/tree/task-graph-aggregators) of `LinZhihao-723/spider`, commit [`2e303f7a`](https://github.com/LinZhihao-723/spider/commit/2e303f7a9a6d5024fdc30cb91f667b161e93fc3e), based on `fc50d33a` |

## 1. What was compared, and the results

16 queries compute `COUNT`, `SUM`, `MIN` and `MAX` over numeric fields of 186,287,600 log events in 66 CLP archives. None has a `GROUP BY`. Two engines run them on the same archives, on the same machine, one after the other:

- **Our engine:** a proof of concept. Spider, CLP's task scheduler, runs one task per archive. The task reads the archive with `clp_s` and aggregates with Velox. Spider combines the results of the archives.
- **Presto:** Presto 0.299 with native workers and the CLP connector, from published images.

Both have 8 workers with one CPU each. Every value of every run is compared with an expected result that was computed from the raw logs without CLP.

### End to end

**Our engine was faster in all 16 queries.** Average of 5 measured runs in milliseconds, hot: the archives are in the page cache and all processes are warm. The ratios are Presto's time divided by ours. Measured on 2026-12-26.

| Query | Our engine (default: Velox filters) | Our engine, `clp-s` filters | Presto | Presto / default | Presto / `clp-s` filter |
| --- | --- | --- | --- | --- | --- |
| A1 | 50.6 | 1,474 | 1,568 | 31.0 | 1.06 |
| A2 | 1,428 | 1,580 | 1,881 | 1.32 | 1.19 |
| A3 | 417 | 1,524 | 1,949 | 4.67 | 1.28 |
| A4 | 239 | 1,497 | 1,745 | 7.30 | 1.17 |
| A5 | 281 | 1,506 | 2,463 | 8.77 | 1.64 |
| A6 | 91.2 | 1,481 | 1,898 | 20.8 | 1.28 |
| F1 | 87.3 | 82.5 | 102 | 1.17 | 1.24 |
| F2 | 1,395 | 1,499 | 3,104 | 2.22 | 2.07 |
| F6 | 235 | 234 | 443 | 1.89 | 1.89 |
| F7 | 91.9 | 95.1 | 118 | 1.28 | 1.24 |
| F8 | 1,445 | 1,527 | 3,587 | 2.48 | 2.35 |
| V1 | 237 | 239 | 346 | 1.46 | 1.45 |
| T1 | 869 | 882 | 2,381 | 2.74 | 2.70 |
| T2 | 113 | 105 | 177 | 1.57 | 1.69 |
| E1 | 235 | 233 | 373 | 1.59 | 1.60 |
| M1 | 204 | 1,507 | 2,034 | 9.99 | 1.35 |
| Geometric mean | | | | 3.45 | 1.52 |

- **Our engine is shown with both of its row filters** (section 6.2). By default, Velox filters the rows. With the other setting, `clp_s` filters them, as in the connector, so this column is the closer comparison of the two engines.
- **The large ratios come from tables that our default doesn't read.** In A1, A3 to A6 and M1, most tables of an archive have none of the needed columns. Our default then takes their number of rows from the metadata and doesn't decompress them. With the `clp-s` filter all of them are decompressed. In the cold runs, Presto's workers read as many bytes from the disk as our engine with the `clp-s` filter, in every query.
- **The rest is mostly computing time.** This is the CPU time of all 8 worker containers together, hot, in milliseconds. In the queries of 1.4 s and more, the workers of both engines were 88 to 93 % busy.

| Query | Our engine (default) | Our engine, `clp-s` filters | Presto |
| --- | --- | --- | --- |
| A1 | 126 | 10,879 | 11,258 |
| A2 | 10,508 | 11,648 | 13,492 |
| A3 | 3,037 | 11,286 | 14,011 |
| A4 | 1,653 | 10,999 | 12,520 |
| A5 | 1,995 | 11,101 | 17,785 |
| A6 | 475 | 10,884 | 13,559 |
| F1 | 441 | 441 | 471 |
| F2 | 10,284 | 11,095 | 22,541 |
| F6 | 1,617 | 1,622 | 2,823 |
| F7 | 526 | 513 | 549 |
| F8 | 10,646 | 11,287 | 25,370 |
| V1 | 1,616 | 1,630 | 2,167 |
| T1 | 6,652 | 6,748 | 16,826 |
| T2 | 655 | 622 | 943 |
| E1 | 1,620 | 1,600 | 2,171 |
| M1 | 1,325 | 11,075 | 14,468 |

**Queries whose hot runs differ by more than 10 %,** fastest to slowest run in milliseconds. An empty cell means that they differ by less:

| Query | Our engine (default) | Our engine, `clp-s` filters | Presto |
| --- | --- | --- | --- |
| A1 | 45.4 to 55.0 |  |  |
| A6 | 77.9 to 99.4 |  |  |
| F1 | 74.8 to 91.3 | 78.2 to 89.4 | 94.2 to 109 |
| F7 | 86.1 to 98.7 | 84.7 to 103 | 110 to 130 |
| V1 |  | 216 to 254 | 325 to 379 |
| T1 |  |  | 2,312 to 2,564 |
| T2 | 109 to 121 | 95.8 to 111 | 166 to 192 |
| E1 |  |  | 350 to 416 |
| M1 | 190 to 225 |  |  |

**Cold,** average of 3 runs in milliseconds. The archives aren't in Linux' page cache, but the processes are warm:

| Query | Our engine (default: Velox filters) | Our engine, `clp-s` filters | Presto | Presto / default | Presto / `clp-s` filter |
| --- | --- | --- | --- | --- | --- |
| A1 | 68.0 | 1,487 | 1,609 | 23.7 | 1.08 |
| A2 | 1,440 | 1,618 | 1,895 | 1.32 | 1.17 |
| A3 | 459 | 1,591 | 2,012 | 4.39 | 1.26 |
| A4 | 274 | 1,560 | 1,848 | 6.76 | 1.18 |
| A5 | 322 | 1,559 | 2,525 | 7.85 | 1.62 |
| A6 | 106 | 1,507 | 1,970 | 18.6 | 1.31 |
| F1 | 104 | 106 | 139 | 1.35 | 1.32 |
| F2 | 1,413 | 1,538 | 3,205 | 2.27 | 2.08 |
| F6 | 279 | 284 | 506 | 1.82 | 1.78 |
| F7 | 112 | 109 | 162 | 1.44 | 1.49 |
| F8 | 1,462 | 1,572 | 3,653 | 2.50 | 2.32 |
| V1 | 265 | 277 | 397 | 1.50 | 1.44 |
| T1 | 889 | 920 | 2,424 | 2.73 | 2.64 |
| T2 | 131 | 127 | 202 | 1.54 | 1.59 |
| E1 | 278 | 273 | 419 | 1.51 | 1.54 |
| M1 | 224 | 1,517 | 2,093 | 9.35 | 1.38 |
| Geometric mean | | | | 3.34 | 1.53 |

### Our engine: library time next to end-to-end time

The library is the part of our engine that opens an archive, reads it and aggregates it. Its time is added up over all tasks of a query, so it is larger than the elapsed time. Divided by the 8 workers, it is a lower bound of the elapsed time. The rest is scheduling, starting tasks, combining results, the client, and workers without work at the end. Same runs as above, in milliseconds.

**Don't compare a library time with a Presto time.** Only end-to-end times are comparable.

| Query | Row filter | End to end | Library, sum of all tasks | Library / 8 |
| --- | --- | --- | --- | --- |
| A1 | `velox` | 50.6 | 80.6 | 10.1 |
| A1 | `clp-s` | 1,474 | 10,823 | 1,353 |
| A2 | `velox` | 1,428 | 10,451 | 1,306 |
| A2 | `clp-s` | 1,580 | 11,592 | 1,449 |
| A3 | `velox` | 417 | 2,979 | 372 |
| A3 | `clp-s` | 1,524 | 11,231 | 1,404 |
| A4 | `velox` | 239 | 1,594 | 199 |
| A4 | `clp-s` | 1,497 | 10,941 | 1,368 |
| A5 | `velox` | 281 | 1,937 | 242 |
| A5 | `clp-s` | 1,506 | 11,046 | 1,381 |
| A6 | `velox` | 91.2 | 429 | 53.6 |
| A6 | `clp-s` | 1,481 | 10,825 | 1,353 |
| F1 | `velox` | 87.3 | 390 | 48.8 |
| F1 | `clp-s` | 82.5 | 390 | 48.8 |
| F2 | `velox` | 1,395 | 10,229 | 1,279 |
| F2 | `clp-s` | 1,499 | 11,043 | 1,380 |
| F6 | `velox` | 235 | 1,559 | 195 |
| F6 | `clp-s` | 234 | 1,563 | 195 |
| F7 | `velox` | 91.9 | 470 | 58.8 |
| F7 | `clp-s` | 95.1 | 461 | 57.6 |
| F8 | `velox` | 1,445 | 10,588 | 1,324 |
| F8 | `clp-s` | 1,527 | 11,228 | 1,404 |
| V1 | `velox` | 237 | 1,556 | 195 |
| V1 | `clp-s` | 239 | 1,578 | 197 |
| T1 | `velox` | 869 | 6,619 | 827 |
| T1 | `clp-s` | 882 | 6,717 | 840 |
| T2 | `velox` | 113 | 625 | 78.2 |
| T2 | `clp-s` | 105 | 596 | 74.6 |
| E1 | `velox` | 235 | 1,561 | 195 |
| E1 | `clp-s` | 233 | 1,538 | 192 |
| M1 | `velox` | 204 | 1,262 | 158 |
| M1 | `clp-s` | 1,507 | 11,020 | 1,377 |

## 2. Machine and rules

| | |
| --- | --- |
| CPU | Intel Core Ultra 9 386H, 16 CPUs, no SMT |
| Memory | 23.5 GiB visible to Linux |
| System | Ubuntu 22.04 in WSL2, kernel 6.18.33.2 |
| Docker | 29.7.2, Compose 5.5.0, cgroup v2 with the systemd driver |

| Rule | Our engine | Presto |
| --- | --- | --- |
| Workers | 8 Spider worker containers | 8 native worker containers |
| CPUs of the workers | 0 to 7. Each container is pinned to one CPU of its own | The same |
| Work at the same time | One task per worker | One driver per worker (`task.max-drivers-per-task=1`) |
| Processes on a worker's CPU | The execution manager and the task executor of this worker share the one CPU | The worker process with all of its threads |
| Everything else, on CPUs 8 to 15 | Spider's scheduler and storage, the databases, the other CLP services, the client | Coordinator, metadata database, client |
| Memory limit of a worker, without swap | 512 MB | 512 MB |

- **End-to-end time** starts just before the client submits the query, and ends when it has all values. One runner measures both engines (`components/clp-velox/bench/runner/run.py`). The client is already running, so its start isn't included.
- **Clock:** `CLOCK_MONOTONIC_RAW`. On this WSL2 machine `CLOCK_MONOTONIC` runs about 5 % too fast and the wall clock jumps. Presto reports its own times with Java's clock, so we don't use them.
- **One engine at a time.** The runner refuses to start if any container is running. Our engine is measured completely first, then Presto.
- **Rounds of a session:** 1 warm-up round, 3 cold rounds, 3 warm-up rounds, 5 hot rounds. Each round runs all queries once, in a shuffled order with a recorded seed. Our engine runs each query with both of its row filters (section 6) and alternates which one comes first. Presto's session had the same rounds and the same order.
- **Cold** means that the archives are dropped from the page cache before each run. The processes stay warm. Under WSL2 the host may still have the data in its cache.
- **Drift of the machine:** A1, F8 and T2 are measured again on our engine after the Presto session. F8 was 2 to 3 % faster than before, and T2 between 2 % faster and 5 % slower. A1 was 3 % faster with the `clp-s` filter, and 5 ms (11 %) faster with the default, whose single runs differ by more than 20 % within a session. So the machine didn't change noticeably.
- **Clock steps:** the wall clock of this machine steps back by 1.7 s about every 30 s. If a step falls into a query, Presto's coordinator can fail it with HTTP 500, `value is negative`. In trials this happened in 1 of 12 queries with a step, and in none of 228 without one. Four more queries failed in the same way in trials without a record of the clock. So the runner waits until an expected step is over before it starts a run, for both engines. This wait isn't part of any time.
- **No limit was reached.** No worker was throttled or reached its memory limit. The highest memory peak of a worker, page cache included, was 226 MiB in our engine and 409 MiB in Presto.
- **All 648 runs of the three sessions** (ours, Presto, ours again) gave the expected values. None was repeated or left out.
- **Checks in every run,** also in warm-up runs: number, type and value of each result, and NULL only where NULL is expected. A session stops at the first wrong value or error. For our engine, the number of matching events is checked too.
- **Workers:** the runner checks before and after a session that there are 8 workers. For Presto this is `activeWorkers` of `/v1/cluster`.

## 3. Dataset

The MongoDB logs of [Log Archival Bench](https://github.com/y-scope/log-archival-bench) (LAB, commit `b986094`). They are JSON logs of a MongoDB server that ran YCSB workloads.

| | |
| --- | --- |
| Download | `https://zenodo.org/records/11075361/files/mongodb.tar.gz?download=1`, the source that LAB's `data/mongod/metadata.yaml` names |
| Size of the download | 1,590,845,765 bytes |
| SHA-256 | `ffc0ac59d70c23b4c9f355386da1033d75d0af2ea2a7897f9f1575f8f6eafccf` |
| Raw logs | 260 files, 69,582,861,765 bytes (64.8 GiB) |
| Events | 186,287,600, one JSON object per line |
| Time range | 2023-03-22 03:34:54.576 to 14:18:50.756 UTC |
| Timestamp field | `t.$date` |

- `components/clp-velox/bench/dataset/manifest.tsv` has the name, size, number of events and time range of each raw file. `extract.sh` compares names and sizes with it.
- LAB's `docs/methodology.md` links another Zenodo record, 10516284. We didn't compare the two. The checksum above decides.
- **The dataset has integers only.** None of its 177 numeric fields has a floating point number.

Fields that the queries use:

| Field | Events with an integer | Share |
| --- | --- | --- |
| `id` | 186,287,600 | 100 % |
| `attr.snapshotId` | 54,527,795 | 29.3 % |
| `attr.writeConcern.w` | 10,404,469 (and 4 events with a string) | 5.6 % |
| `attr.durationMillis` | 9,257,993 | 5.0 % |
| `attr.reslen` | 9,053,830 | 4.9 % |
| `attr.opId` | 9,053,444 | 4.9 % |
| `attr.flowControl.timeAcquiringMicros` | 5,404,387 | 2.9 % |
| `attr.replOpTime.t` | 5,202,241 | 2.8 % |
| `attr.message.ts_usec` | 721,282 | 0.39 % |
| `attr.tickets` | 38,611 | 0.02 % |
| `attr.data.dataSize` | 541 | 0.0003 % |

F6 also uses `attr.numYields`, and F7 `attr.message.ts_sec`, in their filters.

## 4. Archives

### 4.1 Raise the target archive size to 1 GiB

> **`archive_output.target_archive_size` must be 1073741824 (1 GiB). CLP's default is 268435456 (256 MiB) and gives 260 archives instead of 66.** Results from 260 archives can't be compared with the ones here.

Where it is set:

- **With the scripts of this benchmark:** `TARGET_ARCHIVE_SIZE` in `components/clp-velox/bench/config.sh`. Its default is 1073741824. `components/clp-velox/bench/dataset/deployment.sh` writes it into the configuration of the CLP deployment that compresses the logs.
- **With your own CLP deployment:** in `etc/clp-config.yaml`, before CLP starts:

  ```yaml
  archive_output:
    target_archive_size: 1073741824  # 1 GiB instead of the default 268435456 (256 MiB)
  ```

  If CLP is running, restart it. Then compress all 260 files in one job.

**Why it matters:** CLP puts raw files into a compression task until the task reaches the target size, and each task writes at least one archive. All raw files except the last are slightly larger than 256 MiB. With the default, each file becomes a task of its own. With 1 GiB, four files share a task, which gives 65 tasks.

**Why 66 archives and not 65:** 65 tasks wrote 66 archives. CLP also limits the encoded data of an archive, to 288 MiB with the default settings (`target_segment_size` + `target_dictionaries_size`). One task reached this limit after 1,059,515,375 of its 1,073,742,527 bytes and wrote the rest into a second archive with 53,484 events.

**LAB reports 65 archives, but they are different ones.** LAB joins all files into one and compresses it with a single `clp-s` run and `--target-encoded-size 268435456`. That limits the encoded data, not the raw logs.

**A new ingestion can give a slightly different number.** CLP takes the files in the order in which the file system lists them, and this order decides which files share a task. The results of the queries don't depend on it, but the time of a query can. Both engines must read the same archives.

### 4.2 All settings

| Setting | Value |
| --- | --- |
| CLP | `649bf0ed7ac5374dbdf48a58b2c75862c26a754a`, package version 0.13.1-dev |
| `archive_output.target_archive_size` | **1073741824, changed** |
| `archive_output.target_dictionaries_size` | 33554432 (default) |
| `archive_output.target_segment_size` | 268435456 (default) |
| `archive_output.target_encoded_file_size` | 268435456 (default) |
| `archive_output.compression_level` | 3 (default) |
| `archive_output.retention_period` | null (default). The events are from 2023, so any other value would make them expire |
| `archive_output.storage` | `fs` |
| Compression workers | 6. The scripts here use 8 by default (`INGEST_WORKERS`). This doesn't change which files share a task |
| Command | `compress.sh --dataset mongodb --timestamp-key 't.$date' <raw logs>`, one job |

From these settings, CLP runs this command for each task:

```
clp-s c <output directory> --print-archive-stats --target-encoded-size 301989888 --compression-level 3 \
    --single-file-archive --timestamp-key 't.$date' --files-from <list of the task's files>
```

### 4.3 Result

| | |
| --- | --- |
| Archives | 66 single-file archives, format 0.7.0 |
| Size | 351,723,183 bytes, 198 times smaller than the raw logs |
| Size of one archive | 65 have 3.6 to 8.9 MB, one has 131,120 bytes |
| Events of one archive | 65 have 2.5 to 3.2 million, one has 53,484 |
| Dataset in CLP | `mongodb` |
| Download | We don't publish the archives. Section 8.3 makes them from the public raw logs |

**The archives overlap in time,** because one task mixes files from different times. A time range therefore excludes fewer archives than in LAB's setup. This is the same for both engines.

### 4.4 Check the result

- `versions.txt` next to the finished archives has the number of archives, the target archive size, the revision and the archive format. This also shows the number: `ls "$ARCHIVES/archives/mongodb" | wc -l`.
- `sha256sum --check --quiet SHA256SUMS` in the directory of the archives shows that they are unchanged. After a new ingestion, `SHA256SUMS` describes your archives, not ours.
- `components/clp-velox/bench/dataset/all.sh` also checks events, sizes and time ranges in the metadata database. It decompresses all archives, computes all 16 queries from the text again, and compares the KQL of each query with the expected number of events.

**The expected results don't come from CLP.** A small Rust program (`components/clp-velox/bench/oracle`) computes them from the raw logs. It also finds the numbers of results that LAB expects for its own six queries.

## 5. Queries

`components/clp-velox/bench/queries.json` defines all queries, with the expected values. `components/clp-velox/bench/presto/sql-overrides.json` replaces the SQL of 14 queries for Presto, for the reason in [section 7.3](#73-the-clp_get_bigint-override). The SQL below is what is really run.

`Archives in range` are those that remain after selection by time range, for both engines. `Archives with matches` have at least one matching event.

| ID | Filter | Matching events | Archives in range | Archives with matches |
| --- | --- | --- | --- | --- |
| A1 | none | 186,287,600 | 66 | 66 |
| A2 | none | 186,287,600 | 66 | 66 |
| A3 | none | 186,287,600 | 66 | 66 |
| A4 | none | 186,287,600 | 66 | 66 |
| A5 | none | 186,287,600 | 66 | 66 |
| A6 | none | 186,287,600 | 66 | 66 |
| F1 | `attr.tickets: *` | 38,611 | 66 | 66 |
| F2 | `id: 22419` | 336,293 | 66 | 66 |
| F6 | `attr.durationMillis >= 100 AND (NOT attr.reslen: 45 OR attr.numYields > 0)` | 124 | 66 | 23 |
| F7 | `attr.message.ts_sec > 1679490000` | 53,053 | 66 | 1 |
| F8 | `id < 22414` | 116,295,170 | 66 | 66 |
| V1 | `attr.durationMillis >= 2` | 117,198 | 66 | 65 |
| T1 | 1 hour | 37,041,237 | 40 | 34 |
| T2 | `attr.durationMillis >= 1`, 10 minutes | 72,015 | 29 | 10 |
| E1 | `attr.durationMillis > 1000000` | 0 | 66 | 0 |
| M1 | none | 186,287,600 | 66 | 66 |

- All filters are numeric. Our engine doesn't support conditions on strings when Velox filters the rows.
- F1 and F2 use the filters of LAB's queries Q1 and Q2. LAB's queries only search and don't aggregate.
- The IDs F3, F4 and F5 belonged to earlier queries with string filters and aren't used any more.
- In our engine, each aggregate names the type of its field, here always BIGINT. Events without the field, or with a value of another type, count as NULL. `CLP_GET_BIGINT` in Presto has the same meaning.

Each query below has the aggregates and the KQL that our engine gets, and the SQL exactly as it was sent to Presto in the measured runs.

### A1

Lower bound of the whole path: every event matches and no column is read.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 186287600 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT COUNT(*) FROM clp.default.mongodb
```

### A2

One aggregate over a column that every event has: the most values that one aggregate can read here.

| | |
| --- | --- |
| Our engine, aggregates | `SUM(id)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 97106390114479 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT SUM(id) FROM clp.default.mongodb
```

### A3

All four functions over one column that 29 % of the events have. The other events must count for COUNT(*) but not for COUNT(x).

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `COUNT(attr.snapshotId)`, `SUM(attr.snapshotId)`, `MIN(attr.snapshotId)`, `MAX(attr.snapshotId)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 186287600, 54527795, 2432762592223816, 2, 87162169 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT COUNT(*), COUNT(CLP_GET_BIGINT('attr.snapshotId')), SUM(CLP_GET_BIGINT('attr.snapshotId')), MIN(CLP_GET_BIGINT('attr.snapshotId')), MAX(CLP_GET_BIGINT('attr.snapshotId')) FROM clp.default.mongodb
```

### A4

One aggregate over a column that 5 % of the events have, with many zeros and small values. Without a filter, 95 % of the rows give NULL.

| | |
| --- | --- |
| Our engine, aggregates | `SUM(attr.durationMillis)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 1519047 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT SUM(CLP_GET_BIGINT('attr.durationMillis')) FROM clp.default.mongodb
```

### A5

Eight aggregates over four columns that 3 to 5 % of the events have: the cost of more columns compared with A4. attr.opId is in other events than the three others.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(attr.durationMillis)`, `SUM(attr.durationMillis)`, `MAX(attr.durationMillis)`, `SUM(attr.reslen)`, `MIN(attr.reslen)`, `MAX(attr.reslen)`, `MAX(attr.opId)`, `SUM(attr.flowControl.timeAcquiringMicros)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 9257993, 1519047, 7076, 5137347493, 38, 1993, 9257537, 10316377 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT COUNT(CLP_GET_BIGINT('attr.durationMillis')), SUM(CLP_GET_BIGINT('attr.durationMillis')), MAX(CLP_GET_BIGINT('attr.durationMillis')), SUM(CLP_GET_BIGINT('attr.reslen')), MIN(CLP_GET_BIGINT('attr.reslen')), MAX(CLP_GET_BIGINT('attr.reslen')), MAX(CLP_GET_BIGINT('attr.opId')), SUM(CLP_GET_BIGINT('attr.flowControl.timeAcquiringMicros')) FROM clp.default.mongodb
```

### A6

A column that only 541 of 186 million events have. Values are above the 32-bit range. Without a filter all rows are scanned; with projection only, the share of useful rows is almost zero.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(attr.data.dataSize)`, `SUM(attr.data.dataSize)`, `MIN(attr.data.dataSize)`, `MAX(attr.data.dataSize)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 541, 573428237260, 0, 5839398004 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT COUNT(CLP_GET_BIGINT('attr.data.dataSize')), SUM(CLP_GET_BIGINT('attr.data.dataSize')), MIN(CLP_GET_BIGINT('attr.data.dataSize')), MAX(CLP_GET_BIGINT('attr.data.dataSize')) FROM clp.default.mongodb
```

### F1

Filter on the existence of the aggregated column (0.02 % of the events), as in LAB's Q1. Compared with A6, it shows what a filter saves for a rare column.

| | |
| --- | --- |
| Our engine, aggregates | `SUM(attr.tickets)`, `MIN(attr.tickets)`, `MAX(attr.tickets)` |
| Our engine, KQL | `attr.tickets: *` |
| Expected values, in this order | 38610994797076, 999999354, 1000000000 |
| Matching events | 38,611 |

Presto, SQL:

```sql
SELECT SUM(CLP_GET_BIGINT('attr.tickets')), MIN(CLP_GET_BIGINT('attr.tickets')), MAX(CLP_GET_BIGINT('attr.tickets')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.tickets') IS NOT NULL
```

KQL asks if the field exists, SQL if it isn't NULL. They differ only for a JSON null, which this field never has.

### F2

Rows match, but none has the aggregated field: COUNT(*) is large, COUNT(x) is 0, and SUM is NULL, not 0. The filter of LAB's Q2.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `COUNT(attr.reslen)`, `SUM(attr.reslen)` |
| Our engine, KQL | `id: 22419` |
| Expected values, in this order | 336293, 0, NULL |
| Matching events | 336,293 |

Presto, SQL:

```sql
SELECT COUNT(*), COUNT(CLP_GET_BIGINT('attr.reslen')), SUM(CLP_GET_BIGINT('attr.reslen')) FROM clp.default.mongodb WHERE id = 22419
```

### F6

A filter with AND, OR and NOT over numeric fields that matches only a handful of events: almost all of the time is spent on finding them. Each of the conditions changes the result.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.durationMillis)`, `MAX(attr.durationMillis)`, `SUM(attr.reslen)` |
| Our engine, KQL | `attr.durationMillis >= 100 AND (NOT attr.reslen: 45 OR attr.numYields > 0)` |
| Expected values, in this order | 124, 57762, 7076, 110699 |
| Matching events | 124 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.durationMillis')), MAX(CLP_GET_BIGINT('attr.durationMillis')), SUM(CLP_GET_BIGINT('attr.reslen')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.durationMillis') >= 100 AND (CLP_GET_BIGINT('attr.reslen') != 45 OR CLP_GET_BIGINT('attr.numYields') > 0)
```

`NOT attr.reslen: 45` only matches events that have the field, as `!=` in SQL does.

### F7

One comparison that matches 0.03 % of the events, with aggregates over another column and over the filtered one.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.message.ts_usec)`, `MIN(attr.message.ts_sec)`, `MAX(attr.message.ts_sec)` |
| Our engine, KQL | `attr.message.ts_sec > 1679490000` |
| Expected values, in this order | 53053, 26251171814, 1679490001, 1679494730 |
| Matching events | 53,053 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.message.ts_usec')), MIN(CLP_GET_BIGINT('attr.message.ts_sec')), MAX(CLP_GET_BIGINT('attr.message.ts_sec')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.message.ts_sec') > 1679490000
```

### F8

A filter on a column that every event has, which keeps 62 % of the events: the cost of evaluating a filter that saves little, compared with A3. It keeps half of the values of the aggregated column.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.snapshotId)`, `MIN(attr.snapshotId)`, `MAX(attr.snapshotId)` |
| Our engine, KQL | `id < 22414` |
| Expected values, in this order | 116295170, 1216665993830823, 2, 87162169 |
| Matching events | 116,295,170 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.snapshotId')), MIN(CLP_GET_BIGINT('attr.snapshotId')), MAX(CLP_GET_BIGINT('attr.snapshotId')) FROM clp.default.mongodb WHERE id < 22414
```

### V1

The filter reads the column that is aggregated and keeps about 1 % of its values: the typical question for slow operations.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.durationMillis)`, `MIN(attr.durationMillis)`, `MAX(attr.durationMillis)` |
| Our engine, KQL | `attr.durationMillis >= 2` |
| Expected values, in this order | 117198, 366425, 2, 7076 |
| Matching events | 117,198 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.durationMillis')), MIN(CLP_GET_BIGINT('attr.durationMillis')), MAX(CLP_GET_BIGINT('attr.durationMillis')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.durationMillis') >= 2
```

### T1

A time range of one hour without another filter. Archives outside of it should cost nothing.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.reslen)`, `MAX(attr.reslen)` |
| Our engine, KQL | `*` |
| Our engine, time range | 1679461200000 to 1679464799999 ms, both included (2023-03-22 05:00:00.000 to 05:59:59.999 UTC) |
| Expected values, in this order | 37041237, 72513751, 304 |
| Matching events | 37,041,237 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.reslen')), MAX(CLP_GET_BIGINT('attr.reslen')) FROM clp.default.mongodb WHERE t."$date" BETWEEN TIMESTAMP '2023-03-22 05:00:00.000' AND TIMESTAMP '2023-03-22 05:59:59.999'
```

The literals have no time zone, so the session must use UTC. Both ends are included.

### T2

A narrow time range together with a filter on a value: few events match, so the fixed costs of a query and of each archive dominate.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `SUM(attr.durationMillis)`, `MAX(attr.durationMillis)`, `MIN(attr.reslen)`, `MAX(attr.reslen)` |
| Our engine, KQL | `attr.durationMillis >= 1` |
| Our engine, time range | 1679464800000 to 1679465399999 ms, both included (2023-03-22 06:00:00.000 to 06:09:59.999 UTC) |
| Expected values, in this order | 72015, 72771, 249, 45, 45 |
| Matching events | 72,015 |

Presto, SQL:

```sql
SELECT COUNT(*), SUM(CLP_GET_BIGINT('attr.durationMillis')), MAX(CLP_GET_BIGINT('attr.durationMillis')), MIN(CLP_GET_BIGINT('attr.reslen')), MAX(CLP_GET_BIGINT('attr.reslen')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.durationMillis') >= 1 AND t."$date" BETWEEN TIMESTAMP '2023-03-22 06:00:00.000' AND TIMESTAMP '2023-03-22 06:09:59.999'
```

As for T1.

### E1

The column exists in every archive, but no value passes the filter: COUNT is 0, and the others are NULL.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(*)`, `COUNT(attr.durationMillis)`, `SUM(attr.durationMillis)`, `MIN(attr.durationMillis)`, `MAX(attr.durationMillis)` |
| Our engine, KQL | `attr.durationMillis > 1000000` |
| Expected values, in this order | 0, 0, NULL, NULL, NULL |
| Matching events | 0 |

Presto, SQL:

```sql
SELECT COUNT(*), COUNT(CLP_GET_BIGINT('attr.durationMillis')), SUM(CLP_GET_BIGINT('attr.durationMillis')), MIN(CLP_GET_BIGINT('attr.durationMillis')), MAX(CLP_GET_BIGINT('attr.durationMillis')) FROM clp.default.mongodb WHERE CLP_GET_BIGINT('attr.durationMillis') > 1000000
```

### M1

A field that is an integer in 10,404,469 events and a string in 4, and a field with negative values only. The strings must be left out, not converted and not an error.

| | |
| --- | --- |
| Our engine, aggregates | `COUNT(attr.writeConcern.w)`, `SUM(attr.writeConcern.w)`, `SUM(attr.replOpTime.t)`, `MIN(attr.replOpTime.t)` |
| Our engine, KQL | `*` |
| Expected values, in this order | 10404469, 10404469, -5202241, -1 |
| Matching events | 186,287,600 |

Presto, SQL:

```sql
SELECT COUNT(CLP_GET_BIGINT('attr.writeConcern.w')), SUM(CLP_GET_BIGINT('attr.writeConcern.w')), SUM(CLP_GET_BIGINT('attr.replOpTime.t')), MIN(CLP_GET_BIGINT('attr.replOpTime.t')) FROM clp.default.mongodb
```

4 events have a string in `attr.writeConcern.w`. They must count as NULL.

## 6. Configuration of our engine

### 6.1 Architecture

A client process stays open and takes one query after the other. For each query it reads the types of the fields and the list of archives from CLP's metadata database, and submits one job to Spider with one task per archive. A Spider worker container has two processes: the execution manager gets tasks from the scheduler, and the task executor runs them. For each task, the executor calls a C++ library that contains CLP's archive reader and Velox. `clp_s` parses the KQL, skips archives and tables that can't match, and decompresses the tables that are needed. Velox filters the rows and aggregates them. The partial results of all archives are combined by aggregators in Spider's storage service, where the client reads the final values.

- **There is no SQL.** The client takes the aggregates and the KQL filter directly. It doesn't use CLP's API server or its query queue.
- **Velox reads the decompressed columns in place** where their form and alignment allow it. Other values are copied.
- **Tables without a needed column aren't decompressed.** Their number of rows comes from the archive's metadata. For `COUNT(*)` without a filter (A1), no table is decompressed.

### 6.2 Row filters

| Mode | What filters the rows | Use |
| --- | --- | --- |
| `velox` (default) | Velox. `clp_s` still chooses archives and tables by the KQL | The results in section 1 |
| `clp-s` | `clp_s`. Velox only aggregates. Every table that can match is decompressed | Only for comparison. It is closer to what the connector does |

### 6.3 Versions and settings

| | |
| --- | --- |
| CLP | Branch `velox-aggregation-benchmark` of the fork, based on `649bf0ed` |
| Spider | `2e303f7a` of the fork, based on `fc50d33a`. The aggregators aren't in Spider's main branch |
| Velox | `1d9c83a941f569adbccb091bd4772ee9f3cd6a01`, the revision in the Presto commit that the connector is built against |
| CPU flags of Velox | `-mavx2 -mfma -mavx -mf16c -mlzcnt -mbmi2`, the `avx` target, which is also the connector's default for x86-64 |
| Images and hashes of the binaries | Written into each result line, `components/clp-velox/bench/results`. `libclp_velox.so` has the SHA-256 `57adaf0ada73e2686123e49b911a3ee324f7510e47303fae01f899c6f70f66ea`. Your build has another hash, because the library contains the paths of its source files. The measurements ran before the code was committed, so these lines name the base revisions of CLP and Spider. The sources were the same as in the branches |
| Database | MariaDB 10.11.16 |

| Setting | Value | Where |
| --- | --- | --- |
| Workers | `spider.worker.pools.general.replicas: 8`, the two other pools 0 | `components/clp-velox/bench/dataset/deployment.sh` |
| CPU and memory of the containers | Section 2, set with `docker update`. The workers are restarted afterwards, so that they see one CPU | `components/clp-velox/bench/runner/adapters/clp_velox.py` |
| Polling interval of the client | 1 ms. The client's default is 20 ms, which would add up to 20 ms to each time | Same file |
| Retention of archives | Off | `components/clp-velox/bench/dataset/deployment.sh` |
| Everything else in CLP and Spider | Default | |

**A setting that we added and left off:** `velox_aggregation.max_free_memory` in `clp-config.yaml` is the number of bytes of freed memory that a task executor may keep for the next task. The default 0 leaves the allocator unchanged, and all results here use it. With 64 MiB, A2, F2 and F8 were 13 to 14 % faster and T1 6 %, but 11 of the 16 queries were 15 to 41 % slower.

## 7. Configuration of Presto

All files are in `components/clp-velox/bench/presto`. `cluster.sh` generates the configuration, so it is the place to look for exact values. The layout follows the integration tests of the connector at `cbe063b`.

### 7.1 Images

| Part | Tag | Digest |
| --- | --- | --- |
| Connector, both plugins | `ghcr.io/y-scope/clp-plugin-presto-connector:0.1.0-SNAPSHOT`, as of 2026-12-26 | `sha256:1ea0704e3ef2352f4f1b5f945152566da6f5104cef382c8e992b28887b2ee3cc` |
| Coordinator | `prestodb/presto:0.299` | `sha256:52495a126cf2a6bc7ffce736b2dcb081144c216185f5685881755d880007afbc` |
| Workers | `prestodb/presto-native:0.299` | `sha256:a4bc7ffc03cbaf689a120cbec91d4e644529bf6c47b1cb15dac6729e2e178249` |
| Metadata database | `mariadb:10.11.16` | `sha256:8a99982dced50264560fd8ada91aa34c276636bc02713f01f252c540930f9915` |

**The connector's image doesn't state its source revision.** Statements about its code in this document refer to `cbe063b`, the version that we read. This version builds CLP `d83131f6`. `components/core` is identical in `d83131f6` and `649bf0ed`, on which our engine is based.

### 7.2 Settings

These are all settings that we set, except `node.properties`, which only has the names of the nodes and the data directory of the coordinator. Everything else is at its default.

**Containers**

| | Coordinator | Each of the 8 workers | Database |
| --- | --- | --- | --- |
| CPUs | 8 to 15, shared with the database and the client | One of 0 to 7 (`cpuset`), and `cpus: 1` | 8 to 15 |
| Memory limit, no swap | 2 GB | 512 MB | 512 MB |

**Coordinator, `config.properties`**

| Setting | Value | Reason |
| --- | --- | --- |
| `coordinator`, `discovery-server.enabled` | `true` | One coordinator with the discovery service |
| `discovery.uri`, `http-server.http.port` | `http://coordinator:8080`, `8080` | |
| `node-scheduler.include-coordinator` | `false` | The connector can only read in native workers |
| `presto.version` | `clp-bench` | Must be the same on all nodes |
| `native-execution-enabled` | `true` | From the connector's integration tests, as are the next six |
| `optimizer.optimize-hash-generation` | `false` | |
| `regex-library` | `RE2J` | |
| `use-alternative-function-signatures` | `true` | |
| `inline-sql-functions` | `false` | |
| `nested-data-serialization-enabled` | `false` | |
| `use-connector-provided-serialization-codecs` | `true` | |

`jvm.config`: `-Xms1024m -Xmx1024m -XX:+UseG1GC -XX:+ExitOnOutOfMemoryError -Djdk.attach.allowAttachSelf=true`

**Coordinator, catalog `clp.properties`**

| Setting | Value |
| --- | --- |
| `connector.name` | `clp` |
| `clp.metadata-db-url`, `-name`, `-user`, `-password` | The MariaDB container, database `clp-db` |
| `clp.metadata-table-prefix` | `clp_` |
| `clp.metadata-refresh-interval` | 60, the default |
| `clp.metadata-expire-interval` | 600, the default |

**Workers, `config.properties`**

| Setting | Value | Reason |
| --- | --- | --- |
| `task.max-drivers-per-task` | `1` | One driver for the one CPU |
| `system-memory-gb`, `query-memory-gb` | `1` | The smallest possible value, since they are whole GB |
| `async-data-cache-enabled` | `false` | The connector reads the archives itself and doesn't use Velox's data cache |
| `runtime-metrics-collection-enabled`, `register-test-functions` | `false` | From the connector's integration tests |
| `shutdown-onset-sec` | `1` | Same. Only for stopping |
| `plugin.dir` | `/opt/presto-server/plugin/clp` | |
| `presto.version`, `discovery.uri`, `http-server.http.port` | `clp-bench`, `http://coordinator:8080`, `7777` | |

`velox.properties` is empty. The worker's catalog has `connector.name=clp` and `clp.storage-type=fs`. The archives are mounted read-only from the local disk.

**Metadata database:** MariaDB with the tables of the CLP deployment that made the archives (datasets, archives, column metadata). Started with `--innodb-buffer-pool-size=64M --performance-schema=OFF`.

**Session:** catalog `clp`, schema `default`, time zone UTC. No session properties.

### 7.3 The `CLP_GET_BIGINT` override

A1 and A2 run with plain SQL. The other 14 queries use a field below `attr`. As plain SQL, such as `SUM(attr.durationMillis)`, all of them fail:

```
NOT_SUPPORTED: Failed to parse type [activeIndexBuilds bigint]. Type not registered.
```

- **Reason:** the connector exposes `attr` as one nested `ROW` type with all of its fields. 36 fields of this dataset, all below `attr.timeStats`, have a space in their name, such as `after activeIndexBuilds`. The coordinator sends the type to the worker without quotes. The worker takes `after` as the name and can't parse the rest. This happens for each query that uses any field below `attr`.
- **What we do:** we write `CLP_GET_BIGINT('attr.x')` instead of `attr.x`, and change nothing else. The `ROW` type is then never sent. Missing fields and values of other types are NULL, as in our engine. The expected values are the same.
- **M1 needs the function anyway** for `attr.writeConcern.w`, which has integers and strings.
- **Effect on the time:** with a plain `attr.x`, the connector creates all fields of `attr` for each batch, whatever the query needs (`ClpDataSource::addFieldsRecursively`). We therefore expect the function to be faster than plain SQL, not slower. There is no controlled measurement of this.

### 7.4 Please check

**What Presto does with the queries,** from `EXPLAIN` and from the statistics of a check run. Please tell us if you expect something else:

- **The connector filters the rows, with `clp_s`.** All filters are pushed down completely as KQL. No plan has a filter operator left. In our engine, Velox filters the rows by default.
- Only the needed fields are read, and partial aggregation runs on the workers. One worker also runs the final aggregation over 8 rows.
- There is **one split per archive.** 66 splits give six workers 8 splits and two workers 9. T1 has 40 splits and T2 has 29, because the connector excludes archives by time range.

**Questions for the reviewers:**

1. **Is `CLP_GET_BIGINT` the right way to write these queries?** Is there a better way around the field names with spaces, or a fix in the connector?
2. **Which source revision is the image with the digest above built from?** Should we use another image?
3. **Scheduler:** all of its settings are at their defaults. We didn't tune `node-scheduler.max-splits-per-node` or anything else. Splits are spread by number, not by size, and 66 isn't a multiple of 8, so the workers don't finish together. In our engine, a worker gets its next task when it is free. Would other settings be better?
4. **Is one split per archive right,** or can an archive be split further?
5. **8 workers with one CPU and one driver each:** we chose this to match the 8 Spider workers. A usual deployment would have one worker with 8 drivers. Would that be noticeably faster?
6. **Memory:** is the limit of a worker enough? With 1 GB instead of 512 MB, a second session of Presto took the same time (+0.2 % on average, -5 to +4 % for a single query). `system-memory-gb` and `query-memory-gb` can't be below 1, so Velox doesn't know the smaller limit of the container. The heap of the coordinator is 1 GB.
7. **Metadata cache:** the coordinator caches tables and columns for 60 s, the connector's default. The first query after that reads 383 column entries from the database again, and this counts in its time. The list of archives is read for every query. Our client reads types and archives for every query and caches nothing.
8. **Warm-up:** is it enough for Java's compiler in the coordinator? With the rounds of section 2, each query has run 7 times before the first hot run that counts.
9. **Tables without a needed column:** can the connector skip them, or take their number of rows from the metadata? This makes the largest difference in section 1.
10. **Are the coordinator settings above still the recommended ones** for native workers with 0.299?

**Known differences between the two sides,** so that you can judge them:

| Difference | In favour of |
| --- | --- |
| Presto parses SQL and plans the query. Our client gets the aggregates and KQL directly | Our engine |
| Presto's final aggregation runs on a worker's CPU. Ours runs in Spider's storage, on CPUs 8 to 15. It combines one row per worker in Presto, and one per archive in ours | Our engine |
| Our engine only does what these queries need. Presto is a general engine | Our engine |
| Our engine was developed with these queries as its test cases. Presto was only configured, not tuned | Our engine |
| Each Spider worker has two processes on its CPU. Tasks are started and reported one by one, and their results are stored through Spider's storage service | Presto |
| `CLP_GET_BIGINT` avoids creating all fields of `attr` | Presto, compared with plain SQL |

**An archive that can't be opened counts as empty in the connector,** without an error (`ClpArchiveCursor::loadSplit`, for archives on a file system). We check the checksums of the archives before each session, and every value in every run.

## 8. How to reproduce

We ran all of this section from empty directories with fresh clones, on the machine of section 2. All steps worked, and all values were as expected. Sections 8.2 and 8.4 to 8.7 ran with clones of the two public branches. The geometric means of the times were within 1 % of section 1, for both of our row filters and for Presto. Section 8.3 ran before the branches were public, with the same changes as patches. **Nobody has repeated the steps on another machine yet.** What we did differently:

- `mongodb.tar.gz` was already there, and so were the tools of section 8.1.
- We set `TAG` and `SPIDER_TAG`, to keep the images of earlier builds.
- For the memory of the Windows host, builds had a memory limit, and the raw logs were dropped from the page cache during the ingestion.

| Step | Time here |
| --- | --- |
| 8.3, build of the unmodified CLP | 17 minutes with 3 parallel compiler processes |
| 8.3, from the raw logs to checked archives | 12 minutes |
| 8.4, Spider's images | 5 minutes with 4 parallel jobs |
| 8.4, Velox, CLP and its images | 40 minutes with 3 parallel compiler processes, of which the library with Velox takes 26 |
| 8.5, main session | 7 minutes |
| 8.6, check of the values and Presto's session | 10 minutes, without pulling the images |

### 8.1 What you need

- Linux on x86-64 with AVX2, and 16 CPUs. With fewer CPUs, give `runner/session.sh` other `--worker-cpus` and `--control-cpus`, the same ones for both engines. `runner/all.sh main` always uses 0 to 7 and 8 to 15. `presto/check.py` needs `WORKER_CPUS` and `CONTROL_CPUSET` in the environment and `--workers` instead.
- Docker Engine with Compose and Buildx, cgroup v2 and the systemd cgroup driver. Buildx must use its default `docker` driver, because one image is built on another local image. The runner finds the processes of a container below `/sys/fs/cgroup/system.slice`, so Docker Desktop and rootless Docker aren't supported.
- No other running container during a measurement.
- Ubuntu 22.04 with what CLP needs to build. `docs/src/dev-docs/building-package.md` has the list: Python 3.10 with `python3-dev` and `python3-venv`, [Task](https://taskfile.dev), [uv](https://docs.astral.sh/uv/), and the packages that `components/core/tools/scripts/lib_install/ubuntu-jammy/install-all.sh` installs.
- For Velox and the scripts here also: GCC 11, CMake 3.28 or newer, `git`, `curl`, `java`, `rsync`, `bc`, `libcurl4-openssl-dev`, `libssl-dev`, `zlib1g-dev`, and filled package lists (`sudo apt-get update`). `components/clp-velox/README.md` has the list for Velox.
- A Rust toolchain with `cargo` in the `PATH`. We used Rust 1.100.1. `pigz` is optional.
- Free disk space: 70 GB for the raw logs and the ingestion, 28 GB for the two builds of CLP, and 4.3 GB for Presto's images.
- 16 GB of memory for the ingestion, and 2.5 GB for each parallel job when Velox is built.
- Internet access during the builds.

### 8.2 Get the code

Both repositories must be next to each other, because `Cargo.toml` in CLP refers to `../spider`:

```bash
git clone --recurse-submodules --branch velox-aggregation-benchmark https://github.com/LinZhihao-723/clp.git clp
git clone --recurse-submodules --branch task-graph-aggregators https://github.com/LinZhihao-723/spider.git spider
export BENCH=$PWD/clp/components/clp-velox/bench
export WORK=<directory with 100 GB of free space>
export MONGODB_TAR=$WORK/mongodb.tar.gz ARCHIVES=$WORK/archives BENCH_WORK=$WORK/tmp
```

- Run all commands of this section in one shell, because later steps need these variables.
- `components/clp-velox/bench` must stay where it is, because its scripts look for the CLP code three levels above.

### 8.3 Make the archives

The archives were made with an unmodified CLP. Build its package and worker image in a separate checkout:

```bash
git clone --recurse-submodules https://github.com/y-scope/clp.git clp-ingest
cd clp-ingest
git checkout 649bf0ed7ac5374dbdf48a58b2c75862c26a754a
git submodule update --init --recursive
export CLP_CPP_MAX_PARALLELISM_PER_BUILD_TASK=3
task package
task docker-images:spider-worker
docker tag "$(cat build/clp-spider-worker-image.id)" clp-spider-worker:ingest
export CLP_REVISION=649bf0ed7ac5374dbdf48a58b2c75862c26a754a
export CLP_PACKAGE=$PWD/build/clp-package WORKER_IMAGE=clp-spider-worker:ingest CLP_S=$PWD/build/core/clp-s
cd ..
```

Then run all steps, from the download to the checked archives:

```bash
"$BENCH/dataset/all.sh"
```

- **`TARGET_ARCHIVE_SIZE` is 1 GiB by default here.** Don't change it, see section 4.1.
- The download step wasn't tested, because Zenodo refuses connections from our network with HTTP 403. If this happens to you, copy the file to `$MONGODB_TAR` from another machine. The script checks its SHA-256.
- To continue after a failed step, give its name: `all.sh compress`. The names are in the file.
- At the end, `$ARCHIVES/versions.txt` must say about 66 archives. Our second ingestion gave 66 again, with 210 bytes more in total. The end-to-end times on both sets were within 5 %, except A1 (13 % slower) and T2 (9 % faster) with the default row filter. These are short queries whose single runs differ by more than 10 % anyway.
- `"$BENCH/dataset/extract.sh" remove` deletes the raw logs again, 65 GB.

### 8.4 Build our engine

```bash
"$BENCH/integration/build-spider-images.sh" spider
"$BENCH/integration/build-images.sh" "$WORK/build"
```

- **The first script** builds Spider's three images, with the Rust version of CLP's toolchain (1.100.1 when we measured). `task docker:build` in Spider would take the newest stable Rust.
- **The second one** builds the library with Velox, the CLP package and the worker image. At the end it prints the IDs of all images.
- `JOBS` is the number of parallel compiler processes, 3 by default. On our machine with 23.5 GiB, builds of Velox with more were killed twice because the host ran out of memory.

### 8.5 Measure our engine

```bash
export BUILD=$WORK/build CLP_S=$PWD/clp/build/core/clp-s
"$BENCH/runner/all.sh" "$WORK/results" main
```

`main` is the session behind section 1. To repeat the check for drift after Presto, run `"$BENCH/runner/session.sh" "$WORK/results/drift-8.jsonl" A1 F8 T2`. It starts a deployment, loads the archives, runs all rounds and removes the deployment. Without `main`, the script also measures other numbers of workers and comparisons with the `clp-s` command, about one hour in total. The comparisons need the built oracle (`components/clp-velox/bench/oracle/run.sh` builds it, as does the ingestion).

### 8.6 Measure Presto

This needs the archives of section 8.3, but not sections 8.4 and 8.5.

```bash
mkdir -p "$WORK/results"
"$BENCH/presto/cluster.sh" setup                                  # checks the archives, pulls the images by digest
"$BENCH/presto/session.sh" "$BENCH/presto/check.py" --plans "$WORK/plans.txt"   # checks all values, writes the plans
"$BENCH/runner/session.sh" "$WORK/results/presto-8.jsonl" --engine presto        # the measurement
"$BENCH/presto/cluster.sh" teardown                               # removes containers and volumes, keeps the images
```

The third command is the one behind section 1. It starts and stops the cluster itself.

### 8.7 Results

```bash
"$BENCH/runner/report.py" "$WORK/results"
```

It prints all tables, and refuses to if any run had a wrong value. **Our own result files** are in `components/clp-velox/bench/results`, compressed with gzip: `main-8` (our engine), `presto-8`, `drift-8`, and `presto-8-1g`, the Presto session with 1 GB for each worker. This prints their tables:

```bash
gunzip --keep "$BENCH"/results/*.gz
"$BENCH/runner/report.py" "$BENCH/results"
```

- For Presto it prints `UNTESTED ADAPTER`, because the adapter was only marked as tested after these sessions had succeeded.
- Its memory table has the resident memory of the processes, up to 502 MiB for a Presto worker. This includes shared pages that the kernel doesn't count for the worker's container, so it is higher than the peak in section 2.

The result files have one JSON object per run, with images, settings, CPUs, limits, time, values and verdict. `components/clp-velox/bench/README.md` describes the format. To repeat a session, delete its result file and its directory below `$BENCH_WORK/sessions`.

## 9. Known limits

- **One machine, and a virtual one** (WSL2). Expect other absolute times, and maybe other ratios.
- **Integers only.** Nothing here says anything about floating point numbers, strings, arrays, `GROUP BY`, joins, or queries that return events.
- **One query at a time.** Concurrent queries weren't measured.
- **Small data on disk.** All archives together have 352 MB and fit into the page cache. Archives on S3 weren't measured.
- **The engines ran one after the other,** not alternating. A slow change of the machine could look like a difference between them. The repeated queries of section 2 are there to detect this.
- **Differences below about 5 % mean nothing.** Repeated sessions of our engine differed by that much, and those of the short queries A1 and T2 by up to 13 %.
- **Our engine is a proof of concept.** It supports `COUNT`, `SUM`, `MIN` and `MAX` on numbers and timestamps, up to 8 aggregates per query, with archives on a file system only.
- **The sums are small enough for a DOUBLE to be exact** (below 2^53), and none overflows. The queries wouldn't notice an engine that adds in DOUBLE.
- **These numbers can't be compared with LAB's.** LAB has other queries, other archives and another machine.
