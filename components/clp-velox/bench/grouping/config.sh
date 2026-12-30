# Settings of the GROUP BY benchmark. Everything that isn't here comes from the earlier benchmark, EARLIER, unchanged.
MAP_BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
: "${EARLIER:=$(readlink -f "$MAP_BENCH/..")}"
: "${BENCH_WORK:=$HOME/clp-grouping-bench}"
# The same logs in both archive formats, for the scripts that run more than one session. The others take ARCHIVES.
: "${ARCHIVES_V1:=$HOME/log-data/mongodb-clp-archives-1gib}"
: "${ARCHIVES_V2:=$HOME/log-data/mongodb-clp-archives-1gib-c0}"
# Names of our own, so that nobody else's cluster is touched.
: "${PRESTO_PROJECT:=mapbench-presto}"
: "${PRESTO_STATE:=$BENCH_WORK/presto}"
# Below the ports that Linux gives to outgoing connections, which could take them otherwise.
: "${PRESTO_PORT:=28700}" "${INTEGRATION_PORT_BASE:=25000}"
# CPUs 2n and 2n+1 are the two threads of a core. Workers get one thread of the cores 0 to 7 each, whose other threads stay
# free, and everything else runs on the cores 8 to 15. The same for both engines.
: "${WORKER_CPUS:=0 2 4 6 8 10 12 14}"
: "${CONTROL_CPUSET:=16-31}"
export MAP_BENCH EARLIER BENCH_WORK ARCHIVES_V1 ARCHIVES_V2 PRESTO_PROJECT PRESTO_STATE PRESTO_PORT INTEGRATION_PORT_BASE WORKER_CPUS CONTROL_CPUSET
. "$EARLIER/config.sh"
# Python would write its cache into the earlier benchmark's directory.
export PYTHONDONTWRITEBYTECODE=1
