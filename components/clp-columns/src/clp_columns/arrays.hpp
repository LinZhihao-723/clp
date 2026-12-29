#ifndef CLP_COLUMNS_ARRAYS_HPP
#define CLP_COLUMNS_ARRAYS_HPP

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <vector>

#include <clp_columns/clp_columns.h>
#include <clp_columns/StringKeys.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

namespace clp_columns {
/**
 * An open archive, which the arrays that refer to its memory keep alive.
 */
struct Source {
    // The cursor's counters, so they must be constructed before it and destroyed after it.
    clp_velox_stats stats{};
    std::unique_ptr<clp_velox::ArchiveCursor> cursor;
    StringKeys string_keys;
    // The arrays that refer to memory of `cursor`.
    std::atomic_size_t num_views{0};
};

/**
 * Creates arrays with the values of consecutive rows of the cursor's current table. Values that are
 * stored as Arrow needs them stay where they are.
 *
 * @param source
 * @param column_types The type of each of the cursor's columns.
 * @param batch
 * @param arrays Returns one array per column, which is only marked as released if the table doesn't
 * have the column. Unchanged if this function throws.
 * @throws RunError with StatusCode::ArchiveRead if a stored value isn't a number, or if a column
 * has too few values.
 * @throws RunError with StatusCode::Internal if a reader's node type doesn't belong to its column's
 * type.
 */
auto export_arrays(
        std::shared_ptr<Source> const& source,
        std::vector<clp_velox::ColumnType> const& column_types,
        clp_velox::RowBatch const& batch,
        ArrowArray* arrays
) -> void;
}  // namespace clp_columns

#endif  // CLP_COLUMNS_ARRAYS_HPP
