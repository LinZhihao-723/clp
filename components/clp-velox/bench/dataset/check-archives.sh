#!/usr/bin/env bash
# Decompresses every archive with clp-s, one at a time, and lets the oracle compute all queries and the number of events
# from the text. The results together must be the expected ones. Usage: check-archives.sh [archives directory]
# Writes $CHECKS/per-archive.jsonl: the exact results of each archive.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
need CLP_S
A=${1:-$DEPLOYMENT/var/data/archives/$DATASET}
mkdir -p "$CHECKS"
python3 -I "$BENCH/oracle/make_queries.py" oracle-input "$BENCH/queries.json" > "$CHECKS/queries.jsonl"
: > "$CHECKS/per-archive.jsonl"
for a in "$A"/*; do
    T=$(mktemp -d "$CHECKS/decompressed.XXXXXX")
    $RUN "$CLP_S" x "$a" "$T"
    find "$T" -type f -print0 | sort -z | xargs -0 cat |
        $RUN "$BENCH/oracle/target/release/ndjson-oracle" --raw --threads "$THREADS" --queries "$CHECKS/queries.jsonl" |
        python3 -I "$BENCH/dataset/per_archive.py" add "$BENCH/queries.json" "$(basename "$a")" >> "$CHECKS/per-archive.jsonl"
    find "${T:?}" -mindepth 1 -delete; rmdir "$T"
done
python3 -I "$BENCH/dataset/per_archive.py" check "$BENCH/queries.json" "$CHECKS/per-archive.jsonl" "$CHECKS/archives.tsv"
