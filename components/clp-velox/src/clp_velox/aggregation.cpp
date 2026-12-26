#include "aggregation.hpp"

#include <algorithm>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <iterator>
#include <memory>
#include <optional>
#include <string>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#include <fmt/format.h>
#include <velox/common/memory/Memory.h>
#include <velox/connectors/Connector.h>
#include <velox/core/Expressions.h>
#include <velox/core/ITypedExpr.h>
#include <velox/core/PlanFragment.h>
#include <velox/core/PlanNode.h>
#include <velox/core/QueryConfig.h>
#include <velox/core/QueryCtx.h>
#include <velox/exec/Split.h>
#include <velox/exec/Task.h>
#include <velox/type/Type.h>
#include <velox/vector/ComplexVector.h>
#include <velox/vector/SimpleVector.h>

#include <clp_velox/ClpConnector.hpp>
#include <clp_velox/row_filter.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/ScopedTimer.hpp>
#include <clp_velox/types.hpp>
#include <clp_velox/vector_builder.hpp>

using facebook::velox::core::AggregationNode;
using facebook::velox::core::PlanNodePtr;
using facebook::velox::core::QueryConfig;
using facebook::velox::core::QueryCtx;
using facebook::velox::exec::Task;
using facebook::velox::RowVector;
using facebook::velox::RowVectorPtr;
using facebook::velox::SimpleVector;
using facebook::velox::TypePtr;

