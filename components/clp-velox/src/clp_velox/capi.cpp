#include <cstddef>
#include <cstdint>
#include <limits>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <variant>
#include <vector>

#include <fmt/format.h>

#include <clp/utf8_utils.hpp>
#include <clp_velox/aggregation.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/build_info.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/guard.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/runtime.hpp>
#include <clp_velox/ScopedTimer.hpp>
#include <clp_velox/types.hpp>

namespace clp_velox { namespace {
constexpr int64_t cNanosecondsInMillisecond{1000LL * 1000LL};
constexpr uint32_t cVeloxDefaultBatchRows{65'536};

[[noreturn]] auto throw_invalid_argument(std::string const& message) -> void;

/**
 * @param value
 * @param name What the string is, for the error message.
 * @return A copy of the caller's string.
 * @throws RunError with StatusCode::InvalidArgument if the string isn't valid UTF-8, contains a
 * zero byte or has no data although its size isn't 0.
 */
[[nodiscard]] auto to_string(clp_velox_string const& value, std::string_view name) -> std::string;

/**
 * @tparam ElementType
 * @param elements
 * @param num_elements
 * @param name What the elements are, for the error message.
 * @return A view of the caller's array.
 * @throws RunError with StatusCode::InvalidArgument if the array is nullptr although it isn't
 * empty.
 */
template <typename ElementType>
[[nodiscard]] auto
to_span(ElementType const* elements, uint64_t num_elements, std::string_view name)
        -> std::span<ElementType const>;

auto require_zero(int32_t reserved, std::string_view name) -> void;

/**
 * @param request
 * @param flag Whether the bound is set.
 * @param millisecs
 * @param name What the bound is, for the error message.
 * @return The bound.
 * @return std::nullopt if the flag isn't set.
 * @throws RunError with StatusCode::InvalidArgument if the bound is set without the flag, or can't
 * be converted to nanoseconds.
 */
[[nodiscard]] auto to_time_bound(
        clp_velox_request const& request,
        uint32_t flag,
        int64_t millisecs,
        std::string_view name
) -> std::optional<int64_t>;

[[nodiscard]] auto to_scan(clp_velox_request const& request) -> ArchiveScan;

[[nodiscard]] auto to_column(clp_velox_column const& column) -> Column;

[[nodiscard]] auto
to_aggregate(clp_velox_aggregate const& aggregate, std::span<Column const> columns) -> Aggregate;

/**
 * @param request
 * @return The validated request.
 * @throws RunError with StatusCode::InvalidArgument if the request is invalid.
 */
[[nodiscard]] auto to_aggregation_request(clp_velox_request const& request) -> AggregationRequest;

[[nodiscard]] auto to_c_value(Value const& value) -> clp_velox_value;

auto validate_error(clp_velox_error const* error) -> void;

auto throw_invalid_argument(std::string const& message) -> void {
    throw RunError{StatusCode::InvalidArgument, message};
}

auto to_string(clp_velox_string const& value, std::string_view name) -> std::string {
    if (0 == value.size) {
        return {};
    }
    if (nullptr == value.data) {
        throw_invalid_argument(fmt::format("{} has a size but no data", name));
    }
    std::string_view const view{value.data, value.size};
    if (false == clp::is_utf8_encoded(view)) {
        throw_invalid_argument(fmt::format("{} isn't valid UTF-8", name));
    }
    if (std::string_view::npos != view.find('\0')) {
        throw_invalid_argument(fmt::format("{} contains a zero byte", name));
    }
    return std::string{view};
}

template <typename ElementType>
auto to_span(ElementType const* elements, uint64_t num_elements, std::string_view name)
        -> std::span<ElementType const> {
    if (0 == num_elements) {
        return {};
    }
    if (nullptr == elements) {
        throw_invalid_argument(fmt::format("{} have a size but no data", name));
    }
    return {elements, num_elements};
}

auto require_zero(int32_t reserved, std::string_view name) -> void {
    if (0 != reserved) {
        throw_invalid_argument(fmt::format("the reserved field of {} isn't 0", name));
    }
}

auto to_time_bound(
        clp_velox_request const& request,
        uint32_t flag,
        int64_t millisecs,
        std::string_view name
) -> std::optional<int64_t> {
    if (0 == (request.flags & flag)) {
        if (0 != millisecs) {
            throw_invalid_argument(fmt::format("{} is set without its flag", name));
        }
        return std::nullopt;
    }
    if (millisecs > std::numeric_limits<int64_t>::max() / cNanosecondsInMillisecond
        || millisecs < std::numeric_limits<int64_t>::min() / cNanosecondsInMillisecond)
    {
        throw_invalid_argument(fmt::format("{} is out of range: {}", name, millisecs));
    }
    return millisecs;
}

auto to_scan(clp_velox_request const& request) -> ArchiveScan {
    constexpr uint32_t cAllFlags{
            CLP_VELOX_HAS_BEGIN | CLP_VELOX_HAS_END | CLP_VELOX_IGNORE_CASE
            | CLP_VELOX_FILTER_ROWS_IN_CLP_S
    };

    if (CLP_VELOX_SOURCE_FILESYSTEM != request.archive.source) {
        throw_invalid_argument(fmt::format("unknown archive source: {}", request.archive.source));
    }
    require_zero(request.archive.reserved, "the archive");
    if (0 != (request.flags & ~cAllFlags)) {
        throw_invalid_argument(fmt::format("unknown flags: {:#x}", request.flags));
    }

    ArchiveScan scan{
            .location = to_string(request.archive.location, "the archive's location"),
            .archive_id = to_string(request.archive.archive_id, "the archive's ID"),
            .query = to_string(request.query, "the query"),
            .begin_millisecs = to_time_bound(
                    request,
                    CLP_VELOX_HAS_BEGIN,
                    request.begin_millisecs,
                    "the begin of the time range"
            ),
            .end_millisecs = to_time_bound(
                    request,
                    CLP_VELOX_HAS_END,
                    request.end_millisecs,
                    "the end of the time range"
            ),
            .ignore_case = 0 != (request.flags & CLP_VELOX_IGNORE_CASE),
            .filter_rows_in_clp_s = 0 != (request.flags & CLP_VELOX_FILTER_ROWS_IN_CLP_S)
    };
    if (scan.location.empty()) {
        throw_invalid_argument("the archive has no location");
    }
    if (scan.begin_millisecs.has_value() && scan.end_millisecs.has_value()
        && scan.begin_millisecs.value() > scan.end_millisecs.value())
    {
        throw_invalid_argument("the time range begins after its end");
    }
    return scan;
}

auto to_column(clp_velox_column const& column) -> Column {
    require_zero(column.reserved, "a column");
    switch (column.type) {
        case CLP_VELOX_COLUMN_INT64:
        case CLP_VELOX_COLUMN_FLOAT64:
        case CLP_VELOX_COLUMN_TIMESTAMP:
            break;
        default:
            throw_invalid_argument(fmt::format("unknown column type: {}", column.type));
    }
    Column result{
            .path = to_string(column.path, "a column's path"),
            .type = static_cast<ColumnType>(column.type)
    };
    static_cast<void>(create_column_descriptor(result));
    return result;
}

auto to_aggregate(clp_velox_aggregate const& aggregate, std::span<Column const> columns)
        -> Aggregate {
    switch (aggregate.function) {
        case CLP_VELOX_FUNCTION_COUNT:
        case CLP_VELOX_FUNCTION_SUM:
        case CLP_VELOX_FUNCTION_MIN:
        case CLP_VELOX_FUNCTION_MAX:
            break;
        default:
            throw_invalid_argument(
                    fmt::format("unknown aggregate function: {}", aggregate.function)
            );
    }
    auto const function{static_cast<AggregateFunction>(aggregate.function)};
    if (CLP_VELOX_ALL_ROWS == aggregate.column) {
        if (AggregateFunction::Count != function) {
            throw_invalid_argument("only a count can be computed without a column");
        }
        return {.function = function, .column_idx = std::nullopt};
    }
    if (0 > aggregate.column || columns.size() <= static_cast<size_t>(aggregate.column)) {
        throw_invalid_argument(
                fmt::format("an aggregate's column is out of range: {}", aggregate.column)
        );
    }
    auto const column_idx{static_cast<size_t>(aggregate.column)};
    if (AggregateFunction::Sum == function && ColumnType::Timestamp == columns[column_idx].type) {
        throw_invalid_argument("timestamps can't be summed up");
    }
    return {.function = function, .column_idx = column_idx};
}

auto to_aggregation_request(clp_velox_request const& request) -> AggregationRequest {
    AggregationRequest result{.scan = to_scan(request), .columns = {}, .aggregates = {}};

    for (auto const& column : to_span(request.columns, request.num_columns, "the columns")) {
        result.columns.emplace_back(to_column(column));
    }
    for (auto const& aggregate :
         to_span(request.aggregates, request.num_aggregates, "the aggregates"))
    {
        result.aggregates.emplace_back(to_aggregate(aggregate, result.columns));
    }
    if (result.aggregates.empty()) {
        throw_invalid_argument("there are no aggregates");
    }

    if (CLP_VELOX_MAX_BATCH_ROWS < request.batch_rows) {
        throw_invalid_argument(fmt::format("too many rows per batch: {}", request.batch_rows));
    }
    result.batch_rows = CLP_VELOX_DEFAULT_BATCH_ROWS == request.batch_rows ? cVeloxDefaultBatchRows
                                                                           : request.batch_rows;
    return result;
}

auto to_c_value(Value const& value) -> clp_velox_value {
    clp_velox_value result{};
    if (auto const* const int64_value{std::get_if<int64_t>(&value)}; nullptr != int64_value) {
        result.kind = CLP_VELOX_VALUE_INT64;
        result.int64_value = *int64_value;
    } else if (auto const* const float64_value{std::get_if<double>(&value)};
               nullptr != float64_value)
    {
        result.kind = CLP_VELOX_VALUE_FLOAT64;
        result.float64_value = *float64_value;
    }
    return result;
}

auto validate_error(clp_velox_error const* error) -> void {
    if (nullptr != error && nullptr == error->message && 0 != error->capacity) {
        throw_invalid_argument("the error has a capacity but no buffer");
    }
}
}}  // namespace clp_velox

auto clp_velox_abi_version() noexcept -> uint32_t {
    return CLP_VELOX_ABI_VERSION;
}

auto clp_velox_build_info() noexcept -> clp_velox_string {
    return {.data = clp_velox::cBuildInfo.data(), .size = clp_velox::cBuildInfo.size()};
}

auto clp_velox_init(clp_velox_init_options const* options, clp_velox_error* error) noexcept
        -> int32_t {
    return clp_velox::run_guarded(error, [&] {
        clp_velox::validate_error(error);
        std::optional<int32_t> log_level{CLP_VELOX_LOG_WARNING};
        if (nullptr != options) {
            log_level = 0 == options->reserved ? std::optional{options->log_level} : std::nullopt;
        }
        clp_velox::initialize(
                log_level,
                nullptr != options ? options->max_free_memory : CLP_VELOX_UNCHANGED_MALLOC
        );
    });
}

auto clp_velox_aggregate_archive(
        clp_velox_request const* request,
        clp_velox_value* values,
        uint64_t num_values,
        clp_velox_stats* stats,
        clp_velox_error* error
) noexcept -> int32_t {
    return clp_velox::run_guarded(error, [&] {
        static std::mutex mutex;

        clp_velox::require_initialized();
        clp_velox::validate_error(error);
        if (nullptr == request) {
            clp_velox::throw_invalid_argument("there is no request");
        }
        if (nullptr == values) {
            clp_velox::throw_invalid_argument("there is no buffer for the values");
        }
        if (num_values != request->num_aggregates) {
            clp_velox::throw_invalid_argument(
                    "the number of values differs from the number of aggregates"
            );
        }
        auto const aggregation_request{clp_velox::to_aggregation_request(*request)};

        std::lock_guard const lock{mutex};
        clp_velox::AggregationResult result;
        uint64_t total_nanos{0};
        {
            clp_velox::ScopedTimer const timer{total_nanos};
            try {
                result = clp_velox::aggregate_archive(aggregation_request);
            } catch (...) {
                clp_velox::release_free_memory();
                throw;
            }
            clp_velox::release_free_memory();
        }

        std::span<clp_velox_value> const values_view{values, num_values};
        for (size_t i{0}; i < values_view.size(); ++i) {
            values_view[i] = clp_velox::to_c_value(result.values.at(i));
        }
        if (nullptr != stats) {
            *stats = result.stats;
            stats->total_nanos = total_nanos;
        }
    });
}
