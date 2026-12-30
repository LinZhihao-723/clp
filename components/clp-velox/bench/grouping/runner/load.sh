#!/usr/bin/env bash
# Runs load.py with the settings of this benchmark. The counterpart of session.sh for many queries at once.
#   load.sh <results.jsonl> [arguments of load.py...]      BUILD, TAG, SPIDER_TAG, ARCHIVES and STATE as for session.sh
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); BENCH=$(readlink -f "$HERE/..")
set -o allexport
. "$BENCH/config.sh"
. "$EARLIER/integration/env.sh"
set +o allexport
[[ $# -gt 0 ]] || { sed -n '2,3s/^# \?//p' "$0"; exit 2; }
mkdir -p "$(dirname "$1")"; OUT=$(readlink -f "$1"); shift
exec python3 "$HERE/load.py" --state "${STATE:-$BENCH_WORK/sessions/$(basename "$OUT" .jsonl)}" --output "$OUT" "$@"
