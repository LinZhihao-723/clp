#ifndef CLP_VELOX_ARCHIVECURSOR_HPP
#define CLP_VELOX_ARCHIVECURSOR_HPP

#include <cstddef>
#include <cstdint>
#include <memory>
#include <span>
#include <unordered_set>
#include <vector>

#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ColumnReader.hpp>
#include <clp_s/SchemaReader.hpp>
#include <clp_s/search/ast/ColumnDescriptor.hpp>
#include <clp_s/search/Projection.hpp>
#include <clp_s/search/QueryRunner.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/row_filter.hpp>
#include <clp_velox/types.hpp>

namespace clp_velox {
/**
 * Rows of one table.
 */
struct RowBatch {
    size_t num_rows{0};
    uint64_t begin_row_idx{0};
    // The rows, or an empty span if they are the `num_rows` rows from `begin_row_idx`.
    std::span<uint64_t const> row_indices;
    int64_t condition_idx{0};
};

/**
 * Iterates over the events of one archive that match a filter, one batch of rows of a single table
 * at a time. Exceptions of `clp_s` pass through every method unchanged.
 */
class ArchiveCursor {
public:
    // Factory methods
    /**
     * Opens an archive and finds the tables that can contain matches.
     *
     * @param scan
     * @param columns The columns to look up in each table.
     * @param stats Counters that the cursor adds to. Must outlive the cursor.
     * @return The cursor. It has no batches if nothing in the archive can match.
     * @throws RunError with StatusCode::InvalidArgument if a column's path is invalid.
     * @throws RunError with StatusCode::InvalidQuery if the query is invalid.
     * @throws RunError with StatusCode::Unsupported if the archive doesn't support the request.
     * @throws RunError with StatusCode::ArchiveRead if the archive's metadata can't be read.
     */
    [[nodiscard]] static auto
    open(ArchiveScan const& scan, std::span<Column const> columns, clp_velox_stats& stats)
            -> std::unique_ptr<ArchiveCursor>;

    // Delete copy constructor and assignment operator
    ArchiveCursor(ArchiveCursor const&) = delete;
    auto operator=(ArchiveCursor const&) -> ArchiveCursor& = delete;

    // Delete move constructor and assignment operator
    ArchiveCursor(ArchiveCursor&&) = delete;
    auto operator=(ArchiveCursor&&) -> ArchiveCursor& = delete;

    // Destructor
    ~ArchiveCursor() = default;

    // Methods
    /**
     * Finds the next matching rows. All of them belong to the same table.
     *
     * @param max_num_rows
     * @return The rows, valid until the next call, or no rows at the end of the archive.
     * @throws RunError with StatusCode::Unsupported if a table stores a column in a way that can't
     * be read.
     */
    [[nodiscard]] auto fetch_next(size_t max_num_rows) -> RowBatch;

    /**
     * @return Whether `fetch_next` will invalidate the values of the column readers.
     */
    [[nodiscard]] auto is_table_finished() const -> bool {
        return m_next_row_idx >= m_num_table_rows;
    }

    /**
     * @return The conditions that `fetch_next` doesn't check. The readers of its columns come after
     * those of the columns given to `open`.
     */
    [[nodiscard]] auto get_row_filter() const -> RowFilter const& { return m_row_filter; }

    /**
     * @param column_idx
     * @return The reader of the column in the current batch's table, or nullptr if the table
     * doesn't have the column.
     */
    [[nodiscard]] auto get_column_reader(size_t column_idx) const -> clp_s::BaseColumnReader* {
        return m_column_readers.at(column_idx);
    }

    [[nodiscard]] auto get_archive_reader() const -> clp_s::ArchiveReader& {
        return *m_archive_reader;
    }

private:
    // Constructors
    explicit ArchiveCursor(clp_velox_stats& stats) : m_stats{&stats} {}

    // Methods
    auto initialize(ArchiveScan const& scan, std::span<Column const> columns) -> void;

    /**
     * Loads the next table that can contain matches.
     *
     * @return Whether there was such a table.
     */
    [[nodiscard]] auto load_next_table() -> bool;

    /**
     * @param schema_id
     * @param node_ids The nodes whose columns are needed.
     * @return The table's reader, in which other columns may not be readable.
     */
    [[nodiscard]] auto read_table(int32_t schema_id, std::unordered_set<int32_t> const& node_ids)
            -> clp_s::SchemaReader&;

    /**
     * Looks up the columns in the current table.
     *
     * @param schema_id
     * @param schema_reader
     */
    auto find_columns(int32_t schema_id, clp_s::SchemaReader& schema_reader) -> void;

    [[nodiscard]] auto has_columns(int32_t schema_id) const -> bool;

    // Variables
    clp_velox_stats* m_stats;
    std::shared_ptr<clp_s::ArchiveReader> m_archive_reader;
    std::unique_ptr<clp_s::search::Projection> m_projection;
    std::unique_ptr<clp_s::search::QueryRunner> m_query_runner;
    std::vector<int32_t> m_matched_schema_ids;
    size_t m_next_schema_idx{0};
    clp_s::FilterClass* m_filter{nullptr};
    std::vector<clp_s::BaseColumnReader*> m_column_readers;
    uint64_t m_num_table_rows{0};
    uint64_t m_next_row_idx{0};
    std::vector<uint64_t> m_row_indices;
    size_t m_num_columns{0};
    bool m_filter_rows_in_clp_s{false};
    RowFilter m_row_filter;
    std::unordered_set<int32_t> m_needed_node_ids;
    int64_t m_condition_idx{0};
};

/**
 * @param column
 * @return A descriptor that matches the column's path and the node types that its type reads.
 * @throws RunError with StatusCode::InvalidArgument if the path is invalid, has a namespace or
 * contains a wildcard.
 */
[[nodiscard]] auto create_column_descriptor(Column const& column)
        -> std::shared_ptr<clp_s::search::ast::ColumnDescriptor>;
}  // namespace clp_velox

#endif  // CLP_VELOX_ARCHIVECURSOR_HPP
