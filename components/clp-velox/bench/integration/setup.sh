#!/usr/bin/env bash
# Starts a CLP deployment of its own with the images of build-images.sh, loads the MongoDB archives of the benchmark if
# they exist, and compresses the generated logs, each file into one archive.
#   setup.sh <new directory for all state> <directory of build-images.sh>
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); BENCH=$(readlink -f "$HERE/.."); W=$1; BUILD=$(readlink -f "$2")
. "$HERE/env.sh"
: "${MONGODB_ARCHIVES:=$(. "$BENCH/config.sh" && echo "$ARCHIVES")}"
[[ ! -e $W ]] || { echo "$W exists"; exit 2; }
mkdir -p "$W"; W=$(readlink -f "$W")
echo "$BUILD" > "$W/build-directory"
export CLP_PACKAGE=$BUILD/package
python3 -I "$HERE/generate.py" "$W/logs"
[[ ! -x $BENCH/oracle/target/release/ndjson-oracle ]] ||
    python3 -I "$HERE/cross_check.py" "$W/logs" "$BENCH/oracle/target/release/ndjson-oracle"

deployment=$BENCH/dataset/deployment.sh
"$deployment" new "$W/deployment" "$W/logs"
"$deployment" start "$W/deployment" > "$W/start.log" 2>&1 || { tail -n 20 "$W/start.log"; exit 1; }
project=$("$deployment" project "$W/deployment")
# Spider's scheduler ends with exit code 0 when it loses the storage service, so CLP's default policy, on-failure, never
# starts it again, and no job runs any more. `start-clp.sh --restart-policy unless-stopped` does the same as this.
for container in $(docker ps -q --filter "label=com.docker.compose.project=$project"); do
    docker update --memory 1g --memory-swap 1g --restart unless-stopped "$container" > /dev/null
done
docker ps --filter "label=com.docker.compose.project=$project" --format '{{.Label "com.docker.compose.service"}} {{.Image}}' | sort | uniq -c

if [[ -d $MONGODB_ARCHIVES/archives ]]; then
    "$MONGODB_ARCHIVES/load.sh" deployment "$W/deployment/var/data/archives" "$("$deployment" database "$W/deployment")"
    # Older copies of load.sh don't do this, and the first compression below would then lose its archive.
    "$deployment" sql "$W/deployment" <<< "UPDATE compression_jobs SET spider_id = NULL"
    cp "$MONGODB_ARCHIVES/checks/per-archive.jsonl" "$W/"
else
    echo "$MONGODB_ARCHIVES has no archives, so the queries over them are skipped"
fi
for log in "$W"/logs/*.jsonl; do
    (cd "$W/deployment/package" && ./sbin/compress.sh -c "$W/deployment/clp-config.yaml" --dataset generated \
        --timestamp-key t "$log") > "$W/compress-$(basename "$log" .jsonl).log" 2>&1 || {
        cat "$W/compress-$(basename "$log" .jsonl).log"; exit 1; }
done
echo "$(ls "$W/deployment/var/data/archives/generated" | wc -l) archives of generated logs"
