#ifndef CLP_VELOX_CLPCONNECTOR_HPP
#define CLP_VELOX_CLPCONNECTOR_HPP

#include <cstdint>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <velox/common/future/VeloxPromise.h>
#include <velox/common/memory/MemoryPool.h>
#include <velox/connectors/Connector.h>
#include <velox/type/Filter.h>
#include <velox/type/Type.h>
#include <velox/vector/ComplexVector.h>

#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/RunError.hpp>
#include <clp_velox/types.hpp>
#include <clp_velox/vector_builder.hpp>

namespace clp_velox {
constexpr std::string_view cConnectorId{"clp-s"};

class ClpTableHandle : public facebook::velox::connector::ConnectorTableHandle {
public:
    // Constructors
    ClpTableHandle() : ConnectorTableHandle{std::string{cConnectorId}} {}

    // Delete copy constructor and assignment operator
    ClpTableHandle(ClpTableHandle const&) = delete;
    auto operator=(ClpTableHandle const&) -> ClpTableHandle& = delete;

    // Delete move constructor and assignment operator
    ClpTableHandle(ClpTableHandle&&) = delete;
    auto operator=(ClpTableHandle&&) -> ClpTableHandle& = delete;

    // Destructor
    ~ClpTableHandle() override = default;

    // Methods implementing `ConnectorTableHandle`
    [[nodiscard]] auto name() const -> std::string const& override { return connectorId(); }
};

class ClpColumnHandle : public facebook::velox::connector::ColumnHandle {
public:
    // Constructors
    explicit ClpColumnHandle(Column column) : m_column{std::move(column)} {}

    // Delete copy constructor and assignment operator
    ClpColumnHandle(ClpColumnHandle const&) = delete;
    auto operator=(ClpColumnHandle const&) -> ClpColumnHandle& = delete;

    // Delete move constructor and assignment operator
    ClpColumnHandle(ClpColumnHandle&&) = delete;
    auto operator=(ClpColumnHandle&&) -> ClpColumnHandle& = delete;

    // Destructor
    ~ClpColumnHandle() override = default;

    // Methods implementing `ColumnHandle`
    [[nodiscard]] auto name() const -> std::string const& override { return m_column.path; }

    // Methods
    [[nodiscard]] auto get_column() const -> Column const& { return m_column; }

private:
    // Variables
    Column m_column;
};

/**
 * What a scan leaves behind for the caller of the Velox task.
 */
struct ScanState {
    std::optional<RunError> error;
    clp_velox_stats stats{};
    std::unique_ptr<ArchiveCursor> cursor;
    ViewCounter view_counter{std::make_shared<int64_t>(0)};
};

/**
 * Opens an archive.
 *
 * @throws RunError
 */
auto open_cursor(ArchiveScan const& scan, std::span<Column const> columns, ScanState& state)
        -> void;

/**
 * One archive with its filter.
 */
class ClpSplit : public facebook::velox::connector::ConnectorSplit {
public:
    // Constructors
    explicit ClpSplit(std::shared_ptr<ScanState> state)
            : ConnectorSplit{std::string{cConnectorId}},
              m_state{std::move(state)} {}

    // Delete copy constructor and assignment operator
    ClpSplit(ClpSplit const&) = delete;
    auto operator=(ClpSplit const&) -> ClpSplit& = delete;

    // Delete move constructor and assignment operator
    ClpSplit(ClpSplit&&) = delete;
    auto operator=(ClpSplit&&) -> ClpSplit& = delete;

    // Destructor
    ~ClpSplit() override = default;

    // Methods implementing `ConnectorSplit`
    [[nodiscard]] auto toString() const -> std::string override { return "archive"; }

    // Methods
    [[nodiscard]] auto get_state() const -> std::shared_ptr<ScanState> const& { return m_state; }

private:
    // Variables
    std::shared_ptr<ScanState> m_state;
};

/**
 * Reads the matching events of a `ClpSplit` as vectors with one flat or constant NULL child for
 * each column.
 */
class ClpDataSource : public facebook::velox::connector::DataSource {
public:
    // Constructors
    ClpDataSource(
            facebook::velox::RowTypePtr output_type,
            std::vector<Column> columns,
            facebook::velox::memory::MemoryPool* pool
    )
            : m_output_type{std::move(output_type)},
              m_columns{std::move(columns)},
              m_pool{pool} {}

    // Delete copy constructor and assignment operator
    ClpDataSource(ClpDataSource const&) = delete;
    auto operator=(ClpDataSource const&) -> ClpDataSource& = delete;

    // Delete move constructor and assignment operator
    ClpDataSource(ClpDataSource&&) = delete;
    auto operator=(ClpDataSource&&) -> ClpDataSource& = delete;

    // Destructor
    ~ClpDataSource() override = default;

    // Methods implementing `DataSource`
    auto addSplit(std::shared_ptr<facebook::velox::connector::ConnectorSplit> split)
            -> void override;

    [[nodiscard]] auto next(uint64_t size, facebook::velox::ContinueFuture& future)
            -> std::optional<facebook::velox::RowVectorPtr> override;

    auto addDynamicFilter(
            facebook::velox::column_index_t output_channel,
            std::shared_ptr<facebook::velox::common::Filter> const& filter
    ) -> void override;

    [[nodiscard]] auto getCompletedBytes() -> uint64_t override { return 0; }

    [[nodiscard]] auto getCompletedRows() -> uint64_t override {
        return nullptr == m_state ? 0 : m_state->stats.num_rows_scanned;
    }

private:
    // Methods
    /**
     * Runs a step that reads the archive. If it fails, stores the error in the split's state.
     *
     * @tparam StepType
     * @param step
     * @return Forwards `step`'s return value.
     * @throws facebook::velox::VeloxException if `step` fails.
     */
    template <typename StepType>
    [[nodiscard]] auto run_step(StepType const& step) -> decltype(step());

    // Variables
    facebook::velox::RowTypePtr m_output_type;
    std::vector<Column> m_columns;
    facebook::velox::memory::MemoryPool* m_pool;
    std::shared_ptr<ScanState> m_state;
};

/**
 * Velox connector that reads CLP archives. Each split is one archive.
 */
class ClpConnector : public facebook::velox::connector::Connector {
public:
    // Constructors
    ClpConnector() : Connector{std::string{cConnectorId}} {}

    // Delete copy constructor and assignment operator
    ClpConnector(ClpConnector const&) = delete;
    auto operator=(ClpConnector const&) -> ClpConnector& = delete;

    // Delete move constructor and assignment operator
    ClpConnector(ClpConnector&&) = delete;
    auto operator=(ClpConnector&&) -> ClpConnector& = delete;

    // Destructor
    ~ClpConnector() override = default;

    // Methods implementing `Connector`
    [[nodiscard]] auto createDataSource(
            facebook::velox::RowTypePtr const& output_type,
            facebook::velox::connector::ConnectorTableHandlePtr const& table_handle,
            facebook::velox::connector::ColumnHandleMap const& column_handles,
            facebook::velox::connector::ConnectorQueryCtx* query_ctx
    ) -> std::unique_ptr<facebook::velox::connector::DataSource> override;

    [[nodiscard]] auto createDataSink(
            facebook::velox::RowTypePtr input_type,
            facebook::velox::connector::ConnectorInsertTableHandlePtr table_handle,
            facebook::velox::connector::ConnectorQueryCtx* query_ctx,
            facebook::velox::connector::CommitStrategy commit_strategy
    ) -> std::unique_ptr<facebook::velox::connector::DataSink> override;
};
}  // namespace clp_velox

#endif  // CLP_VELOX_CLPCONNECTOR_HPP
