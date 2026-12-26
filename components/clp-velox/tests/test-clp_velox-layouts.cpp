#include <algorithm>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <iterator>
#include <limits>
#include <optional>
#include <random>
#include <span>
#include <string>
#include <thread>
#include <utility>
#include <variant>
#include <vector>

#include <catch2/catch_message.hpp>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/Defs.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/aggregation.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/guard.hpp>
#include <clp_velox/types.hpp>

#include "oracle.hpp"
#include "test_utils.hpp"

using clp_s::NodeType;

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace clp_velox::tests {
namespace {
constexpr int64_t cInt64Max{std::numeric_limits<int64_t>::max()};
constexpr int64_t cInt64Min{std::numeric_limits<int64_t>::min()};

/**
 * Events of five schemas, two of which don't have the integer column `x`.
 */
struct MixedEvents {
    std::vector<std::string> events;
    std::vector<int64_t> x_values;
};

/**
 * @param num_events
 * @param seed
 * @return Events with random values.
 */
[[nodiscard]] auto create_mixed_events(size_t num_events, uint32_t seed) -> MixedEvents;

[[nodiscard]] auto create_integer_events(std::vector<int64_t> const& values)
        -> std::vector<std::string>;

auto create_mixed_events(size_t num_events, uint32_t seed) -> MixedEvents {
    // NOLINTNEXTLINE(cert-msc32-c,cert-msc51-cpp): the test must be reproducible.
    std::mt19937_64 generator{seed};
    std::uniform_int_distribution<int64_t> x_distribution{-1'000'000'000'000, 1'000'000'000'000};
    std::uniform_int_distribution<int> schema_distribution{0, 4};
    MixedEvents result;
    for (size_t i{0}; i < num_events; ++i) {
        auto const x{x_distribution(generator)};
        switch (schema_distribution(generator)) {
            case 0:
                result.events.emplace_back(fmt::format(R"({{"x":{},"id":{}}})", x, i));
                result.x_values.emplace_back(x);
                break;
            case 1:
                result.events.emplace_back(fmt::format(R"({{"id":{},"x":{},"y":"a b"}})", i, x));
                result.x_values.emplace_back(x);
                break;
            case 2:
                result.events.emplace_back(fmt::format(R"({{"z":{{"x":{}}},"x":{}}})", i, x));
                result.x_values.emplace_back(x);
                break;
            case 3:
                result.events.emplace_back(fmt::format(R"({{"id":{},"z":{{"x":{}}}}})", i, x));
                break;
            default:
                result.events.emplace_back(fmt::format(R"({{"id":{},"y":"{}"}})", i, x));
                break;
        }
    }
    return result;
}

auto create_integer_events(std::vector<int64_t> const& values) -> std::vector<std::string> {
    std::vector<std::string> events;
    events.reserve(values.size());
    for (auto const value : values) {
        events.emplace_back(fmt::format(R"({{"x":{}}})", value));
    }
    return events;
}
}  // namespace

TEST_CASE("clp_velox-integers-several_schemas", "[clp_velox][integers]") {
    auto const [events, x_values]{create_mixed_events(500, 1)};
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    query.filter_rows_in_clp_s = true;
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(500, x_values) == outcome.values));
    REQUIRE(outcome.message.empty());
    REQUIRE((5 == outcome.stats.num_schemas_matched));
    REQUIRE((5 == outcome.stats.num_schemas_scanned));
    REQUIRE((500 == outcome.stats.num_rows_scanned));
    REQUIRE((500 == outcome.stats.num_rows_matched));
    REQUIRE((5 == outcome.stats.num_batches));
    REQUIRE((0 < outcome.stats.open_nanos));
    REQUIRE((0 < outcome.stats.table_nanos));
    REQUIRE((0 < outcome.stats.filter_nanos));
    REQUIRE((0 < outcome.stats.column_nanos));
    REQUIRE(
            (outcome.stats.open_nanos + outcome.stats.table_nanos + outcome.stats.filter_nanos
                     + outcome.stats.column_nanos
             <= outcome.stats.total_nanos)
    );
}

