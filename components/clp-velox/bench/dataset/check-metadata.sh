#!/usr/bin/env bash
# Compares the metadata database of the running deployment with the archives on disk and with the oracle.
# Writes to $CHECKS: jobs, archives, datasets and columns as TSV files.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
mkdir -p "$CHECKS"
sql() { "$BENCH/dataset/deployment.sh" sql "$DEPLOYMENT" --batch --skip-column-names <<< "$1"; }
sql "SELECT id, status, status_msg, num_tasks, uncompressed_size, compressed_size FROM compression_jobs" > "$CHECKS/jobs.tsv"
sql "SELECT id, name, archive_storage_path, is_deleted, retention_period_minutes FROM clp_datasets" > "$CHECKS/datasets.tsv"
sql "SELECT LOWER(CONCAT_WS('-', SUBSTR(HEX(a.uuid),1,8), SUBSTR(HEX(a.uuid),9,4), SUBSTR(HEX(a.uuid),13,4), SUBSTR(HEX(a.uuid),17,4), SUBSTR(HEX(a.uuid),21))) u, d.name, a.begin_timestamp_millisecs, a.end_timestamp_millisecs, a.num_uncompressed_bytes, a.num_compressed_bytes, a.num_log_events FROM clp_archives a JOIN clp_datasets d ON d.id = a.dataset_id ORDER BY u" > "$CHECKS/archives.tsv"
sql "SELECT d.name, CONVERT(c.name USING utf8mb4), c.type FROM clp_column_metadata c JOIN clp_datasets d ON d.id = c.dataset_id ORDER BY 1, 2, 3" > "$CHECKS/columns.tsv"
python3 -I "$BENCH/dataset/check_metadata.py" "$CHECKS" "$DEPLOYMENT/var/data/archives/$DATASET" "$BENCH/queries.json"
