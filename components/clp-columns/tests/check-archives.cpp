/**
 * Runs the queries of a benchmark on real archives.
 *
 * Usage: check-archives <queries.json> <directory of archives> <n>
 *
 * 1. Aggregates every archive with `clp-columns` and with the Velox library, and compares the
 * values and counters of each archive, and the values of all archives with those that the file
 * expects.
 * 2. For the first n archives, compares each matching row with the row filter of `clp-s`, in all
 *    columns that any query uses.
 */

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <span>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include <fmt/format.h>
#include <nlohmann/json.hpp>

#include <clp_columns/clp_columns.h>
#include <clp_s/ColumnReader.hpp>
#include <clp_velox/ArchiveCursor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "aggregate_like_velox.hpp"
#include "Reader.hpp"

using clp_columns::tests::Reader;

namespace {
constexpr uint64_t cBatchRows{8192};

struct Query {
    std::string id;
    std::string kql;
    std::optional<int64_t> begin_millisecs{std::nullopt};
    std::optional<int64_t> end_millisecs{std::nullopt};
    std::vector<std::string> paths;
    std::vector<int32_t> types;
    std::vector<clp_velox_aggregate> aggregates;
    std::vector<nlohmann::json> expected;
};

[[nodiscard]] auto get_type(std::string const& name) -> int32_t {
    if ("BIGINT" == name) {
        return CLP_COLUMNS_COLUMN_INT64;
    }
    if ("DOUBLE" == name) {
        return CLP_COLUMNS_COLUMN_FLOAT64;
    }
    if (name.starts_with("TIMESTAMP")) {
        return CLP_COLUMNS_COLUMN_TIMESTAMP;
    }
    throw std::invalid_argument{"unknown type " + name};
}

[[nodiscard]] auto read_queries(std::string const& path) -> std::vector<Query> {
    std::map<std::string, int32_t> const functions{
            {"count", CLP_VELOX_FUNCTION_COUNT},
            {"sum", CLP_VELOX_FUNCTION_SUM},
            {"min", CLP_VELOX_FUNCTION_MIN},
            {"max", CLP_VELOX_FUNCTION_MAX}
    };
    std::ifstream file{path};
    std::vector<Query> queries;
    auto const root = nlohmann::json::parse(file);
    for (auto const& json : root.at("queries")) {
        Query query;
        query.id = json.at("id");
        query.kql = json.at("kql");
        if (auto const& range{json.at("time_range_ms")}; false == range.is_null()) {
            query.begin_millisecs = range.at("begin").get<int64_t>();
            query.end_millisecs = range.at("end").get<int64_t>();
        }
        for (auto const& aggregate : json.at("aggregates")) {
            auto column_idx{CLP_VELOX_ALL_ROWS};
            if (false == aggregate.at("column").is_null()) {
                column_idx = static_cast<int32_t>(query.paths.size());
                query.paths.emplace_back(aggregate.at("column"));
                query.types.emplace_back(get_type(aggregate.at("column_type")));
            }
            query.aggregates.push_back(
                    {.function = functions.at(aggregate.at("function")), .column = column_idx}
            );
        }
        for (auto const& value : json.at("expected").at("values")) {
            query.expected.emplace_back(value);
        }
        queries.emplace_back(std::move(query));
    }
    return queries;
}

/**
 * Adds an archive's values to the total, and exits if a sum overflows.
 */
auto merge(
        std::vector<clp_velox_value>& totals,
        std::span<clp_velox_value const> values,
        std::span<clp_velox_aggregate const> aggregates
) -> void {
    for (size_t i{0}; i < values.size(); ++i) {
        auto const& value{values[i]};
        auto& total{totals.at(i)};
        if (CLP_VELOX_VALUE_NULL == value.kind) {
            continue;
        }
        if (CLP_VELOX_VALUE_INT64 != value.kind) {
            fmt::print("a float is not supported\n");
            std::exit(1);
        }
        if (CLP_VELOX_VALUE_NULL == total.kind) {
            total = value;
            continue;
        }
        switch (aggregates[i].function) {
            case CLP_VELOX_FUNCTION_MIN:
                total.int64_value = std::min(total.int64_value, value.int64_value);
                break;
            case CLP_VELOX_FUNCTION_MAX:
                total.int64_value = std::max(total.int64_value, value.int64_value);
                break;
            default:
                if (__builtin_add_overflow(
                            total.int64_value,
                            value.int64_value,
                            &total.int64_value
                    ))
                {
                    fmt::print("overflow\n");
                    std::exit(1);
                }
                break;
        }
    }
}

[[nodiscard]] auto to_velox_string(std::string_view value) -> clp_velox_string {
    return {.data = value.data(), .size = value.size()};
}

[[nodiscard]] auto to_columns_string(std::string_view value) -> clp_columns_string {
    return {.data = value.data(), .size = value.size()};
}

[[nodiscard]] auto to_millis(uint64_t nanos) -> double {
    return static_cast<double>(nanos) / 1e6;
}

/**
 * @return Whether all archives and the total have the right values.
 */
[[nodiscard]] auto check_values(Query const& query, std::vector<std::string> const& archives)
        -> bool {
    std::vector<clp_velox_column> columns;
    for (size_t i{0}; i < query.paths.size(); ++i) {
        columns.push_back(
                {.path = to_velox_string(query.paths.at(i)),
                 .type = query.types.at(i),
                 .reserved = 0}
        );
    }
    std::vector<clp_velox_value> totals(query.aggregates.size());
    clp_velox_stats sums{};
    clp_velox_stats velox_sums{};
    auto const add = [](clp_velox_stats& sum, clp_velox_stats const& stats) {
        sum.num_schemas_matched += stats.num_schemas_matched;
        sum.num_schemas_scanned += stats.num_schemas_scanned;
        sum.num_schemas_counted += stats.num_schemas_counted;
        sum.num_rows_matched += stats.num_rows_matched;
        sum.num_values_viewed += stats.num_values_viewed;
        sum.num_values_copied += stats.num_values_copied;
        sum.open_nanos += stats.open_nanos;
        sum.table_nanos += stats.table_nanos;
        sum.column_nanos += stats.column_nanos;
    };
    for (size_t archive_idx{0}; archive_idx < archives.size(); ++archive_idx) {
        auto const& archive{archives.at(archive_idx)};
        clp_velox_request const request{
                .archive
                = {.source = CLP_VELOX_SOURCE_FILESYSTEM,
                   .reserved = 0,
                   .location = to_velox_string(archive),
                   .archive_id = to_velox_string("check")},
                .query = to_velox_string(query.kql),
                .begin_millisecs = query.begin_millisecs.value_or(0),
                .end_millisecs = query.end_millisecs.value_or(0),
                .flags = (query.begin_millisecs.has_value() ? CLP_VELOX_HAS_BEGIN : 0)
                         | (query.end_millisecs.has_value() ? CLP_VELOX_HAS_END : 0),
                .batch_rows = CLP_VELOX_DEFAULT_BATCH_ROWS,
                .columns = columns.data(),
                .num_columns = columns.size(),
                .aggregates = query.aggregates.data(),
                .num_aggregates = query.aggregates.size()
        };
        std::vector<clp_velox_value> values(query.aggregates.size());
        clp_velox_stats stats{};
        // The first run only fills the page cache.
        for (size_t run_idx{0}; run_idx < 2; ++run_idx) {
            clp_columns::tests::set_velox_runs_first(0 == archive_idx % 2);
            if (auto const status{clp_velox_aggregate_archive(
                        &request,
                        values.data(),
                        values.size(),
                        &stats,
                        nullptr
                )};
                CLP_VELOX_OK != status)
            {
                fmt::print("{} {}: status {}\n", query.id, archive, status);
                return false;
            }
        }
        merge(totals, values, query.aggregates);
        add(sums, stats);
        add(velox_sums, clp_columns::tests::get_last_velox_stats());
    }

    auto is_correct{true};
    for (size_t i{0}; i < totals.size(); ++i) {
        auto const& total{totals.at(i)};
        auto const& expected{query.expected.at(i)};
        is_correct &= CLP_VELOX_VALUE_NULL == total.kind
                              ? expected.is_null()
                              : expected.is_number_integer()
                                        && expected.get<int64_t>() == total.int64_value;
    }
    fmt::print(
            "{}: total {}, {} rows, tables {} matched {} read {} counted, values {} viewed {} "
            "copied; ms open {:.1f} (Velox {:.1f}) table {:.1f} ({:.1f}) column {:.1f} ({:.1f})\n",
            query.id,
            is_correct ? "as expected" : "DIFFERS",
            sums.num_rows_matched,
            sums.num_schemas_matched,
            sums.num_schemas_scanned,
            sums.num_schemas_counted,
            sums.num_values_viewed,
            sums.num_values_copied,
            to_millis(sums.open_nanos),
            to_millis(velox_sums.open_nanos),
            to_millis(sums.table_nanos),
            to_millis(velox_sums.table_nanos),
            to_millis(sums.column_nanos),
            to_millis(velox_sums.column_nanos)
    );
    return is_correct;
}

using CellValue = std::variant<std::monostate, int64_t, double>;

[[nodiscard]] auto get_cell(clp_s::BaseColumnReader* reader, int32_t type, uint64_t row_idx)
        -> CellValue {
    if (nullptr == reader) {
        return std::monostate{};
    }
    if (CLP_COLUMNS_COLUMN_TIMESTAMP == type) {
        return dynamic_cast<clp_s::TimestampColumnReader&>(*reader).get_encoded_time(row_idx);
    }
    auto const value{reader->extract_value(row_idx)};
    if (CLP_COLUMNS_COLUMN_FLOAT64 == type) {
        return std::get<double>(value);
    }
    return std::get<int64_t>(value);
}

[[nodiscard]] auto get_cell(Reader const& reader, size_t column_idx, size_t row_idx) -> CellValue {
    if (false == reader.has_column(column_idx)) {
        return std::monostate{};
    }
    if (CLP_COLUMNS_COLUMN_FLOAT64 == reader.get_layout().column_types[column_idx]) {
        return reader.get_values<double>(column_idx)[row_idx];
    }
    return reader.get_values<int64_t>(column_idx)[row_idx];
}

struct RowCounts {
    uint64_t num_rows{0};
    uint64_t num_values{0};
};

/**
 * Compares each matching row with the row filter of `clp-s`. Exits if one differs.
 */
[[nodiscard]] auto check_rows(
        Query const& query,
        std::string const& archive,
        std::vector<std::pair<std::string, int32_t>> const& columns
) -> RowCounts {
    auto const fail = [&](std::string_view reason) {
        fmt::print("{} {}: {}\n", query.id, archive, reason);
        std::exit(1);
    };

    std::vector<clp_velox::Column> cursor_columns;
    std::vector<clp_columns_column> reader_columns;
    for (auto const& [path, type] : columns) {
        cursor_columns.push_back({.path = path, .type = static_cast<clp_velox::ColumnType>(type)});
        reader_columns.push_back({.path = to_columns_string(path), .type = type, .reserved = 0});
    }
    clp_velox_stats stats{};
    auto const cursor{clp_velox::ArchiveCursor::open(
            {.location = archive,
             .archive_id = "check",
             .query = query.kql,
             .begin_millisecs = query.begin_millisecs,
             .end_millisecs = query.end_millisecs,
             .ignore_case = false,
             .filter_rows_in_clp_s = true},
            cursor_columns,
            stats
    )};
    clp_columns_request const request{
            .archive
            = {.source = CLP_COLUMNS_SOURCE_FILESYSTEM,
               .reserved = 0,
               .location = to_columns_string(archive),
               .archive_id = to_columns_string("check")},
            .query = to_columns_string(query.kql),
            .begin_millisecs = query.begin_millisecs.value_or(0),
            .end_millisecs = query.end_millisecs.value_or(0),
            .flags = (query.begin_millisecs.has_value() ? CLP_COLUMNS_HAS_BEGIN : 0)
                     | (query.end_millisecs.has_value() ? CLP_COLUMNS_HAS_END : 0),
            .reserved = 0,
            .columns = reader_columns.data(),
            .num_columns = reader_columns.size()
    };
    Reader reader;
    if (auto const status{reader.open(request)}; CLP_COLUMNS_OK != status.code) {
        fail(status.message);
    }

    RowCounts counts;
    clp_velox::RowBatch expected_rows;
    size_t next_expected_idx{0};
    while (true) {
        if (auto const status{reader.next(cBatchRows)}; CLP_COLUMNS_OK != status.code) {
            fail(status.message);
        }
        if (0 == reader.get_batch().num_rows) {
            break;
        }
        for (size_t row_idx{0}; row_idx < reader.get_batch().num_rows; ++row_idx) {
            if (false == reader.matches(row_idx)) {
                continue;
            }
            if (next_expected_idx == expected_rows.num_rows) {
                expected_rows = cursor->fetch_next(cBatchRows);
                next_expected_idx = 0;
                if (0 == expected_rows.num_rows) {
                    fail("too many rows");
                }
            }
            auto const expected_row_idx{expected_rows.row_indices[next_expected_idx]};
            ++next_expected_idx;
            ++counts.num_rows;
            for (size_t i{0}; i < columns.size(); ++i) {
                auto const cell{get_cell(reader, i, row_idx)};
                if (cell
                    != get_cell(
                            cursor->get_column_reader(i),
                            columns.at(i).second,
                            expected_row_idx
                    ))
                {
                    fail(fmt::format(
                            "row {} has another {}",
                            counts.num_rows,
                            columns.at(i).first
                    ));
                }
                counts.num_values += std::holds_alternative<std::monostate>(cell) ? 0 : 1;
            }
        }
    }
    if (next_expected_idx != expected_rows.num_rows || 0 != cursor->fetch_next(1).num_rows) {
        fail("too few rows");
    }
    return counts;
}
}  // namespace

