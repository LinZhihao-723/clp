#include "arrays.hpp"

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iterator>
#include <memory>
#include <span>
#include <string>
#include <utility>
#include <variant>  // IWYU pragma: keep
#include <vector>

#include <fmt/format.h>

#include <clp_columns/clp_columns.h>
#include <clp_columns/StringKeys.hpp>
#include <clp_s/ColumnReader.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_s/Utils.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/RunError.hpp>
#include <clp_velox/types.hpp>

using clp_s::NodeType;
using clp_velox::ColumnType;
using clp_velox::RowBatch;
using clp_velox::RunError;
using clp_velox::StatusCode;

namespace clp_columns {
namespace {
/**
 * The values of a column. Without `copy`, they are in the table's memory.
 */
struct Values {
    void const* data{nullptr};
    std::shared_ptr<void const> copy;
};

/**
 * What an exported array refers to.
 */
class ArrayOwner {
public:
    // Constructors
    ArrayOwner(Values const& values, std::shared_ptr<Source> const& source)
            : m_buffers{nullptr, values.data},
              m_copy{values.copy} {
        if (nullptr == m_copy) {
            m_source = source;
            m_source->num_views.fetch_add(1, std::memory_order_relaxed);
        }
    }

    // Delete copy constructor and assignment operator
    ArrayOwner(ArrayOwner const&) = delete;
    auto operator=(ArrayOwner const&) -> ArrayOwner& = delete;

    // Delete move constructor and assignment operator
    ArrayOwner(ArrayOwner&&) = delete;
    auto operator=(ArrayOwner&&) -> ArrayOwner& = delete;

    // Destructor
    ~ArrayOwner() {
        if (nullptr != m_source) {
            m_source->num_views.fetch_sub(1, std::memory_order_release);
        }
    }

    // Methods
    [[nodiscard]] auto get_buffers() -> void const** { return m_buffers.data(); }