TEST_CASE("clp_velox-stats-counts", "[clp_velox][stats]") {
    std::vector<std::string> events;
    for (int64_t i{0}; i < 10; ++i) {
        events.emplace_back(fmt::format(R"({{"x":{}}})", i));
    }
    for (int64_t i{0}; i < 7; ++i) {
        events.emplace_back(fmt::format(R"({{"x":{},"y":1}})", i));
    }
    for (int64_t i{0}; i < 4; ++i) {
        events.emplace_back(fmt::format(R"({{"x":{},"z":1}})", -i));
    }
    events.emplace_back(R"({"s":"present"})");
    events.emplace_back(R"({"s":"present","y":1})");
    events.emplace_back(R"({"y":1})");
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};

    // The two schemas with only `s` could match, but the dictionary doesn't have the value.
    query.kql = "x >= 5 OR s: absent";
    query.filter_rows_in_clp_s = true;
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(7, std::vector<int64_t>{5, 6, 7, 8, 9, 5, 6}) == outcome.values));
    REQUIRE((5 == outcome.stats.num_schemas_matched));
    REQUIRE((3 == outcome.stats.num_schemas_scanned));
    REQUIRE((21 == outcome.stats.num_rows_scanned));
    REQUIRE((7 == outcome.stats.num_rows_matched));
    REQUIRE((2 == outcome.stats.num_batches));
}

TEST_CASE("clp_velox-stats-table_bytes", "[clp_velox][stats]") {
    // Two tables: one with 1000 rows and the columns t, x, y, f, s and the index of the event, one
    // with 500 rows and without f.
    std::vector<std::string> events;
    for (int64_t i{0}; i < 1500; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"t":{},"x":{},"y":{},{}"s":"value{}"}})",
                        1'679'456'094'000 + i,
                        i % 100,
                        (i * 7919) % 1009,
                        i < 1000 ? fmt::format(R"("f":{}.5,)", i % 10) : "",
                        i % 3
                )
        );
    }
    TestArchive const old_archive{
            events,
            {.timestamp_key = "t",
             .column_stream_min_table_size = std::numeric_limits<size_t>::max()}
    };
    TestArchive const new_archive{
            events,
            {.timestamp_key = "t", .column_stream_min_table_size = 0}
    };
    auto const filter_rows_in_clp_s{GENERATE(false, true)};
    CAPTURE(filter_rows_in_clp_s);
    auto const check = [&](std::string const& kql,
                           std::optional<int64_t> begin_millisecs,
                           uint64_t num_bytes) {
        CAPTURE(kql, begin_millisecs);
        auto query{create_query(old_archive.get_path(), "x", ColumnType::Int64)};
        query.kql = kql;
        query.begin_millisecs = begin_millisecs;
        query.filter_rows_in_clp_s = filter_rows_in_clp_s;
        auto const old_outcome{run(query)};
        query.location = new_archive.get_path();
        auto const new_outcome{run(query)};
        CAPTURE(old_outcome.message, new_outcome.message);
        REQUIRE((CLP_VELOX_OK == old_outcome.status));
        REQUIRE((CLP_VELOX_OK == new_outcome.status));
        REQUIRE((old_outcome.values == new_outcome.values));
        REQUIRE((0 < new_outcome.stats.num_rows_matched));
        REQUIRE((old_outcome.stats.num_rows_matched == new_outcome.stats.num_rows_matched));
        REQUIRE((num_bytes == new_outcome.stats.num_table_bytes_decompressed));
        // The timestamp has 16 bytes per row, and every other column 8.
        REQUIRE((1000 * 56 + 500 * 48 == old_outcome.stats.num_table_bytes_decompressed));
        REQUIRE((0 < old_outcome.stats.num_table_bytes_read));
        REQUIRE((0 < new_outcome.stats.num_table_bytes_read));
    };
    check("*", std::nullopt, 1500 * 8);
    check("x > 10", std::nullopt, 1500 * 8);
    check("y > 10", std::nullopt, 1500 * 16);
    check("y > 10 OR f > 3.0", std::nullopt, 1000 * 24 + 500 * 16);
    check("*", 1'679'456'094'500, 1500 * 24);
    check("y > 10 AND x < 50", 1'679'456'094'500, 1500 * 32);

    auto query{create_query(new_archive.get_path(), "x", ColumnType::Int64)};
    query.columns.clear();
    query.aggregates = {{.function = AggregateFunction::Count, .column_idx = std::nullopt}};
    query.filter_rows_in_clp_s = filter_rows_in_clp_s;
    auto const outcome{run(query)};
    REQUIRE((std::vector<Value>{int64_t{1500}} == outcome.values));
    REQUIRE((0 == outcome.stats.num_table_bytes_decompressed));
}

