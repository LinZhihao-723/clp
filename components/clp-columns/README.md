# clp-columns

A shared library that reads the number columns of one CLP archive as Arrow arrays, and its string
columns as IDs whose texts can be looked up. `clp_s` chooses, reads and decompresses the tables. The caller gets the rows of each table that can contain matches,
together with the condition that its rows must meet, and filters them itself. Only conditions on
numbers, booleans and timestamps are supported. The library has a C interface,
[clp_columns.h](include/clp_columns/clp_columns.h), and is optional: nothing else in CLP needs it to
build.

It shares `ArchiveCursor` with [clp-velox](../clp-velox), but doesn't contain Velox.

## Requirements

Those of [clp-velox](../clp-velox/README.md#requirements). The first run downloads Velox's source
too, but doesn't build it.

## Build

Run these in the root of the repository:

* `task clp-columns:build` builds the dependencies from their sources on the first run, and then
  `build/clp-columns/libclp_columns.so`.
* `task clp-columns:test` runs the tests. They include those of `clp-velox`, and compare the results
  with a Velox library that `task clp-velox:build` has built from the same sources.

These variables can be set in the environment or after the task's name:

* `CLP_CPP_MAX_PARALLELISM_PER_BUILD_TASK` (environment only): the number of parallel jobs.
* `V`: the directory of the dependencies, `build/clp-velox/deps` by default. It can be shared with
  `clp-velox`.
* `RUN`: a command to run the builds and tests with, such as a script that limits their memory.
* `VELOX_LIBRARY`: the library for the tests, `build/clp-velox/libclp_velox.so` by default.

`build/clp-columns/cmake/tests/check-archives` runs the queries of a benchmark on real archives and
checks each matching row; see [check-archives.cpp](tests/check-archives.cpp). It needs the path of
the Velox library in the environment variable `CLP_COLUMNS_TEST_VELOX_LIBRARY`.
