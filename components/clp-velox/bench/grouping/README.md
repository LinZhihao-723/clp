# Benchmark: aggregations with groups, CLP against Presto

9 queries with GROUP BY and COUNT(DISTINCT) over the 186,287,600 events of the MongoDB dataset, on CLP with Spider's map aggregator and on Presto with the CLP connector. It uses the dataset, the Presto cluster and the deployment scripts of the [benchmark without groups](../README.md), one directory up.

- **`queries.json`** has the queries: KQL and groups for CLP, SQL for Presto, and the expected rows. `oracle/` computed them from the raw logs, without CLP.
- **Every row of every run is compared** with the expected ones. A session ends at the first wrong one.

| Name in the results | How the maps of the archives are added up |
| --- | --- |
| `map` | Spider's map aggregator, which leaves behind only what the query needs |
| `all-pairs` | The same, but it leaves behind all pairs |
| `direct` | No aggregator: the tasks write all pairs into a table of CLP's database, and the client's SQL adds them up |

## What you need

- **Programs:** those in section 8.1 of [REPORT.md](../REPORT.md#81-what-you-need).
- **CPUs:** 32 threads, where the CPUs 2n and 2n+1 are the two threads of a core. Check it with `lscpu -e`. For another machine, set `WORKER_CPUS` and `CONTROL_CPUSET`, see `config.sh`, and `--worker-cpus` of `load_all.py`.
- **Memory:** 48 GB for the 1,000 queries: Presto's 16 workers may take 2 GB each. We had 47 GiB.
- **Nothing else may run.** The scripts refuse to start if there are other containers, or if other programs use more than one CPU.

## Build

Both repositories must be next to each other, because `Cargo.toml` in CLP refers to `../spider`:

```bash
git clone --recurse-submodules --branch map-aggregation-prototype https://github.com/LinZhihao-723/clp clp
git clone --recurse-submodules --branch map-aggregator-prototype https://github.com/LinZhihao-723/spider spider
cd clp/components/clp-velox/bench/grouping
export TAG=grouping SPIDER_TAG=grouping BUILD=<directory for the package> JOBS=<parallel compiler processes>
../integration/build-spider-images.sh ../../../../../spider
../integration/build-images.sh "$BUILD"
load-client/build.sh "$BUILD"
```

- `JOBS` is 3 by default. Velox needs about 2.5 GB of memory for each.
- **The two `build-*-images.sh` haven't run in this form yet.** The images that we measured come from the same code and the same steps, run by a script of our own.
- **`load-client`** keeps 1,000 queries open over a few connections. `clp-aggregate --stdin` runs one after the other.

## Archives

The same 260 log files in two formats, 66 archives each: V1 for Presto, whose connector reads no other, and V2 with a compressed stream for each column (`archive_output.column_stream_min_table_size` 0) for CLP. If you have the archives of the benchmark without groups, use them.

```bash
export ARCHIVES_V1=<directory> ARCHIVES_V2=<directory>
export BENCH_WORK=<directory for the engines' files, on the same filesystem, or the archives are copied for each session>
```

- **V1:** section 8.3 of [REPORT.md](../REPORT.md#83-make-the-archives), with `ARCHIVES=$ARCHIVES_V1`.
- **V2:** the same steps with the package of this branch. Not run in this form: ours come from an earlier state of the branch.

  ```bash
  (. ../integration/env.sh
   export CLP_PACKAGE=$BUILD/package CLP_S=$(readlink -f ../../../../build/core/clp-s) COLUMN_STREAM_MIN_TABLE_SIZE=0
   export ARCHIVES=$ARCHIVES_V2 BENCH_WORK=<another directory, 80 GB>
   ../dataset/all.sh)
  ```

## Measure

```bash
runner/all.py <results>/final            # one query at a time, about 50 minutes
runner/load_all.py <results>/load        # 1,000 queries at once, about 50 minutes
```

- **After a stop,** the same command goes on with the session that was interrupted. `--list` shows the state, `--only <session>,...` runs some of them, `--again` repeats failed ones.
- **`all.py`:** 8 workers with 512 MB, on one thread of 8 cores (CPUs 0, 2, ..., 14). Everything else runs on the CPUs 16 to 31. Each session has 1 warm-up round, 3 cold ones, 3 warm-up rounds and 5 hot ones.
- **`load_all.py`:** 16 workers with 2 GB on the CPUs 0 to 15, both threads of 8 cores. All queries are handed over at the same moment, once a mix of Q1 to Q7 and once only Q1. Spider's scheduler may have 1,024 active jobs (`active_job_list_capacity`, 16 as delivered). `--active 16,128,256,512,1024` measures the map aggregator with other numbers too.
- **Presto runs 4 queries of the mix at once, or 8 of Q1,** and queues the others. These were the fastest of 1, 2, 4, 8 and 16 without an error, in trials with 56 queries. Try others with `load.sh`, see below.

One session, or a short trial that also runs beside other containers (`--tolerate all`):

```bash
ARCHIVES=$ARCHIVES_V2 runner/session.sh trial/ours.jsonl --engine clp-map --cold 1 --warm-up 1 --hot 1 --check-seconds 5 --tolerate all
ARCHIVES=$ARCHIVES_V1 runner/session.sh trial/presto.jsonl --engine presto --cold 1 --warm-up 1 --hot 1 --check-seconds 5 --tolerate all
ARCHIVES=$ARCHIVES_V1 runner/load.sh trial/load/presto-c2.jsonl --engine presto --concurrency 2 --queries 56 --check-seconds 0 --tolerate all
```

## Tables and charts

```bash
runner/report.py <results>/final && runner/verify.py <results>/final            # tables.md and tables.json
runner/load_report.py <results>/load && runner/load_verify.py <results>/load    # load.md and load.json
uv run --no-project --with matplotlib charts/final.py <results> <directory for the images>
uv run --no-project --with matplotlib charts/active.py <results> <image>        # needs --active 16,128,256,512,1024
```

`verify.py` and `load_verify.py` compute every number again with SQL, compare all rows again, and read the printed tables. With fewer rounds than in `all.py`, `verify.py` complains about the number of runs. The runs of a trial (`--tolerate all`) are marked as such.

## Our results

`results/` has the raw lines of our final sessions of 2026-12-29, one line per run or query, compressed. This prints our tables:

```bash
cp -r results <results> && gunzip -r <results>
```

- **`results/final`:** the eight sessions of `all.py`.
- **`results/load`:** the sessions of `load_all.py` with `--active 16,128,256,512,1024`.
- **Changed after the measurement:** only the local paths of the sources and of the build, which are now `<clp>`, `<spider>` and `<build>`, and the name of the two sessions with 16 active jobs. The sessions of `results/load` were started one by one with `load.sh`, with the settings that `load_all.py` has now.

## Clock and other traps

- **Times are from `CLOCK_MONOTONIC_RAW`.** Before each session, `runner/machine.py` compares it with the hardware clock for a minute. On our machine (WSL2), `CLOCK_MONOTONIC` was up to 7 % too fast.
- **Presto can fail when the wall clock jumps back,** with `IllegalArgumentException: value is negative`. `all.py` waits for a quiet moment, 1,000 queries can't. Such queries count as failed. If the report shows failed queries and jumps of the clock, make the clock steady and repeat the session.
- **Our databases get a buffer pool and a redo log of 1 GiB,** and 300,000 old rows. The sessions with `defaults` in their name have MariaDB's own settings.
- **CLP's database logs every statement to a file.** The sessions with `direct` turn that off, because it would write all pairs twice.
- **Never `chmod -R` a session's directory** in `$BENCH_WORK/sessions`. The archives in it are hard links to those in `$ARCHIVES_V1` and `$ARCHIVES_V2`. `rm -rf` is fine.
- **CLP refuses a `BENCH_WORK` below `/dev`,** such as `/dev/shm`.
- At the very end, `(. ./config.sh; "$EARLIER/presto/cluster.sh" teardown)` in bash removes Presto's volumes.

## Tests of the scripts

In bash, without an engine:

```bash
(. ./config.sh; ARCHIVES=$ARCHIVES_V2 python3 runner/test_runner.py)    # a few seconds
(. ./config.sh; ARCHIVES=$ARCHIVES_V2 python3 runner/test_load.py)      # 3 minutes
python3 runner/test_all.py                                              # a minute, on a quiet machine
```
