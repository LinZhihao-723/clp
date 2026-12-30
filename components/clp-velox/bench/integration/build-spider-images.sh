#!/usr/bin/env bash
# Builds the images spider-storage, spider-scheduler and spider-worker with the tag $SPIDER_TAG from a Spider checkout
# that has the aggregators. build-images.sh and the deployments of this benchmark need them.
#   build-spider-images.sh <Spider checkout> [arguments of docker build...]
# Compared with `task docker:build` in Spider, this limits the parallel jobs, tags the images, and takes the Rust version
# of CLP's toolchain, since the worker loads CLP's library. The Dockerfile takes the newest stable one. RUST_VERSION sets
# another one. The checkout isn't changed. Takes about 5 minutes, and needs internet and `task`.
set -o errexit -o nounset -o pipefail
[[ $# -gt 0 ]] || { sed -n '2,7s/^# //p' "$0"; exit 2; }
SPIDER=$(readlink -f "$1"); shift
: "${SPIDER_TAG:=aggregator}" "${RUST_VERSION:=}" "${JOBS:=3}"
[[ -e $SPIDER/components/spider-core/src/task/aggregator.rs ]] || { echo "$SPIDER has no Spider with aggregators"; exit 2; }
[[ -e $SPIDER/tools/yscope-dev-utils/exports ]] || { echo "run git submodule update --init in $SPIDER"; exit 2; }
# If these lines change in Spider, the version would silently not be pinned.
grep -q '^RUN task build:rust$' "$SPIDER/tools/docker/Dockerfile"
grep -q 'rustup toolchain install stable$' "$SPIDER/taskfiles/toolchains.yaml"
grep -q 'rustup default stable$' "$SPIDER/taskfiles/toolchains.yaml"
if [[ -z $RUST_VERSION ]]; then
    CLP=$(readlink -f "$(dirname "$(readlink -f "$0")")/../../../..")
    (cd "$CLP" && task toolchains:rust)
    RUST_VERSION=$(. "$CLP/build/toolchains/rust/env" && rustc --version | cut -d ' ' -f 2)
fi
revision=$(git -C "$SPIDER" rev-parse HEAD)
[[ -z $(git -C "$SPIDER" status --porcelain --untracked-files=no) ]] || revision+=-modified
dockerfile=$(mktemp); trap 'rm -f "$dockerfile"' EXIT
sed "s|^RUN task build:rust\$|RUN sed -i 's/rustup toolchain install stable\$/rustup toolchain install $RUST_VERSION/; s/rustup default stable\$/rustup default $RUST_VERSION/' taskfiles/toolchains.yaml\nENV CARGO_BUILD_JOBS=$JOBS\n&|" \
    "$SPIDER/tools/docker/Dockerfile" > "$dockerfile"
for service in storage scheduler worker; do
    echo "[$(date +%T)] spider-$service:$SPIDER_TAG"
    docker build --pull --target "$service" --label "org.opencontainers.image.revision=$revision" \
        --tag "spider-$service:$SPIDER_TAG" --file "$dockerfile" "$@" "$SPIDER"
done
for service in storage scheduler worker; do
    echo "spider-$service:$SPIDER_TAG $(docker image inspect --format '{{.Id}}' "spider-$service:$SPIDER_TAG")"
done
