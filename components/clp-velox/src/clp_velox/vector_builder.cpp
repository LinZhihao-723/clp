#include "vector_builder.hpp"

#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iterator>
#include <memory>
#include <numeric>
#include <span>
#include <string>
#include <utility>
#include <variant>  // IWYU pragma: keep
#include <vector>

#include <fmt/format.h>
#include <velox/buffer/Buffer.h>
#include <velox/common/memory/MemoryPool.h>
#include <velox/type/CppToType.h>
#include <velox/type/Type.h>
#include <velox/vector/BaseVector.h>
#include <velox/vector/FlatVector.h>
#include <velox/vector/TypeAliases.h>

#include <clp_s/ColumnReader.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/types.hpp>

using clp_s::NodeType;
using facebook::velox::BaseVector;
using facebook::velox::FlatVector;
using facebook::velox::vector_size_t;
using facebook::velox::VectorPtr;

namespace clp_velox {
namespace {
/**
 * @tparam ValueType
 * @tparam ReadValueType
 * @param row_indices
 * @param pool
 * @param read_value Returns the value of a row.
 * @return A vector with the rows' values.
 */
template <typename ValueType, typename ReadValueType>
[[nodiscard]] auto build_flat_vector(
        std::span<uint64_t const> row_indices,
        facebook::velox::memory::MemoryPool* pool,
        ReadValueType const& read_value
) -> VectorPtr;

/**
 * @param text
 * @return The double closest to the number in `text`.
 * @throws RunError with StatusCode::ArchiveRead if `text` isn't a number.
 */
[[nodiscard]] auto parse_double(std::string const& text) -> double;

template <typename ValueType, typename ReadValueType>
auto build_flat_vector(
        std::span<uint64_t const> row_indices,
        facebook::velox::memory::MemoryPool* pool,
        ReadValueType const& read_value
) -> VectorPtr {
    auto vector{BaseVector::create<FlatVector<ValueType>>(
            facebook::velox::CppToType<ValueType>::create(),
            static_cast<vector_size_t>(row_indices.size()),
            pool
    )};
    std::span<ValueType> const values{vector->mutableRawValues(), row_indices.size()};
    for (size_t i{0}; i < row_indices.size(); ++i) {
        values[i] = read_value(row_indices[i]);
    }
    return vector;
}

struct ViewReleaser {
    auto addRef() const -> void { ++*counter; }

    auto release() const -> void { --*counter; }

