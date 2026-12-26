#!/usr/bin/env bash
# Loads the saved metadata into an empty, temporary database and runs the queries that the Presto connector runs
# (ClpMySqlMetadataProvider.java and ClpMySqlSplitProvider.java at cbe063b). Doesn't need Presto.
# Usage: check-presto-metadata.sh [database image]
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
IMAGE=${1:-mariadb:10.11.16}
db=$(docker run --detach --rm --memory 1g --env MYSQL_ROOT_PASSWORD=check --env MYSQL_DATABASE=clp-db "$IMAGE")
trap 'docker stop "$db" > /dev/null' EXIT
for _ in $(seq 60); do
    docker logs "$db" 2>&1 | grep -q "port: 3306" && break
    sleep 1
done
"$ARCHIVES/load.sh" metadata "$db" clp-db
sql() { docker exec -i "$db" mariadb -uroot -pcheck --batch --skip-column-names clp-db <<< "$1"; }
D="d.name = '$DATASET' AND d.is_deleted = FALSE"
echo "tables:"; sql "SELECT name, archive_storage_path FROM clp_datasets WHERE is_deleted = FALSE"
echo "columns by type:"
sql "SELECT c.type, COUNT(*) FROM clp_column_metadata c JOIN clp_datasets d ON d.id = c.dataset_id WHERE $D GROUP BY 1"
echo "timestamp fields that select archives:"
sql "SELECT c.name FROM clp_column_metadata c JOIN clp_datasets d ON c.dataset_id = d.id WHERE $D AND c.name IN ('$TIMESTAMP_KEY') GROUP BY c.name HAVING MIN(c.type) = 14 AND MAX(c.type) = 14"
S="FROM clp_archives a JOIN clp_datasets d ON a.dataset_id = d.id WHERE $D"
echo "splits without a time range: $(sql "SELECT COUNT(a.uuid) $S")"
python3 -I -c 'import json, sys
for q in json.load(open(sys.argv[1]))["queries"]:
    if q["time_range_ms"]: print(q["id"], q["time_range_ms"]["begin"], q["time_range_ms"]["end"])' "$BENCH/queries.json" |
while read -r id begin end; do
    echo "splits of $id: $(sql "SELECT COUNT(a.uuid) $S AND ((a.end_timestamp_millisecs >= $begin AND a.begin_timestamp_millisecs <= $end) OR (a.begin_timestamp_millisecs = 0 AND a.end_timestamp_millisecs = 0))")"
done
