#include <cstddef>
#include <cstdint>
#include <limits>
#include <random>
#include <string>
#include <utility>
#include <vector>

#include <catch2/catch_message.hpp>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "test_utils.hpp"

namespace clp_velox::tests {
namespace {
/**
 * Runs a query with both row filters and requires the same outcome.
 *
 * @param query
 * @return The outcome with the row filter of Velox.
 */
[[nodiscard]] auto compare(Query query) -> Outcome;

auto compare(Query query) -> Outcome {
    query.filter_rows_in_clp_s = true;
    auto const expected{run(query)};
    query.filter_rows_in_clp_s = false;
    auto actual{run(query)};
    CAPTURE(query.kql, expected.status, expected.message, actual.status, actual.message);
    REQUIRE((expected.status == actual.status));
    REQUIRE((expected.values == actual.values));
    REQUIRE((expected.stats.num_rows_matched == actual.stats.num_rows_matched));
    return actual;
}

[[nodiscard]] auto create_random_filter(std::mt19937_64& generator, int depth) -> std::string {
    auto const pick
            = [&](int n) { return static_cast<int>(generator() % static_cast<uint64_t>(n)); };
    static std::vector<std::string> const operators{": ", " > ", " >= ", " < ", " <= "};
    if (0 < depth && 0 != pick(3)) {
        auto const left{create_random_filter(generator, depth - 1)};
        auto const right{create_random_filter(generator, depth - 1)};
        switch (pick(5)) {
            case 0:
                return fmt::format("NOT ({})", left);
            case 1:
            case 2:
                return fmt::format("({} AND {})", left, right);
            default:
                return fmt::format("({} OR {})", left, right);
        }
    }
    static std::vector<std::string> const columns{"i", "f", "m", "n.i", "missing", "rare", "t"};
    static std::vector<std::string> const values{
            "0",
            "1",
            "5",
            "-3",
            "2.5",
            "7.0",
            "-0.0",
            "1e3",
            "9223372036854775807",
            "-1.5",
            "1e400"
    };
    std::string result;
    switch (pick(8)) {
        case 0:
            result = fmt::format("{}: *", columns.at(static_cast<size_t>(pick(7))));
            break;
        case 1:
            result = fmt::format(
                    "{}: {}",
                    0 == pick(2) ? "b" : "n.b",
                    0 == pick(2) ? "true" : "false"
            );
            break;
        case 2:
            result = fmt::format(
                    "t {} {}",
                    0 == pick(2) ? ">" : "<=",
                    1'679'456'094'000 + pick(500)
            );
            break;
        default:
            result = fmt::format(
                    "{}{}{}",
                    columns.at(static_cast<size_t>(pick(6))),
                    operators.at(static_cast<size_t>(pick(5))),
                    values.at(static_cast<size_t>(pick(11)))
            );
            break;
    }
    return 0 == pick(4) ? "NOT " + result : result;
}
}  // namespace

TEST_CASE("clp_velox-row_filters-random", "[clp_velox][row_filter]") {
    std::mt19937_64 generator{11};
    auto const pick
            = [&](int n) { return static_cast<int>(generator() % static_cast<uint64_t>(n)); };
    for (bool const retain_float_format : {false, true}) {
        std::vector<std::string> events;
        for (int i{0}; i < 400; ++i) {
            std::string event{fmt::format(R"({{"t":{},"id":{})", 1'679'456'094'000 + i, i)};
            if (0 != pick(3)) {
                event += fmt::format(R"(,"i":{})", pick(13) - 6);
            }
            if (0 != pick(3)) {
                event += fmt::format(R"(,"f":{:.1f})", (pick(25) - 12) / 2.0);
            }
            if (0 != pick(2)) {
                event += 0 == pick(2) ? fmt::format(R"(,"m":{})", pick(9))
                                      : fmt::format(R"(,"m":{:.1f})", pick(18) / 2.0);
            }
            if (0 != pick(2)) {
                event += fmt::format(R"(,"b":{})", 0 == pick(2));
            }
            if (0 != pick(2)) {
                event += fmt::format(R"(,"n":{{"i":{},"b":{}}})", pick(7), 0 == pick(2));
            }
            if (0 == pick(40)) {
                event += R"(,"rare":5)";
            }
            events.emplace_back(event + "}");
        }
        TestArchive const archive{
                events,
                {.timestamp_key = "t", .retain_float_format = retain_float_format}
        };
        int num_with_some_matches{0};
        for (int i{0}; i < 1500; ++i) {
            auto query{create_query(
                    archive.get_path(),
                    0 == i % 2 ? "i" : "m",
                    0 == i % 2 ? ColumnType::Int64 : ColumnType::Float64
            )};
            query.kql = create_random_filter(generator, 3);
            query.batch_rows = 0 == i % 3 ? 7 : 0;
            if (0 == i % 5) {
                query.begin_millisecs = 1'679'456'094'100;
            }
            if (0 == i % 7) {
                query.end_millisecs = 1'679'456'094'300;
            }
            auto const num_rows_matched{compare(query).stats.num_rows_matched};
            if (0 < num_rows_matched && events.size() > num_rows_matched) {
                ++num_with_some_matches;
            }
        }
        REQUIRE((300 < num_with_some_matches));
    }
}

// In a table with one stream, the columns are stored one after the other, so the booleans, which
// come first, decide how the numbers are aligned, and the last number ends where the table ends.
// With a stream for each column, all numbers are aligned.
TEST_CASE("clp_velox-row_filters-alignment", "[clp_velox][row_filter]") {
    auto const has_column_streams{GENERATE(false, true)};
    CAPTURE(has_column_streams);
    uint64_t num_values_viewed{0};
    uint64_t num_values_copied{0};
    for (int num_rows{1}; num_rows <= 70; ++num_rows) {
        for (bool const has_boolean : {false, true}) {
            std::vector<std::string> events;
            events.reserve(static_cast<size_t>(num_rows));
            for (int i{0}; i < num_rows; ++i) {
                auto const value{(i * 37) % 71};
                events.emplace_back(
                        fmt::format(
                                R"({{{}"i":{},"f":{}.5,"last":{}}})",
                                has_boolean ? fmt::format(R"("b":{},)", 0 == i % 2) : "",
                                value,
                                value,
                                value - 35
                        )
                );
            }
            TestArchive const archive{
                    events,
                    {.column_stream_min_table_size
                     = has_column_streams ? 0 : std::numeric_limits<size_t>::max()}
            };
            for (auto const& [path, type] :
                 std::vector<std::pair<std::string, ColumnType>>{
                         {"i", ColumnType::Int64},
                         {"f", ColumnType::Float64},
                         {"last", ColumnType::Int64}
                 })
            {
                for (auto const& kql :
                     std::vector<std::string>{
                             "*",
                             "i > 20",
                             "f <= 40.5 AND NOT last: -35",
                             "last >= 0 OR i: 0",
                             "b: true AND f > 3",
                             "NOT b: false"
                     })
                {
                    for (uint32_t const batch_rows : {0U, 1U, 5U}) {
                        auto query{create_query(archive.get_path(), path, type)};
                        query.kql = kql;
                        query.batch_rows = batch_rows;
                        auto const outcome{compare(query)};
                        num_values_viewed += outcome.stats.num_values_viewed;
                        num_values_copied += outcome.stats.num_values_copied;
                    }
                }
            }
        }
    }
    REQUIRE((0 < num_values_viewed));
    REQUIRE((has_column_streams == (0 == num_values_copied)));
}

TEST_CASE("clp_velox-row_filters-unsupported", "[clp_velox][row_filter]") {
    std::vector<std::string> const events{
            R"({"x":1,"s":"5","a":[1,5]})",
            R"({"x":2,"s":5,"d":"2024-01-01T00:00:00Z"})",
            R"({"x":3,"s":"five and six","n":null})",
            R"({"x":4,"s":6.5,"o":{"p":5}})",
            R"({"x":5,"o":{}})"
    };
    for (bool const structurize_arrays : {false, true}) {
        TestArchive const archive{events, {.structurize_arrays = structurize_arrays}};
        auto const create = [&](std::string const& kql) {
            auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
            query.kql = kql;
            return query;
        };
        for (auto const& kql :
             std::vector<std::string>{
                     "s: 5",
                     "s: abc",
                     "s: five*",
                     "NOT s: 5",
                     "x: 1 OR s: abc",
                     "x: 1 AND s: abc",
                     "NOT (x: 1 OR s: abc)",
                     "a: 5",
                     "x: 1 OR a: 5",
                     "NOT a: 5",
                     "*: 5",
                     "x: *1"
             })
        {
            auto const outcome{run(create(kql))};
            CAPTURE(kql, structurize_arrays, outcome.status, outcome.message);
            REQUIRE((CLP_VELOX_UNSUPPORTED == outcome.status));
            REQUIRE((std::string::npos != outcome.message.find("Velox can only filter")));
        }
        for (auto const& kql :
             std::vector<std::string>{
                     "s > 4",
                     "NOT s > 4",
                     "s: *",
                     "NOT s: *",
                     "a: *",
                     "NOT a: *",
                     "o: *",
                     "o.*: *",
                     "n: null",
                     "NOT n: null",
                     "n: *",
                     "x: 1 OR *: *",
                     "x: 2 AND (s > 4 OR missing: abc)",
                     "$_filename: \"events.jsonl\" AND x > 2",
                     "d: *",
                     "x: true",
                     "NOT x: true",
                     "x: \"1\"",
                     "missing: abc",
                     "NOT missing: abc OR x: 1",
                     "s < 5 OR s >= 5"
             })
        {
            CAPTURE(kql, structurize_arrays);
            static_cast<void>(compare(create(kql)));
        }
    }
}
}  // namespace clp_velox::tests
