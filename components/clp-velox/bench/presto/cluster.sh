#!/usr/bin/env bash
# A small Presto cluster with the CLP connector over the saved archives. Settings: config.sh.
#   cluster.sh setup      checks the archives, pulls the images by digest
#   cluster.sh start      starts the cluster and returns when all workers are active, or fails
#   cluster.sh stop       removes the containers, keeps the images and the named volumes
#   cluster.sh teardown   removes containers, volumes and the generated configuration, keeps the images
#   cluster.sh describe   settings, images and versions as JSON
#   cluster.sh compose <arguments>
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/config.sh"
read -r -a CPUS <<< "$WORKER_CPUS"
compose() { docker compose --file "$PRESTO/compose.yaml" --file "$PRESTO_STATE/workers.yaml" "$@"; }

write_config() {
    mkdir -p "$PRESTO_STATE/coordinator/catalog"
    cat > "$PRESTO_STATE/coordinator/config.properties" <<TXT
coordinator=true
# Both nodes must have the same version, or the worker never gets work.
presto.version=clp-bench
node-scheduler.include-coordinator=false
http-server.http.port=8080
discovery-server.enabled=true
discovery.uri=http://coordinator:8080
native-execution-enabled=true
optimizer.optimize-hash-generation=false
regex-library=RE2J
use-alternative-function-signatures=true
inline-sql-functions=false
nested-data-serialization-enabled=false
use-connector-provided-serialization-codecs=true
TXT
    cat > "$PRESTO_STATE/coordinator/jvm.config" <<TXT
-Xms$COORDINATOR_HEAP
-Xmx$COORDINATOR_HEAP
-XX:+UseG1GC
-XX:+ExitOnOutOfMemoryError
-Djdk.attach.allowAttachSelf=true
TXT
    cat > "$PRESTO_STATE/coordinator/node.properties" <<TXT
node.environment=bench
node.id=clp-bench-coordinator
node.internal-address=coordinator
node.data-dir=/var/lib/presto/data
TXT
    cat > "$PRESTO_STATE/coordinator/catalog/clp.properties" <<TXT
connector.name=clp
clp.metadata-db-url=jdbc:mysql://database:3306
clp.metadata-db-name=clp-db
clp.metadata-db-user=clp
clp.metadata-db-password=bench
clp.metadata-table-prefix=clp_
clp.metadata-refresh-interval=$METADATA_REFRESH_SECONDS
clp.metadata-expire-interval=$((METADATA_REFRESH_SECONDS * 10))
TXT
    echo "services:" > "$PRESTO_STATE/workers.yaml"
    local i w
    for i in "${!CPUS[@]}"; do
        w=$PRESTO_STATE/worker-$i
        mkdir -p "$w/catalog"
        cat > "$w/config.properties" <<TXT
presto.version=clp-bench
discovery.uri=http://coordinator:8080
http-server.http.port=7777
system-memory-gb=$WORKER_VELOX_MEMORY_GB
query-memory-gb=$WORKER_VELOX_MEMORY_GB
task.max-drivers-per-task=1
# The connector doesn't use Velox's data cache. Off, so that no cache can be in play.
async-data-cache-enabled=false
shutdown-onset-sec=1
register-test-functions=false
runtime-metrics-collection-enabled=false
plugin.dir=/opt/presto-server/plugin/clp
TXT
        cat > "$w/node.properties" <<TXT
node.environment=bench
node.id=clp-bench-worker-$i
node.location=bench
node.internal-address=worker-$i
TXT
        echo "# The worker requires this file." > "$w/velox.properties"
        printf 'connector.name=clp\nclp.storage-type=fs\n' > "$w/catalog/clp.properties"
        cat >> "$PRESTO_STATE/workers.yaml" <<TXT
  worker-$i:
    extends: {file: "$PRESTO/worker.yaml", service: "worker"}
    cpuset: "${CPUS[$i]}"
    volumes: ["$w:/opt/presto-server/etc:ro"]
TXT
    done
}

case ${1:-} in
    setup)
        # The connector treats an archive that it can't open as empty, so a damaged file would go unnoticed.
        (cd "$ARCHIVES" && sha256sum --check --quiet SHA256SUMS) && echo "archives are as saved"
        for i in "$CONNECTOR_IMAGE" "$DATABASE_IMAGE" "$COORDINATOR_IMAGE" "$NATIVE_WORKER_IMAGE"; do
            docker image inspect "$i" > /dev/null 2>&1 || docker pull --quiet "$i"
        done
        write_config ;;
    start)
        write_config
        compose up --detach --quiet-pull
        workers=0
        for _ in $(seq 120); do
            workers=$(curl -fsS "http://127.0.0.1:$PRESTO_PORT/v1/cluster" 2> /dev/null |
                python3 -I -c 'import json, sys; print(json.load(sys.stdin)["activeWorkers"])' 2> /dev/null) || workers=0
            [[ $workers == "${#CPUS[@]}" ]] && { echo "ready, $workers active workers"; exit; }
            sleep 1
        done
        compose logs --tail 40
        echo "$workers of ${#CPUS[@]} workers are active"
        exit 1 ;;
    stop)
        write_config
        compose stop --timeout 10
        # The coordinator's image declares an anonymous volume, which `compose down` alone would leave behind.
        compose rm --force --volumes
        compose down --timeout 10 ;;
    teardown)
        write_config
        compose down --timeout 10 --volumes
        rm -rf -- "${PRESTO_STATE:?}"/{coordinator,worker-*,workers.yaml}
        rmdir --ignore-fail-on-non-empty "$PRESTO_STATE" ;;
    describe)
        python3 -I - <<'PY'
import json, os
keys = ("CONNECTOR_IMAGE COORDINATOR_IMAGE NATIVE_WORKER_IMAGE DATABASE_IMAGE WORKER_CPUS"
        " WORKER_MEMORY WORKER_VELOX_MEMORY_GB CONTROL_CPUSET COORDINATOR_MEMORY COORDINATOR_HEAP DATABASE_MEMORY"
        " METADATA_REFRESH_SECONDS").split()
print(json.dumps({k.lower(): os.environ[k] for k in keys}))
PY
        ;;
    compose) shift; [[ -e $PRESTO_STATE/workers.yaml ]] || write_config; compose "$@" ;;
    *) sed -n '2,8s/^# //p' "$0"; exit 2 ;;
esac
