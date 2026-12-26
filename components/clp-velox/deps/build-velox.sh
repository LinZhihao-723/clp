#!/usr/bin/env bash
# Builds Velox's libraries for a global aggregation and merges them into $PREFIX/lib/libvelox_aggregation.a.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); source "$here/env.sh"
"$here/check-recipe.sh"
export CPU_TARGET=avx  # get_cxx_flags of Velox would otherwise look at the CPU of the build machine
cmake -G Ninja -S "$here/superbuild" -B "$BUILD/velox" -DCMAKE_BUILD_TYPE=Release \
    -DVELOX_SOURCE_DIR="$SRC/velox" -DCMAKE_PREFIX_PATH="$PREFIX" -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
    -DBISON_EXECUTABLE="$TOOLS/usr/bin/bison" -DFLEX_EXECUTABLE="$TOOLS/usr/bin/flex" \
    -DFLEX_INCLUDE_DIR="$TOOLS/usr/include"
cmake --build "$BUILD/velox" -j "$JOBS" --target velox_aggregation_objects
rm -f "$PREFIX/lib/libvelox_aggregation.a"
{
    echo "CREATE $PREFIX/lib/libvelox_aggregation.a"
    find "$BUILD/velox" -name '*.a' | sort | sed 's/^/ADDLIB /'
    echo SAVE; echo END
} | ar -M
ranlib "$PREFIX/lib/libvelox_aggregation.a"
cp "$here/velox-aggregation.cmake" "$PREFIX/"
ls -l "$PREFIX/lib/libvelox_aggregation.a"
