#!/usr/bin/env bash
# Compresses the raw logs through a running deployment, as one job into one dataset, with CLP's default
# settings except target_archive_size and column_stream_min_table_size, which `deployment.sh new` sets.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
t0=$(cut -d' ' -f1 /proc/uptime)
(cd "$DEPLOYMENT/package" && CLP_DISABLE_TELEMETRY=true ./sbin/compress.sh -c "$DEPLOYMENT/clp-config.yaml" \
    --dataset "$DATASET" --timestamp-key "$TIMESTAMP_KEY" "$RAW/mongodb")
echo "archive format: $(python3 -I "$BENCH/dataset/archive_version.py" "$DEPLOYMENT/var/data/archives/$DATASET")"
echo "compression took $(echo "$(cut -d' ' -f1 /proc/uptime) - $t0" | bc) s"
