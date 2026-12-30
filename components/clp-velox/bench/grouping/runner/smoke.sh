#!/usr/bin/env bash
# A short session for testing, also while other containers run: one round of each kind, and all rows without LIMIT against the truth.
#   smoke.sh <directory for the results> <name> [arguments of run.py...]      for our engine with BUILD, TAG, SPIDER_TAG
# Needs the truth, see ../oracle/run.sh: $BENCH_WORK/truth/full.
# The results are marked as a trial. Their times say nothing if others use the machine.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); out=$1 name=$2; shift 2
. "$HERE/../config.sh"
"$HERE/session.sh" "$out/$name.jsonl" --cold 1 --warm-up 1 --hot 1 --check-seconds 5 --tolerate all \
    --full "$out/$name-full.jsonl.gz" "$@"
python3 "$HERE/../presto/check_full.py" "$BENCH_WORK/truth/full" "$out/$name-full.jsonl.gz"
rm "$out/$name-full.jsonl.gz"
