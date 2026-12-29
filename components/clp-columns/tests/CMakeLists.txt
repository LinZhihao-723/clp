set(CLP_COLUMNS_VELOX_LIBRARY "" CACHE FILEPATH "libclp_velox.so, whose results the tests compare")
if(NOT EXISTS "${CLP_COLUMNS_VELOX_LIBRARY}")
    message(FATAL_ERROR "The tests need CLP_COLUMNS_VELOX_LIBRARY; see README.md.")
endif()

find_package(Catch2 3.8.0 REQUIRED)
find_package(nlohmann_json REQUIRED)

# The interface of `clp-velox` on top of this library.
add_library(
    clp_columns_test_utils OBJECT
    aggregate_like_velox.cpp
    aggregate_like_velox.hpp
    Reader.cpp
    Reader.hpp
)
target_compile_options(clp_columns_test_utils PRIVATE -Wall -Wextra -Wpedantic)
target_include_directories(clp_columns_test_utils BEFORE PUBLIC stubs)
target_link_libraries(
    clp_columns_test_utils
    PUBLIC
    clp_columns
    clp_columns_cursor
    ${CMAKE_DL_LIBS}
)

set(CLP_VELOX_TESTS_DIR "${CLP_COLUMNS_CURSOR_DIR}/tests")
add_executable(
    clp_columns_tests
    header.c
    test-clp_columns-arrays.cpp
    "${CLP_VELOX_TESTS_DIR}/main.cpp"
    "${CLP_VELOX_TESTS_DIR}/oracle.cpp"
    "${CLP_VELOX_TESTS_DIR}/test-clp_velox-errors.cpp"
    "${CLP_VELOX_TESTS_DIR}/test-clp_velox-floats.cpp"
    "${CLP_VELOX_TESTS_DIR}/test-clp_velox-layouts.cpp"
    "${CLP_VELOX_TESTS_DIR}/test-clp_velox-row_filters.cpp"
    "${CLP_VELOX_TESTS_DIR}/test_utils.cpp"
)
set_target_properties(clp_columns_tests PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON)
target_compile_options(clp_columns_tests PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(
    clp_columns_tests
    PRIVATE
    Catch2::Catch2
    clp_columns_test_utils
    clp_s::archive_writer
)
# NOTE: `clp_velox-aggregation-*` only concern Velox itself.
add_test(NAME clp_columns_tests COMMAND clp_columns_tests "~clp_velox-aggregation-*")
# The same tests with one zstd stream for each column.
add_test(NAME clp_columns_tests_v2 COMMAND clp_columns_tests "~clp_velox-aggregation-*")
set_tests_properties(
    clp_columns_tests
    PROPERTIES
    ENVIRONMENT "CLP_COLUMNS_TEST_VELOX_LIBRARY=${CLP_COLUMNS_VELOX_LIBRARY}"
)
set_tests_properties(
    clp_columns_tests_v2
    PROPERTIES
    ENVIRONMENT
    "CLP_COLUMNS_TEST_VELOX_LIBRARY=${CLP_COLUMNS_VELOX_LIBRARY};CLP_S_TEST_COLUMN_STREAM_MIN_TABLE_SIZE=0"
)

add_executable(check-archives check-archives.cpp)
target_compile_options(check-archives PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(
    check-archives
    PRIVATE
    clp_columns_cursor
    clp_columns_test_utils
    nlohmann_json::nlohmann_json
)

# These need a process of their own.
add_executable(clp_columns_process_tests process_state.c)
set_target_properties(clp_columns_process_tests PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON)
target_compile_options(clp_columns_process_tests PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(clp_columns_process_tests PRIVATE clp_columns)
foreach(
    name IN ITEMS
    call_before_init
    init_twice
    invalid_free_memory
    keep_free_memory
    sticky_failure
    unchanged_malloc
)
    add_test(NAME clp_columns_${name} COMMAND clp_columns_process_tests ${name})
endforeach()
add_test(
    NAME clp_columns_exports
    COMMAND
        "${CMAKE_CURRENT_SOURCE_DIR}/check-exports.sh" "${CMAKE_NM}" "$<TARGET_FILE:clp_columns>"
)
