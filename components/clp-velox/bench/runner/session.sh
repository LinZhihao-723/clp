#!/usr/bin/env bash
# Runs one measuring session: run.py with the settings of this benchmark, from starting the engine to stopping it.
#   session.sh <results.jsonl> [arguments of run.py...]      run.py --help lists them
#   BUILD=<directory of integration/build-images.sh>         needed for our engine
#   CLP_S=<clp-s binary>                                     needed for --engine clp-s
# One session at a time, and nothing else on the machine. Put a lock in front of it, e.g.
#   flock <lock file> session.sh ...
# On a machine where other programs can use up the memory, MEMGUARD_LOG is a log whose last line has "free commit <n> MB".
# MEASURING_FLAG is a file that exists while a session measures, for programs that must leave the page cache alone.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); BENCH=$(readlink -f "$HERE/..")
set -o allexport
. "$BENCH/config.sh"
. "$BENCH/integration/env.sh"
: "${SPIDER_REVISION:=$(git -C "$BENCH/../../../../spider" rev-parse HEAD 2> /dev/null)}"
set +o allexport
: "${MEASURING_FLAG:=}" "${MEMGUARD_LOG:=}" "${MEMGUARD_START:=8000}" "${MEMGUARD_WAIT:=300}"
[[ $# -gt 0 ]] || { sed -n '2,10s/^# \?//p' "$0"; exit 2; }
OUT=$(readlink -f "$1"); shift
[[ ! -e $OUT ]] || { echo "$OUT exists"; exit 2; }
free_mb() { grep -o 'free commit [0-9]*' "$MEMGUARD_LOG" | tail -1 | grep -o '[0-9]*$'; }
if [[ -n $MEMGUARD_LOG ]]; then
    waited=0
    until (($(free_mb) >= MEMGUARD_START)); do
        ((waited < MEMGUARD_WAIT)) || { echo "only $(free_mb) MB free after $waited s, not started"; exit 75; }
        sleep 10; waited=$((waited + 10))
    done
    echo "$(free_mb) MB free"
    lines=$(wc -l < "$MEMGUARD_LOG")
fi
if [[ -n $MEASURING_FLAG ]]; then
    [[ ! -e $MEASURING_FLAG ]] || { echo "$MEASURING_FLAG exists, another session is running"; exit 2; }
    trap 'rm -f "$MEASURING_FLAG"' EXIT
    touch "$MEASURING_FLAG"
fi
code=0
python3 "$HERE/run.py" --state "$BENCH_WORK/sessions/$(basename "$OUT" .jsonl)" --output "$OUT" "$@" || code=$?
if [[ -n $MEMGUARD_LOG ]] && tail -n "+$((lines + 1))" "$MEMGUARD_LOG" | grep 'DROPPED ALL'; then
    echo "the page cache was dropped during the session, repeat it"; exit 3
fi
exit "$code"
