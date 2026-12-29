cmake_minimum_required(VERSION 3.28)
project(clp-columns LANGUAGES C CXX)

set(CLP_COLUMNS_DEPS_PREFIX "" CACHE PATH "Install prefix of the dependencies; see README.md")
option(CLP_COLUMNS_BUILD_TESTING "Build the tests." OFF)

if(NOT EXISTS "${CLP_COLUMNS_DEPS_PREFIX}/lib/libzstd.a")
    message(
        FATAL_ERROR
        "CLP_COLUMNS_DEPS_PREFIX must be the install prefix of the dependencies; see README.md."
    )
endif()

if(NOT CMAKE_BUILD_TYPE)
    set(CMAKE_BUILD_TYPE "Release" CACHE STRING "Choose the type of build." FORCE)
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_VISIBILITY_PRESET hidden)
set(CMAKE_VISIBILITY_INLINES_HIDDEN ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

# Linking with link-time optimization needs far more memory than compiling.
set_property(GLOBAL PROPERTY JOB_POOLS clp_columns_link=1)
set(CMAKE_JOB_POOL_LINK clp_columns_link)

list(PREPEND CMAKE_PREFIX_PATH "${CLP_COLUMNS_DEPS_PREFIX}")

foreach(name IN ITEMS ENABLE_LIBARCHIVE JSONCONSTRUCTOR REDUCER_DEPENDENCIES SEARCH_SQL)
    set(CLP_BUILD_CLP_S_${name} OFF CACHE BOOL "" FORCE)
endforeach()
set(CLP_BUILD_CLP_S_ARCHIVEWRITER ${CLP_COLUMNS_BUILD_TESTING} CACHE BOOL "" FORCE)
set(CLP_BUILD_CLP_REGEX_UTILS OFF CACHE BOOL "" FORCE)
set(CLP_BUILD_EXECUTABLES OFF CACHE BOOL "" FORCE)
set(CLP_BUILD_TESTING OFF CACHE BOOL "" FORCE)
add_subdirectory(../core clp EXCLUDE_FROM_ALL SYSTEM)

find_package(fmt REQUIRED)
find_package(spdlog REQUIRED)

execute_process(
    COMMAND git describe --always --dirty --abbrev=40 --exclude=*
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
    OUTPUT_VARIABLE CLP_COLUMNS_CLP_REVISION
    OUTPUT_STRIP_TRAILING_WHITESPACE
    RESULT_VARIABLE git_result
    ERROR_QUIET
)
if(NOT 0 EQUAL git_result)
    set(CLP_COLUMNS_CLP_REVISION "unknown")
endif()
configure_file(src/clp_columns/build_info.hpp.in generated/clp_columns/build_info.hpp @ONLY)

# `ArchiveCursor` of `clp-velox`, which doesn't need Velox itself, with another `row_filter.hpp`.
set(CLP_COLUMNS_CURSOR_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../clp-velox")
add_library(
    clp_columns_cursor OBJECT
    "${CLP_COLUMNS_CURSOR_DIR}/src/clp_velox/ArchiveCursor.cpp"
    src/clp_velox/row_filter.cpp
    src/clp_velox/row_filter.hpp
)
target_compile_options(clp_columns_cursor PRIVATE -Wall -Wextra -Wpedantic)
# NOTE: `src` must come before the directories of `clp-velox`.
target_include_directories(
    clp_columns_cursor
    PUBLIC
    include
    src
    "${CLP_COLUMNS_CURSOR_DIR}/src"
    "${CLP_COLUMNS_CURSOR_DIR}/include"
)
target_link_libraries(
    clp_columns_cursor
    PUBLIC
    clp_s::archive_reader
    clp_s::search
    clp_s::search::ast
    clp_s::search::kql
    fmt::fmt
    spdlog::spdlog
)

add_library(
    clp_columns SHARED
    include/clp_columns/clp_columns.h
    src/clp_columns/arrays.cpp
    src/clp_columns/arrays.hpp
    src/clp_columns/capi.cpp
    src/clp_columns/guard.cpp
    src/clp_columns/guard.hpp
    src/clp_columns/runtime.cpp
    src/clp_columns/runtime.hpp
    src/clp_columns/StringKeys.cpp
    src/clp_columns/StringKeys.hpp
)
target_compile_options(clp_columns PRIVATE -Wall -Wextra -Wpedantic)
target_include_directories(
    clp_columns
    INTERFACE
    include
    PRIVATE
    "${CMAKE_CURRENT_BINARY_DIR}/generated"
)
target_link_libraries(clp_columns PRIVATE clp_columns_cursor)
set(CLP_COLUMNS_EXPORTS_MAP "${CMAKE_CURRENT_SOURCE_DIR}/exports.map")
target_link_options(
    clp_columns
    PRIVATE
    -Wl,--version-script=${CLP_COLUMNS_EXPORTS_MAP}
    -Wl,--exclude-libs,ALL
    -Wl,-Bsymbolic
    -Wl,--gc-sections
    -Wl,--no-undefined
)
set_target_properties(
    clp_columns
    PROPERTIES
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}"
    LINK_DEPENDS "${CLP_COLUMNS_EXPORTS_MAP}"
)

if(CLP_COLUMNS_BUILD_TESTING)
    enable_testing()
    add_subdirectory(tests)
endif()
