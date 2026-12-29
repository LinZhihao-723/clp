/**
 * Implements the interface of `clp-velox` with `clp-columns` and a simple loop, so that the tests
 * of `clp-velox` run with `clp-columns`. Each result is compared with the one of the Velox library
 * in the environment variable `CLP_COLUMNS_TEST_VELOX_LIBRARY`.
 */

#include "aggregate_like_velox.hpp"

#include <dlfcn.h>

#include <algorithm>
#include <array>
#include <bit>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <fmt/format.h>

#include <clp_columns/clp_columns.h>
#include <clp_velox/clp_velox.h>
#include <clp_velox/ScopedTimer.hpp>

#include "Reader.hpp"

using clp_columns::tests::Reader;

namespace {
constexpr uint32_t cDefaultBatchRows{65'536};
constexpr size_t cMessageCapacity{1024};
constexpr int32_t cDifferent{-1};

// NOLINTNEXTLINE(cppcoreguidelines-avoid-non-const-global-variables): only for programs with one
// thread.
clp_velox_stats last_velox_stats{};
// NOLINTNEXTLINE(cppcoreguidelines-avoid-non-const-global-variables): as above.
bool velox_runs_first{false};

struct VeloxLibrary {
    decltype(&clp_velox_init) init{nullptr};
    decltype(&clp_velox_aggregate_archive) aggregate_archive{nullptr};
};

struct Result {
    int32_t status{};
    std::string message;
    std::vector<clp_velox_value> values;
    clp_velox_stats stats{};
};

[[nodiscard]] auto get_velox_library() -> VeloxLibrary const& {
    static VeloxLibrary const library{[]() -> VeloxLibrary {
        auto const* const path{std::getenv("CLP_COLUMNS_TEST_VELOX_LIBRARY")};
        if (nullptr == path) {
            fmt::print(stderr, "CLP_COLUMNS_TEST_VELOX_LIBRARY isn't set\n");
            std::abort();
        }
        auto* const handle{dlopen(path, RTLD_NOW | RTLD_LOCAL)};
        if (nullptr == handle) {
            fmt::print(stderr, "{}\n", dlerror());
            std::abort();
        }
        return {.init
                = reinterpret_cast<decltype(&clp_velox_init)>(dlsym(handle, "clp_velox_init")),
                .aggregate_archive = reinterpret_cast<decltype(&clp_velox_aggregate_archive)>(
                        dlsym(handle, "clp_velox_aggregate_archive")
                )};
    }()};
    return library;
}

/**
 * The state of one aggregate, with the rules of Velox.
 */
struct Accumulator {
    int64_t count{0};
    int64_t int64_value{0};
    double float64_value{0};

    [[nodiscard]] auto add(int32_t function, int64_t value) -> bool {
        auto const is_first{0 == count++};
        switch (function) {
            case CLP_VELOX_FUNCTION_SUM:
                return false == __builtin_add_overflow(int64_value, value, &int64_value);
            case CLP_VELOX_FUNCTION_MIN:
                int64_value = is_first || value < int64_value ? value : int64_value;
                break;
            case CLP_VELOX_FUNCTION_MAX:
                int64_value = is_first || value > int64_value ? value : int64_value;
                break;
            default:
                break;
        }
        return true;
    }

    [[nodiscard]] auto add(int32_t function, double value) -> bool {
        auto const less = [](double left, double right) {
            return std::isnan(right) ? false == std::isnan(left) : left < right;
        };
        auto const is_first{0 == count++};
        switch (function) {
            case CLP_VELOX_FUNCTION_SUM:
                float64_value += value;
                break;
            case CLP_VELOX_FUNCTION_MIN:
                float64_value = is_first || less(value, float64_value) ? value : float64_value;
                break;
            case CLP_VELOX_FUNCTION_MAX:
                float64_value = is_first || less(float64_value, value) ? value : float64_value;
                break;
            default:
                break;
        }
        return true;
    }
};

[[nodiscard]] auto to_columns_string(clp_velox_string const& value) -> clp_columns_string {
    return {.data = value.data, .size = value.size};
}

[[nodiscard]] auto find_invalid_argument(
        clp_velox_request const* request,
        clp_velox_value const* values,
        uint64_t num_values,
        clp_velox_error const* error
) -> std::optional<std::string> {
    if (nullptr != error && nullptr == error->message && 0 != error->capacity) {
        return "the error has a capacity but no buffer";
    }
    if (nullptr == request) {
        return "there is no request";
    }
    if (nullptr == values) {
        return "there is no buffer for the values";
    }
    if (num_values != request->num_aggregates) {
        return "the number of values differs from the number of aggregates";
    }
    if (0 == num_values || nullptr == request->aggregates) {
        return "there are no aggregates";
    }
    for (auto const& aggregate : std::span{request->aggregates, num_values}) {
        if (0 > aggregate.function || CLP_VELOX_FUNCTION_MAX < aggregate.function) {
            return "unknown aggregate function";
        }
        if (CLP_VELOX_ALL_ROWS == aggregate.column) {
            if (CLP_VELOX_FUNCTION_COUNT != aggregate.function) {
                return "only a count can be computed without a column";
            }
            continue;
        }
        if (0 > aggregate.column || request->num_columns <= static_cast<uint64_t>(aggregate.column))
        {
            return "an aggregate's column is out of range";
        }
        if (nullptr != request->columns && CLP_VELOX_FUNCTION_SUM == aggregate.function
            && CLP_VELOX_COLUMN_TIMESTAMP == request->columns[aggregate.column].type)
        {
            return "timestamps can't be summed up";
        }
    }
    if (CLP_VELOX_MAX_BATCH_ROWS < request->batch_rows) {
        return "too many rows per batch";
    }
    return std::nullopt;
}

[[nodiscard]] auto aggregate(clp_velox_request const& request) -> Result {
    // Velox only scans the columns that aggregates use.
    std::span const aggregates{request.aggregates, request.num_aggregates};
    std::vector<clp_columns_column> columns;
    std::vector<size_t> new_column_indices(request.num_columns);
    for (size_t i{0}; i < request.num_columns; ++i) {
        auto const* const column{nullptr == request.columns ? nullptr : request.columns + i};
        auto const is_used{std::ranges::any_of(aggregates, [&](auto const& aggregate) {
            return static_cast<int64_t>(i) == aggregate.column;
        })};
        if (nullptr == column) {
            return {.status = CLP_VELOX_INVALID_ARGUMENT,
                    .message = "the columns have a size but no data",
                    .values = {}};
        }
        auto const it{std::ranges::find_if(columns, [&](auto const& other) {
            return column->type == other.type && column->path.size == other.path.size
                   && nullptr != column->path.data && nullptr != other.path.data
                   && 0 == std::memcmp(column->path.data, other.path.data, column->path.size);
        })};
        new_column_indices.at(i) = static_cast<size_t>(it - columns.begin());
        if (columns.end() == it && (is_used || 0 != column->reserved)) {
            columns.push_back(
                    {.path = to_columns_string(column->path),
                     .type = column->type,
                     .reserved = column->reserved}
            );
        }
    }
    clp_columns_request const columns_request{
            .archive
            = {.source = request.archive.source,
               .reserved = request.archive.reserved,
               .location = to_columns_string(request.archive.location),
               .archive_id = to_columns_string(request.archive.archive_id)},
            .query = to_columns_string(request.query),
            .begin_millisecs = request.begin_millisecs,
            .end_millisecs = request.end_millisecs,
            .flags = request.flags,
            .reserved = 0,
            .columns = columns.data(),
            .num_columns = columns.size()
    };

    Result result;
    Reader reader;
    if (auto const status{reader.open(columns_request)}; CLP_COLUMNS_OK != status.code) {
        return {.status = status.code, .message = status.message, .values = {}};
    }
    std::vector<Accumulator> accumulators(aggregates.size());
    auto const batch_rows{0 == request.batch_rows ? cDefaultBatchRows : request.batch_rows};
    while (true) {
        if (auto const status{reader.next(batch_rows)}; CLP_COLUMNS_OK != status.code) {
            return {.status = status.code, .message = status.message, .values = {}};
        }
        auto const num_rows{reader.get_batch().num_rows};
        if (0 == num_rows) {
            break;
        }
        for (size_t row_idx{0}; row_idx < num_rows; ++row_idx) {
            if (false == reader.matches(row_idx)) {
                continue;
            }
            ++result.stats.num_rows_matched;
            for (size_t i{0}; i < aggregates.size(); ++i) {
                auto& accumulator{accumulators.at(i)};
                if (CLP_VELOX_ALL_ROWS == aggregates[i].column) {
                    ++accumulator.count;
                    continue;
                }
                auto const column_idx{
                        new_column_indices.at(static_cast<size_t>(aggregates[i].column))
                };
                if (false == reader.has_column(column_idx)) {
                    continue;
                }
                auto const is_float{CLP_COLUMNS_COLUMN_FLOAT64 == columns.at(column_idx).type};
                auto const is_valid{
                        is_float ? accumulator.add(
                                           aggregates[i].function,
                                           reader.get_values<double>(column_idx)[row_idx]
                                   )
                                 : accumulator.add(
                                           aggregates[i].function,
                                           reader.get_values<int64_t>(column_idx)[row_idx]
                                   )
                };
                if (false == is_valid) {
                    return {.status = CLP_VELOX_NUMERIC_OVERFLOW,
                            .message = "integer overflow",
                            .values = {}};
                }
            }
        }
    }

    for (size_t i{0}; i < aggregates.size(); ++i) {
        auto const& accumulator{accumulators.at(i)};
        auto& value{result.values.emplace_back()};
        if (CLP_VELOX_FUNCTION_COUNT == aggregates[i].function) {
            value.kind = CLP_VELOX_VALUE_INT64;
            value.int64_value = accumulator.count;
        } else if (0 == accumulator.count) {
            value.kind = CLP_VELOX_VALUE_NULL;
        } else if (CLP_VELOX_COLUMN_FLOAT64 == request.columns[aggregates[i].column].type) {
            value.kind = CLP_VELOX_VALUE_FLOAT64;
            value.float64_value = accumulator.float64_value;
        } else {
            value.kind = CLP_VELOX_VALUE_INT64;
            value.int64_value = accumulator.int64_value;
        }
    }
    auto const stats{reader.get_stats()};
    result.stats.num_schemas_matched = stats.num_schemas_matched;
    result.stats.num_schemas_scanned = stats.num_schemas_scanned;
    result.stats.num_schemas_counted = stats.num_schemas_counted;
    result.stats.num_rows_scanned = stats.num_rows_scanned;
    result.stats.num_batches = stats.num_batches;
    result.stats.open_nanos = stats.open_nanos;
    result.stats.table_nanos = stats.table_nanos;
    result.stats.column_nanos = stats.column_nanos;
    result.stats.num_values_viewed = stats.num_values_viewed;
    result.stats.num_values_copied = stats.num_values_copied;
    result.stats.num_table_bytes_decompressed = stats.num_table_bytes_decompressed;
    result.stats.num_table_bytes_read = stats.num_table_bytes_read;
    return result;
}

[[nodiscard]] auto run_velox(clp_velox_request const& request) -> Result {
    Result result;
    result.values.resize(request.num_aggregates);
    std::array<char, cMessageCapacity> message{};
    clp_velox_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    result.status = get_velox_library().aggregate_archive(
            &request,
            result.values.data(),
            result.values.size(),
            &result.stats,
            &error
    );
    result.message.assign(message.data(), error.size);
    return result;
}

[[nodiscard]] auto is_equal(clp_velox_value const& left, clp_velox_value const& right) -> bool {
    return left.kind == right.kind && left.int64_value == right.int64_value
           && ((std::isnan(left.float64_value) && std::isnan(right.float64_value))
               || std::bit_cast<uint64_t>(left.float64_value)
                          == std::bit_cast<uint64_t>(right.float64_value));
}

/**
 * @param actual
 * @param expected
 * @return What differs, or an empty string.
 */
[[nodiscard]] auto find_difference(Result const& actual, Result const& expected) -> std::string {
    if (actual.status != expected.status) {
        return fmt::format(
                "status {} ({}) instead of {} ({})",
                actual.status,
                actual.message,
                expected.status,
                expected.message
        );
    }
    if (CLP_VELOX_OK != actual.status) {
        constexpr std::string_view cSharedMessageEnd{"can only filter"};
        if (CLP_VELOX_NUMERIC_OVERFLOW == actual.status
            || std::string::npos != expected.message.find(cSharedMessageEnd)
            || actual.message == expected.message)
        {
            return {};
        }
        return fmt::format("message \"{}\" instead of \"{}\"", actual.message, expected.message);
    }
    for (size_t i{0}; i < expected.values.size(); ++i) {
        auto const& left{actual.values.at(i)};
        auto const& right{expected.values.at(i)};
        if (false == is_equal(left, right)) {
            return fmt::format(
                    "value {}: {}, {}, {} instead of {}, {}, {}",
                    i,
                    left.kind,
                    left.int64_value,
                    left.float64_value,
                    right.kind,
                    right.int64_value,
                    right.float64_value
            );
        }
    }
    auto const get_counters = [](clp_velox_stats const& stats) {
        return fmt::format(
                "schemas {} {} {}, rows {} {}, batches {}, values {} {}, bytes {} {}",
                stats.num_schemas_matched,
                stats.num_schemas_scanned,
                stats.num_schemas_counted,
                stats.num_rows_scanned,
                stats.num_rows_matched,
                stats.num_batches,
                stats.num_values_viewed,
                stats.num_values_copied,
                stats.num_table_bytes_decompressed,
                stats.num_table_bytes_read
        );
    };
    auto const actual_counters{get_counters(actual.stats)};
    auto const expected_counters{get_counters(expected.stats)};
    return actual_counters == expected_counters
                   ? std::string{}
                   : fmt::format("{} instead of {}", actual_counters, expected_counters);
}
}  // namespace

namespace clp_columns::tests {
auto get_last_velox_stats() -> clp_velox_stats {
    return last_velox_stats;
}

auto set_velox_runs_first(bool runs_first) -> void {
    velox_runs_first = runs_first;
}
}  // namespace clp_columns::tests

auto clp_velox_init(clp_velox_init_options const* options, clp_velox_error* error) noexcept
        -> int32_t {
    if (nullptr != options || nullptr != error) {
        return CLP_VELOX_INVALID_ARGUMENT;
    }
    if (auto const status{clp_columns_init(nullptr, nullptr)}; CLP_COLUMNS_OK != status) {
        return status;
    }
    return get_velox_library().init(nullptr, nullptr);
}

auto clp_velox_aggregate_archive(
        clp_velox_request const* request,
        clp_velox_value* values,
        uint64_t num_values,
        clp_velox_stats* stats,
        clp_velox_error* error
) noexcept -> int32_t {
    static std::mutex mutex;
    std::lock_guard const lock{mutex};

    Result result;
    if (auto invalid_argument{find_invalid_argument(request, values, num_values, error)};
        invalid_argument.has_value())
    {
        result = {.status = CLP_VELOX_INVALID_ARGUMENT, .message = *invalid_argument, .values = {}};
    } else if (0 != (request->flags & CLP_VELOX_FILTER_ROWS_IN_CLP_S)) {
        result = run_velox(*request);
    } else {
        Result expected;
        if (velox_runs_first) {
            expected = run_velox(*request);
        }
        uint64_t total_nanos{0};
        {
            clp_velox::ScopedTimer const timer{total_nanos};
            result = aggregate(*request);
        }
        result.stats.total_nanos = total_nanos;
        if (false == velox_runs_first) {
            expected = run_velox(*request);
        }
        last_velox_stats = expected.stats;
        if (auto const difference{find_difference(result, expected)}; false == difference.empty()) {
            fmt::print(stderr, "differs from Velox: {}\n", difference);
            result = {.status = cDifferent, .message = difference, .values = {}};
        }
        constexpr std::string_view cStart{"only numbers, booleans and timestamps can be filtered"};
        if (result.message.starts_with(cStart)) {
            result.message = "Velox can only filter numbers, booleans and timestamps"
                             + result.message.substr(cStart.size());
            if (result.message != expected.message) {
                fmt::print(stderr, "{} instead of {}\n", result.message, expected.message);
                result = {.status = cDifferent, .message = "message differs", .values = {}};
            }
        }
    }

    if (nullptr != error) {
        error->size = 0;
        if (CLP_VELOX_OK != result.status && nullptr != error->message) {
            error->size = std::min<size_t>(error->capacity, result.message.size());
            std::memcpy(error->message, result.message.data(), error->size);
        }
    }
    if (CLP_VELOX_OK != result.status) {
        return result.status;
    }
    for (size_t i{0}; i < num_values; ++i) {
        values[i] = result.values.at(i);
    }
    if (nullptr != stats) {
        *stats = result.stats;
    }
    return CLP_VELOX_OK;
}
