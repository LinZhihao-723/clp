#include <stddef.h>
#include <stdint.h>

#include <clp_columns/clp_columns.h>

#define ASSERT_LAYOUT(type, size, alignment)                                                       \
    _Static_assert(sizeof(type) == (size), "unexpected size of " #type);                           \
    _Static_assert(_Alignof(type) == (alignment), "unexpected alignment of " #type)
#define ASSERT_OFFSET(type, member, offset)                                                        \
    _Static_assert(offsetof(type, member) == (offset), "unexpected offset of " #type "." #member)

ASSERT_LAYOUT(clp_columns_string, 16, 8);
ASSERT_LAYOUT(clp_columns_error, 24, 8);
ASSERT_LAYOUT(clp_columns_init_options, 16, 8);
ASSERT_LAYOUT(clp_columns_archive, 40, 8);
ASSERT_LAYOUT(clp_columns_column, 24, 8);
ASSERT_LAYOUT(clp_columns_request, 96, 8);
ASSERT_LAYOUT(clp_columns_condition_node, 40, 8);
ASSERT_LAYOUT(clp_columns_condition, 16, 8);
ASSERT_LAYOUT(clp_columns_layout, 32, 8);
ASSERT_LAYOUT(clp_columns_batch, 16, 8);
ASSERT_LAYOUT(clp_columns_key_texts, 16, 8);
ASSERT_LAYOUT(clp_columns_stats, 96, 8);
ASSERT_LAYOUT(struct ArrowArray, 80, 8);

ASSERT_OFFSET(clp_columns_init_options, max_free_memory, 8);
ASSERT_OFFSET(clp_columns_request, query, 40);
ASSERT_OFFSET(clp_columns_request, begin_millisecs, 56);
ASSERT_OFFSET(clp_columns_request, end_millisecs, 64);
ASSERT_OFFSET(clp_columns_request, flags, 72);
ASSERT_OFFSET(clp_columns_request, columns, 80);
ASSERT_OFFSET(clp_columns_request, num_columns, 88);
ASSERT_OFFSET(clp_columns_condition_node, column, 8);
ASSERT_OFFSET(clp_columns_condition_node, num_operands, 12);
ASSERT_OFFSET(clp_columns_condition_node, value, 16);
ASSERT_OFFSET(clp_columns_condition_node, low, 24);
ASSERT_OFFSET(clp_columns_condition_node, high, 32);

uint32_t get_abi_version_from_c(void);

uint32_t get_abi_version_from_c(void) { return clp_columns_abi_version(); }
