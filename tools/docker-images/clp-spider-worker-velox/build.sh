#!/usr/bin/env bash

# Adds the libraries for aggregations, with Velox and without it, to a Spider worker image.
# Usage: build.sh <clp-spider-worker image> [tag of the new image]

set -o errexit
set -o nounset
set -o pipefail

script_dir="$( cd "$( dirname "${BASH_SOURCE[0]}" )" &> /dev/null && pwd )"
repo_root="${script_dir}/../../.."

# NOTE: This can't use `build_clp_image` since it always pulls the base image, which may only exist
# locally.
docker build \
    --build-arg "CLP_SPIDER_WORKER_IMAGE=${1}" \
    --file "${script_dir}/Dockerfile" \
    --iidfile "${repo_root}/build/clp-spider-worker-velox-image.id" \
    --tag "${2:-clp-spider-worker-velox:dev}" \
    "${repo_root}"
