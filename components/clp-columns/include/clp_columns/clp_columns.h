#ifndef CLP_COLUMNS_CLP_COLUMNS_H
#define CLP_COLUMNS_CLP_COLUMNS_H

#include <stdint.h>

#define CLP_COLUMNS_API __attribute__((visibility("default")))

#ifdef __cplusplus
    #define CLP_COLUMNS_NOEXCEPT noexcept
extern "C" {
#else
    #define CLP_COLUMNS_NOEXCEPT
#endif

#define CLP_COLUMNS_ABI_VERSION 2

/* Status codes. Only CLP_COLUMNS_OK means that the outputs are valid. Those that clp_velox.h has
   too have the same number there. */
#define CLP_COLUMNS_OK 0
#define CLP_COLUMNS_INVALID_ARGUMENT 1
#define CLP_COLUMNS_INVALID_QUERY 2
#define CLP_COLUMNS_UNSUPPORTED 3
#define CLP_COLUMNS_ARCHIVE_READ 4
#define CLP_COLUMNS_OUT_OF_MEMORY 6
#define CLP_COLUMNS_INTERNAL 7
#define CLP_COLUMNS_NOT_INITIALIZED 8
#define CLP_COLUMNS_IN_USE 9 /* arrays of the current table haven't been released */

/* clp_columns_init_options.log_level */
#define CLP_COLUMNS_LOG_INFO 0
#define CLP_COLUMNS_LOG_WARNING 1
#define CLP_COLUMNS_LOG_ERROR 2

/* clp_columns_init_options.max_free_memory */
#define CLP_COLUMNS_UNCHANGED_MALLOC 0u
#define CLP_COLUMNS_LIMIT_MAX_FREE_MEMORY 2147483647u

/* clp_columns_archive.source */
#define CLP_COLUMNS_SOURCE_FILESYSTEM 0

/* clp_columns_column.type and clp_columns_layout.column_types, with their Arrow types. Only
   conditions use CLP_COLUMNS_COLUMN_BOOLEAN. */
#define CLP_COLUMNS_COLUMN_INT64 0     /* Int64 */
#define CLP_COLUMNS_COLUMN_FLOAT64 1   /* Float64 */
#define CLP_COLUMNS_COLUMN_TIMESTAMP 2 /* Int64, in Unix epoch nanoseconds */
#define CLP_COLUMNS_COLUMN_BOOLEAN 3   /* UInt8, 0 or 1 */
/* Int64, an ID for the string of each row, whose text clp_columns_get_key_texts returns. Equal
   strings of an archive have equal IDs. */
#define CLP_COLUMNS_COLUMN_STRING_KEY 5

/* clp_columns_request.flags */
#define CLP_COLUMNS_HAS_BEGIN 1u
#define CLP_COLUMNS_HAS_END 2u
#define CLP_COLUMNS_IGNORE_CASE 4u

/* clp_columns_condition_node.kind */
#define CLP_COLUMNS_NODE_AND 0
#define CLP_COLUMNS_NODE_OR 1
#define CLP_COLUMNS_NODE_NOT 2
#define CLP_COLUMNS_NODE_COMPARE_INTEGER 3 /* any column but CLP_COLUMNS_COLUMN_FLOAT64 */
#define CLP_COLUMNS_NODE_FLOAT64_RANGE 4   /* low <= column <= high */

/* clp_columns_condition_node.comparison */
#define CLP_COLUMNS_EQ 0
#define CLP_COLUMNS_NE 1
#define CLP_COLUMNS_LT 2
#define CLP_COLUMNS_LE 3
#define CLP_COLUMNS_GT 4
#define CLP_COLUMNS_GE 5

#ifndef ARROW_C_DATA_INTERFACE
    #define ARROW_C_DATA_INTERFACE

    #define ARROW_FLAG_DICTIONARY_ORDERED 1
    #define ARROW_FLAG_NULLABLE 2
    #define ARROW_FLAG_MAP_KEYS_SORTED 4

struct ArrowSchema {
    char const* format;
    char const* name;
    char const* metadata;
    int64_t flags;
    int64_t n_children;
    struct ArrowSchema** children;
    struct ArrowSchema* dictionary;
    void (*release)(struct ArrowSchema*);
    void* private_data;
};

struct ArrowArray {
    int64_t length;
    int64_t null_count;
    int64_t offset;
    int64_t n_buffers;
    int64_t n_children;
    void const** buffers;
    struct ArrowArray** children;
    struct ArrowArray* dictionary;
    void (*release)(struct ArrowArray*);
    void* private_data;
};
#endif /* ARROW_C_DATA_INTERFACE */

/* UTF-8 without a terminating zero. data may be NULL if size is 0. */
typedef struct clp_columns_string {
    char const* data;
    uint64_t size;
} clp_columns_string;

/* The caller provides message and capacity. The library writes at most capacity bytes, cut at a
   character boundary, without a terminating zero, and sets size to the number of bytes written. */
typedef struct clp_columns_error {
    char* message;
    uint64_t capacity;
    uint64_t size;
} clp_columns_error;

typedef struct clp_columns_init_options {
    int32_t log_level;
    int32_t reserved; /* 0 */
    /* As clp_velox_init_options.max_free_memory, but enforced by clp_columns_close. */
    uint64_t max_free_memory;
} clp_columns_init_options;

typedef struct clp_columns_archive {
    int32_t source;
    int32_t reserved;              /* 0 */
    clp_columns_string location;   /* the path of the archive's file or directory */
    clp_columns_string archive_id; /* only for messages */
} clp_columns_archive;

typedef struct clp_columns_column {
    clp_columns_string path; /* keys joined by '.', escaped as in KQL */
    int32_t type;            /* not CLP_COLUMNS_COLUMN_BOOLEAN */
    int32_t reserved;        /* 0 */
} clp_columns_column;

typedef struct clp_columns_request {
    clp_columns_archive archive;
    clp_columns_string query; /* KQL; "*" matches every event */
    int64_t begin_millisecs;  /* inclusive; 0 unless CLP_COLUMNS_HAS_BEGIN is set */
    int64_t end_millisecs;    /* inclusive; 0 unless CLP_COLUMNS_HAS_END is set */
    uint32_t flags;
    uint32_t reserved; /* 0 */
    clp_columns_column const* columns;
    uint64_t num_columns;
} clp_columns_request;

/* A node of a condition's syntax tree. Unused fields are 0. A condition only refers to columns that
   the tables with this condition have, so it is never NULL. */
typedef struct clp_columns_condition_node {
    int32_t kind;
    int32_t comparison;    /* of CLP_COLUMNS_NODE_COMPARE_INTEGER */
    uint32_t column;       /* index into clp_columns_layout.column_types, of the last two kinds */
    uint32_t num_operands; /* 2 or more for AND and OR, 1 for NOT */
    int64_t value;         /* of CLP_COLUMNS_NODE_COMPARE_INTEGER */
    /* Of CLP_COLUMNS_NODE_FLOAT64_RANGE. Compared as in C: NaN is in no range, and -0.0 equals 0.0.
       Neither bound is NaN. */
    double low;
    double high;
} clp_columns_condition_node;

/* The nodes in prefix order: each node comes right before its operands. Without nodes, every row
   matches. */
typedef struct clp_columns_condition {
    clp_columns_condition_node const* nodes;
    uint64_t num_nodes;
} clp_columns_condition;

/* What all batches of a reader have in common. */
typedef struct clp_columns_layout {
    /* The request's columns, and then those that conditions compare. If a condition compares a
       requested column, the column is in both parts, and its arrays share a buffer. */
    int32_t const* column_types;
    uint64_t num_columns;
    /* The distinct conditions of all tables. */
    clp_columns_condition const* conditions;
    uint64_t num_conditions;
} clp_columns_layout;

/* Consecutive rows of one table. */
typedef struct clp_columns_batch {
    uint64_t num_rows;  /* 0 at the end of the archive */
    uint64_t condition; /* index into clp_columns_layout.conditions; the rows aren't filtered yet */
} clp_columns_batch;

/* The text of the i-th ID is data[offsets[i]] to data[offsets[i + 1] - 1], without a terminating
   zero. It may contain any bytes. */
typedef struct clp_columns_key_texts {
    char const* data;
    uint64_t const* offsets;
} clp_columns_key_texts;

typedef struct clp_columns_stats {
    uint64_t num_schemas_matched;
    uint64_t num_schemas_scanned; /* tables that were read */
    uint64_t num_schemas_counted; /* tables of which only the number of rows was needed */
    uint64_t num_rows_scanned;    /* rows of the scanned and counted tables */
    uint64_t num_batches;
    uint64_t open_nanos;   /* opening, metadata, schema matching */
    uint64_t table_nanos;  /* reading and decompressing tables */
    uint64_t column_nanos; /* creating the arrays, and dictionaries of their columns */
    uint64_t num_values_viewed; /* values that the arrays have where clp-s decompressed them */
    uint64_t num_values_copied;
    uint64_t num_table_bytes_decompressed;
    uint64_t num_table_bytes_read; /* compressed; may include the following table's first bytes */
} clp_columns_stats;

/* An open archive. A reader may move between threads, but no two calls may overlap, also not for
   different readers. Arrays can be released on any thread at any time. */
typedef struct clp_columns_reader clp_columns_reader;

CLP_COLUMNS_API uint32_t clp_columns_abi_version(void) CLP_COLUMNS_NOEXCEPT;

/* Static text with the revision of CLP, valid while the library is loaded. */
CLP_COLUMNS_API clp_columns_string clp_columns_build_info(void) CLP_COLUMNS_NOEXCEPT;

/* Initializes the process on the first call. Later calls return the first call's status and ignore
   options. Without options, the log level is CLP_COLUMNS_LOG_WARNING, and malloc isn't changed.
   error may be NULL. */
CLP_COLUMNS_API int32_t clp_columns_init(
        clp_columns_init_options const* options,
        clp_columns_error* error
) CLP_COLUMNS_NOEXCEPT;

/* Opens an archive and finds the tables that can contain matches. On success, the caller must close
   *reader, and *layout is valid until then. Otherwise, *reader is NULL. error may be NULL. */
CLP_COLUMNS_API int32_t clp_columns_open(
        clp_columns_request const* request,
        clp_columns_reader** reader,
        clp_columns_layout* layout,
        clp_columns_error* error
) CLP_COLUMNS_NOEXCEPT;

/* Reads the next rows, at most max_rows, which can't be 0. columns must have room for num_columns
   arrays, and num_columns must equal clp_columns_layout.num_columns. The library overwrites them
   without releasing what they had.

   The arrays have batch->num_rows values without NULLs or children, aligned to the size of a value.
   An array whose release is NULL stands for a column that the table doesn't have, so it is NULL in
   all rows. At the end of the archive, columns isn't changed.

   The caller must release the other arrays, which are valid until then. Most of them are views of a
   buffer that the next table needs. So a call after the last rows of a table, also of the last
   table, fails with CLP_COLUMNS_IN_USE while a view is left, and can be repeated afterwards. After
   any other failure, the reader can only be closed. A failure doesn't change columns. error may be
   NULL. */
CLP_COLUMNS_API int32_t clp_columns_next_batch(
        clp_columns_reader* reader,
        uint64_t max_rows,
        clp_columns_batch* batch,
        struct ArrowArray* columns,
        uint64_t num_columns,
        clp_columns_error* error
) CLP_COLUMNS_NOEXCEPT;

/* Looks up the texts of IDs that arrays of CLP_COLUMNS_COLUMN_STRING_KEY had. On success, *texts is
   valid until the next call for this reader or until it is closed. error may be NULL. */
CLP_COLUMNS_API int32_t clp_columns_get_key_texts(
        clp_columns_reader* reader,
        int64_t const* ids,
        uint64_t num_ids,
        clp_columns_key_texts* texts,
        clp_columns_error* error
) CLP_COLUMNS_NOEXCEPT;

CLP_COLUMNS_API void clp_columns_get_stats(
        clp_columns_reader const* reader,
        clp_columns_stats* stats
) CLP_COLUMNS_NOEXCEPT;

/* Closes the archive. Arrays that haven't been released stay valid. reader may be NULL. */
CLP_COLUMNS_API void clp_columns_close(clp_columns_reader* reader) CLP_COLUMNS_NOEXCEPT;

#ifdef __cplusplus
}
#endif

#endif
