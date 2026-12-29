#ifndef CLP_VELOX_ROW_FILTER_HPP
#define CLP_VELOX_ROW_FILTER_HPP

#include <cstddef>
#include <cstdint>
#include <map>
#include <memory>
#include <unordered_map>
#include <vector>

#include <clp_columns/clp_columns.h>
#include <clp_s/SchemaTree.hpp>
#include <clp_s/search/ast/Expression.hpp>
#include <clp_velox/types.hpp>

// NOTE: This header replaces the one of the same name in `clp-velox`, so that `ArchiveCursor` can
// be built without Velox.
namespace clp_velox {
struct FilterColumn {
    int32_t node_id{};
    ColumnType type{};
};

/**
 * The conditions of all schemas.
 */
struct RowFilter {
    // Types
    // The nodes in prefix order, whose columns are indices into `RowFilter::columns`. Without
    // nodes, every row matches.
    using Condition = std::vector<clp_columns_condition_node>;

    // Methods
    [[nodiscard]] auto needs_columns(int32_t schema_id) const -> bool {
        return false == conditions.at(static_cast<size_t>(condition_indices.at(schema_id))).empty();
    }

    // Variables
    std::vector<FilterColumn> columns;
    // The distinct conditions.
    std::vector<Condition> conditions;
    // Only has the schemas that can contain matches.
    std::unordered_map<int32_t, int64_t> condition_indices;
};

/**
 * @param schema_exprs The condition of each schema, whose columns are resolved in the schema.
 * @param schema_tree
 * @return The filter.
 * @throws RunError with StatusCode::Unsupported if a condition isn't about numbers or booleans.
 */
[[nodiscard]] auto create_row_filter(
        std::map<int32_t, std::shared_ptr<clp_s::search::ast::Expression>> const& schema_exprs,
        clp_s::SchemaTree const& schema_tree
) -> RowFilter;
}  // namespace clp_velox

#endif  // CLP_VELOX_ROW_FILTER_HPP