TEST_CASE("clp_velox-stats-timers", "[clp_velox][stats]") {
    // NOLINTNEXTLINE(cert-msc32-c,cert-msc51-cpp): the test must be reproducible.
    std::mt19937_64 generator{5};
    std::vector<std::string> events;
    for (int64_t i{0}; i < 20'000; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"x":{},"s":"{:x}{:x}{:x}{:x}"}})",
                        i,
                        generator(),
                        generator(),
                        generator(),
                        generator()
                )
        );
    }
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};

    query.filter_rows_in_clp_s = true;

    // The dictionary of `s` is read with the table, or by a filter that searches it.
    auto const unfiltered{run(query)};
    REQUIRE((CLP_VELOX_OK == unfiltered.status));
    REQUIRE((unfiltered.stats.filter_nanos < unfiltered.stats.table_nanos));
    query.kql = R"(s: "*a*b*c*d*e*f*")";
    auto const filtered{run(query)};
    REQUIRE((CLP_VELOX_OK == filtered.status));
    REQUIRE((filtered.stats.table_nanos < filtered.stats.filter_nanos));
}

TEST_CASE("clp_velox-integers-batch_sizes", "[clp_velox][integers]") {
    auto const num_events{GENERATE(size_t{1}, size_t{2}, size_t{777}, size_t{25'003})};
    auto const [events, x_values]{create_mixed_events(num_events, 2)};
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    for (uint32_t const batch_rows : {0U, 1U, 2U, 10'000U, 1'048'576U}) {
        CAPTURE(num_events, batch_rows);
        query.batch_rows = batch_rows;
        auto const outcome{run(query)};
        REQUIRE((CLP_VELOX_OK == outcome.status));
        REQUIRE((aggregate_integers(static_cast<int64_t>(num_events), x_values) == outcome.values));
        if (1 == batch_rows) {
            REQUIRE((num_events == outcome.stats.num_batches));
        }
    }
}

TEST_CASE("clp_velox-archives-formats", "[clp_velox][integers]") {
    auto [events, x_values]{create_mixed_events(500, 4)};
    events.emplace_back(R"({"x":[5,{"x":6}],"y":"a b"})");
    events.emplace_back(R"({"x":7,"y":["a b",8]})");
    x_values.emplace_back(7);
    TestArchive::Options const options{
            .single_file = GENERATE(true, false),
            .structurize_arrays = GENERATE(true, false)
    };
    CAPTURE(options.single_file, options.structurize_arrays);
    TestArchive const archive{events, options};
    REQUIRE((options.single_file == std::filesystem::is_regular_file(archive.get_path())));

    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    REQUIRE((aggregate_integers(502, x_values) == run(query).values));
    query.kql = "x > 0";
    query.filter_rows_in_clp_s = true;
    std::erase_if(x_values, [](auto const value) { return value <= 0; });
    REQUIRE((aggregate_integers(std::ssize(x_values) + 1, x_values) == run(query).values));
}

TEST_CASE("clp_velox-archives-without_events", "[clp_velox][integers]") {
    TestArchive const archive{[](clp_s::ArchiveWriter&) {}};
    auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Int64))};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(0, {}) == outcome.values));
}

TEST_CASE("clp_velox-aggregates-same_column", "[clp_velox][integers]") {
    std::vector<std::string> const events{
            R"({"x":1,"y":10})",
            R"({"x":2,"y":1.5})",
            R"({"x":3.25,"y":30})"
    };
    TestArchive const archive{events};
    Query const query{
            .location = archive.get_path(),
            .columns
            = {{.path = "y", .type = ColumnType::Int64},
               {.path = "x", .type = ColumnType::Int64},
               {.path = "x", .type = ColumnType::Float64},
               {.path = "x", .type = ColumnType::Int64},
               {.path = "unused", .type = ColumnType::Float64}},
            .aggregates
            = {{.function = AggregateFunction::Max, .column_idx = 1},
               {.function = AggregateFunction::Sum, .column_idx = 2},
               {.function = AggregateFunction::Sum, .column_idx = 0},
               {.function = AggregateFunction::Sum, .column_idx = 3},
               {.function = AggregateFunction::Count, .column_idx = std::nullopt},
               {.function = AggregateFunction::Sum, .column_idx = 1}}
    };
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE(
            (std::vector<Value>{int64_t{2}, 3.25, int64_t{40}, int64_t{3}, int64_t{3}, int64_t{3}}
             == outcome.values)
    );
}

