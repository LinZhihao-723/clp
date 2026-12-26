cmake_minimum_required(VERSION 3.28)
project(clp-velox LANGUAGES C CXX)

set(CLP_VELOX_DEPS_PREFIX "" CACHE PATH "Install prefix of the dependencies that deps/ builds")
option(CLP_VELOX_BUILD_TESTING "Build the tests." OFF)

if(NOT EXISTS "${CLP_VELOX_DEPS_PREFIX}/velox-aggregation.cmake")
    message(
        FATAL_ERROR
        "CLP_VELOX_DEPS_PREFIX must be the install prefix of the dependencies; see README.md."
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
set_property(GLOBAL PROPERTY JOB_POOLS clp_velox_link=1)
set(CMAKE_JOB_POOL_LINK clp_velox_link)

# This must come before CLP, so that CLP and Velox use the same libraries.
list(PREPEND CMAKE_PREFIX_PATH "${CLP_VELOX_DEPS_PREFIX}")

foreach(name IN ITEMS ENABLE_LIBARCHIVE JSONCONSTRUCTOR REDUCER_DEPENDENCIES SEARCH_SQL)
    set(CLP_BUILD_CLP_S_${name} OFF CACHE BOOL "" FORCE)
endforeach()
set(CLP_BUILD_CLP_S_ARCHIVEWRITER ${CLP_VELOX_BUILD_TESTING} CACHE BOOL "" FORCE)
set(CLP_BUILD_CLP_REGEX_UTILS OFF CACHE BOOL "" FORCE)
set(CLP_BUILD_EXECUTABLES OFF CACHE BOOL "" FORCE)
set(CLP_BUILD_TESTING OFF CACHE BOOL "" FORCE)
add_subdirectory(../core clp EXCLUDE_FROM_ALL SYSTEM)

include("${CLP_VELOX_DEPS_PREFIX}/velox-aggregation.cmake")
find_package(spdlog REQUIRED)

# Sets `output_variable` to the revision that is checked out in `directory`.
function(get_git_revision directory output_variable)
    execute_process(
        COMMAND git describe --always --dirty --abbrev=40 --exclude=*
        WORKING_DIRECTORY "${directory}"
        OUTPUT_VARIABLE revision
        OUTPUT_STRIP_TRAILING_WHITESPACE
        RESULT_VARIABLE result
        ERROR_QUIET
    )
    if(NOT 0 EQUAL result)
        set(revision "unknown")
    endif()
    set(${output_variable} "${revision}" PARENT_SCOPE)
endfunction()

get_git_revision("${CMAKE_CURRENT_SOURCE_DIR}" CLP_VELOX_CLP_REVISION)
get_git_revision("${VELOX_AGGREGATION_SOURCE}" CLP_VELOX_VELOX_REVISION)
configure_file(src/clp_velox/build_info.hpp.in generated/clp_velox/build_info.hpp @ONLY)

add_library(
    clp_velox_objects OBJECT
    include/clp_velox/clp_velox.h
    src/clp_velox/aggregation.cpp
    src/clp_velox/aggregation.hpp
    src/clp_velox/ArchiveCursor.cpp
    src/clp_velox/ArchiveCursor.hpp
    src/clp_velox/capi.cpp
    src/clp_velox/ClpConnector.cpp
    src/clp_velox/ClpConnector.hpp
    src/clp_velox/guard.cpp
    src/clp_velox/guard.hpp
    src/clp_velox/row_filter.cpp
    src/clp_velox/row_filter.hpp
    src/clp_velox/RunError.hpp
    src/clp_velox/runtime.cpp
    src/clp_velox/runtime.hpp
    src/clp_velox/ScopedTimer.hpp
    src/clp_velox/types.hpp
    src/clp_velox/vector_builder.cpp
    src/clp_velox/vector_builder.hpp
    "${VELOX_AGGREGATION_SOURCE}/velox/functions/prestosql/Comparisons.cpp"
    "${VELOX_AGGREGATION_SOURCE}/velox/functions/prestosql/Not.cpp"
)
set_source_files_properties(
    "${VELOX_AGGREGATION_SOURCE}/velox/functions/prestosql/Comparisons.cpp"
    "${VELOX_AGGREGATION_SOURCE}/velox/functions/prestosql/Not.cpp"
    PROPERTIES
    COMPILE_OPTIONS "-w"
)
target_compile_options(clp_velox_objects PRIVATE -Wall -Wextra -Wpedantic)
target_include_directories(
    clp_velox_objects
    PUBLIC
    include
    PRIVATE
    src
    "${CMAKE_CURRENT_BINARY_DIR}/generated"
)
target_link_libraries(
    clp_velox_objects
    PUBLIC
    clp_s::archive_reader
    clp_s::search
    clp_s::search::ast
    clp_s::search::kql
    spdlog::spdlog
    velox::aggregation
)

add_library(clp_velox SHARED)
target_link_libraries(clp_velox PRIVATE clp_velox_objects)
target_include_directories(clp_velox INTERFACE include)
set(CLP_VELOX_EXPORTS_MAP "${CMAKE_CURRENT_SOURCE_DIR}/exports.map")
target_link_options(
    clp_velox
    PRIVATE
    -Wl,--version-script=${CLP_VELOX_EXPORTS_MAP}
    -Wl,--exclude-libs,ALL
    -Wl,-Bsymbolic
    -Wl,--gc-sections
    -Wl,--no-undefined
)
set_target_properties(
    clp_velox
    PROPERTIES
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}"
    LINK_DEPENDS "${CLP_VELOX_EXPORTS_MAP}"
)

if(CLP_VELOX_BUILD_TESTING)
    enable_testing()
    add_subdirectory(tests)
endif()