auto main(int argc, char** argv) -> int {
    std::span const args{argv, static_cast<size_t>(argc)};
    if (4 != args.size() || CLP_VELOX_OK != clp_velox_init(nullptr, nullptr)) {
        fmt::print("usage: check-archives <queries.json> <directory of archives> <n>\n");
        return 1;
    }
    auto const queries{read_queries(args[1])};
    std::vector<std::string> archives;
    for (auto const& entry : std::filesystem::directory_iterator{args[2]}) {
        archives.emplace_back(entry.path().string());
    }
    std::ranges::sort(archives);
    fmt::print("{} queries, {} archives\n", queries.size(), archives.size());
    if (queries.empty() || archives.empty()) {
        return 1;
    }

    size_t num_wrong{0};
    for (auto const& query : queries) {
        num_wrong += check_values(query, archives) ? 0 : 1;
        static_cast<void>(std::fflush(stdout));
    }

    std::set<std::pair<std::string, int32_t>> all_columns{
            {"t.$date", CLP_COLUMNS_COLUMN_TIMESTAMP}
    };
    for (auto const& query : queries) {
        for (size_t i{0}; i < query.paths.size(); ++i) {
            all_columns.emplace(query.paths.at(i), query.types.at(i));
        }
    }
    std::vector<std::pair<std::string, int32_t>> const columns{
            all_columns.begin(),
            all_columns.end()
    };
    auto const num_archives{std::min(archives.size(), std::stoul(args[3]))};
    for (auto const& query : queries) {
        RowCounts sums;
        for (size_t i{0}; i < num_archives; ++i) {
            auto const counts{check_rows(query, archives.at(i), columns)};
            sums.num_rows += counts.num_rows;
            sums.num_values += counts.num_values;
        }
        fmt::print(
                "{}: {} matching rows of {} archives are equal, {} values in {} columns\n",
                query.id,
                sums.num_rows,
                num_archives,
                sums.num_values,
                columns.size()
        );
        static_cast<void>(std::fflush(stdout));
    }
    fmt::print("{} of {} queries have wrong totals\n", num_wrong, queries.size());
    return 0 == num_wrong ? 0 : 1;
}
