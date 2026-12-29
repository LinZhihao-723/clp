#ifndef CLP_VELOX_TYPES_HPP
#define CLP_VELOX_TYPES_HPP

#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <variant>
#include <vector>

#include <clp_velox/clp_velox.h>

namespace clp_velox {
enum class ColumnType : uint8_t {
    Int64 = CLP_VELOX_COLUMN_INT64,
    Float64 = CLP_VELOX_COLUMN_FLOAT64,
    Timestamp = CLP_VELOX_COLUMN_TIMESTAMP,
    // Only for row filters
    Boolean,
    ConditionIdx,
    // Only for `clp-columns`
    StringKey
};

enum class AggregateFunction : uint8_t {
    Count = CLP_VELOX_FUNCTION_COUNT,
    Sum = CLP_VELOX_FUNCTION_SUM,
    Min = CLP_VELOX_FUNCTION_MIN,
    Max = CLP_VELOX_FUNCTION_MAX
};

struct Column {
    std::string path;
    ColumnType type{ColumnType::Int64};

    [[nodiscard]] auto operator==(Column const&) const -> bool = default;
};

struct Aggregate {
    AggregateFunction function{AggregateFunction::Count};
    // The index into the request's columns, or std::nullopt for `COUNT(*)`.
    std::optional<size_t> column_idx;
};

/**
 * An archive and the filter that selects its events.
 */
struct ArchiveScan {
    std::string location;
    std::string archive_id;
    std::string query;
    std::optional<int64_t> begin_millisecs{std::nullopt};
    std::optional<int64_t> end_millisecs{std::nullopt};
    bool ignore_case{false};
    bool filter_rows_in_clp_s{false};
};

struct AggregationRequest {
    ArchiveScan scan;
    std::vector<Column> columns;
    std::vector<Aggregate> aggregates;
    uint32_t batch_rows{};
};

// `std::monostate` is NULL.
using Value = std::variant<std::monostate, int64_t, double>;

struct AggregationResult {
    std::vector<Value> values;
    clp_velox_stats stats{};
};
}  // namespace clp_velox

#endif  // CLP_VELOX_TYPES_HPP
