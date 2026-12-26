#!/usr/bin/env bash
# Computes the exact profile of the dataset and the expected results of the benchmark's queries.
# Usage: run.sh <mongodb.tar.gz> <output directory>
# Fails if the results differ from the expected ones in queries.json, unless UPDATE=1.
# THREADS (default 5) is the number of parser threads. RUN (default empty) is put in front of the heavy commands.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")")
INPUT=$(readlink -f "$1"); OUT=$2
mkdir -p "$OUT"
QUERIES=$HERE/../queries.json
ORACLE=$HERE/target/release/ndjson-oracle
[[ -x $ORACLE ]] || ${RUN:-} cargo build --release --locked --manifest-path "$HERE/Cargo.toml"
{
    python3 -I "$HERE/make_queries.py" oracle-input "$QUERIES"
    cat "$HERE/lab-queries.jsonl" "$HERE/check-like.jsonl" "$HERE/check-filters.jsonl"
} > "$OUT/queries.jsonl"
unpack=(gzip -dc)
[[ -z $(command -v pigz) ]] || unpack=(pigz -dc)
"${unpack[@]}" "$INPUT" | ${RUN:-} "$ORACLE" --threads "${THREADS:-5}" --queries "$OUT/queries.jsonl" --profile "$OUT/profile.json" > "$OUT/results.json"
python3 -I "$HERE/make_queries.py" fill "$QUERIES" "$OUT/results.json"
python3 -I - "$OUT/profile.json" > "$OUT/manifest.tsv" <<'PY'
import json, sys
for f in json.load(open(sys.argv[1]))["files"]:
    print(f["name"], f["bytes"], f["events"], f["begin_ms"], f["end_ms"], sep="\t")
PY
M=$HERE/../dataset/manifest.tsv
[[ -e $M && ${UPDATE:-} != 1 ]] || cp "$OUT/manifest.tsv" "$M"
cmp "$OUT/manifest.tsv" "$M"
python3 -I - "$OUT/results.json" <<'PY'
import json, sys
# The numbers of results that LAB itself expects, src/template.py, check_results.
lab = [38611, 336293, 1, 122, 52421, 38611]
rows = {q["id"]: q["rows"] for q in json.load(open(sys.argv[1]))["queries"]}
ours = [rows[f"LAB-Q{i}"] for i in range(1, 7)]
print("LAB's queries:", ours, "as LAB expects" if ours == lab else f"LAB expects {lab}")
sys.exit(ours != lab)
PY
