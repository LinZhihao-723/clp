#ifndef CLP_VELOX_ROW_FILTER_HPP
#define CLP_VELOX_ROW_FILTER_HPP

#include <cstdint>
#include <map>
#include <memory>
#include <string>
#include <unordered_map>
#include <vector>

#include <velox/core/ITypedExpr.h>

#include <clp_s/SchemaTree.hpp>
#include <clp_s/search/ast/Expression.hpp>
#include <clp_velox/types.hpp>

namespace clp_velox {
/**
 * Registers the functions that the expressions of `create_row_filter` use.
 */
auto register_filter_functions() -> void;

struct FilterColumn {
    int32_t node_id{};
    ColumnType type{};
};

/**
 * The conditions of all schemas as one expression that Velox evaluates.
 */
struct RowFilter {
    // Methods
    [[nodiscard]] static auto get_column_name(FilterColumn const& column) -> std::string;

    [[nodiscard]] auto needs_columns(int32_t schema_id) const -> bool {
        return nullptr != conditions.at(static_cast<size_t>(condition_indices.at(schema_id)));
    }

    [[nodiscard]] auto has_condition_column() const -> bool { return 1 < conditions.size(); }

    // Variables
    std::vector<FilterColumn> columns;
    // The distinct conditions, of which nullptr matches every row.
    std::vector<facebook::velox::core::TypedExprPtr> conditions;
    // Only has the schemas that can contain matches.
    std::unordered_map<int32_t, int64_t> condition_indices;
    // nullptr if every row of these schemas matches.
    facebook::velox::core::TypedExprPtr expr;
};

inline constexpr char const* cConditionColumnName{"condition"};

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
