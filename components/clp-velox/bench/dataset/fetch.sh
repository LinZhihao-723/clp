#!/usr/bin/env bash
# Makes sure that LAB's MongoDB dataset is there and has the right content. Downloads it only if the file is missing.
set -o errexit -o nounset -o pipefail
. "$(dirname "$(readlink -f "$0")")/../config.sh"
URL=https://zenodo.org/records/11075361/files/mongodb.tar.gz?download=1
if [[ ! -e $MONGODB_TAR ]]; then
    mkdir -p "$(dirname "$MONGODB_TAR")"
    code=$(curl --location --silent --show-error --retry 3 --output "$MONGODB_TAR.part" --write-out '%{http_code}' "$URL") || true
    if [[ $code == 403 ]]; then
        echo "Zenodo refuses downloads from this network (HTTP 403). Stop here, and ask Zenodo or your network's"
        echo "administrator to lift the block, or copy the file from another machine to $MONGODB_TAR."
        exit 3
    fi
    [[ $code == 200 ]] || { echo "download failed, HTTP $code"; exit 1; }
    mv "$MONGODB_TAR.part" "$MONGODB_TAR"
fi
echo "$(cat "$BENCH/dataset/mongodb.tar.gz.sha256")  $MONGODB_TAR" | sha256sum --check
