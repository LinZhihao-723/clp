#!/usr/bin/env bash
# Starts a Presto cluster of its own, runs trial.py with the given arguments, and stops the cluster.
# WORKER_MEMORY (default 512m) is the limit of each worker.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")")
. "$HERE/../config.sh"
"$EARLIER/presto/cluster.sh" setup
"$EARLIER/presto/session.sh" taskset -c "$CONTROL_CPUSET" python3 "$HERE/trial.py" "$@"
