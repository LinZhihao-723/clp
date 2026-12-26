#include "ClpConnector.hpp"

#include <cstddef>
#include <cstdint>
#include <exception>
#include <memory>
#include <new>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fmt/format.h>
#include <velox/common/base/Exceptions.h>
#include <velox/common/base/VeloxException.h>
#include <velox/common/future/VeloxPromise.h>
#include <velox/connectors/Connector.h>
#include <velox/type/Filter.h>
#include <velox/type/Type.h>
#include <velox/type/Variant.h>
#include <velox/vector/BaseVector.h>
#include <velox/vector/ComplexVector.h>
#include <velox/vector/TypeAliases.h>

#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/ScopedTimer.hpp>
#include <clp_velox/types.hpp>
#include <clp_velox/vector_builder.hpp>

using facebook::velox::BaseVector;
using facebook::velox::RowTypePtr;
using facebook::velox::RowVector;
using facebook::velox::RowVectorPtr;
using facebook::velox::vector_size_t;
using facebook::velox::VectorPtr;
using facebook::velox::VeloxException;

namespace clp_velox {
namespace {
constexpr std::string_view cStodMessage{"stod"};

[[nodiscard]] auto create_read_error(std::string_view message) -> RunError;

auto create_read_error(std::string_view message) -> RunError {
    if (cStodMessage == message) {
        return {StatusCode::ArchiveRead,
                "a stored number couldn't be converted to a double while evaluating the filter"};
    }
    return {StatusCode::ArchiveRead, fmt::format("failed to read the archive: {}", message)};
}

[[nodiscard]] auto
find_child(ArchiveCursor const& cursor, size_t column_idx, std::vector<VectorPtr> const& children)
        -> VectorPtr {
    for (size_t i{0}; i < column_idx; ++i) {
        if (cursor.get_column_reader(i) == cursor.get_column_reader(column_idx)) {
            return children.at(i);
        }
    }
    return nullptr;
}

template <typename StepType>
auto map_errors(StepType const& step) -> decltype(step()) {
    try {
        return step();
    } catch (VeloxException const&) {
        throw;
    } catch (RunError const&) {
        throw;
    } catch (std::bad_alloc const&) {
        throw RunError{
                StatusCode::OutOfMemory,
                "out of memory while reading the archive, which may be damaged"
        };
    } catch (std::exception const& e) {
        throw create_read_error(e.what());
    } catch (...) {
        throw RunError{StatusCode::Internal, "unknown exception while reading the archive"};
    }
}
}  // namespace

auto open_cursor(ArchiveScan const& scan, std::span<Column const> columns, ScanState& state)
        -> void {
    map_errors([&] { state.cursor = ArchiveCursor::open(scan, columns, state.stats); });
}

auto ClpDataSource::addSplit(std::shared_ptr<facebook::velox::connector::ConnectorSplit> split)
        -> void {
    auto const clp_split{std::dynamic_pointer_cast<ClpSplit>(split)};
    VELOX_CHECK_NOT_NULL(clp_split);
    m_state = clp_split->get_state();
}

auto ClpDataSource::next(uint64_t size, [[maybe_unused]] facebook::velox::ContinueFuture& future)
        -> std::optional<RowVectorPtr> {
    return run_step([&]() -> RowVectorPtr {
        auto& cursor{*m_state->cursor};
        if (cursor.is_table_finished() && 0 != *m_state->view_counter) {
            throw RunError{StatusCode::Internal, "a vector outlives its table"};
        }
        auto const batch{cursor.fetch_next(size)};
        if (0 == batch.num_rows) {
            return nullptr;
        }

        ScopedTimer const timer{m_state->stats.column_nanos};
        std::vector<VectorPtr> children;
        children.reserve(m_columns.size());
        for (size_t column_idx{0}; column_idx < m_columns.size(); ++column_idx) {
            auto const type{m_columns.at(column_idx).type};
            if (ColumnType::ConditionIdx == type) {
                children.emplace_back(
                        BaseVector::createConstant(
                                get_velox_type(type),
                                facebook::velox::Variant{batch.condition_idx},
                                static_cast<vector_size_t>(batch.num_rows),
                                m_pool
                        )
                );
                continue;
            }
            auto* const reader{cursor.get_column_reader(column_idx)};
            if (false == batch.row_indices.empty()) {
                children.emplace_back(build_vector(type, reader, batch.row_indices, m_pool));
                continue;
            }
            auto child{nullptr == reader ? nullptr : find_child(cursor, column_idx, children)};
            children.emplace_back(
                    nullptr != child ? std::move(child)
                                     : view_vector(
                                               type,
                                               reader,
                                               batch,
                                               m_pool,
                                               m_state->view_counter,
                                               m_state->stats
                                       )
            );
        }
        return std::make_shared<RowVector>(
                m_pool,
                m_output_type,
                nullptr,
                static_cast<vector_size_t>(batch.num_rows),
                std::move(children)
        );
    });
}

auto ClpDataSource::addDynamicFilter(
        [[maybe_unused]] facebook::velox::column_index_t output_channel,
        [[maybe_unused]] std::shared_ptr<facebook::velox::common::Filter> const& filter
) -> void {
    VELOX_UNSUPPORTED("the connector doesn't support dynamic filters");
}

template <typename StepType>
auto ClpDataSource::run_step(StepType const& step) -> decltype(step()) {
    try {
        return map_errors(step);
    } catch (RunError const& e) {
        m_state->error = e;
    }
    VELOX_FAIL("{}", m_state->error->what());
}

auto ClpConnector::createDataSource(
        RowTypePtr const& output_type,
        [[maybe_unused]] facebook::velox::connector::ConnectorTableHandlePtr const& table_handle,
        facebook::velox::connector::ColumnHandleMap const& column_handles,
        facebook::velox::connector::ConnectorQueryCtx* query_ctx
) -> std::unique_ptr<facebook::velox::connector::DataSource> {
    std::vector<Column> columns;
    columns.reserve(output_type->size());
    for (auto const& output_name : output_type->names()) {
        auto const column_handle{
                std::dynamic_pointer_cast<ClpColumnHandle const>(column_handles.at(output_name))
        };
        VELOX_CHECK_NOT_NULL(column_handle);
        columns.emplace_back(column_handle->get_column());
    }
    return std::make_unique<ClpDataSource>(
            output_type,
            std::move(columns),
            query_ctx->memoryPool()
    );
}

auto ClpConnector::createDataSink(
        [[maybe_unused]] RowTypePtr input_type,
        [[maybe_unused]] facebook::velox::connector::ConnectorInsertTableHandlePtr table_handle,
        [[maybe_unused]] facebook::velox::connector::ConnectorQueryCtx* query_ctx,
        [[maybe_unused]] facebook::velox::connector::CommitStrategy commit_strategy
) -> std::unique_ptr<facebook::velox::connector::DataSink> {
    VELOX_UNSUPPORTED("the connector is read-only");
}
}  // namespace clp_velox