TEST_CASE("clp_velox-count-without_columns", "[clp_velox][integers]") {
    auto const [events, x_values]{create_mixed_events(30'000, 3)};
    TestArchive const archive{events};
    auto const outcome{run(
            {.location = archive.get_path(),
             .columns = {},
             .aggregates = {{.function = AggregateFunction::Count, .column_idx = std::nullopt}}}
    )};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((std::vector<Value>{int64_t{30'000}} == outcome.values));
}

TEST_CASE("clp_velox-filter-no_matches", "[clp_velox][filter]") {
    std::vector<std::string> const events{
            R"({"t":1679456094576,"x":1,"s":"apple"})",
            R"({"t":1679456094577,"x":2,"s":"banana"})"
    };
    TestArchive const archive{events, {.timestamp_key = "t"}};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    query.kql = GENERATE(
            std::string{"nonexistent: 1"},
            std::string{"x > 100"},
            std::string{"s: cherry"},
            std::string{"t > 1679456094999"},
            std::string{"NOT *"},
            std::string{"x: 1 AND x: 2"},
            std::string{"$_filename: \"other.jsonl\""}
    );
    query.filter_rows_in_clp_s = true;
    CAPTURE(query.kql);
    auto outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(0, {}) == outcome.values));
    REQUIRE((0 == outcome.stats.num_rows_matched));

    query.kql = "*";
    query.begin_millisecs = 1'679'456'095'000;
    outcome = run(query);
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(0, {}) == outcome.values));
    REQUIRE((0 == outcome.stats.num_schemas_matched));
}

TEST_CASE("clp_velox-filter-matches", "[clp_velox][filter]") {
    std::vector<std::string> const events{
            R"({"x":1,"s":"Apple pie","n":{"a.b":7}})",
            R"({"x":2,"s":"banana"})",
            R"({"x":3,"s":"apple PIE"})",
            R"({"x":4,"s":"pie"})",
            R"({"s":"apple pie"})"
    };
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};

    query.filter_rows_in_clp_s = true;
    query.kql = "s: \"apple*\"";
    REQUIRE((aggregate_integers(2, std::vector<int64_t>{3}) == run(query).values));
    query.ignore_case = true;
    REQUIRE((aggregate_integers(3, std::vector<int64_t>{1, 3}) == run(query).values));
    query.ignore_case = false;

    query.kql = "x >= 2 AND NOT s: pie";
    REQUIRE((aggregate_integers(2, std::vector<int64_t>{2, 3}) == run(query).values));

    // As in a search with `clp-s`, only the comparison that no type supports is left out.
    query.kql = "x: 2 OR s < \"c\"";
    REQUIRE((aggregate_integers(1, std::vector<int64_t>{2}) == run(query).values));

    // The index of an event isn't one of its fields.
    query.kql = "*: 0";
    REQUIRE((aggregate_integers(0, {}) == run(query).values));
    query.kql = "*: 7";
    REQUIRE((aggregate_integers(1, std::vector<int64_t>{1}) == run(query).values));

    query.kql = "$_filename: \"events.jsonl\"";
    REQUIRE((aggregate_integers(5, std::vector<int64_t>{1, 2, 3, 4}) == run(query).values));
    query.kql = "$_filename: \"EVENTS.JSONL\"";
    REQUIRE((aggregate_integers(0, {}) == run(query).values));
    query.ignore_case = true;
    REQUIRE((aggregate_integers(5, std::vector<int64_t>{1, 2, 3, 4}) == run(query).values));

    query = create_query(archive.get_path(), R"(n.a\.b)", ColumnType::Int64);
    REQUIRE((aggregate_integers(5, std::vector<int64_t>{7}) == run(query).values));
}

TEST_CASE("clp_velox-columns-missing", "[clp_velox][integers]") {
    std::vector<std::string> const events{
            R"({"id":1})",
            R"({"id":2,"x":null})",
            R"({"id":3,"x":"5"})",
            R"({"id":4,"x":"five and six"})",
            R"({"id":5,"x":[5,6]})",
            R"({"id":6,"x":[{"x":7}]})",
            R"({"id":7,"x":true})",
            R"({"id":8,"x":{"y":8}})",
            R"({"id":9,"x":{}})"
    };
    TestArchive const archive{events};
    auto const type{GENERATE(ColumnType::Int64, ColumnType::Float64)};
    auto const outcome{run(create_query(archive.get_path(), "x", type))};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((aggregate_integers(9, {}) == outcome.values));
}

TEST_CASE("clp_velox-columns-null", "[clp_velox][integers]") {
    std::vector<std::string> const
            events{R"({"x":null})", R"({"x":-3})", R"({"x":null})", R"({"x":0})", R"({"y":1})"};
    TestArchive const archive{events};
    auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Int64))};
    REQUIRE((aggregate_integers(5, std::vector<int64_t>{-3, 0}) == outcome.values));
}

