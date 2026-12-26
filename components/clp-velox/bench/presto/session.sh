#!/usr/bin/env bash
# Runs one command with the cluster up, and always stops the cluster afterwards.
# Usage: session.sh <command> [arguments...]
# On a machine where other programs can use up the memory, set MEMGUARD_LOG to a log whose last line has
# "free commit <n> MB". The cluster then starts only with MEMGUARD_START MB free, and is stopped below MEMGUARD_STOP MB.
set -o errexit -o nounset -o pipefail
D=$(dirname "$(readlink -f "$0")")
: "${MEMGUARD_LOG:=}" "${MEMGUARD_START:=8000}" "${MEMGUARD_STOP:=4500}" "${MEMGUARD_WAIT:=600}"
free_mb() { grep -o 'free commit [0-9]*' "$MEMGUARD_LOG" | tail -1 | grep -o '[0-9]*$'; }
if [[ -n $MEMGUARD_LOG ]]; then
    waited=0
    until (( $(free_mb) >= MEMGUARD_START )); do
        (( waited < MEMGUARD_WAIT )) || { echo "only $(free_mb) MB free after $waited s, not started"; exit 75; }
        sleep 10; waited=$((waited + 10))
    done
    echo "$(free_mb) MB free"
fi
watcher=
finish() {
    code=$?
    trap - EXIT INT TERM
    [[ -z $watcher ]] || kill "$watcher" 2> /dev/null || true
    "$D/cluster.sh" stop > /dev/null 2>&1 || echo "stopping failed, run cluster.sh stop"
    echo "cluster stopped"
    exit "$code"
}
trap finish EXIT
trap 'exit 130' INT TERM
if [[ -n $MEMGUARD_LOG ]]; then
    (while sleep 5; do
        (( $(free_mb) >= MEMGUARD_STOP )) || { echo "only $(free_mb) MB free, stopping"; "$D/cluster.sh" stop; kill -TERM $$; exit; }
    done) &
    watcher=$!
fi
"$D/cluster.sh" start
"$@"
