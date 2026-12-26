# Builds the part of Velox that a global aggregation needs, from an unmodified Velox checkout.
# The target `velox_aggregation_objects` pulls in every required Velox library; build-velox.sh merges them.
cmake_minimum_required(VERSION 3.28)
project(velox-aggregation LANGUAGES C CXX)

set(VELOX_SOURCE_DIR "" CACHE PATH "Velox checkout")
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
set(CMAKE_POLICY_DEFAULT_CMP0077 NEW)
set(CMAKE_POLICY_DEFAULT_CMP0144 NEW)

list(PREPEND CMAKE_MODULE_PATH "${CMAKE_CURRENT_LIST_DIR}/cmake")

set(Boost_USE_STATIC_LIBS ON)
set(VELOX_DEPENDENCY_SOURCE SYSTEM)
set(VELOX_GFLAGS_TYPE static)
# Velox looks for ICU and stemmer in every configuration, but nothing built here uses them. "BUNDLED" only defines the
# targets, and nothing is downloaded because no target depends on them.
set(ICU_SOURCE BUNDLED)
set(stemmer_SOURCE BUNDLED)

set(VELOX_BUILD_TESTING OFF)
set(VELOX_BUILD_RUNNER OFF)
set(VELOX_BUILD_TEST_UTILS OFF)
set(VELOX_MONO_LIBRARY OFF)
set(VELOX_ENABLE_AGGREGATES OFF)
set(VELOX_ENABLE_CCACHE OFF)
set(VELOX_ENABLE_EXEC ON)
set(VELOX_ENABLE_EXPRESSION ON)
set(VELOX_ENABLE_GEO OFF)
set(VELOX_ENABLE_HIVE_CONNECTOR OFF)
set(VELOX_ENABLE_ICEBERG_FUNCTIONS OFF)
set(VELOX_ENABLE_PARQUET OFF)
set(VELOX_ENABLE_PRESTO_FUNCTIONS ON)
set(VELOX_ENABLE_SPARK_FUNCTIONS OFF)
set(VELOX_ENABLE_TPCDS_CONNECTOR OFF)
set(VELOX_ENABLE_TPCH_CONNECTOR OFF)
# velox_rpc_error_classification links to FBThrift even if the options that look for it are off. It isn't built here.
add_library(FBThrift::thriftcpp2 INTERFACE IMPORTED GLOBAL)

add_subdirectory("${VELOX_SOURCE_DIR}" velox EXCLUDE_FROM_ALL SYSTEM)

# Velox's own target `velox_aggregates` has about 50 aggregates and needs most Presto functions. These three need neither.
set(AGGREGATES_DIR "${VELOX_SOURCE_DIR}/velox/functions/prestosql/aggregates")
add_library(
    velox_aggregation_objects STATIC
    ${AGGREGATES_DIR}/CountAggregate.cpp
    ${AGGREGATES_DIR}/MinMaxAggregates.cpp
    ${AGGREGATES_DIR}/SumAggregate.cpp
)
separate_arguments(CPU_FLAGS UNIX_COMMAND "$ENV{CPU_FLAGS}")
target_compile_options(velox_aggregation_objects PRIVATE ${CPU_FLAGS} -fcoroutines -w)
target_compile_definitions(
    velox_aggregation_objects
    PRIVATE USE_VELOX_COMMON_BASE HAS_UNCAUGHT_EXCEPTIONS FOLLY_HAS_COROUTINES=1 VELOX_DISABLE_GOOGLETEST
)
target_include_directories(velox_aggregation_objects SYSTEM PRIVATE ${VELOX_SOURCE_DIR} ${VELOX_SOURCE_DIR}/velox/external)
target_link_libraries(
    velox_aggregation_objects
    PRIVATE velox_exec velox_functions_aggregates velox_functions_lib velox_connector_registry velox_presto_serializer
)
