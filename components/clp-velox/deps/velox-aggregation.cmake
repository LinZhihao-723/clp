# Defines the imported target `velox::aggregation`: headers, compile flags and static libraries of Velox for a global
# aggregation (sum, min, max, count) over a custom connector or in-memory vectors.
#
# Usage:
#   include(<prefix>/velox-aggregation.cmake)
#   target_link_libraries(<library> PRIVATE velox::aggregation)
include_guard(GLOBAL)

set(VELOX_AGGREGATION_PREFIX "${CMAKE_CURRENT_LIST_DIR}" CACHE PATH "Prefix with the libraries")
set(VELOX_AGGREGATION_SOURCE "${CMAKE_CURRENT_LIST_DIR}/../src/velox" CACHE PATH "Velox checkout, for the headers")

find_package(OpenSSL REQUIRED COMPONENTS Crypto SSL)
find_package(Threads REQUIRED)
find_package(ZLIB REQUIRED)

add_library(velox::aggregation INTERFACE IMPORTED GLOBAL)
target_include_directories(
    velox::aggregation
    SYSTEM INTERFACE
    "${VELOX_AGGREGATION_SOURCE}"
    "${VELOX_AGGREGATION_SOURCE}/velox/external"
    "${VELOX_AGGREGATION_PREFIX}/include"
)
target_compile_definitions(
    velox::aggregation
    INTERFACE
    FOLLY_HAS_COROUTINES=1
    HAS_UNCAUGHT_EXCEPTIONS
    NDEBUG
    USE_VELOX_COMMON_BASE
    VELOX_DISABLE_GOOGLETEST
)
target_compile_features(velox::aggregation INTERFACE cxx_std_20)
# The layout of folly's and Velox's types and the bodies of their inline functions depend on these flags.
target_compile_options(
    velox::aggregation INTERFACE $<$<COMPILE_LANGUAGE:CXX>:-mavx2;-mfma;-mavx;-mf16c;-mlzcnt;-mbmi2;-fcoroutines>
)

# One group, because the archives depend on each other in cycles.
file(GLOB velox_aggregation_absl "${VELOX_AGGREGATION_PREFIX}/lib/libabsl_*.a")
set(velox_aggregation_archives ${velox_aggregation_absl})
foreach(name IN ITEMS
    velox_aggregation folly glog gflags event re2 fmt double-conversion
    boost_context boost_filesystem boost_program_options boost_regex boost_thread boost_atomic boost_date_time
    boost_system
)
    list(APPEND velox_aggregation_archives "${VELOX_AGGREGATION_PREFIX}/lib/lib${name}.a")
endforeach()
target_link_libraries(
    velox::aggregation
    INTERFACE
    -Wl,--start-group
    ${velox_aggregation_archives}
    -Wl,--end-group
    -Wl,--as-needed
    OpenSSL::SSL
    OpenSSL::Crypto
    ZLIB::ZLIB
    Threads::Threads
    ${CMAKE_DL_LIBS}
)
