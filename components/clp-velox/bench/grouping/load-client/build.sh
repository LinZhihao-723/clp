#!/usr/bin/env bash
# Builds the client that shares its connections, from this checkout and the one of Spider next to it. Both must be those
# of the images.
#   build.sh <directory of ../../integration/build-images.sh>      writes load-client there
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); BUILD=$(readlink -f "$1"); CLP=$(readlink -f "$HERE/../../../../..")
[[ ! -f $CLP/build/toolchains/rust/env ]] || . "$CLP/build/toolchains/rust/env"
cargo build --release --locked --manifest-path "$HERE/Cargo.toml" --target-dir "$HERE/target"
cp "$HERE/target/release/load-client" "$BUILD/load-client"
