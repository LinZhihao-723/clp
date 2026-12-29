/* A stand-in for the library that reads the columns of archives, for tests. An archive is a text
   file with a line for each of these:
     echo                       opening fails with the request as the message
     status <s> <text>          opening fails with this status, a number, and message
     layout <type>...           the types, numbers, of the columns that only conditions need
     raw_layout <type>...       the types of all columns, whatever the request has
     condition <node>...        a condition, whose nodes are and:<n>, or:<n>, not:<n>,
                                int:<column>:<comparison>:<value> and float:<column>:<low>:<high>
     table <condition> <n> <values>...
                                a table with n rows. For each column, the values without spaces and
                                separated by commas, or `-` if the table doesn't have it
     fail <s> <text>            reading fails here with this status and message
   The text of the key 0 is empty, that of 1 has a zero byte, that of a key from 1000 on is as long
   as its value, and negative keys have none. */

#include <clp_columns/clp_columns.h>

#include <inttypes.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef STUB_ABI_VERSION
    #define STUB_ABI_VERSION CLP_COLUMNS_ABI_VERSION
#endif

#ifndef STUB_INIT_STATUS
    #define STUB_INIT_STATUS CLP_COLUMNS_OK
#endif

enum {
    cMaxNumColumns = 16,
    cMaxNumConditions = 16,
    cMaxNumNodes = 32
};

/* What a reader shares with its arrays. */
typedef struct shared {
    atomic_int num_references;
    atomic_int num_arrays;
} shared;

typedef struct array_data {
    shared* shared;
    void const* buffers[2];
    void* values;
} array_data;

struct clp_columns_reader {
    shared* shared;
    char* text;
    char* next_line;
    char* columns[cMaxNumColumns];
    uint64_t condition;
    uint64_t num_rows;
    uint64_t next_row;
    int32_t types[cMaxNumColumns];
    uint64_t num_columns;
    clp_columns_condition_node nodes[cMaxNumConditions][cMaxNumNodes];
    clp_columns_condition conditions[cMaxNumConditions];
    uint64_t num_conditions;
    clp_columns_stats stats;
    char* key_data;
    uint64_t* key_offsets;
};

static int32_t init_status = CLP_COLUMNS_NOT_INITIALIZED;

