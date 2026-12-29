#include <algorithm>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <limits>
#include <memory>
#include <new>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fmt/format.h>

#include <clp/utf8_utils.hpp>
#include <clp_columns/arrays.hpp>
#include <clp_columns/build_info.hpp>
#include <clp_columns/clp_columns.h>
#include <clp_columns/guard.hpp>
#include <clp_columns/runtime.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/row_filter.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/ScopedTimer.hpp>
#include <clp_velox/types.hpp>

using clp_velox::ArchiveScan;
using clp_velox::Column;
using clp_velox::ColumnType;
using clp_velox::RowFilter;
using clp_velox::RunError;
using clp_velox::ScopedTimer;
using clp_velox::StatusCode;

struct clp_columns_reader {
    std::shared_ptr<clp_columns::Source> source;
    std::vector<ColumnType> column_types;
    std::vector<int32_t> raw_column_types;
    std::vector<RowFilter::Condition> conditions;
    std::vector<clp_columns_condition> raw_conditions;
    std::optional<RunError> error;
    std::string key_text_data;
    std::vector<uint64_t> key_text_offsets;
};

namespace clp_columns { namespace {
static_assert(CLP_COLUMNS_INVALID_ARGUMENT == static_cast<int32_t>(StatusCode::InvalidArgument));
static_assert(CLP_COLUMNS_INVALID_QUERY == static_cast<int32_t>(StatusCode::InvalidQuery));
static_assert(CLP_COLUMNS_UNSUPPORTED == static_cast<int32_t>(StatusCode::Unsupported));
static_assert(CLP_COLUMNS_ARCHIVE_READ == static_cast<int32_t>(StatusCode::ArchiveRead));
static_assert(CLP_COLUMNS_OUT_OF_MEMORY == static_cast<int32_t>(StatusCode::OutOfMemory));
static_assert(CLP_COLUMNS_INTERNAL == static_cast<int32_t>(StatusCode::Internal));
static_assert(CLP_COLUMNS_NOT_INITIALIZED == static_cast<int32_t>(StatusCode::NotInitialized));
static_assert(CLP_COLUMNS_COLUMN_INT64 == static_cast<int32_t>(ColumnType::Int64));
static_assert(CLP_COLUMNS_COLUMN_FLOAT64 == static_cast<int32_t>(ColumnType::Float64));
static_assert(CLP_COLUMNS_COLUMN_TIMESTAMP == static_cast<int32_t>(ColumnType::Timestamp));
static_assert(CLP_COLUMNS_COLUMN_BOOLEAN == static_cast<int32_t>(ColumnType::Boolean));
static_assert(CLP_COLUMNS_COLUMN_STRING_KEY == static_cast<int32_t>(ColumnType::StringKey));

constexpr int64_t cNanosecondsInMillisecond{1000LL * 1000LL};

[[noreturn]] auto throw_invalid_argument(std::string const& message) -> void;

/**
 * @param value
 * @param name What the string is, for the error message.
 * @return A copy of the caller's string.
 * @throws RunError with StatusCode::InvalidArgument if the string isn't valid UTF-8, contains a
 * zero byte or has no data although its size isn't 0.
 */
[[nodiscard]] auto to_string(clp_columns_string const& value, std::string_view name) -> std::string;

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
        clp_columns_request const& request,
        uint32_t flag,
        int64_t millisecs,
        std::string_view name
) -> std::optional<int64_t>;

[[nodiscard]] auto to_scan(clp_columns_request const& request) -> ArchiveScan;

[[nodiscard]] auto to_column(clp_columns_column const& column) -> Column;

/**
 * Runs a step that reads the archive.
 *
 * @tparam StepType
 * @param step
 * @return Forwards `step`'s return value.
 * @throws RunError with the reason if `step` fails.
 */
template <typename StepType>
auto map_read_errors(StepType const& step) -> decltype(step());

[[nodiscard]] auto create_reader(ArchiveScan const& scan, std::span<Column const> columns)
        -> std::unique_ptr<clp_columns_reader>;

auto validate_error(clp_columns_error const* error) -> void;

auto throw_invalid_argument(std::string const& message) -> void {
    throw RunError{StatusCode::InvalidArgument, message};
}

auto to_string(clp_columns_string const& value, std::string_view name) -> std::string {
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
        clp_columns_request const& request,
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

auto to_scan(clp_columns_request const& request) -> ArchiveScan {
    constexpr uint32_t cAllFlags{
            CLP_COLUMNS_HAS_BEGIN | CLP_COLUMNS_HAS_END | CLP_COLUMNS_IGNORE_CASE
    };

    if (CLP_COLUMNS_SOURCE_FILESYSTEM != request.archive.source) {
        throw_invalid_argument(fmt::format("unknown archive source: {}", request.archive.source));
    }
    require_zero(request.archive.reserved, "the archive");
    if (0 != (request.flags & ~cAllFlags)) {
        throw_invalid_argument(fmt::format("unknown flags: {:#x}", request.flags));
    }

    if (0 != request.reserved) {
        throw_invalid_argument("the reserved field of the request isn't 0");
    }

    ArchiveScan scan{
            .location = to_string(request.archive.location, "the archive's location"),
            .archive_id = to_string(request.archive.archive_id, "the archive's ID"),
            .query = to_string(request.query, "the query"),
            .begin_millisecs = to_time_bound(
                    request,
                    CLP_COLUMNS_HAS_BEGIN,
                    request.begin_millisecs,
                    "the begin of the time range"
            ),
            .end_millisecs = to_time_bound(
                    request,
                    CLP_COLUMNS_HAS_END,
                    request.end_millisecs,
                    "the end of the time range"
            ),
            .ignore_case = 0 != (request.flags & CLP_COLUMNS_IGNORE_CASE)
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

auto to_column(clp_columns_column const& column) -> Column {
    require_zero(column.reserved, "a column");
    switch (column.type) {
        case CLP_COLUMNS_COLUMN_INT64:
        case CLP_COLUMNS_COLUMN_FLOAT64:
        case CLP_COLUMNS_COLUMN_TIMESTAMP:
        case CLP_COLUMNS_COLUMN_STRING_KEY:
            break;
        default:
            throw_invalid_argument(fmt::format("unknown column type: {}", column.type));
    }
    Column result{
            .path = to_string(column.path, "a column's path"),
            .type = static_cast<ColumnType>(column.type)
    };
    static_cast<void>(clp_velox::create_column_descriptor(result));
    return result;
}

auto validate_error(clp_columns_error const* error) -> void {
    if (nullptr != error && nullptr == error->message && 0 != error->capacity) {
        throw_invalid_argument("the error has a capacity but no buffer");
    }
}

template <typename StepType>
auto map_read_errors(StepType const& step) -> decltype(step()) {
    constexpr std::string_view cStodMessage{"stod"};

    try {
        return step();
    } catch (RunError const&) {
        throw;
    } catch (std::bad_alloc const&) {
        throw RunError{
                StatusCode::OutOfMemory,
                "out of memory while reading the archive, which may be damaged"
        };
    } catch (std::exception const& e) {
        if (cStodMessage == e.what()) {
            throw RunError{
                    StatusCode::ArchiveRead,
                    "a stored number couldn't be converted to a double while evaluating the filter"
            };
        }
        throw RunError{
                StatusCode::ArchiveRead,
                fmt::format("failed to read the archive: {}", e.what())
        };
    } catch (...) {
        throw RunError{StatusCode::Internal, "unknown exception while reading the archive"};
    }
}

auto create_reader(ArchiveScan const& scan, std::span<Column const> columns)
        -> std::unique_ptr<clp_columns_reader> {
    auto reader{std::make_unique<clp_columns_reader>()};
    reader->source = std::make_shared<Source>();
    auto& source{*reader->source};
    map_read_errors([&] {
        source.cursor = clp_velox::ArchiveCursor::open(scan, columns, source.stats);
    });

    auto const& row_filter{source.cursor->get_row_filter()};
    for (auto const& column : columns) {
        reader->column_types.emplace_back(column.type);
    }
    for (auto const& column : row_filter.columns) {
        reader->column_types.emplace_back(column.type);
    }
    for (auto const type : reader->column_types) {
        reader->raw_column_types.emplace_back(static_cast<int32_t>(type));
    }

    reader->conditions = row_filter.conditions;
    for (auto& nodes : reader->conditions) {
        for (auto& node : nodes) {
            if (CLP_COLUMNS_NODE_COMPARE_INTEGER == node.kind
                || CLP_COLUMNS_NODE_FLOAT64_RANGE == node.kind)
            {
                node.column += static_cast<uint32_t>(columns.size());
            }
        }
        reader->raw_conditions.push_back({.nodes = nodes.data(), .num_nodes = nodes.size()});
    }
    return reader;
}
}}  // namespace clp_columns

auto clp_columns_abi_version() noexcept -> uint32_t {
    return CLP_COLUMNS_ABI_VERSION;
}

auto clp_columns_build_info() noexcept -> clp_columns_string {
    return {.data = clp_columns::cBuildInfo.data(), .size = clp_columns::cBuildInfo.size()};
}

auto clp_columns_init(clp_columns_init_options const* options, clp_columns_error* error) noexcept
        -> int32_t {
    return clp_columns::run_guarded(error, [&] {
        clp_columns::validate_error(error);
        std::optional<int32_t> log_level{CLP_COLUMNS_LOG_WARNING};
        if (nullptr != options) {
            log_level = 0 == options->reserved ? std::optional{options->log_level} : std::nullopt;
        }
        clp_columns::initialize(
                log_level,
                nullptr != options ? options->max_free_memory : CLP_COLUMNS_UNCHANGED_MALLOC
        );
    });
}

auto clp_columns_open(
        clp_columns_request const* request,
        clp_columns_reader** reader,
        clp_columns_layout* layout,
        clp_columns_error* error
) noexcept -> int32_t {
    if (nullptr != reader) {
        *reader = nullptr;
    }
    return clp_columns::run_guarded(error, [&] {
        clp_columns::require_initialized();
        clp_columns::validate_error(error);
        if (nullptr == request) {
            clp_columns::throw_invalid_argument("there is no request");
        }
        if (nullptr == reader || nullptr == layout) {
            clp_columns::throw_invalid_argument("there is no buffer for the reader or its layout");
        }
        auto const scan{clp_columns::to_scan(*request)};
        std::vector<Column> columns;
        for (auto const& column :
             clp_columns::to_span(request->columns, request->num_columns, "the columns"))
        {
            columns.emplace_back(clp_columns::to_column(column));
        }

        std::unique_ptr<clp_columns_reader> new_reader;
        try {
            new_reader = clp_columns::create_reader(scan, columns);
        } catch (...) {
            clp_columns::release_free_memory();
            throw;
        }
        *layout
                = {.column_types = new_reader->raw_column_types.data(),
                   .num_columns = new_reader->raw_column_types.size(),
                   .conditions = new_reader->raw_conditions.data(),
                   .num_conditions = new_reader->raw_conditions.size()};
        *reader = new_reader.release();
    });
}

auto clp_columns_next_batch(
        clp_columns_reader* reader,
        uint64_t max_rows,
        clp_columns_batch* batch,
        ArrowArray* columns,
        uint64_t num_columns,
        clp_columns_error* error
) noexcept -> int32_t {
    auto is_in_use{false};
    auto const status{clp_columns::run_guarded(error, [&] {
        // `ArchiveCursor` adds this to the index of a row.
        constexpr uint64_t cMaxRows{1ULL << 62U};

        clp_columns::validate_error(error);
        if (nullptr == reader) {
            clp_columns::throw_invalid_argument("there is no reader");
        }
        if (nullptr == batch) {
            clp_columns::throw_invalid_argument("there is no buffer for the batch");
        }
        if (0 == max_rows) {
            clp_columns::throw_invalid_argument("a batch can't have 0 rows");
        }
        if (num_columns != reader->column_types.size()) {
            clp_columns::throw_invalid_argument(
                    "the number of arrays differs from the number of columns"
            );
        }
        if (nullptr == columns && 0 != num_columns) {
            clp_columns::throw_invalid_argument("there is no buffer for the arrays");
        }
        if (reader->error.has_value()) {
            throw RunError{reader->error.value()};
        }

        auto& source{*reader->source};
        if (source.cursor->is_table_finished()
            && 0 != source.num_views.load(std::memory_order_acquire))
        {
            is_in_use = true;
            throw RunError{
                    StatusCode::Internal,
                    "arrays of the current table haven't been released"
            };
        }
        try {
            clp_columns::map_read_errors([&] {
                auto const rows{source.cursor->fetch_next(std::min(max_rows, cMaxRows))};
                if (0 != rows.num_rows) {
                    ScopedTimer const timer{source.stats.column_nanos};
                    clp_columns::export_arrays(reader->source, reader->column_types, rows, columns);
                }
                *batch
                        = {.num_rows = rows.num_rows,
                           .condition = static_cast<uint64_t>(rows.condition_idx)};
            });
        } catch (RunError const& e) {
            reader->error = e;
            throw;
        }
    })};
    return is_in_use ? CLP_COLUMNS_IN_USE : status;
}

auto clp_columns_get_key_texts(
        clp_columns_reader* reader,
        int64_t const* ids,
        uint64_t num_ids,
        clp_columns_key_texts* texts,
        clp_columns_error* error
) noexcept -> int32_t {
    return clp_columns::run_guarded(error, [&] {
        clp_columns::validate_error(error);
        if (nullptr == reader) {
            clp_columns::throw_invalid_argument("there is no reader");
        }
        if (nullptr == texts) {
            clp_columns::throw_invalid_argument("there is no buffer for the texts");
        }
        auto const id_view{clp_columns::to_span(ids, num_ids, "the IDs")};
        if (reader->error.has_value()) {
            throw RunError{reader->error.value()};
        }

        auto& source{*reader->source};
        ScopedTimer const timer{source.stats.column_nanos};
        reader->key_text_data.clear();
        reader->key_text_offsets.assign(1, 0);
        clp_columns::map_read_errors([&] {
            for (auto const id : id_view) {
                source.string_keys.append_text(
                        id,
                        source.cursor->get_archive_reader(),
                        reader->key_text_data
                );
                reader->key_text_offsets.push_back(reader->key_text_data.size());
            }
        });
        *texts
                = {.data = reader->key_text_data.data(), .offsets = reader->key_text_offsets.data()
                };
    });
}

auto clp_columns_get_stats(clp_columns_reader const* reader, clp_columns_stats* stats) noexcept
        -> void {
    if (nullptr == reader || nullptr == stats) {
        return;
    }
    auto const& source_stats{reader->source->stats};
    *stats
            = {.num_schemas_matched = source_stats.num_schemas_matched,
               .num_schemas_scanned = source_stats.num_schemas_scanned,
               .num_schemas_counted = source_stats.num_schemas_counted,
               .num_rows_scanned = source_stats.num_rows_scanned,
               .num_batches = source_stats.num_batches,
               .open_nanos = source_stats.open_nanos,
               .table_nanos = source_stats.table_nanos,
               .column_nanos = source_stats.column_nanos,
               .num_values_viewed = source_stats.num_values_viewed,
               .num_values_copied = source_stats.num_values_copied,
               .num_table_bytes_decompressed = source_stats.num_table_bytes_decompressed,
               .num_table_bytes_read = source_stats.num_table_bytes_read};
}

auto clp_columns_close(clp_columns_reader* reader) noexcept -> void {
    if (nullptr == reader) {
        return;
    }
    delete reader;
    clp_columns::release_free_memory();
}
