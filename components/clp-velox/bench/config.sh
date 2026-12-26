# Settings of all benchmark scripts. Set a variable in the environment to change it.
BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Large temporary files: the raw logs and the deployment that compresses them, about 80 GB.
: "${BENCH_WORK:=$HOME/clp-velox-bench/work}"
: "${MONGODB_TAR:=$HOME/log-data/mongodb.tar.gz}"
# The finished archives with their metadata.
: "${ARCHIVES:=$HOME/log-data/mongodb-clp-archives-1gib}"
# archive_output.target_archive_size of CLP, in bytes. 1 GiB gives 65 tasks with four raw files each, and about as many
# archives, see README.md. CLP's own default, 268435456 (256 MiB), gives 260. Set ARCHIVES and BENCH_WORK too when you
# change it.
: "${TARGET_ARCHIVE_SIZE:=1073741824}"
# archive_output.column_stream_min_table_size of CLP, in bytes: tables of at least this size get a compressed stream for
# each column. 0: all tables. Empty: no table, which is the format of round one. Set ARCHIVES and BENCH_WORK too when you
# change it.
: "${COLUMN_STREAM_MIN_TABLE_SIZE:=}"
: "${DATASET:=mongodb}"
: "${TIMESTAMP_KEY:=t.\$date}"
# A CLP package directory (output of `task package` in CLP), and its image with the Spider worker.
: "${CLP_PACKAGE:=}"
: "${WORKER_IMAGE:=}"
# The clp-s binary that decompresses the archives for the check.
: "${CLP_S:=}"
: "${INGEST_WORKERS:=8}"
# velox_aggregation.max_free_memory of our engine, in bytes. 0 leaves the allocator unchanged. Empty: CLP's default.
: "${MAX_FREE_MEMORY:=}"
: "${PORT_BASE:=58000}"
: "${THREADS:=5}"
# Put in front of heavy commands that run outside of containers, e.g. a script that limits their memory.
: "${RUN:=}"
RAW=$BENCH_WORK/mongodb-raw
DEPLOYMENT=$BENCH_WORK/mongodb-ingest
CHECKS=$BENCH_WORK/mongodb-checks
need() { local v; for v in "$@"; do [[ -n ${!v} ]] || { echo "set $v, see config.sh"; exit 2; }; done; }
