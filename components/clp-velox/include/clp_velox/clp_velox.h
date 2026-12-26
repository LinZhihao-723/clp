#ifndef CLP_VELOX_CLP_VELOX_H
#define CLP_VELOX_CLP_VELOX_H

#include <stdint.h>

#define CLP_VELOX_API __attribute__((visibility("default")))

#ifdef __cplusplus
    #define CLP_VELOX_NOEXCEPT noexcept
extern "C" {
#else
    #define CLP_VELOX_NOEXCEPT
#endif

#define CLP_VELOX_ABI_VERSION 4

/* Status codes. Only CLP_VELOX_OK means that the outputs are valid. */
#define CLP_VELOX_OK 0
#define CLP_VELOX_INVALID_ARGUMENT 1
#define CLP_VELOX_INVALID_QUERY 2
#define CLP_VELOX_UNSUPPORTED 3
#define CLP_VELOX_ARCHIVE_READ 4
#define CLP_VELOX_NUMERIC_OVERFLOW 5
#define CLP_VELOX_OUT_OF_MEMORY 6
#define CLP_VELOX_INTERNAL 7
#define CLP_VELOX_NOT_INITIALIZED 8

/* clp_velox_init_options.log_level */
#define CLP_VELOX_LOG_INFO 0
#define CLP_VELOX_LOG_WARNING 1
#define CLP_VELOX_LOG_ERROR 2

/* clp_velox_init_options.max_free_memory */
#define CLP_VELOX_UNCHANGED_MALLOC 0u
#define CLP_VELOX_LIMIT_MAX_FREE_MEMORY 2147483647u

/* clp_velox_archive.source */
#define CLP_VELOX_SOURCE_FILESYSTEM 0

/* clp_velox_column.type */
#define CLP_VELOX_COLUMN_INT64 0
#define CLP_VELOX_COLUMN_FLOAT64 1
#define CLP_VELOX_COLUMN_TIMESTAMP 2

/* clp_velox_aggregate.function */
#define CLP_VELOX_FUNCTION_COUNT 0
#define CLP_VELOX_FUNCTION_SUM 1
#define CLP_VELOX_FUNCTION_MIN 2
#define CLP_VELOX_FUNCTION_MAX 3

/* clp_velox_aggregate.column for COUNT(*) */
#define CLP_VELOX_ALL_ROWS (-1)

/* clp_velox_request.batch_rows */
#define CLP_VELOX_DEFAULT_BATCH_ROWS 0u
#define CLP_VELOX_MAX_BATCH_ROWS 1048576u

/* clp_velox_request.flags */
#define CLP_VELOX_HAS_BEGIN 1u
#define CLP_VELOX_HAS_END 2u
#define CLP_VELOX_IGNORE_CASE 4u
#define CLP_VELOX_FILTER_ROWS_IN_CLP_S 8u /* instead of in Velox; only for comparison */

/* clp_velox_value.kind */
#define CLP_VELOX_VALUE_NULL 0
#define CLP_VELOX_VALUE_INT64 1
#define CLP_VELOX_VALUE_FLOAT64 2

/* UTF-8 without a terminating zero. data may be NULL if size is 0. */
typedef struct clp_velox_string {
    char const* data;
    uint64_t size;
} clp_velox_string;

/* The caller provides message and capacity. The library writes at most capacity bytes, cut at a
   character boundary, without a terminating zero, and sets size to the number of bytes written. */
typedef struct clp_velox_error {
    char* message;
    uint64_t capacity;
    uint64_t size;
} clp_velox_error;

typedef struct clp_velox_init_options {
    int32_t log_level;
    int32_t reserved; /* 0 */
    /* The bytes of free memory that glibc's malloc may keep for the next archive instead of
       returning them to the kernel, or CLP_VELOX_UNCHANGED_MALLOC. Applies to the whole process
       and is enforced at the end of each clp_velox_aggregate_archive. */
    uint64_t max_free_memory;
} clp_velox_init_options;

typedef struct clp_velox_archive {
    int32_t source;
    int32_t reserved;            /* 0 */
    clp_velox_string location;   /* the path of the archive's file or directory */
    clp_velox_string archive_id; /* only for messages */
} clp_velox_archive;

typedef struct clp_velox_column {
    clp_velox_string path; /* keys joined by '.', escaped as in KQL */
    int32_t type;
    int32_t reserved; /* 0 */
} clp_velox_column;

typedef struct clp_velox_aggregate {
    int32_t function;
    int32_t column; /* index into columns, or CLP_VELOX_ALL_ROWS */
} clp_velox_aggregate;

typedef struct clp_velox_request {
    clp_velox_archive archive;
    clp_velox_string query;      /* KQL; "*" matches every event */
    int64_t begin_millisecs;     /* inclusive; 0 unless CLP_VELOX_HAS_BEGIN is set */
    int64_t end_millisecs;       /* inclusive; 0 unless CLP_VELOX_HAS_END is set */
    uint32_t flags;
    uint32_t batch_rows;         /* CLP_VELOX_DEFAULT_BATCH_ROWS, or 1 to CLP_VELOX_MAX_BATCH_ROWS */
    clp_velox_column const* columns;
    uint64_t num_columns;
    clp_velox_aggregate const* aggregates;
    uint64_t num_aggregates;
} clp_velox_request;

typedef struct clp_velox_value {
    int32_t kind;
    int32_t reserved; /* 0 */
    int64_t int64_value;
    double float64_value;
} clp_velox_value;

typedef struct clp_velox_stats {
    uint64_t num_schemas_matched;
    uint64_t num_schemas_scanned; /* tables that were read */
    uint64_t num_rows_scanned;    /* rows of the scanned and counted tables */
    uint64_t num_rows_matched;
    uint64_t num_batches;
    uint64_t total_nanos;  /* without waiting for another call */
    uint64_t open_nanos;   /* opening, metadata, schema matching */
    uint64_t table_nanos;  /* reading and decompressing tables */
    uint64_t filter_nanos; /* evaluating the filter, in Velox or in clp-s, and its dictionaries */
    uint64_t column_nanos; /* creating the vectors, and dictionaries of their columns */
    uint64_t aggregation_nanos;
    uint64_t num_schemas_counted; /* tables of which only the number of rows was needed */
    uint64_t num_values_viewed;   /* values that Velox read where clp-s decompressed them */
    uint64_t num_values_copied;   /* 0 for num_values_* with CLP_VELOX_FILTER_ROWS_IN_CLP_S */
    uint64_t num_table_bytes_decompressed;
    uint64_t num_table_bytes_read; /* compressed; may include the following table's first bytes */
} clp_velox_stats;

CLP_VELOX_API uint32_t clp_velox_abi_version(void) CLP_VELOX_NOEXCEPT;

/* Static text with the revisions of CLP and Velox, valid while the library is loaded. */
CLP_VELOX_API clp_velox_string clp_velox_build_info(void) CLP_VELOX_NOEXCEPT;

/* Initializes the process on the first call. Later calls return the first call's status and ignore
   options. Without options, the log level is CLP_VELOX_LOG_WARNING, and malloc isn't changed. error
   may be NULL. Logs max_free_memory at any log level. */
CLP_VELOX_API int32_t clp_velox_init(
        clp_velox_init_options const* options,
        clp_velox_error* error
) CLP_VELOX_NOEXCEPT;

/* Aggregates one archive. values must have room for num_values values, and num_values must equal
   request->num_aggregates; values[i] belongs to aggregates[i]. stats and error may be NULL. */
CLP_VELOX_API int32_t clp_velox_aggregate_archive(
        clp_velox_request const* request,
        clp_velox_value* values,
        uint64_t num_values,
        clp_velox_stats* stats,
        clp_velox_error* error
) CLP_VELOX_NOEXCEPT;

#ifdef __cplusplus
}
#endif

#endif