    ViewCounter counter;
};

template <typename VectorValueType, typename ValueType>
[[nodiscard]] auto view_values(
        clp_s::UnalignedMemSpan<ValueType> const& values,
        RowBatch const& batch,
        facebook::velox::memory::MemoryPool* pool,
        ViewCounter const& view_counter,
        clp_velox_stats& stats
) -> VectorPtr {
    static_assert(sizeof(VectorValueType) == sizeof(ValueType));
    if (batch.begin_row_idx + batch.num_rows > values.size()) {
        throw RunError{StatusCode::ArchiveRead, "a column has too few values"};
    }
    auto const* const begin{values.data() + (batch.begin_row_idx * sizeof(ValueType))};
    auto const num_bytes{batch.num_rows * sizeof(ValueType)};
    facebook::velox::BufferPtr buffer;
    if (0 == reinterpret_cast<uintptr_t>(begin) % alignof(VectorValueType)) {
        buffer = facebook::velox::BufferView<ViewReleaser>::create(
                reinterpret_cast<uint8_t const*>(begin),
                num_bytes,
                ViewReleaser{view_counter}
        );
        stats.num_values_viewed += batch.num_rows;
    } else {
        buffer = facebook::velox::AlignedBuffer::allocate<VectorValueType>(batch.num_rows, pool);
        std::memcpy(buffer->asMutable<char>(), begin, num_bytes);
        stats.num_values_copied += batch.num_rows;
    }
    return std::make_shared<FlatVector<VectorValueType>>(
            pool,
            facebook::velox::CppToType<VectorValueType>::create(),
            nullptr,
            static_cast<vector_size_t>(batch.num_rows),
            std::move(buffer),
            std::vector<facebook::velox::BufferPtr>{}
    );
}

auto parse_double(std::string const& text) -> double {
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
}  // namespace

auto get_velox_type(ColumnType type) -> facebook::velox::TypePtr {
    switch (type) {
        case ColumnType::Int64:
        case ColumnType::Timestamp:
            return facebook::velox::BIGINT();
        case ColumnType::Float64:
            return facebook::velox::DOUBLE();
        case ColumnType::Boolean:
            return facebook::velox::TINYINT();
        case ColumnType::ConditionIdx:
            return facebook::velox::BIGINT();
    }
    throw RunError{StatusCode::Internal, "unknown column type"};
}

auto view_vector(
        ColumnType type,
        clp_s::BaseColumnReader* column_reader,
        RowBatch const& batch,
        facebook::velox::memory::MemoryPool* pool,
        ViewCounter const& view_counter,
        clp_velox_stats& stats
) -> VectorPtr {
    if (auto const* const reader{dynamic_cast<clp_s::Int64ColumnReader*>(column_reader)};
        ColumnType::Int64 == type && nullptr != reader)
    {
        return view_values<int64_t>(reader->get_values(), batch, pool, view_counter, stats);
    }
    if (auto const* const reader{dynamic_cast<clp_s::FloatColumnReader*>(column_reader)};
        ColumnType::Float64 == type && nullptr != reader)
    {
        return view_values<double>(reader->get_values(), batch, pool, view_counter, stats);
    }
    if (auto const* const reader{dynamic_cast<clp_s::FormattedFloatColumnReader*>(column_reader)};
        ColumnType::Float64 == type && nullptr != reader)
    {
        return view_values<double>(reader->get_values(), batch, pool, view_counter, stats);
    }
    if (auto const* const reader{dynamic_cast<clp_s::BooleanColumnReader*>(column_reader)};
        ColumnType::Boolean == type && nullptr != reader)
    {
        return view_values<int8_t>(reader->get_values(), batch, pool, view_counter, stats);
    }
    if (nullptr == column_reader) {
        return BaseVector::createNullConstant(
                get_velox_type(type),
                static_cast<vector_size_t>(batch.num_rows),
                pool
        );
    }
    stats.num_values_copied += batch.num_rows;
    std::vector<uint64_t> row_indices(batch.num_rows);
    std::iota(row_indices.begin(), row_indices.end(), batch.begin_row_idx);
    return build_vector(type, column_reader, row_indices, pool);
}

auto build_vector(
        ColumnType type,
        clp_s::BaseColumnReader* column_reader,
        std::span<uint64_t const> row_indices,
        facebook::velox::memory::MemoryPool* pool
) -> VectorPtr {
    if (nullptr == column_reader) {
        return BaseVector::createNullConstant(
                get_velox_type(type),
                static_cast<vector_size_t>(row_indices.size()),
                pool
        );
    }

    auto const node_type{column_reader->get_type()};
    switch (type) {
        case ColumnType::Int64:
            if (NodeType::Integer == node_type || NodeType::DeltaInteger == node_type) {
                return build_flat_vector<int64_t>(row_indices, pool, [&](uint64_t row_idx) {
                    return std::get<int64_t>(column_reader->extract_value(row_idx));
                });
            }
            break;
        case ColumnType::Float64:
            if (NodeType::Float == node_type || NodeType::FormattedFloat == node_type) {
                return build_flat_vector<double>(row_indices, pool, [&](uint64_t row_idx) {
                    return std::get<double>(column_reader->extract_value(row_idx));
                });
            }
            if (NodeType::DictionaryFloat == node_type) {
                std::string text;
                return build_flat_vector<double>(row_indices, pool, [&](uint64_t row_idx) {
                    text.clear();
                    column_reader->extract_string_value_into_buffer(row_idx, text);
                    return parse_double(text);
                });
            }
            break;
        case ColumnType::Timestamp:
            if (NodeType::Timestamp == node_type) {
                auto& timestamp_reader{dynamic_cast<clp_s::TimestampColumnReader&>(*column_reader)};
                return build_flat_vector<int64_t>(row_indices, pool, [&](uint64_t row_idx) {
                    return timestamp_reader.get_encoded_time(row_idx);
                });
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
}  // namespace clp_velox
