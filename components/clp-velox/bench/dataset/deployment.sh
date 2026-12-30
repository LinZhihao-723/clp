#!/usr/bin/env bash
# Runs a copy of a CLP package as a deployment of its own, with all of its state in one directory.
#   deployment.sh new <directory> <logs directory>
#   deployment.sh start|stop|project|database <directory>
#   deployment.sh sql <directory> [mariadb client flags...]   SQL on stdin
# Ports are PORT_BASE+{306 database, 17 MongoDB, 51 Spider, 1 API server, 3 listener, 400 web UI}. Retention is off.
# SPIDER_SCHEDULER: settings of the scheduler, e.g. "dispatch_queue_capacity: 256, tick_interval_ms: 1". Default: as delivered.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
need CLP_PACKAGE WORKER_IMAGE
cmd=$1; W=$2; shift 2
export CLP_SPIDER_WORKER_CONTAINER_IMAGE_REF=$WORKER_IMAGE SPIDER_PULL_POLICY=missing CLP_DISABLE_TELEMETRY=true
project() { echo "clp-package-$(tr -d '[:space:]' < "$W/var/log/instance-id")"; }
database() { docker ps -q --filter "label=com.docker.compose.project=$(project)" --filter label=com.docker.compose.service=database; }
if [[ $cmd == new ]]; then
    [[ ! -e $W ]] || { echo "$W exists"; exit 2; }
    mkdir -p "$W"; W=$(readlink -f "$W"); P=$PORT_BASE
    cp -a "$(readlink -f "$CLP_PACKAGE")" "$W/package"
    scheduler=
    [[ -z ${SPIDER_SCHEDULER:-} ]] || scheduler=", scheduler: {policy: resource_group_round_robin, config: {$SPIDER_SCHEDULER}}"
    cat > "$W/clp-config.yaml" <<YAML
telemetry: {disable: true}
data_directory: $W/var/data
logs_directory: $W/var/log
tmp_directory: $W/var/tmp
logs_input: {type: fs, directory: $(readlink -f "$1")}
archive_output:
  storage: {type: fs, directory: $W/var/data/archives}
  retention_period: null
  target_archive_size: $TARGET_ARCHIVE_SIZE
  ${COLUMN_STREAM_MIN_TABLE_SIZE:+column_stream_min_table_size: $COLUMN_STREAM_MIN_TABLE_SIZE}
stream_output: {storage: {type: fs, directory: $W/var/data/streams}}
bundled: [database, results_cache]
database: {type: mariadb, host: localhost, port: $((P + 306))}
results_cache: {host: localhost, port: $((P + 17)), retention_period: null}
spider: {host: localhost, port: $((P + 51)), worker: {pools: {general: {replicas: $INGEST_WORKERS}, compression: {replicas: 0}, query: {replicas: 0}}}$scheduler}
api_server: {host: localhost, port: $((P + 1)), query_result_listener: {port: $((P + 3))}}
webui: {host: localhost, port: $((P + 400))}
YAML
    if [[ -n $MAX_FREE_MEMORY ]]; then
        echo "velox_aggregation: {max_free_memory: $MAX_FREE_MEMORY}" >> "$W/clp-config.yaml"
    fi
    exit
fi
W=$(readlink -f "$W")
case $cmd in
    start) (cd "$W/package" && ./sbin/start-clp.sh -c "$W/clp-config.yaml") ;;
    stop)
        mkdir -p "$W/container-logs"
        for c in $(docker ps -aq --filter "label=com.docker.compose.project=$(project)"); do
            docker logs "$c" > "$W/container-logs/$(docker inspect --format '{{.Name}}' "$c" | sed 's|^/clp-package-[0-9a-f-]*-||').log" 2>&1 || true
        done
        (cd "$W/package" && ./sbin/stop-clp.sh -c "$W/clp-config.yaml") ;;
    project) project ;;
    database) database ;;
    sql) docker exec -i "$(database)" sh -c 'exec mariadb -uroot -p"$MYSQL_ROOT_PASSWORD" clp-db "$@"' sh "$@" ;;
    *) echo "unknown command $cmd"; exit 2 ;;
esac
