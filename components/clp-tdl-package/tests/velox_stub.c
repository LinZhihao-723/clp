/* A stand-in for the library that aggregates archives with Velox, for tests. An archive is a text
   file with what the call shall do:
     values <value>...    succeed with these values: null, unset, int64 <n>, float64 <x>, kind <n>
     status <s> <text>    fail with this status, a name in clp_velox.h or a number, and message
     message <n>          fail and claim to have written <n> bytes of a message
     echo                 fail with the request as the message, with the names in clp_velox.h
   A first line `once fail`, `once crash` or `once hang` applies to the first call for the archive
   only. That call creates the file <location>.attempted. */

#include <clp_velox/clp_velox.h>

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef STUB_ABI_VERSION
    #define STUB_ABI_VERSION CLP_VELOX_ABI_VERSION
#endif

#ifndef STUB_INIT_STATUS
    #define STUB_INIT_STATUS CLP_VELOX_OK
#endif

#ifndef STUB_MAX_FREE_MEMORY
    #define STUB_MAX_FREE_MEMORY CLP_VELOX_UNCHANGED_MALLOC
#endif

#define RETURN_NAME(prefix, name) \
    case prefix##name: \
        return #name

static int32_t init_status = CLP_VELOX_NOT_INITIALIZED;

static char const* get_source_name(int32_t source) {
    switch (source) {
        RETURN_NAME(CLP_VELOX_SOURCE_, FILESYSTEM);
        default:
            return "unknown";
    }
}

static char const* get_column_type_name(int32_t type) {
    switch (type) {
        RETURN_NAME(CLP_VELOX_COLUMN_, INT64);
        RETURN_NAME(CLP_VELOX_COLUMN_, FLOAT64);
        RETURN_NAME(CLP_VELOX_COLUMN_, TIMESTAMP);
        default:
            return "unknown";
    }
}

static char const* get_function_name(int32_t function) {
    switch (function) {
        RETURN_NAME(CLP_VELOX_FUNCTION_, COUNT);
        RETURN_NAME(CLP_VELOX_FUNCTION_, SUM);
        RETURN_NAME(CLP_VELOX_FUNCTION_, MIN);
        RETURN_NAME(CLP_VELOX_FUNCTION_, MAX);
        default:
            return "unknown";
    }
}

/* Reads a status and moves text to the message after it. */
static int32_t read_status(char** text) {
    static struct {
        char const* name;
        int32_t status;
    } const cStatuses[] = {
            {"INVALID_ARGUMENT ", CLP_VELOX_INVALID_ARGUMENT},
            {"INVALID_QUERY ", CLP_VELOX_INVALID_QUERY},
            {"UNSUPPORTED ", CLP_VELOX_UNSUPPORTED},
            {"ARCHIVE_READ ", CLP_VELOX_ARCHIVE_READ},
            {"NUMERIC_OVERFLOW ", CLP_VELOX_NUMERIC_OVERFLOW},
            {"OUT_OF_MEMORY ", CLP_VELOX_OUT_OF_MEMORY},
            {"INTERNAL ", CLP_VELOX_INTERNAL},
            {"NOT_INITIALIZED ", CLP_VELOX_NOT_INITIALIZED}
    };
    for (size_t i = 0; i < sizeof(cStatuses) / sizeof(cStatuses[0]); ++i) {
        size_t const length = strlen(cStatuses[i].name);
        if (0 == strncmp(*text, cStatuses[i].name, length)) {
            *text += length;
            return cStatuses[i].status;
        }
    }
    int32_t const status = (int32_t)strtol(*text, text, 10);
    *text += strspn(*text, " ");
    return status;
}

static void append(clp_velox_error* error, char const* format, ...) {
    char text[4096];
    va_list args;
    va_start(args, format);
    int const length = vsnprintf(text, sizeof(text), format, args);
    va_end(args);
    uint64_t size = (uint64_t)length;
    if (size > error->capacity - error->size) {
        size = error->capacity - error->size;
    }
    memcpy(error->message + error->size, text, size);
    error->size += size;
}

static int32_t fail(clp_velox_error* error, int32_t status, char const* message) {
    error->size = 0;
    append(error, "%s", message);
    return status;
}

static int32_t echo(clp_velox_request const* request, clp_velox_error* error) {
    uint32_t const known_flags = CLP_VELOX_HAS_BEGIN | CLP_VELOX_HAS_END | CLP_VELOX_IGNORE_CASE
                                 | CLP_VELOX_FILTER_ROWS_IN_CLP_S;
    error->size = 0;
    append(error,
           "source=%s id=%.*s query=%.*s begin=%lld end=%lld flags=%s%s%s%s%s batch_rows=",
           get_source_name(request->archive.source),
           (int)request->archive.archive_id.size,
           request->archive.archive_id.data,
           (int)request->query.size,
           request->query.data,
           (long long)request->begin_millisecs,
           (long long)request->end_millisecs,
           0 != (request->flags & CLP_VELOX_HAS_BEGIN) ? "HAS_BEGIN," : "",
           0 != (request->flags & CLP_VELOX_HAS_END) ? "HAS_END," : "",
           0 != (request->flags & CLP_VELOX_IGNORE_CASE) ? "IGNORE_CASE," : "",
           0 != (request->flags & CLP_VELOX_FILTER_ROWS_IN_CLP_S) ? "FILTER_ROWS_IN_CLP_S," : "",
           0 != (request->flags & ~known_flags) ? "unknown," : "");
    if (CLP_VELOX_DEFAULT_BATCH_ROWS == request->batch_rows) {
        append(error, "DEFAULT");
    } else {
        append(error, "%u", request->batch_rows);
    }
    for (uint64_t i = 0; i < request->num_columns; ++i) {
        clp_velox_column const* column = &request->columns[i];
        append(error,
               " column=%.*s:%s",
               (int)column->path.size,
               column->path.data,
               get_column_type_name(column->type));
    }
    for (uint64_t i = 0; i < request->num_aggregates; ++i) {
        clp_velox_aggregate const* aggregate = &request->aggregates[i];
        append(error, " aggregate=%s:", get_function_name(aggregate->function));
        if (CLP_VELOX_ALL_ROWS == aggregate->column) {
            append(error, "ALL_ROWS");
        } else {
            append(error, "%d", aggregate->column);
        }
    }
    return CLP_VELOX_INTERNAL;
}

