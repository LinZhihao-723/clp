#!/usr/bin/env bash
# Copies the checked archives, the metadata that describes them and the results of the checks to $ARCHIVES, read-only.
# The deployment must be running.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
need CLP_PACKAGE WORKER_IMAGE CLP_S
[[ ! -e $ARCHIVES ]] || { echo "$ARCHIVES exists"; exit 2; }
A=$DEPLOYMENT/var/data/archives/$DATASET
[[ $(wc -l < "$CHECKS/per-archive.jsonl") == $(find "$A" -type f | wc -l) ]] || { echo "run check-archives.sh first"; exit 2; }
mkdir -p "$ARCHIVES/archives" "$ARCHIVES/checks"
cp -a "$A" "$ARCHIVES/archives/$DATASET"
db=$("$BENCH/dataset/deployment.sh" database "$DEPLOYMENT")
dump() { docker exec "$db" sh -c 'exec mariadb-dump -uroot -p"$MYSQL_ROOT_PASSWORD" --single-transaction --skip-comments "$@" clp-db clp_datasets clp_archives clp_long_span_archives clp_column_metadata compression_jobs' sh "$@"; }
dump --no-create-info --replace --complete-insert --hex-blob > "$ARCHIVES/clp-metadata.sql"
dump --no-data --skip-add-drop-table > "$ARCHIVES/clp-metadata-schema.sql"
cp "$CHECKS"/{jobs,datasets,archives,columns}.tsv "$CHECKS/per-archive.jsonl" "$BENCH/queries.json" "$ARCHIVES/checks/"
cp "$BENCH/dataset/load.sh" "$ARCHIVES/"
image() { docker image inspect --format '{{.Id}}' "$1"; }
cat > "$ARCHIVES/versions.txt" <<TXT
ARCHIVE SIZE: archive_output.target_archive_size was $TARGET_ARCHIVE_SIZE bytes. CLP's default is 268435456 (256 MiB).
  1073741824 (1 GiB) gives 65 tasks with four raw files each for this dataset, and 66 archives here. The default
  gives 260: each raw file is just above 256 MiB and becomes an archive of its own. README.md has the config lines.
COLUMN STREAMS: archive_output.column_stream_min_table_size was ${COLUMN_STREAM_MIN_TABLE_SIZE:-not set}.
archives: $(find "$A" -type f | wc -l)
clp package version: $(cat "$CLP_PACKAGE/VERSION")
clp revision: ${CLP_REVISION:-unknown}
clp package image: $(cat "$CLP_PACKAGE/clp-package-image.id" 2>/dev/null || echo unknown)
worker image: $WORKER_IMAGE $(image "$WORKER_IMAGE")
database image: $(docker inspect --format '{{.Config.Image}} {{.Image}}' "$db")
clp-s that decompressed the archives for the check: sha256 $(sha256sum < "$CLP_S" | cut -d' ' -f1)
archive format: $(python3 -I "$BENCH/dataset/archive_version.py" "$ARCHIVES/archives/$DATASET")
workers: $INGEST_WORKERS
command: compress.sh --dataset $DATASET --timestamp-key '$TIMESTAMP_KEY' <raw logs>, all settings but target_archive_size at their defaults
input: mongodb.tar.gz, sha256 $(cat "$BENCH/dataset/mongodb.tar.gz.sha256")
TXT
cp "$BENCH/dataset/archives-README.md" "$ARCHIVES/README.md"
(cd "$ARCHIVES" && find . -type f ! -name SHA256SUMS ! -name README.md -printf '%P\0' | LC_ALL=C sort -z | xargs -0 sha256sum > SHA256SUMS)
(cd "$A" && grep "  archives/$DATASET/" "$ARCHIVES/SHA256SUMS" | sed "s|  archives/$DATASET/|  |" | sha256sum --check --quiet) && echo "copy and original are the same"
cat "$ARCHIVES/versions.txt"
chmod -R a-w "$ARCHIVES"
