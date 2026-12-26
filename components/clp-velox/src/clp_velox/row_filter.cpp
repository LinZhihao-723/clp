#include "row_filter.hpp"

#include <algorithm>
#include <cmath>
#include <cstddef>
#include <cstdint>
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
#include <velox/core/Expressions.h>
#include <velox/expression/RegisterSpecialForm.h>
#include <velox/expression/VectorFunction.h>
#include <velox/functions/prestosql/Comparisons.h>
#include <velox/functions/Registerer.h>
#include <velox/type/Type.h>
#include <velox/type/Variant.h>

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
#include <clp_velox/vector_builder.hpp>

using clp_s::NodeType;
using clp_s::search::ast::AndExpr;
using clp_s::search::ast::EmptyExpr;
using clp_s::search::ast::Expression;
using clp_s::search::ast::FilterExpr;
using clp_s::search::ast::FilterOperation;
using clp_s::search::ast::LiteralType;
using clp_s::search::ast::OrExpr;
using facebook::velox::core::CallTypedExpr;
using facebook::velox::core::ConstantTypedExpr;
using facebook::velox::core::FieldAccessTypedExpr;
using facebook::velox::core::TypedExprPtr;

namespace facebook::velox::functions {
auto register_comparisons() -> void {
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_eq, "eq");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_neq, "neq");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_lt, "lt");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_lte, "lte");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_gt, "gt");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_simd_comparison_gte, "gte");
    VELOX_REGISTER_VECTOR_FUNCTION(udf_not, "not");
    registerFunction<BetweenFunction, bool, double, double, double>({"between"});
}
}  // namespace facebook::velox::functions

namespace clp_velox {
namespace {
using Condition = std::variant<bool, TypedExprPtr>;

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

    [[nodiscard]] auto get_field(int32_t node_id, ColumnType type) -> TypedExprPtr;

