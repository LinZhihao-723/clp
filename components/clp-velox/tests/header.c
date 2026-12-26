#include <stddef.h>
#include <stdint.h>

#include <clp_velox/clp_velox.h>

#define ASSERT_LAYOUT(type, size, alignment)                                                       \
    _Static_assert(sizeof(type) == (size), "unexpected size of " #type);                           \
    _Static_assert(_Alignof(type) == (alignment), "unexpected alignment of " #type)
#define ASSERT_OFFSET(type, member, offset)                                                        \
    _Static_assert(offsetof(type, member) == (offset), "unexpected offset of " #type "." #member)

ASSERT_LAYOUT(clp_velox_string, 16, 8);
ASSERT_LAYOUT(clp_velox_error, 24, 8);
ASSERT_LAYOUT(clp_velox_init_options, 16, 8);
ASSERT_LAYOUT(clp_velox_archive, 40, 8);
ASSERT_LAYOUT(clp_velox_column, 24, 8);
ASSERT_LAYOUT(clp_velox_aggregate, 8, 4);
ASSERT_LAYOUT(clp_velox_request, 112, 8);
ASSERT_LAYOUT(clp_velox_value, 24, 8);
ASSERT_LAYOUT(clp_velox_stats, 128, 8);

ASSERT_OFFSET(clp_velox_init_options, max_free_memory, 8);
ASSERT_OFFSET(clp_velox_request, archive, 0);
ASSERT_OFFSET(clp_velox_request, query, 40);
ASSERT_OFFSET(clp_velox_request, begin_millisecs, 56);
ASSERT_OFFSET(clp_velox_request, end_millisecs, 64);
ASSERT_OFFSET(clp_velox_request, flags, 72);
ASSERT_OFFSET(clp_velox_request, batch_rows, 76);
ASSERT_OFFSET(clp_velox_request, columns, 80);
ASSERT_OFFSET(clp_velox_request, num_columns, 88);
ASSERT_OFFSET(clp_velox_request, aggregates, 96);
ASSERT_OFFSET(clp_velox_request, num_aggregates, 104);

uint32_t get_abi_version_from_c(void);

uint32_t get_abi_version_from_c(void) { return clp_velox_abi_version(); }