static int32_t read_values(char* tokens, clp_velox_value* values, uint64_t num_values) {
    for (uint64_t i = 0; i < num_values; ++i) {
        char const* kind = strtok(tokens, " \n");
        tokens = NULL;
        if (NULL == kind) {
            return CLP_VELOX_INTERNAL;
        }
        if (0 == strcmp(kind, "unset")) {
            continue;
        }
        values[i] = (clp_velox_value){.kind = CLP_VELOX_VALUE_NULL};
        if (0 == strcmp(kind, "null")) {
            continue;
        }
        char const* value = strtok(NULL, " \n");
        if (0 == strcmp(kind, "int64")) {
            values[i].kind = CLP_VELOX_VALUE_INT64;
            values[i].int64_value = strtoll(value, NULL, 10);
        } else if (0 == strcmp(kind, "float64")) {
            values[i].kind = CLP_VELOX_VALUE_FLOAT64;
            values[i].float64_value = strtod(value, NULL);
        } else {
            values[i].kind = atoi(value);
        }
    }
    return CLP_VELOX_OK;
}

uint32_t clp_velox_abi_version(void) {
    return STUB_ABI_VERSION;
}

#ifndef STUB_WITHOUT_BUILD_INFO
clp_velox_string clp_velox_build_info(void) {
    static char const cBuildInfo[] = "stub";
    return (clp_velox_string){.data = cBuildInfo, .size = sizeof(cBuildInfo) - 1};
}
#endif

int32_t clp_velox_init(clp_velox_init_options const* options, clp_velox_error* error) {
    init_status = STUB_INIT_STATUS;
    if (CLP_VELOX_OK != init_status) {
        return fail(error, init_status, "the stub can't be initialized");
    }
    if (CLP_VELOX_LOG_WARNING != options->log_level || 0 != options->reserved
        || STUB_MAX_FREE_MEMORY != options->max_free_memory)
    {
        init_status = CLP_VELOX_INVALID_ARGUMENT;
    }
    return init_status;
}

int32_t clp_velox_aggregate_archive(
        clp_velox_request const* request,
        clp_velox_value* values,
        uint64_t num_values,
        clp_velox_stats* stats,
        clp_velox_error* error
) {
    if (CLP_VELOX_OK != init_status) {
        return init_status;
    }
    if (num_values != request->num_aggregates) {
        return fail(error, CLP_VELOX_INVALID_ARGUMENT, "the number of values is wrong");
    }

    char location[4096];
    snprintf(
            location,
            sizeof(location),
            "%.*s",
            (int)request->archive.location.size,
            request->archive.location.data
    );
    char text[4096] = {0};
    FILE* file = fopen(location, "r");
    if (NULL == file) {
        return fail(error, CLP_VELOX_ARCHIVE_READ, "can't open the archive");
    }
    size_t const length = fread(text, 1, sizeof(text) - 1, file);
    fclose(file);
    text[length] = '\0';

    char* command = text;
    if (0 == strncmp(command, "once ", 5)) {
        char const* action = command + 5;
        command = strchr(command, '\n') + 1;
        strcat(location, ".attempted");
        if (0 != access(location, F_OK)) {
            fclose(fopen(location, "w"));
            if (0 == strncmp(action, "crash", 5)) {
                abort();
            }
            if (0 == strncmp(action, "hang", 4)) {
                sleep(3600);
            }
            return fail(error, CLP_VELOX_ARCHIVE_READ, "the first call fails");
        }
    }

    if (0 == strncmp(command, "echo", 4)) {
        return echo(request, error);
    }
    if (0 == strncmp(command, "status ", 7)) {
        char* message = command + 7;
        int32_t const status = read_status(&message);
        return fail(error, status, message);
    }
    if (0 == strncmp(command, "message ", 8)) {
        memset(error->message, 'x', error->capacity);
        error->size = strtoull(command + 8, NULL, 10);
        return CLP_VELOX_INTERNAL;
    }
    if (0 != strncmp(command, "values ", 7)) {
        return fail(error, CLP_VELOX_ARCHIVE_READ, "the archive is damaged");
    }
    *stats = (clp_velox_stats){
            .num_schemas_matched = 1,
            .num_schemas_scanned = 2,
            .num_rows_scanned = 3,
            .num_rows_matched = 4,
            .num_batches = 5,
            .total_nanos = 6,
            .open_nanos = 7,
            .table_nanos = 8,
            .filter_nanos = 9,
            .column_nanos = 10,
            .aggregation_nanos = 11,
            .num_schemas_counted = 12,
            .num_values_viewed = 13,
            .num_values_copied = 14,
            .num_table_bytes_decompressed = 15,
            .num_table_bytes_read = 16
    };
    return read_values(command + 7, values, num_values);
}
