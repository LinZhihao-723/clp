# Paths and flags of the build. Sourced by the other scripts.
# V: output directory for downloads, sources, builds and the install prefix.
# JOBS: number of parallel compiler processes.
export V=${V:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)/build/clp-velox/deps}
export DL=$V/downloads SRC=$V/src BUILD=$V/build PREFIX=$V/install TOOLS=$V/tools LOGS=$V/logs
export JOBS=${JOBS:-6}
export CPU_FLAGS="-mavx2 -mfma -mavx -mf16c -mlzcnt -mbmi2"
export PATH=$TOOLS/usr/bin:$PATH
export LD_LIBRARY_PATH=$TOOLS/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export M4=$TOOLS/usr/bin/m4 BISON_PKGDATADIR=$TOOLS/usr/share/bison
export CC=/usr/bin/gcc CXX=/usr/bin/g++