TEST_CASE("clp_velox-integers-delta_encoding", "[clp_velox][integers]") {
    constexpr int64_t cNumEvents{25'000};
    std::vector<int64_t> values;
    for (int64_t i{0}; i < cNumEvents; ++i) {
        values.emplace_back(((i * i) % 100'003) - 50'000);
    }
    TestArchive const archive{[&](clp_s::ArchiveWriter& writer) {
        for (auto const value : values) {
            append_event(
                    writer,
                    std::vector<Field>{{.type = NodeType::DeltaInteger, .key = "x", .value = value}}
            );
        }
    }};
    REQUIRE((std::vector{NodeType::DeltaInteger} == archive.get_node_types("x")));

    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    REQUIRE((aggregate_integers(cNumEvents, values) == run(query).values));

    query.kql = "x > 49000";
    std::erase_if(values, [](auto const value) { return value <= 49'000; });
    REQUIRE((values.size() < 1000));
    REQUIRE((10 < values.size()));
    for (uint32_t const batch_rows : {0U, 1U, 7U}) {
        query.batch_rows = batch_rows;
        REQUIRE((
                aggregate_integers(static_cast<int64_t>(values.size()), values) == run(query).values
        ));
    }
}

TEST_CASE("clp_velox-integers-overflow", "[clp_velox][integers][errors]") {
    for (auto const& values :
         {std::vector<int64_t>{cInt64Max - 5, 2, 3},
          std::vector<int64_t>{cInt64Min + 5, -2, -3},
          std::vector<int64_t>{cInt64Max, cInt64Min},
          std::vector<int64_t>{cInt64Max},
          std::vector<int64_t>{cInt64Min}})
    {
        TestArchive const archive{create_integer_events(values)};
        auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Int64))};
        REQUIRE((CLP_VELOX_OK == outcome.status));
        REQUIRE(
                (aggregate_integers(static_cast<int64_t>(values.size()), values) == outcome.values)
        );
    }
    for (auto const& values :
         {std::vector<int64_t>{cInt64Max - 5, 3, 3},
          std::vector<int64_t>{cInt64Min + 5, -3, -3},
          std::vector<int64_t>{cInt64Max, 1, -5}})
    {
        TestArchive const archive{create_integer_events(values)};
        auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
        auto const outcome{run(query)};
        REQUIRE((CLP_VELOX_NUMERIC_OVERFLOW == outcome.status));
        REQUIRE_FALSE(outcome.message.empty());

        std::erase_if(query.aggregates, [](auto const& aggregate) {
            return AggregateFunction::Sum == aggregate.function;
        });
        REQUIRE(
                (std::vector<Value>{
                         int64_t{3},
                         int64_t{3},
                         std::ranges::min(values),
                         std::ranges::max(values)
                 }
                 == run(query).values)
        );
    }
}

TEST_CASE("clp_velox-integers-above_int64", "[clp_velox][integers]") {
    // `clp-s` stores integers above the range of `int64_t` as negative numbers.
    TestArchive const archive{std::vector<std::string>{R"({"x":18446744073709551615})"}};
    auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Int64))};
    REQUIRE((aggregate_integers(1, std::vector<int64_t>{-1}) == outcome.values));
}

