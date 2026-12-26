#!/usr/bin/env bash
# The integration test: builds the images, starts a deployment, runs check.py, and removes the deployment again.
#   run.sh <new directory for all state> [parts of check.py...]
# BUILD=<directory of build-images.sh> uses finished images. RUN is put in front of the whole test, e.g. for a lock.
# Needs Docker, Python 3.10 with PyYAML, about 8 GB of memory and 5 GB of disk. Takes about 10 minutes without the build.
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")")
if [[ -n ${RUN:-} ]]; then
    command=$RUN; unset RUN
    exec $command "$0" "$@"
fi
[[ $# -gt 0 ]] || { sed -n '2,6s/^# //p' "$0"; exit 2; }
W=$1; shift
[[ ! -e $W ]] || { echo "$W exists"; exit 2; }
mkdir -p "$(dirname "$W")"
if [[ -z ${BUILD:-} ]]; then
    BUILD=$W-build
    "$HERE/build-images.sh" "$BUILD"
fi
trap '"$HERE/teardown.sh" "$W"' EXIT
"$HERE/setup.sh" "$W" "$BUILD"
python3 "$HERE/check.py" "$W" "$@"