static void append(clp_columns_error* error, char const* format, ...) {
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

static int32_t fail(clp_columns_error* error, int32_t status, char const* message) {
    error->size = 0;
    append(error, "%s", message);
    return status;
}

/* Fails with "<status> <message>". */
static int32_t fail_as_told(clp_columns_error* error, char* text) {
    char* message = NULL;
    int32_t const status = (int32_t)strtol(text, &message, 10);
    return fail(error, status, message + 1);
}

static int32_t echo(clp_columns_request const* request, clp_columns_error* error) {
    error->size = 0;
    append(error,
           "source=%d id=%.*s query=%.*s begin=%lld end=%lld flags=%u reserved=%d,%u",
           request->archive.source,
           (int)request->archive.archive_id.size,
           request->archive.archive_id.data,
           (int)request->query.size,
           request->query.data,
           (long long)request->begin_millisecs,
           (long long)request->end_millisecs,
           request->flags,
           request->archive.reserved,
           request->reserved);
    for (uint64_t i = 0; i < request->num_columns; ++i) {
        clp_columns_column const* column = &request->columns[i];
        append(error, " column=%.*s:%d", (int)column->path.size, column->path.data, column->type);
    }
    return CLP_COLUMNS_INTERNAL;
}

static void release_reference(shared* shared) {
    if (1 == atomic_fetch_sub(&shared->num_references, 1)) {
        free(shared);
    }
}

static void release_array(struct ArrowArray* array) {
    array_data* data = array->private_data;
    atomic_fetch_sub(&data->shared->num_arrays, 1);
    release_reference(data->shared);
    free(data->values);
    free(data);
    array->release = NULL;
}

static void read_types(clp_columns_reader* reader, char* text) {
    for (char* type = strtok(text, " "); NULL != type; type = strtok(NULL, " ")) {
        reader->types[reader->num_columns++] = atoi(type);
    }
}

static void read_nodes(clp_columns_reader* reader, char* text) {
    clp_columns_condition_node* nodes = reader->nodes[reader->num_conditions];
    uint64_t num_nodes = 0;
    for (char* token = strtok(text, " "); NULL != token; token = strtok(NULL, " ")) {
        clp_columns_condition_node node = {0};
        if (1 == sscanf(token, "and:%u", &node.num_operands)) {
            node.kind = CLP_COLUMNS_NODE_AND;
        } else if (1 == sscanf(token, "or:%u", &node.num_operands)) {
            node.kind = CLP_COLUMNS_NODE_OR;
        } else if (1 == sscanf(token, "not:%u", &node.num_operands)) {
            node.kind = CLP_COLUMNS_NODE_NOT;
        } else if (3
                   == sscanf(token,
                             "int:%u:%d:%" SCNd64,
                             &node.column,
                             &node.comparison,
                             &node.value))
        {
            node.kind = CLP_COLUMNS_NODE_COMPARE_INTEGER;
        } else if (3 == sscanf(token, "float:%u:%lf:%lf", &node.column, &node.low, &node.high)) {
            node.kind = CLP_COLUMNS_NODE_FLOAT64_RANGE;
        } else {
            node.kind = -1;
        }
        nodes[num_nodes++] = node;
    }
    reader->conditions[reader->num_conditions++]
            = (clp_columns_condition){.nodes = nodes, .num_nodes = num_nodes};
}

/* Moves the reader to the next line and terminates that line. */
static char* take_line(clp_columns_reader* reader) {
    char* line = reader->next_line;
    if ('\0' == *line) {
        return NULL;
    }
    char* end = strchr(line, '\n');
    if (NULL == end) {
        reader->next_line = line + strlen(line);
    } else {
        *end = '\0';
        reader->next_line = end + 1;
    }
    return line;
}

/* Exports the next values of a column, and moves text behind them. */
static void export_values(
        clp_columns_reader* reader,
        int32_t type,
        char** text,
        uint64_t num_values,
        struct ArrowArray* array
) {
    array_data* data = calloc(1, sizeof(array_data));
    data->values = calloc(num_values, sizeof(int64_t));
    for (uint64_t i = 0; i < num_values; ++i) {
        if (CLP_COLUMNS_COLUMN_FLOAT64 == type) {
            ((double*)data->values)[i] = strtod(*text, text);
        } else if (CLP_COLUMNS_COLUMN_BOOLEAN == type) {
            ((uint8_t*)data->values)[i] = (uint8_t)strtoul(*text, text, 10);
        } else {
            ((int64_t*)data->values)[i] = strtoll(*text, text, 10);
        }
        *text += ',' == **text ? 1 : 0;
    }
    data->buffers[1] = data->values;
    data->shared = reader->shared;
    atomic_fetch_add(&data->shared->num_references, 1);
    atomic_fetch_add(&data->shared->num_arrays, 1);
    *array = (struct ArrowArray){
            .length = (int64_t)num_values,
            .n_buffers = 2,
            .buffers = data->buffers,
            .release = release_array,
            .private_data = data
    };
}

uint32_t clp_columns_abi_version(void) {
    return STUB_ABI_VERSION;
}

#ifndef STUB_WITHOUT_BUILD_INFO
clp_columns_string clp_columns_build_info(void) {
    static char const cBuildInfo[] = "stub";
    return (clp_columns_string){.data = cBuildInfo, .size = sizeof(cBuildInfo) - 1};
}
#endif

int32_t clp_columns_init(clp_columns_init_options const* options, clp_columns_error* error) {
    init_status = STUB_INIT_STATUS;
    if (CLP_COLUMNS_OK != init_status) {
        return fail(error, init_status, "the stub can't be initialized");
    }
    if (CLP_COLUMNS_LOG_WARNING != options->log_level || 0 != options->reserved) {
        init_status = CLP_COLUMNS_INVALID_ARGUMENT;
    }
    return init_status;
}

int32_t clp_columns_open(
        clp_columns_request const* request,
        clp_columns_reader** reader,
        clp_columns_layout* layout,
        clp_columns_error* error
) {
    *reader = NULL;
    if (CLP_COLUMNS_OK != init_status) {
        return init_status;
    }
    char location[4096];
    snprintf(
            location,
            sizeof(location),
            "%.*s",
            (int)request->archive.location.size,
            request->archive.location.data
    );
    FILE* file = fopen(location, "r");
    if (NULL == file) {
        return fail(error, CLP_COLUMNS_ARCHIVE_READ, "can't open the archive");
    }
    size_t const capacity = 1U << 16U;
    clp_columns_reader* result = calloc(1, sizeof(clp_columns_reader));
    result->text = calloc(1, capacity);
    result->next_line = result->text;
    result->shared = calloc(1, sizeof(shared));
    result->shared->num_references = 1;
    size_t const length = fread(result->text, 1, capacity - 1, file);
    fclose(file);
    result->text[length] = '\0';
    for (uint64_t i = 0; i < request->num_columns; ++i) {
        result->types[result->num_columns++] = request->columns[i].type;
    }

    int32_t status = CLP_COLUMNS_OK;
    while (CLP_COLUMNS_OK == status && 0 != strncmp(result->next_line, "table ", 6)
           && 0 != strncmp(result->next_line, "fail ", 5))
    {
        char* line = take_line(result);
        if (NULL == line) {
            break;
        }
        if (0 == strcmp(line, "echo")) {
            status = echo(request, error);
        } else if (0 == strncmp(line, "status ", 7)) {
            status = fail_as_told(error, line + 7);
        } else if (0 == strncmp(line, "layout ", 7)) {
            read_types(result, line + 7);
        } else if (0 == strncmp(line, "raw_layout", 10)) {
            result->num_columns = 0;
            read_types(result, line + 10);
        } else if (0 == strncmp(line, "condition", 9)) {
            read_nodes(result, line + 9);
        } else {
            status = fail(error, CLP_COLUMNS_ARCHIVE_READ, "the archive is damaged");
        }
    }
    if (CLP_COLUMNS_OK != status) {
        clp_columns_close(result);
        return status;
    }
    *layout = (clp_columns_layout){
            .column_types = result->types,
            .num_columns = result->num_columns,
            .conditions = result->conditions,
            .num_conditions = result->num_conditions
    };
    result->stats = (clp_columns_stats){
            .num_schemas_matched = 1,
            .num_schemas_scanned = 2,
            .num_schemas_counted = 3,
            .num_rows_scanned = 4,
            .num_batches = 5,
            .open_nanos = 6,
            .table_nanos = 7,
            .column_nanos = 8,
            .num_values_viewed = 9,
            .num_values_copied = 10,
            .num_table_bytes_decompressed = 11,
            .num_table_bytes_read = 12
    };
    *reader = result;
    return CLP_COLUMNS_OK;
}

int32_t clp_columns_next_batch(
        clp_columns_reader* reader,
        uint64_t max_rows,
        clp_columns_batch* batch,
        struct ArrowArray* columns,
        uint64_t num_columns,
        clp_columns_error* error
) {
    if (num_columns != reader->num_columns || 0 == max_rows) {
        return fail(error, CLP_COLUMNS_INVALID_ARGUMENT, "the arguments are wrong");
    }
    if (reader->num_rows == reader->next_row) {
        if (0 != reader->shared->num_arrays) {
            return fail(error, CLP_COLUMNS_IN_USE, "arrays haven't been released");
        }
        char* line = take_line(reader);
        if (NULL == line) {
            *batch = (clp_columns_batch){0};
            return CLP_COLUMNS_OK;
        }
        if (0 == strncmp(line, "fail ", 5)) {
            return fail_as_told(error, line + 5);
        }
        strtok(line, " ");
        reader->condition = strtoull(strtok(NULL, " "), NULL, 10);
        reader->num_rows = strtoull(strtok(NULL, " "), NULL, 10);
        reader->next_row = 0;
        for (uint64_t i = 0; i < num_columns; ++i) {
            reader->columns[i] = strtok(NULL, " ");
        }
    }
    uint64_t num_rows = reader->num_rows - reader->next_row;
    if (num_rows > max_rows) {
        num_rows = max_rows;
    }
    for (uint64_t i = 0; i < num_columns; ++i) {
        columns[i] = (struct ArrowArray){0};
        if (0 != strcmp(reader->columns[i], "-")) {
            export_values(reader, reader->types[i], &reader->columns[i], num_rows, &columns[i]);
        }
    }
    reader->next_row += num_rows;
    *batch = (clp_columns_batch){.num_rows = num_rows, .condition = reader->condition};
    return CLP_COLUMNS_OK;
}

int32_t clp_columns_get_key_texts(
        clp_columns_reader* reader,
        int64_t const* ids,
        uint64_t num_ids,
        clp_columns_key_texts* texts,
        clp_columns_error* error
) {
    free(reader->key_data);
    free(reader->key_offsets);
    uint64_t capacity = 1;
    for (uint64_t i = 0; i < num_ids; ++i) {
        if (0 > ids[i]) {
            reader->key_data = NULL;
            reader->key_offsets = NULL;
            return fail(error, CLP_COLUMNS_ARCHIVE_READ, "a key has no text");
        }
        capacity += 32 + (uint64_t)ids[i];
    }
    reader->key_data = malloc(capacity);
    reader->key_offsets = calloc(num_ids + 1, sizeof(uint64_t));
    char* end = reader->key_data;
    for (uint64_t i = 0; i < num_ids; ++i) {
        if (1 == ids[i]) {
            memcpy(end, "a\0b", 3);
            end += 3;
        } else if (1000 <= ids[i]) {
            memset(end, 'x', (size_t)ids[i]);
            end += ids[i];
        } else if (0 != ids[i]) {
            end += sprintf(end, "key %lld", (long long)ids[i]);
        }
        reader->key_offsets[i + 1] = (uint64_t)(end - reader->key_data);
    }
    *texts = (clp_columns_key_texts){.data = reader->key_data, .offsets = reader->key_offsets};
    return CLP_COLUMNS_OK;
}

void clp_columns_get_stats(clp_columns_reader const* reader, clp_columns_stats* stats) {
    *stats = reader->stats;
}

void clp_columns_close(clp_columns_reader* reader) {
    if (NULL != reader) {
        release_reference(reader->shared);
        free(reader->key_data);
        free(reader->key_offsets);
        free(reader->text);
        free(reader);
    }
}