TEST_CASE("clp_velox-timestamps-values", "[clp_velox][timestamps]") {
    using std::chrono::sys_days;
    using namespace std::chrono_literals;

    std::vector<std::string> const events{
            R"({"t":{"$date":"2023-03-22T03:34:54.576Z"},"x":1})",
            R"({"t":{"$date":"2023-03-22T14:18:50.756Z"},"x":2})",
            R"({"t":{"$date":"2023-03-22T03:34:54.577Z"},"x":3})",
            R"({"x":4})"
    };
    TestArchive const archive{events, {.timestamp_key = "t.$date"}};
    auto const day{sys_days{2023y / 3 / 22}};
    auto const to_nanos{[](auto const time) -> int64_t {
        return std::chrono::nanoseconds{time.time_since_epoch()}.count();
    }};
    auto const first_nanos{to_nanos(day + 3h + 34min + 54s + 576ms)};
    auto const last_nanos{to_nanos(day + 14h + 18min + 50s + 756ms)};

    auto query{create_query(archive.get_path(), "t.$date", ColumnType::Timestamp)};
    std::erase_if(query.aggregates, [](auto const& aggregate) {
        return AggregateFunction::Sum == aggregate.function;
    });
    REQUIRE((
            std::vector<Value>{int64_t{4}, int64_t{3}, first_nanos, last_nanos} == run(query).values
    ));
    query.columns = {{.path = "t.$date", .type = ColumnType::Int64}};
    REQUIRE(
            (std::vector<Value>{int64_t{4}, int64_t{0}, std::monostate{}, std::monostate{}}
             == run(query).values)
    );
}

TEST_CASE("clp_velox-timestamps-mixed_types", "[clp_velox][timestamps]") {
    using Timestamp = std::pair<clp_s::epochtime_t, uint64_t>;

    std::vector<Field> const fields{
            {.type = NodeType::Integer, .key = "t", .value = int64_t{1}},
            {.type = NodeType::Timestamp, .key = "t", .value = Timestamp{200, 0}},
            {.type = NodeType::VarString, .key = "t", .value = "text"},
            {.type = NodeType::Timestamp, .key = "t", .value = Timestamp{100, 0}},
            {.type = NodeType::Integer, .key = "t", .value = int64_t{1000}}
    };
    TestArchive const archive{[&](clp_s::ArchiveWriter& writer) {
        for (auto const& field : fields) {
            append_event(writer, std::span{&field, 1});
        }
    }};
    REQUIRE((3 == archive.get_node_types("t").size()));

    auto query{create_query(archive.get_path(), "t", ColumnType::Timestamp)};
    std::erase_if(query.aggregates, [](auto const& aggregate) {
        return AggregateFunction::Sum == aggregate.function;
    });
    REQUIRE(
            (std::vector<Value>{int64_t{5}, int64_t{2}, int64_t{100}, int64_t{200}}
             == run(query).values)
    );
    query.columns = {{.path = "t", .type = ColumnType::Int64}};
    REQUIRE(
            (std::vector<Value>{int64_t{5}, int64_t{2}, int64_t{1}, int64_t{1000}}
             == run(query).values)
    );
}

TEST_CASE("clp_velox-timestamps-range", "[clp_velox][timestamps]") {
    constexpr int64_t cBegin{1'679'456'094'000};
    std::vector<std::string> events;
    for (int64_t i{0}; i < 1000; ++i) {
        events.emplace_back(fmt::format(R"({{"t":{},"x":{}}})", cBegin + i, i));
    }
    events.emplace_back(R"({"x":5000})");
    TestArchive const archive{events, {.timestamp_key = "t"}};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};

    auto const get_expected{[](int64_t first, int64_t last) -> std::vector<Value> {
        std::vector<int64_t> values;
        for (auto i{first}; i <= last; ++i) {
            values.emplace_back(i);
        }
        return aggregate_integers(static_cast<int64_t>(values.size()), values);
    }};

    query.begin_millisecs = cBegin + 100;
    query.end_millisecs = cBegin + 200;
    REQUIRE((get_expected(100, 200) == run(query).values));
    query.end_millisecs = cBegin + 100;
    REQUIRE((get_expected(100, 100) == run(query).values));
    query.end_millisecs.reset();
    REQUIRE((get_expected(100, 999) == run(query).values));
    query.begin_millisecs.reset();
    query.end_millisecs = cBegin + 200;
    REQUIRE((get_expected(0, 200) == run(query).values));
    query.kql = "x >= 150";
    REQUIRE((get_expected(150, 200) == run(query).values));

    TestArchive const archive_without_timestamps{events};
    query.location = archive_without_timestamps.get_path();
    REQUIRE((CLP_VELOX_UNSUPPORTED == run(query).status));
}

