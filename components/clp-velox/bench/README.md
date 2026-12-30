# Benchmark: aggregations over LAB's MongoDB dataset

16 queries with SUM, MIN, MAX and COUNT over the 186,287,600 events of the MongoDB dataset of [Log Archival Bench](https://github.com/y-scope/log-archival-bench) (LAB, `b986094`). Any engine that reads the same archives can run them.

Paths here are relative to this directory, and the commands run in `components/clp-velox`, its parent.

| Part | State |
| --- | --- |
| Queries with KQL, Presto SQL and exact expected results: `queries.json` | done |
| Oracle, which computes the expected results from the raw logs without CLP: `oracle/` | done |
| Dataset, from the raw logs to checked archives with metadata: `dataset/` | done, 66 archives |
| Runner, adapter for our engine, comparisons with `clp-s`, tables: `runner/` | done, results in [REPORT.md](REPORT.md#1-what-was-compared-and-the-results) |
| Adapter for Presto: `runner/adapters/presto.py` | done, results in [REPORT.md](REPORT.md#1-what-was-compared-and-the-results), setup in `presto/README.md` |
| Raw results: `results/` | The result lines of the four sessions in [REPORT.md](REPORT.md#87-results), compressed |
| Queries with GROUP BY and COUNT(DISTINCT), also 1,000 at once: `grouping/` | A benchmark of its own, see [grouping/README.md](grouping/README.md) |

**The dataset has integers only.** The full profile finds 177 numeric fields and not one floating point number. So the benchmark covers BIGINT, and says nothing about DOUBLE: neither its speed nor NaN, infinity, rounding, or sums that depend on the order of the archives. Tests on small generated archives cover those cases.

## Important: raise the target archive size to 1 GiB

**The benchmark uses 66 archives, made with `archive_output.target_archive_size` at 1 GiB. You must raise it: CLP's default of 256 MiB gives 260 archives**, and results from those can't be compared with the ones here.

- **The scripts here set it** (`TARGET_ARCHIVE_SIZE` in `config.sh`, 1073741824 by default).
- **With a CLP deployment of your own,** put this into `etc/clp-config.yaml` before you start CLP and compress the logs. Leave all other settings of `archive_output` at their defaults:

  ```yaml
  archive_output:
    target_archive_size: 1073741824  # 1 GiB instead of the default 268435456 (256 MiB)
  ```

  If the file already has `archive_output:`, add only the second line there. If CLP is running, restart it. Then compress all 260 files in one job, with `--timestamp-key 't.$date'`.
- **Why:** CLP fills a compression task with raw files until it reaches the target, and each task writes at least one archive. All raw files but the last (58 MB) are just above 256 MiB, by 1 to 1,065 bytes. With the default, each file therefore fills a task alone: 260 archives. With 1 GiB, four files go into one task: 65 tasks.
- **Why 66 archives from 65 tasks:** the package also gives each `clp-s` run a limit for the encoded data, 288 MiB (`target_segment_size` + `target_dictionaries_size`). One of the 65 tasks reached it after 1,059,515,375 of its 1,073,742,527 bytes and wrote the rest as a second, small archive. Its files end in `T07-24-18`, `T08-27-05`, `T08-35-02` and `T11-50-17`.
- **The saved archives are the reference for comparing engines.** A new ingestion can group the files differently, because CLP takes them in the order in which the file system lists the directory, without sorting them. That order decides which four files share a task, and so also whether a task reaches the limit. The count can differ a little on another machine. So give every engine the same saved archives, and check them with `SHA256SUMS` first.
- **Check it:** `check-metadata` prints the number of archives, and so does `versions.txt` next to the finished archives.

**The LAB setup has 65 archives, but not the same ones.** LAB joins all files into one, in the order of their names and so of time (`scripts/download_all.py`), and makes one `clp-s` run over it with `--target-encoded-size 268435456`. That limits the encoded data, not the raw logs. `target_archive_size` counts raw logs and decides which files go into one task.

## Steps

Set these variables, or change the defaults in `config.sh`:

| Variable | Meaning |
| --- | --- |
| `MONGODB_TAR` | LAB's `mongodb.tar.gz`, 1.6 GB. Default: `~/log-data/mongodb.tar.gz` |
| `ARCHIVES` | Where the finished archives go. Default: `~/log-data/mongodb-clp-archives-1gib` |
| `TARGET_ARCHIVE_SIZE` | CLP's `archive_output.target_archive_size` in bytes. Default here: 1073741824 (1 GiB). CLP's default gives 260 archives, see above |
| `COLUMN_STREAM_MIN_TABLE_SIZE` | CLP's `archive_output.column_stream_min_table_size` in bytes: tables of at least this size get a compressed stream for each column, so that a query reads only the columns it needs. 0: all tables. Default: not set, the format of round one. Needs a CLP with this setting, and queries need a library that reads archive format 0.8.0. `compress` prints the format of the archives |
| `INGEST_WORKERS` | Compression tasks at the same time. Default: 8. It doesn't change which files share a task. One `clp-s` needs up to 0.42 GB with four files per task, plus the page cache of the raw logs |
| `BENCH_WORK` | Temporary files, about 80 GB. Default: `~/clp-velox-bench/work` |
| `CLP_PACKAGE`, `WORKER_IMAGE` | A CLP package directory (`task package`) and its image with the Spider worker (`task docker-images:spider-worker`), both from CLP `649bf0ed` |
| `CLP_S` | A `clp-s` binary of the same revision. It only decompresses and counts, for the checks |

```bash
bench/dataset/all.sh            # everything, from the raw logs to checked archives
bench/dataset/all.sh compress   # the same, starting at a step
bench/dataset/all.sh new start  # only the steps from `new` to `start`
```

| Step | What it does | Alone |
| --- | --- | --- |
| `fetch` | Checks the SHA-256 of the raw logs. Downloads them from Zenodo if they are missing, and stops with a message on HTTP 403. **The download was never run,** because Zenodo refused connections from our network | `dataset/fetch.sh` |
| `oracle` | Builds the oracle, computes the profile and the expected results, and fails if they differ from `queries.json` | `oracle/run.sh` |
| `extract` | Unpacks the logs and compares them with `dataset/manifest.tsv` | `dataset/extract.sh` |
| `new`, `start`, `stop` | A CLP deployment of its own, with its state in `BENCH_WORK` | `dataset/deployment.sh` |
| `compress` | One compression job into the dataset `mongodb`, with the timestamp key `t.$date` and CLP's default settings except the target archive size and, if set, the column streams | `dataset/compress.sh` |
| `check-metadata` | Compares the database with the files, the number of events and the time range | `dataset/check-metadata.sh` |
| `check-archives` | Decompresses every archive and computes all 16 queries from the text again | `dataset/check-archives.sh` |
| `check-kql` | Compares the KQL of each query with the oracle, through the count of `clp-s` | `dataset/check_kql.py` |
| `save` | Copies archives, metadata, versions and checksums to `ARCHIVES` | `dataset/save.sh` |
| `check-presto-metadata` | Loads the saved metadata into an empty database and runs the connector's own SQL on it | `dataset/check-presto-metadata.sh` |

On 2026-12-26 all steps ran in one go from fresh clones, with a new build of the unmodified CLP: 66 archives, 351,723,393 bytes, every check passed, 12 minutes. The saved archives come from an earlier run, which also gave 66. Nobody has run it on another machine yet.

Needed: Linux, Docker with Compose, Python 3.10, a Rust toolchain, `pigz` (optional, faster), `bc`, 8 CPUs, 16 GB of memory.

## Measure

`Cargo.toml` in CLP refers to `../spider`, a Spider with aggregators. Clone both repositories next to each other, with these directory names:

```bash
git clone --recurse-submodules --branch velox-aggregation-benchmark https://github.com/LinZhihao-723/clp clp
git clone --recurse-submodules --branch task-graph-aggregators https://github.com/LinZhihao-723/spider spider
```

The Spider commit that belongs to this branch is `2e303f7a9a6d5024fdc30cb91f667b161e93fc3e`.

After the dataset is there, these commands build the images, and measure our engine and the comparisons with `clp-s`:

```bash
bench/integration/build-spider-images.sh ../../../spider    # once, 5 minutes
bench/integration/build-images.sh <build directory>    # 40 minutes from an empty build/
cargo build --release --locked --manifest-path bench/oracle/Cargo.toml    # the oracle, only for C3 and C4
export BUILD=<build directory> CLP_S=<CLP checkout>/build/core/clp-s
bench/runner/all.sh <results directory>                # about one hour, or only some parts: main forms scaling clp-s library
bench/runner/report.py <results directory>             # the tables
```

The images get the tags `aggregator` (Spider) and `velox` (CLP). Set `SPIDER_TAG` and `TAG` for all commands to use others, for example to keep the images of an earlier build. `JOBS` is the number of parallel compiler processes, 3 by default. Velox needs about 2.5 GB of memory for each.

One session, for example a few queries with 4 workers:

```bash
bench/runner/session.sh results.jsonl --worker-cpus 0-3 --cold 0 --hot 5 A1 F8 T2
```

| Setting | Meaning |
| --- | --- |
| `--worker-cpus`, default `0-7` | One worker for each CPU, pinned to it |
| `--control-cpus`, default `8-15` | Everything else of the engine, and the runner |
| `--worker-memory`, default `512m` | Limit of each worker, page cache included |
| `MAX_FREE_MEMORY` (environment) | `velox_aggregation.max_free_memory` of our engine in bytes, 0 to 2147483647. Default: CLP's own, 0, which leaves the allocator unchanged. With 64 MiB, the queries that read all tables (A2, F2, F8, T1) were 6 to 14 % faster, and 11 of the other 12 were 15 to 41 % slower |
| `--cold 3`, `--warm-up 3`, `--hot 5` | Rounds. `--seed` sets their order |
| `--clients 8` | So many processes send the same query at the same moment, hot only. Needs enough `--worker-memory`: Presto's workers were killed at 512 MB and 1 GB with 8 clients |
| `--engine`, `--variants`, `--forms` | See `runner/run.py --help` |
| `RUN` (`all.sh`) | Put in front of each session, e.g. a lock and a memory limit. The lock is then held from before the deployment starts until it is stopped |
| `SPIDER_REVISION` | Written into the results. Default: the commit of the Spider checkout next to CLP's |

- **No other container may run.** The runner refuses to start otherwise.
- A session leaves its state and the logs of all containers in `$BENCH_WORK/sessions/<name of the results file>`, and removes its containers and volumes. To repeat a session, delete that directory and the results file.
- `runner/cpu_speed.py` shows if the CPUs are alike. Run it once on a new machine, because each worker is pinned to one CPU.

## Queries

`queries.json` is the only source. For each query it has the purpose, the aggregates, the KQL filter, the time range (both ends included), the SQL for Presto, what could differ between the two forms, and the expected result.

| ID | Aggregates | Filter | Matching events | What it shows |
| --- | --- | --- | --- | --- |
| A1 | `COUNT(*)` | none | 186,287,600 | Lower bound: no column is read |
| A2 | `SUM(id)` | none | 186,287,600 | One aggregate, a value in every event |
| A3 | `COUNT(*)`, and all four over `attr.snapshotId` | none | 186,287,600 | A field in 29 % of the events |
| A4 | `SUM(attr.durationMillis)` | none | 186,287,600 | A field in 5 % of the events |
| A5 | 8 aggregates over 4 fields | none | 186,287,600 | More columns, compared with A4 |
| A6 | all four over `attr.data.dataSize` | none | 186,287,600 | A field in 541 events; values above 32 bits |
| F1 | `SUM`, `MIN`, `MAX` of `attr.tickets` | field exists (LAB Q1) | 38,611 | What a filter saves for a rare field |
| F2 | `COUNT(*)`, `COUNT` and `SUM` of `attr.reslen` | `id` = 22419 (LAB Q2) | 336,293 | Events match, but none has the field: 0 and NULL |
| F6 | `COUNT(*)`, `SUM` and `MAX` of `attr.durationMillis`, `SUM(attr.reslen)` | `attr.durationMillis` >= 100, AND (`attr.reslen` is not 45 OR `attr.numYields` > 0) | 124 | Several conditions with AND, OR and NOT, and almost nothing matches. The time is spent on finding the events |
| F7 | `COUNT(*)`, `SUM(attr.message.ts_usec)`, `MIN` and `MAX` of `attr.message.ts_sec` | `attr.message.ts_sec` > 1679490000 | 53,053 | A selective filter on one field, 0.03 % of the events |
| F8 | `COUNT(*)`, `SUM`, `MIN`, `MAX` of `attr.snapshotId` | `id` < 22414 | 116,295,170 | A filter that keeps 62 % of the events, compared with A3, and half of the 54,527,795 values of `attr.snapshotId` |
| V1 | `COUNT(*)`, `SUM`, `MIN`, `MAX` of `attr.durationMillis` | `attr.durationMillis` >= 2 | 117,198 | The filter reads the aggregated field |
| T1 | `COUNT(*)`, `SUM` and `MAX` of `attr.reslen` | 05:00 to 06:00 UTC | 37,041,237 | Archives outside of the range should cost nothing |
| T2 | `COUNT(*)`, `SUM` and `MAX` of `attr.durationMillis`, `MIN` and `MAX` of `attr.reslen` | 10 minutes, and `attr.durationMillis` >= 1 | 72,015 | Few events match, in 10 of 66 archives, and 29 are in the time range. Fixed costs dominate |
| E1 | `COUNT(*)`, and all four over `attr.durationMillis` | `attr.durationMillis` > 1,000,000 | 0 | Nothing matches: 0 and NULL |
| M1 | `COUNT` and `SUM` of `attr.writeConcern.w`, `SUM` and `MIN` of `attr.replOpTime.t` | none | 186,287,600 | A field with 4 strings among 10,404,469 integers, and negative values |

Expected results, in the order of the aggregates in `queries.json`:

| ID | Result |
| --- | --- |
| A1 | 186287600 |
| A2 | 97106390114479 |
| A3 | 186287600, 54527795, 2432762592223816, 2, 87162169 |
| A4 | 1519047 |
| A5 | 9257993, 1519047, 7076, 5137347493, 38, 1993, 9257537, 10316377 |
| A6 | 541, 573428237260, 0, 5839398004 |
| F1 | 38610994797076, 999999354, 1000000000 |
| F2 | 336293, 0, NULL |
| F6 | 124, 57762, 7076, 110699 |
| F7 | 53053, 26251171814, 1679490001, 1679494730 |
| F8 | 116295170, 1216665993830823, 2, 87162169 |
| V1 | 117198, 366425, 2, 7076 |
| T1 | 37041237, 72513751, 304 |
| T2 | 72015, 72771, 249, 45, 45 |
| E1 | 0, 0, NULL, NULL, NULL |
| M1 | 10404469, 10404469, -5202241, -1 |

All sums fit in `int64`, and none is above 2^53. An engine that adds in DOUBLE would therefore go unnoticed, and so would a wrong reaction to an overflow. Both need tests.

**All filters are numeric:** comparisons, existence, AND, OR and NOT on integer fields, and the time range. Conditions on strings aren't supported when Velox filters the rows. F6, F7 and F8 replaced three queries that filtered strings, F3, F4 and F5, on 2026-12-25. The old IDs aren't used again, so results under them can't be mistaken for the new ones.

LAB's own queries only search. F1 and F2 use its filters Q1 and Q2. Its other four filter strings. F7 is Q5 without its condition on a string.

### Where KQL and SQL could differ

- **Time (T1, T2):** the SQL needs a session in UTC, because its literals have no time zone. The connector sends the range as KQL and also uses it to select archives. Its README lists an open bug with integer timestamps in filters. It doesn't apply, because the timestamps here are text and the archives store them as `Timestamp`: both queries gave the expected values, and the plans have the range as KQL (`presto/check.py --plans` writes them).
- **Mixed types (M1):** the SQL names the type with `CLP_GET_BIGINT`. As a plain column, the field has two types, and what the connector shows depends on `clp.polymorphic-type-enabled`.
- **What the connector doesn't push down** is filtered by Velox with SQL's rules for NULL, not by `clp-s`. For F1, F2, F6 to F8, V1, T1, T2 and E1 nothing is left: the plans have the whole filter as KQL and no filter operator. Check that again (`presto/check.py --plans`) after a change of a query or of the connector.
- **Unreadable archives:** the connector treats an archive that it can't open as empty and returns a wrong number without an error (`ClpArchiveCursor::loadSplit`). Check `SHA256SUMS` before a session.
- **`COUNT(*)` and `COUNT(x)`** differ on purpose in A3, F2 and E1.
- **NOT (F6):** `NOT attr.reslen: 45` matches only events that have the field, as `!=` does in SQL. An engine that also matches events without it finds 125 events instead of 124 (`oracle/check-filters.jsonl`).
- **Names:** the connector shows all fields as one nested type. The dataset has names that differ only in case (`attr.dbPath` and `attr.dbpath`, `acquireCount.W` and `acquireCount.w`), names with a space (`after basic`) and names with `$`. No query uses the first two kinds, but the whole type is built for every query. Look there first if Presto refuses the table.

### Integration test

```bash
BUILD=<build directory> MONGODB_ARCHIVES=$ARCHIVES bench/integration/run.sh <new directory>    # 6 minutes
```

It checks the values of both row filters, damaged archives, timeouts, signals, killed workers and restarts. `MONGODB_ARCHIVES` is a directory that `dataset/all.sh` made. Without archives there, the parts that need them are skipped. The check of a restarted storage service can fail with a connection error (`h2 protocol error` or `operation was canceled`), because Spider's client doesn't repeat such a request. This happened in 2 of 22 interruptions. The query then gives an error and no values, and the next one works.

### What is proven for Presto, and what isn't

Checked against the connector's sources at `cbe063b`, without running Presto:

- **Metadata:** the dump has all tables and columns that `ClpMySqlMetadataProvider` and `ClpMySqlSplitProvider` read. `ClpSchemaTree` maps all 7 types that occur. A split is `archive_storage_path/<UUID>`, and the archives are named by their UUID. `t.$date` has only the type `Timestamp`, so the connector uses it to select archives.
- **Archives:** format 0.7.0. `components/core` is the same in `d83131f6`, which the connector builds, and in `649bf0ed`, which wrote the archives.
- **SQL against KQL:** each query has the same aggregates, in the same order, over the same fields. `ClpFilterToKqlConverter` turns each filter into our KQL, except that `IS NOT NULL` becomes `NOT NOT attr.tickets: *`. All fields that the queries use have only integers in the metadata, but for `attr.writeConcern.w` in M1, which also has strings.

The check runs of 2026-12-26 confirm this (`presto/README.md`). **Unproven:**

- That the published image was built from `cbe063b`.
- That the connector notices an unreadable archive. By its sources it doesn't.
- Everything about DOUBLE, S3 and other data.

## Dataset

260 files, 69,582,861,765 bytes, 186,287,600 events from 2023-03-22 03:34:54.576 to 14:18:50.756 UTC, every line valid JSON with a timestamp. `oracle/run.sh` writes `profile.json`, which has all 590 paths with types, counts, sums, minimum, maximum, distribution and, if few, the distinct values.

| Field | Events | Share | Minimum | Maximum | Sum |
| --- | --- | --- | --- | --- | --- |
| `id` | 186,287,600 | 100 % | 20227 | 6685000 | 97106390114479 |
| `attr.snapshotId` | 54,527,795 | 29.3 % | 2 | 87162169 | 2432762592223816 |
| `attr.writeConcern.w` (and 4 strings) | 10,404,469 | 5.6 % | 1 | 1 | 10404469 |
| `attr.durationMillis` | 9,257,993 | 5.0 % | 0 | 7076 | 1519047 |
| `attr.reslen` | 9,053,830 | 4.9 % | 38 | 1993 | 5137347493 |
| `attr.opId` | 9,053,444 | 4.9 % | 3142 | 9257537 | 41965132765018 |
| `attr.flowControl.timeAcquiringMicros` | 5,404,387 | 2.9 % | 1 | 316 | 10316377 |
| `attr.replOpTime.t` | 5,202,241 | 2.8 % | -1 | -1 | -5202241 |
| `attr.message.ts_usec` | 721,282 | 0.39 % | 16 | 999999 | 363323025957 |
| `attr.storage.data.bytesRead` | 189,050 | 0.10 % | 2 | 44524 | 5315099839 |
| `attr.tickets` | 38,611 | 0.02 % | 999999354 | 1000000000 | 38610994797076 |
| `attr.data.dataSize` | 541 | 0.0003 % | 0 | 5839398004 | 573428237260 |

Many other numeric fields have a single value, such as `attr.ninserted` (always 1). They would hide mistakes, so only M1 uses such fields, for the mixed types and the negative values.

### Oracle

`oracle/` is a Rust program that reads the raw logs as a stream, with `serde_json` as the only library, and 128-bit sums. It evaluates the profile and all queries in one pass. It never uses CLP. How it was checked:

- It finds exactly the numbers of results that LAB expects for its six queries (38611, 336293, 1, 122, 52421, 38611; `src/template.py`, `check_results`), and LAB's number of events.
- `oracle/check-filters.jsonl` has variants of F6 and F8. Without the condition on `attr.numYields`, F6 matches 112 events, without the one on `attr.reslen` 109, and with only `attr.durationMillis` 182.
- `oracle/check_oracle.py` computes the same with Python's `json` and SQLite. On 6 files from the start, the middle and the end (3,608,005 events), all 855 numbers are the same, for the queries and for the profile. A result with three deliberate mistakes was refused. Repeated with F6, F7 and F8 and their variants: no difference in 198 numbers, with 3, 53,053 and 2,213,726 matching events in this sample.

### Archives

66 archives, 351,723,183 bytes (198 times smaller than the raw logs), format 0.7.0, made by one compression job with 65 tasks. The README next to them says how to load them into CLP or, for Presto, only their metadata.

| Check | Result |
| --- | --- |
| Events and time range in the metadata | As counted by the oracle |
| All archives decompressed, and all 16 queries computed from the text | Exactly the expected results. Every archive has the events and the time range of its metadata |
| KQL of all 16 queries through the count of `clp-s` | The expected number of matching events for each |
| Metadata for Presto, loaded into an empty MariaDB | The SQL of the connector finds the table, 383 column entries (a name with two types counts twice), all with types that it knows, and `t.$date` as the field that selects archives: 40 archives for T1, 29 for T2 |

**What an engine spends per archive still matters.** 65 of the archives have 3.6 to 8.9 MB and 2.5 to 3.2 million events, and the second archive of the split task has 0.13 MB and 53,484 events. In the run with CLP's default target, 260 archives had 0.5 to 2.4 MB and about 700,000 events each, so there were four times as many task starts and archives to open.

**The archives overlap in time, so time ranges leave out fewer of them.** In LAB's single run over the joined file, neighbouring events share an archive. Here a task mixes files from different times, and one archive can cover several hours. An engine that selects archives by time still has to open 40 of 66 for T1 and 29 of 66 for T2, although only 34 and 10 have matching events. This holds for every engine alike, because all of them read the same archives and metadata.

| Query | Archives with matching events | Archives in the query's time range |
| --- | --- | --- |
| A1 to A6, F1, F2, F8, M1 | 66 (`attr.data.dataSize` exists in 65) | no time range |
| V1 | 65 | no time range |
| T1 | 34 | 40 |
| T2 | 10 | 29 |
| F6 | 23 | no time range |
| F7 | 1 | no time range |
| E1 | 0 | no time range |

## Method

### Scenarios

| | LAB | Here |
| --- | --- | --- |
| Cold | Clears the page cache (needs root), then runs once | Drops the archives from the page cache with `posix_fadvise` (no root), then runs once. The runner measures how much is still cached and records it |
| Before the cold runs | | One round as a warm-up of the processes, which stay up for the whole session |
| Hot | 3 runs to warm up, then 1 measured run | 3 runs to warm up, then all measured runs |
| Repetitions | 1 | 3 cold and 5 hot. Report the average |
| Cores | 8 | 8 workers on 8 fixed CPUs, the same CPUs for every engine. For Presto: 8 worker processes with one driver each |
| Clock | `time.time()` | `CLOCK_MONOTONIC_RAW`. The wall clock of WSL2 jumps by more than a second, and its `CLOCK_MONOTONIC` runs about 5 % too fast, at a changing rate. Don't use Python's `time.monotonic` or `time.perf_counter`, Rust's `Instant` or C++'s `steady_clock`: all of them read `CLOCK_MONOTONIC` |

Cold runs under WSL2 may still find data in the cache of Windows. Nobody has checked that here, so treat the cold numbers of such a machine as a lower bound.

### Order

- One engine is up at a time, and nothing else runs on the machine.
- Within a round, the queries run in a shuffled order with a recorded seed. All cold runs come before the hot ones.
- The two row filters of our engine alternate for each query: A, B in one round and B, A in the next.
- Two versions of one engine alternate as sessions A, B, B, A, so that a slow change of the machine doesn't favour one of them. Our engine and Presto run one after the other, see `presto/README.md`.

### Correctness

The runner compares the values of **every** run, also of the warm-up, with `expected` in `queries.json`: same number, same type, NULL only where NULL is expected. A run that differs is a `MISMATCH`, its time counts for nothing, and measuring stops until the cause is known. `checks/per-archive.jsonl` next to the archives has the exact result of each archive, which shows the archive where a wrong sum comes from.

### What is measured

- **End to end:** from just before the query is submitted until the client has all values, by the runner's clock. This is the main number for every engine. The client is already running and connected: starting it isn't part of the time.
- **Per archive:** the time of each task, for the engines that can report it.
- **clp-s and Velox:** the share of a task's time in opening the archive, filtering and loading columns (clp-s), and in the operators of Velox. An engine that measures this reports it in `details`; run it separately if it slows the query down.
- **Memory:** peak and average of all processes of the engine, sampled every 0.1 s as LAB does.

### Comparisons

| | Compared with | Queries | Fair because |
| --- | --- | --- | --- |
| C1 | `clp-s s --count` | The number of matching events of all queries | Same filter without projection and without Velox. The difference to our `COUNT(*)` is the price of the path through Velox and Spider |
| C2 | `clp-s s --min` or `--max` | One aggregate of A3, A5, A6, F1, F6 to F8, V1, T1, T2, E1 | It is what `clp-s` can do today. It turns each matching event into JSON and parses it again, and it computes one aggregate per run, so compare it with a query that has only that aggregate |
| C3 | `clp-s s --projection <fields>`, piped into the oracle (`--raw`) | All | Same filter and projection, but as JSON text to another process |
| C4 | `clp-s x` into the oracle (`--raw`) | All, except that the time range can't leave out archives | What users without a query engine do. Include the time to write and read the files |
| C5 | Presto with the CLP connector | All | The same archives, filter code and Velox operators; the difference is Presto's planning, scheduling and exchange |

- **How they run:** `--engine clp-s` with the variants `count` (C1), `extremum` (C2), `projection` (C3) and `decompress` (C4). For C1 and C2, `--forms count,extremum` reduces each query to `COUNT(*)` or to its first MAX, also for our engine and Presto, so that both sides compute the same. Every value is checked here as well.
- C2 has 2 measured rounds without a warm-up round, since one query takes up to 90 s, and C4 one run of A3 and F8, since the text and so the time are about the same for all queries.
- C1 to C4 run one process per archive, with as many at a time as our engine has workers, on the same CPUs.
- **Not proposed:** other databases of LAB, because each would need its own ingestion and tuning. An aggregation inside `clp-s` without Velox would be interesting, but doesn't exist for SUM.

## Results: one format for all engines

[results/](results) has the four sessions of [REPORT.md](REPORT.md): `main-8` (our engine), `presto-8`, `drift-8` (three queries of our engine again, after Presto), and `presto-8-1g` (Presto with 1 GB for each worker). `gunzip --keep results/*.gz` unpacks them, and `runner/report.py results` prints the tables.

One JSON object per line and run, warm-up included:

```json
{
  "format": 1,
  "session": "20270103-a1", "time_utc": "2027-01-03T10:00:00Z",
  "engine": {"name": "clp-velox", "adapter": "clp_velox.py", "tested": true,
             "revisions": {"clp": "…", "spider": "…", "velox": "…"}, "images": {"worker": "sha256:…"}},
  "machine": {"cpu": "…", "cpus": 16, "memory_bytes": 0, "kernel": "…", "virtualization": "wsl2"},
  "resources": {"workers": 8, "registered_workers": 8, "worker_cpus": [0, 1, 2, 3, 4, 5, 6, 7], "cpuset": "0,1,2,3,4,5,6,7",
                "control_cpuset": "8-15", "worker_memory_limit": "512m"},
  "dataset": {"name": "mongodb", "checksums_sha256": "SHA-256 of SHA256SUMS", "archives": 0},
  "query": "A3", "form": "full", "variant": "velox", "scenario": "hot", "phase": "warm-up | measured", "round": 2, "position": 7, "seed": 1,
  "cached_share": 1.0, "waited_for_clock_step_seconds": 0.0, "monotonic_per_raw": 1.0, "realtime_per_raw": 1.0,
  "seconds": 0.0, "engine_seconds": null,
  "memory_bytes": {"peak": 0, "average": 0, "workers_peak": 0, "largest_worker_peak": 0, "largest_idle_worker_anonymous": 0},
  "worker_cgroups": {"cpu_ms": [0.0, "one for each worker"], "throttled_us": 0, "limit_hits": 0, "oom_kills": 0,
                     "reclaimed_pages": 0, "refaulted_pages": 0, "major_faults": 0, "disk_read_bytes": 0,
                     "limit_bytes": [536870912, "one for each worker"], "largest_peak_since_start_bytes": 0},
  "values": [186287600, 54527795, 2432762592223816, 2, 87162169], "matched_events": null,
  "verdict": "ok | MISMATCH | ERROR", "error": null,
  "details": {}
}
```

- `seconds` comes from the runner's clock. `engine_seconds` is what the engine itself reports, for information. Ours uses the same clock as the runner. Presto's comes from Java's `System.nanoTime`, which is `CLOCK_MONOTONIC`, so never compare it with other times.
- The runner records `monotonic_per_raw` and `realtime_per_raw`, how far `CLOCK_MONOTONIC` and the wall clock advanced compared with `CLOCK_MONOTONIC_RAW` during the run.
- `waited_for_clock_step_seconds`: if the wall clock steps at regular intervals, as under WSL2, the runner doesn't start a run when the next step is due, because Presto can fail then (`presto/README.md`). The wait isn't part of any time.
- `worker_cgroups` is what the kernel counted for the workers' containers during the run: CPU time, throttling, hits of the memory limit, reclaimed and reread pages, and bytes read from the disk. `largest_peak_since_start_bytes` is the highest memory of any worker since its container started, page cache included. Lines from before 2026-12-26, 10:30 EST, have neither this nor the previous field.
- **With `--clients`**, `num_clients` is their number, and `clients` has the fields `seconds`, `start_lag_seconds`, `engine_seconds`, `values`, `matched_events`, `error` and `details` for each. In the line itself, `seconds` is the average of the clients, `fastest_seconds` the first and `all_done_seconds` the last to finish, all from the common start. `control_cpu_load` is the busy share of each control CPU. `worker_cgroups` is only `lost_workers` if a worker's container was killed.
- `variant` is what an adapter can do in more than one way. For ours: `velox`, `clp-s` (Velox aggregates the rows that `clp-s` filters), `datafusion` and `loop` (these two filter and aggregate instead of Velox). `details.engine` is what the tasks' logs name. `form` is `full`, `count` or `extremum`; the ID of a reduced query is e.g. `A3:count`.
- `memory_bytes` is resident memory, summed over processes, so pages that processes share count more than once. `peak` and `average` cover all processes of the engine, sampled every 0.1 s. `largest_worker_peak` is exact: the kernel's peak of each process of the largest worker, added up. `largest_idle_worker_anonymous` is the anonymous memory of the largest worker just before the query. In lines from before 2026-12-26, 06:42 EST, all of these are twice the real value.
- **For our engine, `details` has** `max_free_memory` (the limit that the workers used), the times that the client reports (`times_us`), `library` (sums over all tasks of the query's job, and `longest_ms`), `per_archive` (one row for each archive with the columns of `per_archive_fields`: the time line of the task in µs since the job's start, and all times and counters of the library), and `breakdown_ms`, which splits the end-to-end time. They come from the logs of the workers and of Spider's storage, read after the time was taken. A run fails if the logs don't have exactly one task for each archive of the job. The time line uses the wall clock, so `breakdown_ms` is null if that clock jumped during the run.
- `values` follows the order of `aggregates`. Integers stay integers.
- `details` is free, for example `archives_read`, `archives_skipped`, `per_archive`, `clp_s_seconds` and `velox_seconds`. The runner never interprets it.
- `tested` is false for an adapter that has never completed a session against a real engine. Reports have to show it.

## Adapter

The runner knows queries, order, caches, clock, checks and the format. An adapter knows one engine:

```python
class Adapter:
    tested: bool
    variants: list[str]
    def start(self, resources: Resources, state: Path) -> None: ...  # returns when a query can run
    def describe(self) -> dict: ...                  # "engine" of the format
    def check_workers(self) -> int: ...              # fails if the number of live workers isn't as configured
    def cached_files(self) -> list[Path]: ...        # archives to drop from the page cache for a cold run
    def clear_internal_caches(self) -> None: ...     # must fail if the engine has such a cache and it can't be cleared
    def processes(self) -> dict[str, list]: ...      # for the memory: a list of PIDs for each worker, and the others
    def supports(self, query: Query, variant: str) -> bool: ...
    def expected(self, query: Query, variant: str) -> list: ...
    def run(self, query: Query, variant: str, timeout: float) -> Answer: ...
    def collect(self, query: Query, answer: Answer, clock: dict) -> None: ...  # details, after the time was taken
    def stop(self) -> None: ...

@dataclass
class Answer:
    values: list
    engine_seconds: float | None
    matched_events: int | None
    details: dict
```

The interface is in `runner/adapters/base.py`. A new engine needs a module there and a line in `runner/adapters/__init__.py`.

- `run` submits the query, waits, and returns once all values are read. The runner takes the time around it. An adapter does nothing before the submission that the engine would have to do, such as selecting archives, unless that happens inside of `run`.
- An error of the engine is an exception. It must never become NULL or 0.
- Retries inside of an adapter aren't allowed.

**For our engine** (`runner/adapters/clp_velox.py`):

- `start` makes a deployment of its own, pins each worker container to one CPU and everything else to the control CPUs, and **restarts the workers**, because their thread pools take the number of CPUs from when they start. Then it loads the saved archives, waits until all workers have registered with Spider, and starts one `clp-aggregate --stdin` with `docker exec -i`.
- **The client polls with `--poll-interval-ms 1`.** The default of 20 ms adds up to 20 ms to each time. The value is in `engine.settings` of each result.
- `run` writes the query as one line of JSON, with `timeout_secs` set, and reads one line back. `"row_filter": "clp-s"` lets `clp-s` filter the rows instead of Velox. The format is `StdinRequest` in `components/query-coordinator/src/bin/clp_aggregate.rs`.
- **`datafusion` and `loop` only run with `--variants`**, for example `--variants velox,datafusion,loop`, because images from before `libclp_columns.so` don't have them. The runner then uses all six orders of three variants. A run fails if a task's log names another engine.
- `engine_seconds` is `times_us.query` / 10^6.

**For Presto** (`runner/adapters/presto.py`): `start` and `stop` use `presto/cluster.sh`, `run` uses `presto/client.py` with the SQL of `presto/sql-overrides.json`, and `check_workers` compares `activeWorkers` of `/v1/cluster` with the number of workers. `engine_seconds` is `stats.elapsedTimeMillis`. The adapter also compares the CPUs of all threads with the settings, and fails if a container was restarted. The command is `runner/session.sh presto.jsonl --engine presto`.
