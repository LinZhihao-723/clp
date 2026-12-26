#ifndef CLP_VELOX_VECTOR_BUILDER_HPP
#define CLP_VELOX_VECTOR_BUILDER_HPP

#include <cstdint>
#include <span>

#include <velox/common/memory/MemoryPool.h>
#include <velox/type/Type.h>
#include <velox/vector/BaseVector.h>

#include <clp_s/ColumnReader.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/types.hpp>

namespace clp_velox {
[[nodiscard]] auto get_velox_type(ColumnType type) -> facebook::velox::TypePtr;

/**
 * Counts the vectors that refer to memory of `clp_s`.
 */
using ViewCounter = std::shared_ptr<int64_t>;

/**
 * Creates a vector of consecutive rows. Values that are stored as Velox needs them stay where they
 * are, so the vector is valid as long as the reader's table.
 *
 * @param type
 * @param column_reader The column's reader, or nullptr if the table doesn't have the column.
 * @param batch
 * @param pool
 * @param view_counter
 * @param stats
 * @return The vector, or a constant NULL vector if there is no reader.
 */
[[nodiscard]] auto view_vector(
        ColumnType type,
        clp_s::BaseColumnReader* column_reader,
        RowBatch const& batch,
        facebook::velox::memory::MemoryPool* pool,
        ViewCounter const& view_counter,
        clp_velox_stats& stats
) -> facebook::velox::VectorPtr;

/**
 * Copies a column's values into a flat vector.
 *
 * @param type
 * @param column_reader The column's reader, or nullptr if the table doesn't have the column.
 * @param row_indices The rows to copy.
 * @param pool
 * @return The vector, or a constant NULL vector if there is no reader.
 * @throws RunError with StatusCode::ArchiveRead if a stored value isn't a number.
 * @throws RunError with StatusCode::Internal if the reader's node type doesn't belong to `type`.
 */
[[nodiscard]] auto build_vector(
        ColumnType type,
        clp_s::BaseColumnReader* column_reader,
        std::span<uint64_t const> row_indices,
        facebook::velox::memory::MemoryPool* pool
) -> facebook::velox::VectorPtr;
}  // namespace clp_velox

#endif  // CLP_VELOX_VECTOR_BUILDER_HPP
