find_package(Catch2 3.8.0 REQUIRED)
include(Catch)

add_executable(
    clp_velox_tests
    header.c
    main.cpp
    oracle.cpp
    oracle.hpp
    test-clp_velox-errors.cpp
    test-clp_velox-floats.cpp
    test-clp_velox-guard.cpp
    test-clp_velox-layouts.cpp
    test-clp_velox-row_filters.cpp
    test-clp_velox-timers.cpp
    test_utils.cpp
    test_utils.hpp
)
set_target_properties(clp_velox_tests PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON)
target_compile_options(clp_velox_tests PRIVATE -Wall -Wextra -Wpedantic)
target_include_directories(clp_velox_tests PRIVATE ../src)
target_link_libraries(
    clp_velox_tests
    PRIVATE
    Catch2::Catch2
    clp_s::archive_writer
    clp_velox_objects
)
target_link_options(clp_velox_tests PRIVATE -Wl,--gc-sections)
add_test(NAME clp_velox_tests COMMAND clp_velox_tests)

# These need a process of their own, and use the shared library as its callers do.
add_executable(clp_velox_process_tests process_state.c)
set_target_properties(clp_velox_process_tests PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON)
target_compile_options(clp_velox_process_tests PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(clp_velox_process_tests PRIVATE clp_velox)
foreach(
    name IN ITEMS
    call_before_init
    init_twice
    invalid_free_memory
    keep_free_memory
    sticky_failure
    unchanged_malloc
)
    add_test(NAME clp_velox_${name} COMMAND clp_velox_process_tests ${name})
endforeach()
add_test(
    NAME clp_velox_exports
    COMMAND
        "${CMAKE_CURRENT_SOURCE_DIR}/check-exports.sh" "${CMAKE_NM}" "$<TARGET_FILE:clp_velox>"
)
