#include "row_filter.hpp"

#include <algorithm>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <iterator>
#include <limits>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#include <fmt/format.h>

#include <clp_columns/clp_columns.h>
#include <clp_s/archive_constants.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_s/search/ast/AndExpr.hpp>
#include <clp_s/search/ast/ColumnDescriptor.hpp>
#include <clp_s/search/ast/EmptyExpr.hpp>
#include <clp_s/search/ast/Expression.hpp>
#include <clp_s/search/ast/FilterExpr.hpp>
#include <clp_s/search/ast/FilterOperation.hpp>
#include <clp_s/search/ast/Literal.hpp>
#include <clp_s/search/ast/OrExpr.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/types.hpp>

using clp_s::NodeType;
using clp_s::search::ast::AndExpr;
using clp_s::search::ast::EmptyExpr;
using clp_s::search::ast::Expression;
using clp_s::search::ast::FilterExpr;
using clp_s::search::ast::FilterOperation;
using clp_s::search::ast::LiteralType;
using clp_s::search::ast::OrExpr;

namespace clp_velox {
namespace {
using Nodes = RowFilter::Condition;
using Condition = std::variant<bool, Nodes>;

class Translator {
public:
    // Constructors
    Translator(clp_s::SchemaTree const& schema_tree, std::vector<FilterColumn>& columns)
            : m_schema_tree{&schema_tree},
              m_columns{&columns} {}

    // Methods
    /**
     * @param expr
     * @param negate Whether the expressions around `expr` invert it.
     * @return A constant or an expression with the same value for every row.
     */
    [[nodiscard]] auto translate(Expression& expr, bool negate) -> Condition;

private:
    // Methods
    [[nodiscard]] auto translate_filter(FilterExpr& filter, bool negate) -> Condition;

    /**
     * @param node_id
     * @param type
     * @return The index of the node's column in the filter's columns.
     */
    [[nodiscard]] auto get_column_idx(int32_t node_id, ColumnType type) -> uint32_t;

