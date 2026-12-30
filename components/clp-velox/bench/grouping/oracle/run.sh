#!/usr/bin/env bash
# Computes all groups of the benchmark's queries from the raw logs, without CLP, and from them the expected results.
#   run.sh <output directory>            all 260 files, about 5 minutes
#   run.sh --check <output directory>    first the oracle itself: made-up hard cases, and a sample of the raw logs
#                                        (SAMPLE, a directory with some files) against a second implementation
# Fails if the results differ from those in queries.json, unless UPDATE=1. THREADS, default 5.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")")
. "$HERE/../config.sh"
check=; [[ $1 != --check ]] || { check=1; shift; }
OUT=$1; mkdir -p "$OUT"
: "${SAMPLE:=$BENCH_WORK/sample}"
cargo build --release --locked --manifest-path "$HERE/Cargo.toml"
ORACLE=$HERE/target/release/ndjson-oracle
if [[ -n $check ]]; then
    python3 -I "$HERE/check_groups.py" --hard-cases "$ORACLE"
    cat "$SAMPLE"/* | "$ORACLE" --raw --threads "$THREADS" --queries "$HERE/groups.jsonl" --groups "$OUT/sample" > "$OUT/sample.json"
    python3 -I "$HERE/check_groups.py" "$HERE/groups.jsonl" "$OUT/sample" "$SAMPLE"/*
fi
unpack=(gzip -dc)
[[ -z $(command -v pigz) ]] || unpack=(pigz -dc)
"${unpack[@]}" "$MONGODB_TAR" | "$ORACLE" --threads "$THREADS" --queries "$HERE/groups.jsonl" --groups "$OUT/groups" > "$OUT/summary.json"
python3 -I "$HERE/truth.py" "$OUT" "$HERE/../queries.json"
