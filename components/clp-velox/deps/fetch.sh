#!/usr/bin/env bash
# Downloads and unpacks the tools, the dependencies and Velox. Every archive is checked against a SHA-256.
# Can be repeated after an interruption: whatever is complete stays, the rest is fetched again.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); source "$here/env.sh"
"$here/check-recipe.sh"
mkdir -p "$DL/debs" "$SRC" "$TOOLS"

fetch() { # name sha256 url
    local file=$DL/$1.tar.gz
    if ! echo "$2  $file" | sha256sum -c --status 2>/dev/null; then
        curl -sSfL --retry 3 -o "$file" "$3"
        echo "$2  $file" | sha256sum -c --quiet
    fi
    if [[ ! -d $SRC/$1 ]]; then
        rm -rf "$SRC/$1.tmp"
        mkdir "$SRC/$1.tmp" && tar -xzf "$file" -C "$SRC/$1.tmp" --strip-components=1 && mv "$SRC/$1.tmp" "$SRC/$1"
    fi
}

for package in ninja-build bison flex m4 libfl-dev libfl2 libsigsegv2; do
    if ! compgen -G "$DL/debs/${package}_*.deb" > /dev/null; then
        rm -rf "$DL/debs.tmp"
        mkdir "$DL/debs.tmp"
        (cd "$DL/debs.tmp" && apt-get download "$package")
        mv "$DL/debs.tmp/"*.deb "$DL/debs/"
        rmdir "$DL/debs.tmp"
    fi
done
for deb in "$DL"/debs/*.deb; do dpkg -x "$deb" "$TOOLS"; done

gh=https://github.com
fetch absl 7262daa7c1711406248c10f41026d685e88223bc92817d16fb93c19adb57f669 $gh/abseil/abseil-cpp/releases/download/20250512.0/abseil-cpp-20250512.0.tar.gz
fetch boost d6c69e4459eb5d6ec208250291221e7ff4a2affde9af6e49c9303b89c687461f $gh/boostorg/boost/releases/download/boost-1.87.0/boost-1.87.0-b2-nodocs.tar.gz
fetch double-conversion a63ecb93182134ba4293fd5f22d6e08ca417caafa244afaa751cbfddf6415b13 $gh/google/double-conversion/archive/refs/tags/v3.1.5.tar.gz
fetch fast-float 76f958dd97b1cf4d8862d1f0986a47d4bdfa8845252bae15ef0f40de3b95961f $gh/fastfloat/fast_float/archive/refs/tags/v8.2.10.tar.gz
fetch fmt bc23066d87ab3168f27cef3e97d545fa63314f5c79df5ea444d41d56f962c6af $gh/fmtlib/fmt/archive/refs/tags/11.2.0.tar.gz
fetch folly 31d05e867db6d4681989aca5f901079dbc33028e3139419fd5024b611689adea $gh/facebook/folly/archive/refs/tags/v2026.01.05.00.tar.gz
fetch gflags f619a51371f41c0ad6837b2a98af9d4643b3371015d873887f7e8d3237320b2f $gh/gflags/gflags/archive/refs/tags/v2.3.0.tar.gz
fetch glog 8a83bf982f37bb70825df71a9709fa90ea9f4447fb3c099e1d720a439d88bad6 $gh/google/glog/archive/refs/tags/v0.6.0.tar.gz
fetch libevent 92e6de1be9ec176428fd2367677e61ceffc2ee1cb119035037a27d346b0403bb $gh/libevent/libevent/releases/download/release-2.1.12-stable/libevent-2.1.12-stable.tar.gz
fetch re2 eb2df807c781601c14a260a507a5bb4509be1ee626024cb45acbd57cb9d4032b $gh/google/re2/archive/refs/tags/2024-07-02.tar.gz
fetch simdjson b091107844fe928158c5c2265c20360fff312889ddf7ebc4528a0f0f8f2ff9cd $gh/simdjson/simdjson/archive/refs/tags/v4.6.4.tar.gz
fetch xsimd 73f818368b3a4dad92fab1b2933d93694241bd2365a6181747b2df1768f6afdd $gh/xtensor-stack/xsimd/archive/refs/tags/10.0.0.tar.gz

# Only CLP needs these. Versions and hashes: taskfiles/deps/main.yaml of CLP.
fetch antlr4 9f18272a9b32b622835a3365f850dd1063d60f5045fb1e12ce475ae6e18a35bb $gh/antlr/antlr4/archive/refs/tags/4.13.2.tar.gz
fetch catch2 1ab2de20460d4641553addfdfe6acd4109d871d5531f8f519a52ea4926303087 $gh/catchorg/Catch2/archive/refs/tags/v3.8.0.tar.gz
fetch date 7a390f200f0ccd207e8cff6757e04817c1a0aec3e327b006b7eb451c57ee3538 $gh/HowardHinnant/date/archive/refs/tags/v3.0.1.tar.gz
fetch log-surgeon da94979c62299e91ff5f292c0d360017e23c43686ca3a4710b8b082e1c376e4a $gh/y-scope/log-surgeon/archive/b7fceed.tar.gz
fetch msgpack-cxx 7504b7af7e7b9002ce529d4f941e1b7fb1fb435768780ce7da4abaac79bb156f $gh/msgpack/msgpack-c/releases/download/cpp-7.0.0/msgpack-cxx-7.0.0.tar.gz
fetch nlohmann_json 0d8ef5af7f9794e3263480193c491549b2ba6cc74bb018906202ada498a79406 $gh/nlohmann/json/archive/refs/tags/v3.11.3.tar.gz
fetch opentelemetry-cpp d09c2e8dd95bbc1d6ee493a89f32a4736879948d0eb59ad58c855022d1f55cc1 $gh/open-telemetry/opentelemetry-cpp/archive/refs/tags/v1.27.0.tar.gz
fetch protobuf 12bfd76d27b9ac3d65c00966901609e020481b9474ef75c7ff4601ac06fa0b82 $gh/protocolbuffers/protobuf/releases/download/v31.1/protobuf-31.1.tar.gz
fetch spdlog 15a04e69c222eb6c01094b5c7ff8a249b36bb22788d72519646fb85feb267e67 $gh/gabime/spdlog/archive/refs/tags/v1.15.3.tar.gz
fetch xxhash aae608dfe8213dfd05d909a57718ef82f30722c392344583d3f39050c7f29a80 $gh/Cyan4973/xxHash/archive/refs/tags/v0.8.3.tar.gz
fetch ystdlib 65990dc2bcc4a355c2181bfe31a7800f492309d1bcd340f52a34e85047e61bc8 $gh/y-scope/ystdlib-cpp/archive/9ed78cd.tar.gz
fetch zstd eb33e51f49a15e023950cd7825ca74a4a2b43db8354825ac24fc1b7ee09e6fa3 $gh/facebook/zstd/releases/download/v1.5.7/zstd-1.5.7.tar.gz

velox_commit=1d9c83a941f569adbccb091bd4772ee9f3cd6a01
if [[ $(git -C "$SRC/velox" rev-parse HEAD 2>/dev/null) != "$velox_commit" ]]; then
    rm -rf "$SRC/velox" "$SRC/velox.tmp"
    git init -q "$SRC/velox.tmp"
    git -C "$SRC/velox.tmp" fetch -q --depth 1 $gh/facebookincubator/velox.git $velox_commit
    git -C "$SRC/velox.tmp" checkout -q FETCH_HEAD
    mv "$SRC/velox.tmp" "$SRC/velox"
fi
[[ $(git -C "$SRC/velox" rev-parse HEAD) == "$velox_commit" ]]
echo "fetch: ok"