    [[nodiscard]] auto get_num_buffers() const -> size_t { return m_buffers.size(); }

private:
    // Variables
    std::array<void const*, 2> m_buffers;
    std::shared_ptr<void const> m_copy;
    std::shared_ptr<Source> m_source;
};

auto release_array(ArrowArray* array) -> void {
    delete static_cast<ArrayOwner*>(array->private_data);
    array->private_data = nullptr;
    array->release = nullptr;
}

/**
 * @tparam ValueType
 * @tparam ReadValueType
 * @param batch
 * @param read_value Returns the value of a row.
 * @return The rows' values.
 */
template <typename ValueType, typename ReadValueType>
[[nodiscard]] auto copy_values(RowBatch const& batch, ReadValueType const& read_value) -> Values {
    std::shared_ptr<ValueType[]> const copy{new ValueType[batch.num_rows]};
    std::span<ValueType> const values{copy.get(), batch.num_rows};
    for (size_t i{0}; i < values.size(); ++i) {
        values[i] = read_value(batch.begin_row_idx + i);
    }
    return {.data = copy.get(), .copy = copy};
}

template <typename ValueType>
[[nodiscard]] auto view_values(
        clp_s::UnalignedMemSpan<ValueType> const& values,
        RowBatch const& batch,
        clp_velox_stats& stats
) -> Values {
    if (batch.begin_row_idx + batch.num_rows > values.size()) {
        throw RunError{StatusCode::ArchiveRead, "a column has too few values"};
    }
    auto const* const begin{values.data() + (batch.begin_row_idx * sizeof(ValueType))};
    if (0 == reinterpret_cast<uintptr_t>(begin) % alignof(ValueType)) {
        stats.num_values_viewed += batch.num_rows;
        return {.data = begin, .copy = nullptr};
    }
    stats.num_values_copied += batch.num_rows;
    std::shared_ptr<ValueType[]> const copy{new ValueType[batch.num_rows]};
    std::memcpy(copy.get(), begin, batch.num_rows * sizeof(ValueType));
    return {.data = copy.get(), .copy = copy};
}

/**
 * @param text
 * @return The double closest to the number in `text`.
 * @throws RunError with StatusCode::ArchiveRead if `text` isn't a number.
 */
[[nodiscard]] auto parse_double(std::string const& text) -> double {
    char* end{nullptr};
    auto const value{std::strtod(text.c_str(), &end)};
    if (text.empty()
        || std::ssize(text) != std::distance(text.c_str(), static_cast<char const*>(end)))
    {
        throw RunError{
                StatusCode::ArchiveRead,
                "a stored number couldn't be converted to a double"
        };
    }
    return value;
}

[[nodiscard]] auto read_values(
        ColumnType type,
        clp_s::BaseColumnReader& column_reader,
        RowBatch const& batch,
        Source& source
) -> Values {
    auto& stats{source.stats};
    auto const node_type{column_reader.get_type()};
    switch (type) {
        case ColumnType::Int64:
            if (NodeType::Integer == node_type) {
                auto const& reader{dynamic_cast<clp_s::Int64ColumnReader&>(column_reader)};
                return view_values(reader.get_values(), batch, stats);
            }
            if (NodeType::DeltaInteger == node_type) {
                auto& reader{dynamic_cast<clp_s::DeltaEncodedInt64ColumnReader&>(column_reader)};
                stats.num_values_copied += batch.num_rows;
                return copy_values<int64_t>(batch, [&](uint64_t row_idx) {
                    return reader.get_value_at_idx(row_idx);
                });
            }
            break;
        case ColumnType::Float64:
            if (NodeType::Float == node_type) {
                auto const& reader{dynamic_cast<clp_s::FloatColumnReader&>(column_reader)};
                return view_values(reader.get_values(), batch, stats);
            }
            if (NodeType::FormattedFloat == node_type) {
                auto const& reader{dynamic_cast<clp_s::FormattedFloatColumnReader&>(column_reader)};
                return view_values(reader.get_values(), batch, stats);
            }
            if (NodeType::DictionaryFloat == node_type) {
                std::string text;
                stats.num_values_copied += batch.num_rows;
                return copy_values<double>(batch, [&](uint64_t row_idx) {
                    text.clear();
                    column_reader.extract_string_value_into_buffer(row_idx, text);
                    return parse_double(text);
                });
            }
            break;
        case ColumnType::Timestamp:
            if (NodeType::Timestamp == node_type) {
                auto& reader{dynamic_cast<clp_s::TimestampColumnReader&>(column_reader)};
                stats.num_values_copied += batch.num_rows;
                return copy_values<int64_t>(batch, [&](uint64_t row_idx) {
                    return reader.get_encoded_time(row_idx);
                });
            }
            break;
        case ColumnType::Boolean:
            if (NodeType::Boolean == node_type) {
                auto const& reader{dynamic_cast<clp_s::BooleanColumnReader&>(column_reader)};
                return view_values(reader.get_values(), batch, stats);
            }
            break;
        case ColumnType::StringKey:
            if (NodeType::VarString == node_type) {
                auto const& reader{dynamic_cast<clp_s::VariableStringColumnReader&>(column_reader)};
                return view_values(reader.get_variable_ids(), batch, stats);
            }
            if (NodeType::ClpString == node_type) {
                auto const& reader{dynamic_cast<clp_s::ClpStringColumnReader&>(column_reader)};
                stats.num_values_copied += batch.num_rows;
                std::shared_ptr<int64_t[]> const copy{new int64_t[batch.num_rows]};
                source.string_keys.get_ids(
                        reader,
                        batch.begin_row_idx,
                        source.cursor->get_archive_reader(),
                        {copy.get(), batch.num_rows}
                );
                return {.data = copy.get(), .copy = copy};
            }
            break;
        default:
            break;
    }
    throw RunError{
            StatusCode::Internal,
            fmt::format("unexpected node type {} of a column", static_cast<int>(node_type))
    };
}
}  // namespace

auto export_arrays(
        std::shared_ptr<Source> const& source,
        std::vector<ColumnType> const& column_types,
        RowBatch const& batch,
        ArrowArray* arrays
) -> void {
    std::vector<Values> values(column_types.size());
    std::vector<std::unique_ptr<ArrayOwner>> owners(column_types.size());
    for (size_t column_idx{0}; column_idx < column_types.size(); ++column_idx) {
        auto* const reader{source->cursor->get_column_reader(column_idx)};
        if (nullptr == reader) {
            continue;
        }
        size_t same_column_idx{0};
        while (reader != source->cursor->get_column_reader(same_column_idx)) {
            ++same_column_idx;
        }
        values.at(column_idx)
                = same_column_idx < column_idx
                          ? values.at(same_column_idx)
                          : read_values(column_types.at(column_idx), *reader, batch, *source);
        owners.at(column_idx) = std::make_unique<ArrayOwner>(values.at(column_idx), source);
    }

    std::span<ArrowArray> const arrays_view{arrays, column_types.size()};
    for (size_t column_idx{0}; column_idx < arrays_view.size(); ++column_idx) {
        auto& array{arrays_view[column_idx]};
        array = {};
        auto& owner{owners.at(column_idx)};
        if (nullptr == owner) {
            continue;
        }
        array.length = static_cast<int64_t>(batch.num_rows);
        array.n_buffers = static_cast<int64_t>(owner->get_num_buffers());
        array.buffers = owner->get_buffers();
        array.release = release_array;
        array.private_data = owner.release();
    }
}
}  // namespace clp_columns
