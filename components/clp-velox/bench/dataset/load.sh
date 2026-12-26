#!/usr/bin/env bash
# Loads the archives next to this script, and their metadata, into a running and fresh CLP deployment, or the metadata
# alone into an empty database for the Presto connector.
#   load.sh deployment <the deployment's archive output directory> <CLP database container>
#   load.sh metadata <MariaDB or MySQL container> <database name>   creates the tables, needs $MYSQL_ROOT_PASSWORD there
# Archives are hard-linked when both directories are on one filesystem, and copied otherwise.
set -o errexit -o nounset -o pipefail
SRC=$(dirname "$(readlink -f "$0")")
DATASET=$(ls "$SRC/archives")
count="SELECT CONCAT(COUNT(*), ' archives, ', SUM(num_log_events), ' events loaded') FROM clp_archives"
sql() { docker exec -i "$DB" sh -c 'exec "$(command -v mariadb || command -v mysql)" -uroot -p"$MYSQL_ROOT_PASSWORD" --batch --skip-column-names "$1"' sh "$NAME"; }
case ${1:-} in
    deployment)
        TOP=$2; DB=$3; NAME=clp-db; DST=$TOP/$DATASET
        [[ -d $TOP ]] || { echo "$TOP is not a directory"; exit 2; }
        [[ ! -e $DST || -z $(ls -A "$DST") ]] || { echo "$DST isn't empty"; exit 2; }
        [[ $(sql <<< "SELECT (SELECT COUNT(*) FROM clp_archives) + (SELECT COUNT(*) FROM compression_jobs)") == 0 ]] || {
            echo "the database already has archives or compression jobs"; exit 2; }
        link=()
        [[ $(stat -c %d "$SRC/archives") != "$(stat -c %d "$TOP")" ]] || link=(--link)
        mkdir -p "$DST"
        cp -a "${link[@]}" "$SRC/archives/$DATASET/." "$DST/"
        chmod u+w "$DST"
        sql < "$SRC/clp-metadata.sql"
        # The new deployment's Spider numbers its jobs from 1 again. A compression with the same number as the loaded job
        # would take that one for its own, already finished one, and lose its archives.
        sql <<< "UPDATE compression_jobs SET spider_id = NULL"
        sql <<< "$count"
        echo "$(find "$DST" -type f | wc -l) archive files in $DST" ;;
    metadata)
        DB=$2; NAME=$3
        cat "$SRC/clp-metadata-schema.sql" "$SRC/clp-metadata.sql" | sql
        sql <<< "$count" ;;
    *) sed -n '2,6s/^# //p' "$0"; exit 2 ;;
esac