    // Variables
    clp_s::SchemaTree const* m_schema_tree;
    std::vector<FilterColumn>* m_columns;
};

[[nodiscard]] auto call(std::string const& name, std::vector<TypedExprPtr> inputs) -> TypedExprPtr {
    return std::make_shared<CallTypedExpr>(facebook::velox::BOOLEAN(), std::move(inputs), name);
}

template <typename T>
[[nodiscard]] auto constant(facebook::velox::TypePtr const& type, T value) -> TypedExprPtr {
    return std::make_shared<ConstantTypedExpr>(type, facebook::velox::Variant{value});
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

[[nodiscard]] auto get_function_name(FilterOperation operation) -> std::string {
    switch (operation) {
        case FilterOperation::EQ:
            return "eq";
        case FilterOperation::NEQ:
            return "neq";
        case FilterOperation::LT:
            return "lt";
        case FilterOperation::GTE:
            return "gte";
        case FilterOperation::GT:
            return "gt";
        case FilterOperation::LTE:
            return "lte";
        default:
            throw RunError{StatusCode::Internal, "unexpected filter operation"};
    }
}

/**
 * Velox's comparisons order NaN above all other values, but `clp-s` compares as C++ does.
 */
[[nodiscard]] auto
compare_double(TypedExprPtr const& field, FilterOperation operation, double operand, bool negate)
        -> Condition {
    constexpr auto cInfinity{std::numeric_limits<double>::infinity()};
    if (FilterOperation::NEQ == operation) {
        return compare_double(field, FilterOperation::EQ, operand, false == negate);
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
    auto const type{facebook::velox::DOUBLE()};
    auto result{call("between", {field, constant(type, low), constant(type, high)})};
    return negate ? call("not", {std::move(result)}) : std::move(result);
}

auto Translator::get_field(int32_t node_id, ColumnType type) -> TypedExprPtr {
    if (std::ranges::none_of(
                *m_columns,
                [&](auto const& column) { return node_id == column.node_id; }
        ))
    {
        m_columns->push_back({.node_id = node_id, .type = type});
    }
    return std::make_shared<FieldAccessTypedExpr>(
            get_velox_type(type),
            RowFilter::get_column_name({.node_id = node_id, .type = type})
    );
}

auto Translator::translate_filter(FilterExpr& filter, bool negate) -> Condition {
    auto const column{filter.get_column()};
    auto const operation{filter.get_operation()};
    auto const throw_unsupported = [&](std::string_view reason) {
        throw RunError{
                StatusCode::Unsupported,
                fmt::format(
                        "Velox can only filter numbers, booleans and timestamps, but {} {}",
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
            return call(
                    get_function_name(is_inverted ? invert(operation) : operation),
                    {get_field(node_id, is_timestamp ? ColumnType::Timestamp : ColumnType::Int64),
                     constant(facebook::velox::BIGINT(), value)}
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
                    get_field(node_id, ColumnType::Float64),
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
            return call(
                    get_function_name(is_inverted ? invert(operation) : operation),
                    {get_field(node_id, ColumnType::Boolean),
                     constant(facebook::velox::TINYINT(), static_cast<int8_t>(value))}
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
    std::vector<TypedExprPtr> operands;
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
            operands.emplace_back(std::get<TypedExprPtr>(std::move(condition)));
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
    return call(is_and ? "and" : "or", std::move(operands));
}
}  // namespace

auto register_filter_functions() -> void {
    facebook::velox::functions::register_comparisons();
    facebook::velox::exec::registerFunctionCallToSpecialForms();
}

auto RowFilter::get_column_name(FilterColumn const& column) -> std::string {
    return fmt::format("node_{}", column.node_id);
}

auto create_row_filter(
        std::map<int32_t, std::shared_ptr<Expression>> const& schema_exprs,
        clp_s::SchemaTree const& schema_tree
) -> RowFilter {
    RowFilter result;
    Translator translator{schema_tree, result.columns};
    std::unordered_multimap<size_t, int64_t> condition_indices;
    for (auto const& [schema_id, schema_expr] : schema_exprs) {
        auto condition{translator.translate(*schema_expr, false)};
        TypedExprPtr expr;
        if (auto const* const value{std::get_if<bool>(&condition)}; nullptr != value) {
            if (false == *value) {
                continue;
            }
        } else {
            expr = std::get<TypedExprPtr>(std::move(condition));
        }

        auto const hash{nullptr == expr ? size_t{0} : expr->hash()};
        auto const [begin, end]{condition_indices.equal_range(hash)};
        auto const it{std::find_if(begin, end, [&](auto const& entry) {
            auto const& other{result.conditions.at(static_cast<size_t>(entry.second))};
            return nullptr == expr || nullptr == other ? expr == other : *expr == *other;
        })};
        auto condition_idx{static_cast<int64_t>(result.conditions.size())};
        if (end == it) {
            result.conditions.emplace_back(std::move(expr));
            condition_indices.emplace(hash, condition_idx);
        } else {
            condition_idx = it->second;
        }
        result.condition_indices.emplace(schema_id, condition_idx);
    }

    if (result.conditions.empty()) {
        return result;
    }
    if (false == result.has_condition_column()) {
        result.expr = result.conditions.front();
        return result;
    }
    auto const type{facebook::velox::BIGINT()};
    auto const field{std::make_shared<FieldAccessTypedExpr>(type, cConditionColumnName)};
    std::vector<TypedExprPtr> branches;
    for (size_t i{0}; i < result.conditions.size(); ++i) {
        auto is_condition{call("eq", {field, constant(type, static_cast<int64_t>(i))})};
        auto const& condition{result.conditions.at(i)};
        branches.emplace_back(
                nullptr == condition ? std::move(is_condition)
                                     : call("and", {std::move(is_condition), condition})
        );
    }
    result.expr = call("or", std::move(branches));
    return result;
}
}  // namespace clp_velox