TEST_CASE("clp_velox-aggregation-query_config", "[clp_velox]") {
    auto const config{create_query_config(7)};
    REQUIRE((7 == config.preferredOutputBatchRows()));
    REQUIRE((7 == config.maxOutputBatchRows()));
    // A scan that yields fails, because it blocks the only driver of a serial task.
    REQUIRE((0 == config.tableScanGetOutputTimeLimitMs()));
}

TEST_CASE("clp_velox-aggregation-memory_limit", "[clp_velox][errors]") {
    constexpr int64_t cMemoryLimit{1024LL * 1024};
    std::vector<int64_t> values;
    for (int64_t i{0}; i < 300'000; ++i) {
        values.emplace_back(i);
    }
    TestArchive const archive{create_integer_events(values)};
    auto const query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    AggregationRequest const request{
            .scan
            = {.location = query.location,
               .archive_id = "test",
               .query = query.kql,
               .filter_rows_in_clp_s = true},
            .columns = query.columns,
            .aggregates = query.aggregates,
            .batch_rows = CLP_VELOX_MAX_BATCH_ROWS
    };

    initialize_library();
    REQUIRE((CLP_VELOX_OUT_OF_MEMORY == run_guarded(nullptr, [&] {
                 static_cast<void>(aggregate_archive(request, cMemoryLimit));
             })));
    REQUIRE((aggregate_integers(300'000, values) == aggregate_archive(request).values));
}

TEST_CASE("clp_velox-interface-threads", "[clp_velox][threads]") {
    constexpr size_t cNumThreads{8};
    constexpr size_t cNumCalls{40};

    struct Case {
        std::string location;
        std::vector<Value> expected;
    };

    std::vector<MixedEvents> all_events;
    for (uint32_t i{0}; i < 3; ++i) {
        all_events.emplace_back(create_mixed_events(3000 + (1000 * i), 10 + i));
    }
    TestArchive const archive_0{all_events.at(0).events};
    TestArchive const archive_1{all_events.at(1).events};
    TestArchive const archive_2{all_events.at(2).events};
    std::vector<Case> const cases{
            {.location = archive_0.get_path(),
             .expected = aggregate_integers(3000, all_events.at(0).x_values)},
            {.location = archive_1.get_path(),
             .expected = aggregate_integers(4000, all_events.at(1).x_values)},
            {.location = archive_2.get_path(),
             .expected = aggregate_integers(5000, all_events.at(2).x_values)},
            {.location = "/nonexistent/archive", .expected = {}}
    };

    std::vector<size_t> num_wrong(cNumThreads, 0);
    {
        std::vector<std::jthread> threads;
        for (size_t thread_idx{0}; thread_idx < cNumThreads; ++thread_idx) {
            threads.emplace_back([&, thread_idx] {
                for (size_t call_idx{0}; call_idx < cNumCalls; ++call_idx) {
                    auto const& [location, expected]{
                            cases.at((thread_idx + call_idx) % cases.size())
                    };
                    auto const outcome{run(create_query(location, "x", ColumnType::Int64))};
                    auto const expected_status{
                            expected.empty() ? CLP_VELOX_ARCHIVE_READ : CLP_VELOX_OK
                    };
                    if (expected_status != outcome.status || expected != outcome.values) {
                        ++num_wrong.at(thread_idx);
                    }
                }
            });
        }
    }
    REQUIRE((std::vector<size_t>(cNumThreads, 0) == num_wrong));
}
}  // namespace clp_velox::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
