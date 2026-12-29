# clp-velox

A shared library that computes `COUNT`, `SUM`, `MIN` and `MAX` over the events of one CLP archive.
[Velox] filters the rows and does the aggregation, and `clp_s` chooses and reads the tables. Velox
only filters numbers, booleans and timestamps. The library has a C interface,
[clp_velox.h](include/clp_velox/clp_velox.h), and is optional: nothing else in CLP needs it to
build.

## Requirements

* Ubuntu 22.04 on x86-64, with a CPU that supports AVX2 (also where the library runs)
* GCC 11, CMake 3.28 or newer, [Task], `curl`, `git`, `java`
* `libcurl4-openssl-dev`, `libssl-dev`, `zlib1g-dev`
* The Rust toolchain that CLP needs
* The package lists of `apt-get`, since the build downloads (but doesn't install) `bison`, `flex`,
  `m4` and `ninja`
* About 4 GB of disk space, and 2.5 GB of memory for each parallel job

## Build

Run these in the root of the repository:

* `task clp-velox:build` builds Velox and all other dependencies from their sources on the first
  run, and then `build/clp-velox/libclp_velox.so`.
* `task clp-velox:test` runs the tests.
* `task clp-velox:lint-check` checks the C++ code.
* `task docker-images:spider-worker-velox BASE_IMAGE=<image>` adds the library and that of
  [clp-columns](../clp-columns) to a `clp-spider-worker` image.

These variables can be set in the environment or after the task's name:

* `CLP_CPP_MAX_PARALLELISM_PER_BUILD_TASK` (environment only): the number of parallel jobs.
* `V`: the directory of the dependencies, `build/clp-velox/deps` by default. A finished one is
  reused. If `deps/` has changed since it was built, the build stops until the directory is removed.
* `RUN`: a command to run the builds and tests with, such as a script that limits their memory.

[Task]: https://taskfile.dev/
[Velox]: https://github.com/facebookincubator/velox