namespace clp_velox {
namespace {
constexpr char const* cScanNodeId{"scan"};
constexpr char const* cFilterNodeId{"filter"};
constexpr char const* cAggregationNodeId{"aggregation"};

/**
 * The distinct columns that a request's aggregates use, and which of them each aggregate uses.
 */
struct ScannedColumns {
    std::vector<Column> columns;
    // The index into `columns` for each aggregate, or std::nullopt for `COUNT(*)`.
    std::vector<std::optional<size_t>> aggregate_column_indices;
};

[[nodiscard]] auto get_scanned_columns(AggregationRequest const& request) -> ScannedColumns;

[[nodiscard]] auto get_velox_function(AggregateFunction function) -> std::string;

/**
 * @param aggregates
 * @param scanned_columns
 * @return A plan that scans the columns and computes the aggregates' partial step.
 */
[[nodiscard]] auto create_plan(
        std::vector<Aggregate> const& aggregates,
        ScannedColumns const& scanned_columns,
        RowFilter const& row_filter
) -> PlanNodePtr;

/**
 * @param result The output of the aggregation, which has one row.
 * @param aggregates
 * @return The row's values.
 * @throws RunError with StatusCode::Internal if the row doesn't have one value per aggregate, or if
 * a count is NULL.
 */
[[nodiscard]] auto read_values(RowVector const& result, std::vector<Aggregate> const& aggregates)
        -> std::vector<Value>;

auto get_scanned_columns(AggregationRequest const& request) -> ScannedColumns {
    ScannedColumns scanned_columns;
    auto& [columns, aggregate_column_indices]{scanned_columns};
    aggregate_column_indices.reserve(request.aggregates.size());
    for (auto const& aggregate : request.aggregates) {
        if (false == aggregate.column_idx.has_value()) {
            aggregate_column_indices.emplace_back(std::nullopt);
            continue;
        }
        auto const& column{request.columns.at(aggregate.column_idx.value())};
        auto const it{std::ranges::find(columns, column)};
        aggregate_column_indices.emplace_back(std::distance(columns.begin(), it));
        if (columns.end() == it) {
            columns.emplace_back(column);
        }
    }
    return scanned_columns;
}

auto get_velox_function(AggregateFunction function) -> std::string {
    switch (function) {
        case AggregateFunction::Count:
            return "count";
        case AggregateFunction::Sum:
            return "sum";
        case AggregateFunction::Min:
            return "min";
        case AggregateFunction::Max:
            return "max";
    }
    throw RunError{StatusCode::Internal, "unknown aggregate function"};
}

auto create_plan(
        std::vector<Aggregate> const& aggregates,
        ScannedColumns const& scanned_columns,
        RowFilter const& row_filter
) -> PlanNodePtr {
    std::vector<std::string> column_names;
    std::vector<TypePtr> column_types;
    facebook::velox::connector::ColumnHandleMap column_handles;
    for (auto const& column : scanned_columns.columns) {
        auto const& name{column_names.emplace_back(fmt::format("column_{}", column_names.size()))};
        column_types.emplace_back(get_velox_type(column.type));
        column_handles.emplace(name, std::make_shared<ClpColumnHandle>(column));
    }
    for (auto const& column : row_filter.columns) {
        auto const& name{column_names.emplace_back(RowFilter::get_column_name(column))};
        column_types.emplace_back(get_velox_type(column.type));
        column_handles.emplace(
                name,
                std::make_shared<ClpColumnHandle>(Column{.path = name, .type = column.type})
        );
    }
    if (row_filter.has_condition_column()) {
        auto const& name{column_names.emplace_back(cConditionColumnName)};
        column_types.emplace_back(get_velox_type(ColumnType::ConditionIdx));
        column_handles.emplace(
                name,
                std::make_shared<ClpColumnHandle>(
                        Column{.path = name, .type = ColumnType::ConditionIdx}
                )
        );
    }
    PlanNodePtr source{std::make_shared<facebook::velox::core::TableScanNode>(
            cScanNodeId,
            facebook::velox::ROW(std::vector{column_names}, std::vector{column_types}),
            std::make_shared<ClpTableHandle>(),
            column_handles
    )};
    if (nullptr != row_filter.expr) {
        source = std::make_shared<facebook::velox::core::FilterNode>(
                cFilterNodeId,
                row_filter.expr,
                source
        );
    }

    std::vector<std::string> aggregate_names;
    std::vector<AggregationNode::Aggregate> velox_aggregates;
    for (size_t i{0}; i < aggregates.size(); ++i) {
        auto const function{aggregates.at(i).function};
        TypePtr result_type{facebook::velox::BIGINT()};
        std::vector<facebook::velox::core::TypedExprPtr> inputs;
        std::vector<TypePtr> input_types;
        if (auto const& column_idx{scanned_columns.aggregate_column_indices.at(i)};
            column_idx.has_value())
        {
            auto const& type{column_types.at(column_idx.value())};
            if (AggregateFunction::Count != function) {
                result_type = type;
            }
            inputs.emplace_back(
                    std::make_shared<facebook::velox::core::FieldAccessTypedExpr>(
                            type,
                            column_names.at(column_idx.value())
                    )
            );
            input_types.emplace_back(type);
        }

        AggregationNode::Aggregate velox_aggregate;
        velox_aggregate.call = std::make_shared<facebook::velox::core::CallTypedExpr>(
                result_type,
                std::move(inputs),
                get_velox_function(function)
        );
        velox_aggregate.rawInputTypes = std::move(input_types);
        velox_aggregates.emplace_back(std::move(velox_aggregate));
        aggregate_names.emplace_back(fmt::format("aggregate_{}", i));
    }

    return std::make_shared<AggregationNode>(
            cAggregationNodeId,
            AggregationNode::Step::kPartial,
            std::vector<facebook::velox::core::FieldAccessTypedExprPtr>{},
            std::vector<facebook::velox::core::FieldAccessTypedExprPtr>{},
            aggregate_names,
            velox_aggregates,
            false,
            false,
            source
    );
}

auto read_values(RowVector const& result, std::vector<Aggregate> const& aggregates)
        -> std::vector<Value> {
    if (result.childrenSize() != aggregates.size()) {
        throw RunError{StatusCode::Internal, "the aggregation returned an unexpected row"};
    }
    std::vector<Value> values;
    values.reserve(aggregates.size());
    for (size_t i{0}; i < aggregates.size(); ++i) {
        auto const& vector{result.childAt(static_cast<facebook::velox::column_index_t>(i))};
        if (vector->isNullAt(0)) {
            if (AggregateFunction::Count == aggregates.at(i).function) {
                throw RunError{StatusCode::Internal, "the aggregation returned NULL for a count"};
            }
            values.emplace_back(std::monostate{});
        } else if (vector->type()->isDouble()) {
            values.emplace_back(vector->asChecked<SimpleVector<double>>()->valueAt(0));
        } else {
            values.emplace_back(vector->asChecked<SimpleVector<int64_t>>()->valueAt(0));
        }
    }
    return values;
}
}  // namespace

auto create_query_config(uint32_t batch_rows) -> QueryConfig {
    auto const batch_rows_str{std::to_string(batch_rows)};
    return QueryConfig{std::unordered_map<std::string, std::string>{
            {QueryConfig::kPreferredOutputBatchRows, batch_rows_str},
            {QueryConfig::kMaxOutputBatchRows, batch_rows_str},
            {QueryConfig::kTableScanGetOutputTimeLimitMs, "0"},
            {QueryConfig::kMaxSplitPreloadPerDriver, "0"},
    }};
}

auto aggregate_archive(AggregationRequest const& request, int64_t memory_limit)
        -> AggregationResult {
    static std::atomic_uint64_t next_task_idx{0};
    auto const task_id{fmt::format("clp_velox_{}", next_task_idx++)};

    auto const scanned_columns{get_scanned_columns(request)};
    auto const state{std::make_shared<ScanState>()};
    open_cursor(request.scan, scanned_columns.columns, *state);

    auto const pool{facebook::velox::memory::memoryManager()->addRootPool(task_id, memory_limit)};
    auto const query_ctx{QueryCtx::Builder{}
                                 .queryId(task_id)
                                 .queryConfig(create_query_config(request.batch_rows))
                                 .pool(pool)
                                 .build()};
    auto const task{Task::create(
            task_id,
            facebook::velox::core::PlanFragment{create_plan(
                    request.aggregates,
                    scanned_columns,
                    state->cursor->get_row_filter()
            )},
            0,
            query_ctx,
            Task::ExecutionMode::kSerial
    )};
    task->addSplit(cScanNodeId, facebook::velox::exec::Split{std::make_shared<ClpSplit>(state)});
    task->noMoreSplits(cScanNodeId);

    SteadyClockConverter const steady_clock_converter;
    std::vector<RowVectorPtr> batches;
    try {
        while (auto batch{task->next()}) {
            if (0 < batch->size()) {
                batches.emplace_back(std::move(batch));
            }
        }
    } catch (...) {
        if (state->error.has_value()) {
            throw RunError{state->error.value()};
        }
        throw;
    }

    for (auto const& pipeline_stats : task->taskStats().pipelineStats) {
        for (auto const& operator_stats : pipeline_stats.operatorStats) {
            auto const nanos{steady_clock_converter.to_raw_nanos(
                    operator_stats.addInputTiming.wallNanos
                    + operator_stats.getOutputTiming.wallNanos
                    + operator_stats.finishTiming.wallNanos
            )};
            if (cFilterNodeId == operator_stats.planNodeId) {
                state->stats.filter_nanos += nanos;
            } else if (cAggregationNodeId == operator_stats.planNodeId) {
                state->stats.aggregation_nanos += nanos;
                state->stats.num_rows_matched = operator_stats.inputPositions;
            }
        }
    }

    if (1 != batches.size() || 1 != batches.front()->size()) {
        throw RunError{StatusCode::Internal, "the aggregation didn't return exactly one row"};
    }
    return {.values = read_values(*batches.front(), request.aggregates), .stats = state->stats};
}
}  // namespace clp_velox
