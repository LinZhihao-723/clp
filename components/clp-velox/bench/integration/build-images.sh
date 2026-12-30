#!/usr/bin/env bash
# Builds the CLP package and the worker image with the libraries clp-velox and clp-columns from this CLP checkout.
#   build-images.sh <directory for logs and the package>
# Results: the images clp-package:$TAG, clp-spider-worker:$TAG and clp-spider-worker-velox:$TAG, and <directory>/package.
# Needs the images spider-worker, spider-storage and spider-scheduler with the tag $SPIDER_TAG, built from a Spider with
# aggregators. V is a finished directory of Velox's dependencies; without it, they are built first (16 minutes, 4 GB).
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); CLP=$(readlink -f "$HERE/../../../.."); mkdir -p "$1"; OUT=$(readlink -f "$1")
: "${TAG:=velox}" "${SPIDER_TAG:=aggregator}" "${JOBS:=3}" "${RUN:=}" "${V:=$CLP/build/clp-velox/deps}"
[[ ! -e $OUT/package ]] || { echo "$OUT/package exists"; exit 2; }
docker image inspect "spider-worker:$SPIDER_TAG" > /dev/null
cd "$CLP"
export CLP_CPP_MAX_PARALLELISM_PER_BUILD_TASK=$JOBS CARGO_BUILD_JOBS=$JOBS TASK_EXTERNAL_TOOL_CONCURRENCY=$JOBS
step() { echo "[$(date +%T)] $1"; "${@:2}" > "$OUT/$1.log" 2>&1 || { tail -n 30 "$OUT/$1.log"; echo "step $1 failed, see $OUT/$1.log"; exit 1; }; }

# Older versions of tools/yscope-dev-utils don't build log-surgeon with the project's Rust toolchain on their own.
[[ ! -f build/toolchains/rust/env ]] || . build/toolchains/rust/env

step library $RUN task clp-velox:build "V=$V"
step columns $RUN task clp-columns:build "V=$V"
step package $RUN task package
step tdl-package $RUN task clp-tdl-package
step worker docker build --build-arg "SPIDER_WORKER_IMAGE=spider-worker:$SPIDER_TAG" \
    --file tools/docker-images/clp-spider-worker/Dockerfile --tag "clp-spider-worker:$TAG" .
step worker-velox tools/docker-images/clp-spider-worker-velox/build.sh "clp-spider-worker:$TAG" "clp-spider-worker-velox:$TAG"
docker tag "$(<build/clp-package-image.id)" "clp-package:$TAG"
cp -a build/clp-package "$OUT/package"

(cd build && sha256sum clp-velox/libclp_velox.so clp-columns/libclp_columns.so core/clp-s rust-targets/release/{libclp_tdl_package.so,clp-aggregate,query-coordinator}) > "$OUT/binaries.sha256"
{
    echo "clp $(git rev-parse HEAD)"
    git status --short
    echo "spider $(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "spider-worker:$SPIDER_TAG")"
} > "$OUT/sources.txt"
for image in "clp-package:$TAG" "clp-spider-worker:$TAG" "clp-spider-worker-velox:$TAG" \
    "spider-"{worker,storage,scheduler}":$SPIDER_TAG"; do
    docker image inspect --format '{{.Id}}' "$image" | sed "s|^|$image |"
done | tee "$OUT/images.txt"
