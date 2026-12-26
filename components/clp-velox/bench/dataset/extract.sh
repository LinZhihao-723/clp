#!/usr/bin/env bash
# Unpacks the raw logs (65 GiB) and compares names and sizes with manifest.tsv, which the oracle wrote.
# `extract.sh remove` deletes exactly the files of the manifest again.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
M=$BENCH/dataset/manifest.tsv
if [[ ${1:-} == remove ]]; then
    cut -f1 "$M" | while read -r name; do rm -f -- "${RAW:?}/${name:?}"; done
    rmdir "$RAW/mongodb" "$RAW"
    echo "removed the raw logs"; exit
fi
mkdir -p "$RAW"
unpack=gzip; [[ -z $(command -v pigz) ]] || unpack=pigz
$RUN tar --use-compress-program="$unpack" --no-same-owner -xf "$MONGODB_TAR" -C "$RAW"
diff <(cut -f1,2 "$M" | LC_ALL=C sort) <(cd "$RAW" && find . -type f -printf '%P\t%s\n' | LC_ALL=C sort)
echo "$(wc -l < "$M") files, $(awk -F'\t' '{s += $2} END {printf "%d", s}' "$M") bytes, as in the manifest"
