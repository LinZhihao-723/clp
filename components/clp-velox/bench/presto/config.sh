# Settings of the Presto cluster. Set a variable in the environment to change it.
PRESTO=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$PRESTO/../config.sh"
export ARCHIVES
set -o allexport
. "$PRESTO/images.env"
: "${PRESTO_PROJECT:=clp-bench-presto}"
# The generated configuration of both nodes.
: "${PRESTO_STATE:=$BENCH_WORK/presto}"
: "${PRESTO_PORT:=58600}"
# One worker process for each CPU in this list, pinned to it, with one driver (the thread that reads archives).
: "${WORKER_CPUS:=0 1 2 3 4 5 6 7}"
: "${WORKER_MEMORY:=512m}"
# Limit of Velox's own memory, in whole GB, so it can't be below 1. WORKER_MEMORY is the limit that holds.
: "${WORKER_VELOX_MEMORY_GB:=1}"
# Coordinator and database run on other CPUs than the workers.
: "${CONTROL_CPUSET:=8-15}"
: "${COORDINATOR_MEMORY:=2g}"
: "${COORDINATOR_HEAP:=1024m}"
: "${DATABASE_MEMORY:=512m}"
# Seconds after which the coordinator reads tables and columns from the database again. Connector default: 60.
: "${METADATA_REFRESH_SECONDS:=60}"
set +o allexport
