#include <malloc.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>

#include <clp_velox/clp_velox.h>

#define CHECK(condition)                                                                           \
    do {                                                                                           \
        if (!(condition)) {                                                                        \
            fprintf(stderr, "%s:%d: check failed: %s\n", __FILE__, __LINE__, #condition);          \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)

static int32_t aggregate_missing_archive(clp_velox_error *error) {
    clp_velox_aggregate const aggregate = {CLP_VELOX_FUNCTION_COUNT, CLP_VELOX_ALL_ROWS};
    clp_velox_request const request = {.archive = {.source = CLP_VELOX_SOURCE_FILESYSTEM,
                                                   .location = {"/nonexistent/archive", 20},
                                                   .archive_id = {"archive", 7}},
                                       .query = {"*", 1},
                                       .aggregates = &aggregate,
                                       .num_aggregates = 1};
    clp_velox_value value;
    return clp_velox_aggregate_archive(&request, &value, 1, NULL, error);
}

static int call_before_init(void) {
    char message[256];
    clp_velox_error error = {message, sizeof(message), 0};
    CHECK(CLP_VELOX_NOT_INITIALIZED == aggregate_missing_archive(&error));
    CHECK(0 < error.size);
    CHECK(CLP_VELOX_OK == clp_velox_init(NULL, &error));
    CHECK(0 == error.size);
    CHECK(CLP_VELOX_ARCHIVE_READ == aggregate_missing_archive(&error));
    CHECK(0 < error.size);
    return 0;
}

static int init_twice(void) {
    clp_velox_init_options const options = {CLP_VELOX_LOG_ERROR, 0, 0};
    clp_velox_init_options const invalid_options = {42, 0, 0};
    CHECK(CLP_VELOX_OK == clp_velox_init(&options, NULL));
    CHECK(CLP_VELOX_OK == clp_velox_init(&options, NULL));
    CHECK(CLP_VELOX_OK == clp_velox_init(&invalid_options, NULL));
    CHECK(CLP_VELOX_ARCHIVE_READ == aggregate_missing_archive(NULL));
    return 0;
}

static int sticky_failure(void) {
    clp_velox_init_options const invalid_options = {42, 0, 0};
    CHECK(CLP_VELOX_INVALID_ARGUMENT == clp_velox_init(&invalid_options, NULL));
    CHECK(CLP_VELOX_INVALID_ARGUMENT == clp_velox_init(NULL, NULL));
    CHECK(CLP_VELOX_INVALID_ARGUMENT == aggregate_missing_archive(NULL));
    return 0;
}

static void touch(char volatile *buffer, size_t size) {
    for (size_t i = 0; i < size; i += 4096) {
        buffer[i] = 1;
    }
}

static long count_page_faults_of_buffer(size_t size) {
    struct rusage before;
    struct rusage after;
    getrusage(RUSAGE_SELF, &before);
    char *const buffer = malloc(size);
    if (NULL == buffer) {
        return -1;
    }
    touch(buffer, size);
    free(buffer);
    getrusage(RUSAGE_SELF, &after);
    return after.ru_minflt - before.ru_minflt;
}

static long get_anonymous_memory(void) {
    long resident = 0;
    long shared = 0;
    FILE *const file = fopen("/proc/self/statm", "r");
    if (NULL == file) {
        return -1;
    }
    int const num_read = fscanf(file, "%*d %ld %ld", &resident, &shared);
    fclose(file);
    return 2 == num_read ? (resident - shared) * 4096 : -1;
}

static int keep_free_memory(void) {
    long const mebibyte = 1024 * 1024;
    clp_velox_init_options const options = {CLP_VELOX_LOG_ERROR, 0, 64 * mebibyte};
    size_t const size = 100 * mebibyte;
    CHECK(CLP_VELOX_OK == clp_velox_init(&options, NULL));
    long const anonymous_memory = get_anonymous_memory();
    CHECK(25000 < count_page_faults_of_buffer(size));
    CHECK(66 * mebibyte > get_anonymous_memory() - anonymous_memory);
    CHECK(10000 > count_page_faults_of_buffer(size));
    CHECK(100 > count_page_faults_of_buffer(60 * mebibyte));
    CHECK(66 * mebibyte > get_anonymous_memory() - anonymous_memory);
    CHECK(60 * mebibyte < get_anonymous_memory() - anonymous_memory);

    char *const buffer = malloc(size);
    void *const block_behind_buffer = malloc(mebibyte);
    CHECK(NULL != buffer && NULL != block_behind_buffer);
    touch(buffer, size);
    free(buffer);
    CHECK(98 * mebibyte < get_anonymous_memory() - anonymous_memory);
    CHECK(CLP_VELOX_ARCHIVE_READ == aggregate_missing_archive(NULL));
    CHECK(66 * mebibyte > get_anonymous_memory() - anonymous_memory);
    free(block_behind_buffer);
    return 0;
}

static int unchanged_malloc(void) {
    clp_velox_init_options const options = {CLP_VELOX_LOG_ERROR, 0, CLP_VELOX_UNCHANGED_MALLOC};
    size_t const size = (size_t)100 * 1024 * 1024;
    CHECK(CLP_VELOX_OK == clp_velox_init(&options, NULL));
    CHECK(25000 < count_page_faults_of_buffer(size));
    CHECK(25000 < count_page_faults_of_buffer(size));
    return 0;
}

static int invalid_free_memory(void) {
    clp_velox_init_options const options = {CLP_VELOX_LOG_ERROR, 0,
                                            (uint64_t)CLP_VELOX_LIMIT_MAX_FREE_MEMORY + 1};
    char message[256] = {0};
    clp_velox_error error = {message, sizeof(message) - 1, 0};
    CHECK(CLP_VELOX_INVALID_ARGUMENT == clp_velox_init(&options, &error));
    CHECK(NULL != strstr(message, "max_free_memory is 2147483648"));
    return 0;
}

int main(int argc, char **argv) {
    CHECK(2 == argc);
    if (0 == strcmp("call_before_init", argv[1])) {
        return call_before_init();
    }
    if (0 == strcmp("init_twice", argv[1])) {
        return init_twice();
    }
    if (0 == strcmp("sticky_failure", argv[1])) {
        return sticky_failure();
    }
    if (0 == strcmp("keep_free_memory", argv[1])) {
        return keep_free_memory();
    }
    if (0 == strcmp("unchanged_malloc", argv[1])) {
        return unchanged_malloc();
    }
    if (0 == strcmp("invalid_free_memory", argv[1])) {
        return invalid_free_memory();
    }
    return 2;
}
