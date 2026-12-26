#!/usr/bin/env bash
# Measures our engine and the comparisons with clp-s, about one hour. One session after the other.
#   all.sh <directory for the results> [part...]
# Parts, all by default: main (all queries, cold and hot, 8 workers), forms (queries for the comparison with clp-s),
# scaling (1, 4 and 16 workers), clp-s (the comparisons C1 to C4), library (the library alone, without Spider).
# Finished sessions are kept: a part skips the results that exist. RUN is put in front of each session, e.g. a lock and
# a memory limit. Other settings: session.sh.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); BENCH=$(readlink -f "$HERE/..")
[[ $# -gt 0 ]] || { sed -n '2,8s/^# \?//p' "$0"; exit 2; }
mkdir -p "$1"; OUT=$(readlink -f "$1"); shift
: "${RUN:=}" "${MEASURING_FLAG:=}"
: "${LIBRARY:=$BENCH/../../../build/clp-velox/libclp_velox.so}"
prefix=$RUN; unset RUN
session() {
    local name=$1; shift
    [[ ! -e $OUT/$name.jsonl ]] || { echo "$name: exists, skipped"; return; }
    echo "[$(date +%T)] $name"
    $prefix "$HERE/session.sh" "$OUT/$name.jsonl" "$@" > "$OUT/$name.log" 2>&1 || {
        tail -n 5 "$OUT/$name.log"; [[ ! -e $OUT/$name.jsonl ]] || mv "$OUT/$name.jsonl" "$OUT/$name.jsonl.failed"; exit 1; }
}
library() {
    [[ ! -e $OUT/library.jsonl ]] || { echo "library: exists, skipped"; return; }
    echo "[$(date +%T)] library"
    . "$BENCH/config.sh"
    [[ -z $(docker ps -q) ]] || { echo "containers are running"; exit 1; }
    if [[ -n $MEASURING_FLAG ]]; then
        [[ ! -e $MEASURING_FLAG ]] || { echo "$MEASURING_FLAG exists"; exit 2; }
        trap 'rm -f "$MEASURING_FLAG"' EXIT; touch "$MEASURING_FLAG"
    fi
    local check=(taskset -c 0 python3 -I "$BENCH/library/check_library.py")
    { sha256sum "$LIBRARY"
      $prefix "${check[@]}" "$LIBRARY" "$ARCHIVES/archives/$DATASET" A2
      $prefix "${check[@]}" --runs 3 --output "$OUT/library.jsonl.part" "$LIBRARY" "$ARCHIVES/archives/$DATASET"
    } > "$OUT/library.log" 2>&1 || { tail -n 5 "$OUT/library.log"; exit 1; }
    mv "$OUT/library.jsonl.part" "$OUT/library.jsonl"
    [[ -z $MEASURING_FLAG ]] || rm -f "$MEASURING_FLAG"
}
scaling_queries="A1 A2 A3 F8 T2"
for part in "${@:-main forms scaling clp-s library}"; do for part in $part; do
    case $part in
        main) session main-8 ;;
        forms) session forms-8 --forms count,extremum --cold 0 ;;
        scaling)
            session scaling-1 --worker-cpus 0 --cold 0 --warm-up 2 $scaling_queries
            session scaling-4 --worker-cpus 0-3 --cold 0 --warm-up 2 $scaling_queries
            session scaling-8 --worker-cpus 0-7 --cold 0 --warm-up 2 $scaling_queries
            # There are only 16 CPUs, so the workers share 8 to 15 with everything else.
            session scaling-16 --worker-cpus 0-15 --cold 0 --warm-up 2 $scaling_queries ;;
        clp-s)
            session clp-s-c1 --engine clp-s --variants count --forms count --cold 0 --warm-up 1 --hot 5
            # Up to 90 s for each query and round.
            session clp-s-c2 --engine clp-s --variants extremum --forms extremum --cold 0 --warm-up 0 --hot 2
            session clp-s-c3 --engine clp-s --variants projection --cold 0 --warm-up 1 --hot 5
            session clp-s-c4 --engine clp-s --variants decompress --cold 0 --warm-up 0 --hot 1 A3 F8 ;;
        library) library ;;
        *) echo "unknown part $part"; exit 2 ;;
    esac
done; done
echo "[$(date +%T)] done"
