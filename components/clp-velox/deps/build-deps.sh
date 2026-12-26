#!/usr/bin/env bash
# Builds the dependencies as static, position-independent libraries into $PREFIX.
# Usage: build-deps.sh [name...] (default: all, in this order)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); source "$here/env.sh"
"$here/check-recipe.sh"
mkdir -p "$BUILD" "$PREFIX" "$LOGS"

lib() { # name [cmake args...]; SUBDIR: directory with the CMakeLists.txt
    local name=$1; shift
    cmake -G Ninja -S "$SRC/$name/${SUBDIR:-}" -B "$BUILD/$name" \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_CXX_STANDARD=20 -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
        -DCMAKE_CXX_FLAGS="$CPU_FLAGS" -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF \
        -DCMAKE_PREFIX_PATH="$PREFIX" -DCMAKE_INSTALL_PREFIX="$PREFIX" -DCMAKE_INSTALL_LIBDIR=lib \
        -DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DCMAKE_INSTALL_MESSAGE=LAZY "$@"
    cmake --build "$BUILD/$name" -j "$JOBS"
    cmake --install "$BUILD/$name"
}

build_absl() { lib absl -DABSL_BUILD_TESTING=OFF -DABSL_PROPAGATE_CXX_STD=ON; }
build_boost() {
    cd "$SRC/boost"
    [[ -x b2 ]] || ./bootstrap.sh --prefix="$PREFIX"
    ./b2 -j"$JOBS" -d0 --build-dir="$BUILD/boost" --prefix="$PREFIX" variant=release link=static threading=multi \
        cxxstd=20 cflags=-fPIC cxxflags="-fPIC $CPU_FLAGS" \
        --with-{atomic,context,date_time,filesystem,iostreams,process,program_options,regex,system,thread,url} \
        -sNO_BZIP2=1 -sNO_LZMA=1 -sNO_ZSTD=1 install
    cd "$here"
}
build_double-conversion() { lib double-conversion; }
build_fast-float() { lib fast-float; }
build_fmt() { lib fmt -DFMT_DOC=OFF -DFMT_TEST=OFF; }
build_gflags() { lib gflags -DBUILD_STATIC_LIBS=ON -DREGISTER_INSTALL_PREFIX=OFF; }
build_glog() { lib glog -DWITH_GTEST=OFF -DWITH_UNWIND=OFF; }
build_libevent() {
    lib libevent -DEVENT__LIBRARY_TYPE=STATIC -DEVENT__DISABLE_TESTS=ON -DEVENT__DISABLE_BENCHMARK=ON \
        -DEVENT__DISABLE_SAMPLES=ON -DEVENT__DISABLE_REGRESS=ON -DEVENT__DISABLE_OPENSSL=ON
}
build_re2() { lib re2 -DRE2_BUILD_TESTING=OFF; }
build_simdjson() { lib simdjson; }
build_xsimd() { lib xsimd; }
build_folly() {
    # The optional libraries are switched off so that a system package can't become a hidden dependency.
    lib folly -DBUILD_TESTS=OFF -DFOLLY_HAVE_INT128_T=ON -DGFLAGS_SHARED=FALSE -DBOOST_LINK_STATIC=ON \
        -DCMAKE_DISABLE_FIND_PACKAGE_{BZip2,LibLZMA,LZ4,Zstd,Snappy,LibDwarf,LibUring,LibAIO,Libsodium,LibUnwind,Libiberty}=TRUE
}

# Only CLP needs these.
build_antlr4() { SUBDIR=runtime/Cpp lib antlr4 -DANTLR4_INSTALL=ON -DANTLR_BUILD_CPP_TESTS=OFF -DANTLR_BUILD_SHARED=OFF; }
build_catch2() { lib catch2; }
build_date() { lib date; }
build_log-surgeon() { lib log-surgeon -Dlog_surgeon_BUILD_TESTING=OFF; }
build_msgpack-cxx() { lib msgpack-cxx -DMSGPACK_BUILD_DOCS=OFF -DMSGPACK_CXX20=ON; }
build_nlohmann_json() { lib nlohmann_json -DJSON_BuildTests=OFF; }
build_opentelemetry-cpp() {
    lib opentelemetry-cpp -DOPENTELEMETRY_INSTALL=ON -DWITH_BENCHMARK=OFF -DWITH_EXAMPLES=OFF -DWITH_FUNC_TESTS=OFF \
        -DWITH_OTLP_GRPC=OFF -DWITH_OTLP_HTTP=ON
}
build_protobuf() {
    lib protobuf -Dprotobuf_ABSL_PROVIDER=package -Dprotobuf_BUILD_SHARED_LIBS=OFF -Dprotobuf_BUILD_TESTS=OFF \
        -Dprotobuf_INSTALL=ON
}
build_spdlog() { lib spdlog -DSPDLOG_FMT_EXTERNAL=ON -DSPDLOG_BUILD_EXAMPLE=OFF; }
build_xxhash() { SUBDIR=cmake_unofficial lib xxhash -DXXHASH_BUILD_XXHSUM=OFF; }
build_ystdlib() { lib ystdlib -Dystdlib_BUILD_TESTING=OFF -DBoost_USE_STATIC_LIBS=ON; }
build_zstd() {
    SUBDIR=build/cmake lib zstd -DZSTD_BUILD_CONTRIB=OFF -DZSTD_BUILD_PROGRAMS=OFF -DZSTD_BUILD_SHARED=OFF \
        -DZSTD_BUILD_STATIC=ON -DZSTD_BUILD_TESTS=OFF
}

(($#)) || set -- absl boost double-conversion fast-float fmt gflags glog libevent re2 simdjson xsimd folly \
    antlr4 catch2 date log-surgeon msgpack-cxx nlohmann_json protobuf opentelemetry-cpp spdlog xxhash ystdlib zstd
for name; do
    start=$SECONDS
    "build_$name" > "$LOGS/dep-$name.log" 2>&1 || { echo "$name FAILED"; tail -40 "$LOGS/dep-$name.log"; exit 1; }
    echo "$name ok, $((SECONDS - start)) s"
done