    // Variables
    clp_s::SchemaTree const* m_schema_tree;
    std::vector<FilterColumn>* m_columns;
};

/**
 * @param kind CLP_COLUMNS_NODE_AND, CLP_COLUMNS_NODE_OR or CLP_COLUMNS_NODE_NOT.
 * @param operands
 * @return The nodes of the operator and its operands.
 */
[[nodiscard]] auto combine(int32_t kind, std::vector<Nodes> const& operands) -> Nodes {
    Nodes result;
    auto& node{result.emplace_back()};
    node.kind = kind;
    node.num_operands = static_cast<uint32_t>(operands.size());
    for (auto const& operand : operands) {
        result.insert(result.end(), operand.cbegin(), operand.cend());
    }
    return result;
}

[[nodiscard]] auto compare_integer(uint32_t column_idx, int32_t comparison, int64_t value)
        -> Nodes {
    clp_columns_condition_node node{};
    node.kind = CLP_COLUMNS_NODE_COMPARE_INTEGER;
    node.comparison = comparison;
    node.column = column_idx;
    node.value = value;
    return {node};
}

[[nodiscard]] auto invert(FilterOperation operation) -> FilterOperation {
    switch (operation) {
        case FilterOperation::EQ:
            return FilterOperation::NEQ;
        case FilterOperation::NEQ:
            return FilterOperation::EQ;
        case FilterOperation::LT:
            return FilterOperation::GTE;
        case FilterOperation::GTE:
            return FilterOperation::LT;
        case FilterOperation::GT:
            return FilterOperation::LTE;
        case FilterOperation::LTE:
            return FilterOperation::GT;
        default:
            throw RunError{StatusCode::Internal, "unexpected filter operation"};
    }
}

[[nodiscard]] auto get_comparison(FilterOperation operation) -> int32_t {
    switch (operation) {
        case FilterOperation::EQ:
            return CLP_COLUMNS_EQ;
        case FilterOperation::NEQ:
            return CLP_COLUMNS_NE;
        case FilterOperation::LT:
            return CLP_COLUMNS_LT;
        case FilterOperation::GTE:
            return CLP_COLUMNS_GE;
        case FilterOperation::GT:
            return CLP_COLUMNS_GT;
        case FilterOperation::LTE:
            return CLP_COLUMNS_LE;
        default:
            throw RunError{StatusCode::Internal, "unexpected filter operation"};
    }
}

/**
 * @param column_idx
 * @param operation
 * @param operand
 * @param negate
 * @return A condition that matches the same values as `clp-s`, which compares as C++ does. So NaN
 * only matches if the condition is negated.
 */
[[nodiscard]] auto
compare_double(uint32_t column_idx, FilterOperation operation, double operand, bool negate)
        -> Condition {
    constexpr auto cInfinity{std::numeric_limits<double>::infinity()};
    if (FilterOperation::NEQ == operation) {
        return compare_double(column_idx, FilterOperation::EQ, operand, false == negate);
    }
    if (std::isnan(operand) || (FilterOperation::GT == operation && cInfinity == operand)
        || (FilterOperation::LT == operation && -cInfinity == operand))
    {
        return negate;
    }
    auto low{-cInfinity};
    auto high{cInfinity};
    switch (operation) {
        case FilterOperation::EQ:
            low = operand;
            high = operand;
            break;
        case FilterOperation::GT:
            low = std::nextafter(operand, cInfinity);
            break;
        case FilterOperation::GTE:
            low = operand;
            break;
        case FilterOperation::LT:
            high = std::nextafter(operand, -cInfinity);
            break;
        case FilterOperation::LTE:
            high = operand;
            break;
        default:
            throw RunError{StatusCode::Internal, "unexpected filter operation"};
    }
    clp_columns_condition_node node{};
    node.kind = CLP_COLUMNS_NODE_FLOAT64_RANGE;
    node.column = column_idx;
    // Adding 0.0 turns -0.0 into 0.0, so that equal conditions have equal bytes.
    node.low = low + 0.0;
    node.high = high + 0.0;
    Nodes nodes{node};
    return negate ? combine(CLP_COLUMNS_NODE_NOT, {std::move(nodes)}) : std::move(nodes);
}

auto Translator::get_column_idx(int32_t node_id, ColumnType type) -> uint32_t {
    auto const it{std::ranges::find(*m_columns, node_id, &FilterColumn::node_id)};
    auto const column_idx{static_cast<uint32_t>(std::distance(m_columns->begin(), it))};
    if (m_columns->end() == it) {
        m_columns->push_back({.node_id = node_id, .type = type});
    }
    return column_idx;
}

auto Translator::translate_filter(FilterExpr& filter, bool negate) -> Condition {
    auto const column{filter.get_column()};
    auto const operation{filter.get_operation()};
    auto const throw_unsupported = [&](std::string_view reason) {
        throw RunError{
                StatusCode::Unsupported,
                fmt::format(
                        "only numbers, booleans and timestamps can be filtered, but {} {}",
                        column->to_string(),
                        reason
                )
        };
    };

    if (FilterOperation::EXISTS == operation || FilterOperation::NEXISTS == operation) {
        if (column->has_unresolved_tokens() && false == column->is_pure_wildcard()
            && column->matches_exactly(LiteralType::ArrayT) && column->is_bound())
        {
            throw_unsupported("is inside an array");
        }
        return false == negate;
    }

    auto const is_inverted{filter.is_inverted() != negate};
    if (column->is_pure_wildcard() && false == column->matches_any(clp_s::search::ast::cAllTypes)) {
        return is_inverted;
    }
    if (column->is_pure_wildcard() || column->is_unresolved_descriptor()
        || false == column->is_bound())
    {
        throw_unsupported("has a wildcard");
    }
    if (column->has_unresolved_tokens() || column->get_leaf_position().has_value()) {
        throw_unsupported("is inside an array");
    }

    auto const& operand{filter.get_operand()};
    auto const node_id{column->get_bound_node_id()};
    for (auto parent_id{m_schema_tree->get_node(node_id).get_parent_id()};
         clp_s::constants::cRootNodeId != parent_id;
         parent_id = m_schema_tree->get_node(parent_id).get_parent_id())
    {
        auto const parent_type{m_schema_tree->get_node(parent_id).get_type()};
        if (NodeType::Object != parent_type && NodeType::Metadata != parent_type) {
            throw_unsupported("is inside an array");
        }
    }
    auto const node_type{m_schema_tree->get_node(node_id).get_type()};
    switch (column->get_literal_type()) {
        case LiteralType::IntegerT:
        case LiteralType::TimestampT: {
            auto const is_timestamp{LiteralType::TimestampT == column->get_literal_type()};
            if (NodeType::DeprecatedDateString == node_type) {
                throw_unsupported("is a timestamp in an old format");
            }
            if (false == is_timestamp && operand->has_wildcard()) {
                throw_unsupported("is compared with a pattern");
            }
            int64_t value{};
            if (false == operand->as_int(value, operation)) {
                return is_inverted;
            }
            return compare_integer(
                    get_column_idx(
                            node_id,
                            is_timestamp ? ColumnType::Timestamp : ColumnType::Int64
                    ),
                    get_comparison(is_inverted ? invert(operation) : operation),
                    value
            );
        }
        case LiteralType::FloatT: {
            if (operand->has_wildcard()) {
                throw_unsupported("is compared with a pattern");
            }
            double value{};
            if (false == operand->as_float(value, operation)) {
                return is_inverted;
            }
            return compare_double(
                    get_column_idx(node_id, ColumnType::Float64),
                    operation,
                    value,
                    is_inverted
            );
        }
        case LiteralType::BooleanT: {
            bool value{};
            if (false == operand->as_bool(value, operation)) {
                return is_inverted;
            }
            return compare_integer(
                    get_column_idx(node_id, ColumnType::Boolean),
                    get_comparison(is_inverted ? invert(operation) : operation),
                    static_cast<int64_t>(value)
            );
        }
        case LiteralType::StringT:
            throw_unsupported("is a string");
            break;
        case LiteralType::ArrayT:
            throw_unsupported("is an array");
            break;
        default:
            throw_unsupported("has an unknown type");
    }
    return false;
}

auto Translator::translate(Expression& expr, bool negate) -> Condition {
    if (auto* const filter{dynamic_cast<FilterExpr*>(&expr)}; nullptr != filter) {
        return translate_filter(*filter, negate);
    }
    if (auto const value{EmptyExpr::as_constant(expr)}; value.has_value()) {
        return value.value() != negate;
    }
    auto const is_and_expr{nullptr != dynamic_cast<AndExpr*>(&expr)};
    if (false == is_and_expr && nullptr == dynamic_cast<OrExpr*>(&expr)) {
        throw RunError{StatusCode::Internal, "unexpected expression in a filter"};
    }

    auto const is_inverted{expr.is_inverted() != negate};
    auto const is_and{is_and_expr != is_inverted};
    std::vector<Nodes> operands;
    std::optional<RunError> error;
    for (auto const& operand : expr.get_op_list()) {
        try {
            auto condition{translate(dynamic_cast<Expression&>(*operand), is_inverted)};
            if (auto const* const value{std::get_if<bool>(&condition)}; nullptr != value) {
                if (*value != is_and) {
                    return *value;
                }
                continue;
            }
            operands.emplace_back(std::get<Nodes>(std::move(condition)));
        } catch (RunError const& e) {
            // Another operand can still decide the result.
            error = e;
        }
    }
    if (error.has_value()) {
        throw RunError{error.value()};
    }
    if (operands.empty()) {
        return is_and;
    }
    if (1 == operands.size()) {
        return std::move(operands.front());
    }
    return combine(is_and ? CLP_COLUMNS_NODE_AND : CLP_COLUMNS_NODE_OR, operands);
}
}  // namespace

auto create_row_filter(
        std::map<int32_t, std::shared_ptr<Expression>> const& schema_exprs,
        clp_s::SchemaTree const& schema_tree
) -> RowFilter {
    // The bytes of the nodes identify a condition.
    static_assert(
            4 * sizeof(int32_t) + sizeof(int64_t) + 2 * sizeof(double)
            == sizeof(clp_columns_condition_node)
    );

    RowFilter result;
    Translator translator{schema_tree, result.columns};
    std::unordered_map<std::string, int64_t> condition_indices;
    for (auto const& [schema_id, schema_expr] : schema_exprs) {
        auto condition{translator.translate(*schema_expr, false)};
        Nodes nodes;
        if (auto const* const value{std::get_if<bool>(&condition)}; nullptr != value) {
            if (false == *value) {
                continue;
            }
        } else {
            nodes = std::get<Nodes>(std::move(condition));
        }

        std::string const key{
                reinterpret_cast<char const*>(nodes.data()),
                nodes.size() * sizeof(clp_columns_condition_node)
        };
        auto const [it, is_new]{
                condition_indices.emplace(key, static_cast<int64_t>(result.conditions.size()))
        };
        if (is_new) {
            result.conditions.emplace_back(std::move(nodes));
        }
        result.condition_indices.emplace(schema_id, it->second);
    }
    return result;
}
}  // namespace clp_velox
