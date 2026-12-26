#!/usr/bin/env bash
# Runs all steps from the archive of the raw logs to the checked CLP archives. Each step can also be run alone.
# Usage: all.sh [first step [last step]]
set -o errexit -o nounset -o pipefail
D=$(dirname "$(readlink -f "$0")"); . "$D/../config.sh"
need CLP_PACKAGE WORKER_IMAGE CLP_S
steps=(fetch oracle extract new start compress check-metadata check-archives check-kql save stop check-presto-metadata)
first=${1:-fetch} last=${2:-${steps[-1]}}
[[ " ${steps[*]} " == *" $first "* && " ${steps[*]} " == *" $last "* && "${steps[*]/#/ } " != *" $last"*" $first "* ]] || {
    echo "steps, in this order: ${steps[*]}"; exit 2; }
run() {
    case $1 in
        oracle) "$BENCH/oracle/run.sh" "$MONGODB_TAR" "$BENCH_WORK/oracle" ;;
        new|start|stop) "$D/deployment.sh" "$1" "$DEPLOYMENT" "$RAW" ;;
        check-kql) $RUN python3 -I "$D/check_kql.py" "$CLP_S" "$DEPLOYMENT/var/data/archives/$DATASET" "$BENCH/queries.json" ;;
        *) "$D/$1.sh" ;;
    esac
}
for step in "${steps[@]}"; do
    [[ -z $first || $step == "$first" ]] || continue
    first=
    echo "== $step ($(date -Is))"
    run "$step" || { echo "step $step failed"; exit 1; }
    [[ $step != "$last" ]] || break
done
[[ $last == "${steps[-1]}" ]] || exit 0
echo "Done. $ARCHIVES has the archives. '$D/extract.sh remove' deletes the raw logs, and $DEPLOYMENT is no longer needed."
