#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <cmath>
#include <csignal>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <fstream>
#include <ios>
#include <iterator>
#include <limits>
#include <map>
#include <optional>
#include <random>
#include <set>
#include <span>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include <catch2/catch_message.hpp>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp_columns/clp_columns.h>
#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "../../clp-velox/tests/test_utils.hpp"
#include "Reader.hpp"

using clp_s::NodeType;
using clp_velox::tests::append_event;
using clp_velox::tests::create_query;
using clp_velox::tests::Field;
using clp_velox::tests::TemporaryDirectory;
using clp_velox::tests::TestArchive;

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace clp_columns::tests {
namespace {
constexpr double cInfinity{std::numeric_limits<double>::infinity()};
constexpr unsigned int cTimeoutSeconds{120};
constexpr char const* cDamagedArchiveEnvVar{"CLP_COLUMNS_TEST_DAMAGED_ARCHIVE"};
constexpr char const* cRunVeloxTestCase{"clp_columns-run_velox"};

[[nodiscard]] auto create_damage_query(std::string const& path) -> clp_velox::tests::Query {
    auto query{create_query(path, "x", clp_velox::ColumnType::Int64)};
    query.kql = "x > 100 AND (f < 20.5 OR b: true)";
    return query;
}

struct RawRequest {
    std::string location;
    std::string query;
    std::vector<std::pair<std::string, int32_t>> columns;
    std::optional<int64_t> begin_millisecs{std::nullopt};
};

[[nodiscard]] auto to_c_string(std::string_view value) -> clp_columns_string {
    return {.data = value.data(), .size = value.size()};
}

[[nodiscard]] auto open(Reader& reader, RawRequest const& raw) -> Status {
    REQUIRE((CLP_COLUMNS_OK == clp_columns_init(nullptr, nullptr)));
    std::vector<clp_columns_column> columns;
    for (auto const& [path, type] : raw.columns) {
        columns.push_back({.path = to_c_string(path), .type = type, .reserved = 0});
    }
    clp_columns_request const request{
            .archive
            = {.source = CLP_COLUMNS_SOURCE_FILESYSTEM,
               .reserved = 0,
               .location = to_c_string(raw.location),
               .archive_id = to_c_string("test")},
            .query = to_c_string(raw.query),
            .begin_millisecs = raw.begin_millisecs.value_or(0),
            .end_millisecs = 0,
            .flags = raw.begin_millisecs.has_value() ? CLP_COLUMNS_HAS_BEGIN : 0,
            .reserved = 0,
            .columns = columns.data(),
            .num_columns = columns.size()
    };
    return reader.open(request);
}

/**
 * @param reader
 * @param condition_idx
 * @return The condition as text.
 */
[[nodiscard]] auto describe(Reader const& reader, size_t condition_idx) -> std::string {
    auto const& condition{reader.get_layout().conditions[condition_idx]};
    std::string result;
    for (auto const& node : std::span{condition.nodes, condition.num_nodes}) {
        switch (node.kind) {
            case CLP_COLUMNS_NODE_AND:
                result += fmt::format("and{} ", node.num_operands);
                break;
            case CLP_COLUMNS_NODE_OR:
                result += fmt::format("or{} ", node.num_operands);
                break;
            case CLP_COLUMNS_NODE_NOT:
                result += fmt::format("not{} ", node.num_operands);
                break;
            case CLP_COLUMNS_NODE_COMPARE_INTEGER:
                result += fmt::format(
                        "c{}{}{} ",
                        node.column,
                        "=!<{>}"[node.comparison],
                        node.value
                );
                break;
            case CLP_COLUMNS_NODE_FLOAT64_RANGE:
                result += fmt::format("c{}[{},{}] ", node.column, node.low, node.high);
                break;
            default:
                result += "? ";
                break;
        }
    }
    return result;
}

auto release_all(std::vector<ArrowArray>& arrays) -> void {
    for (auto& array : arrays) {
        if (nullptr != array.release) {
            array.release(&array);
        }
    }
}
}  // namespace

TEST_CASE("clp_columns-conditions", "[clp_columns]") {
    std::vector<std::string> const events{
            R"({"t":1679456094576,"i":1,"f":2.5,"b":true})",
            R"({"t":1679456094577,"i":2,"f":0.5,"b":false})"
    };
    TestArchive const archive{events, {.timestamp_key = "t"}};
    auto const next_above = [](double value) { return std::nextafter(value, cInfinity); };
    auto const next_below = [](double value) { return std::nextafter(value, -cInfinity); };
    std::vector<std::pair<std::string, std::string>> const cases{
            {"*", ""},
            {"i: *", ""},
            {"i: 1", "c1=1 "},
            {"NOT i: 1", "c1!1 "},
            {"i > 1", "c1>1 "},
            {"i >= 1", "c1}1 "},
            {"i < 1", "c1<1 "},
            {"i <= 1", "c1{1 "},
            {"NOT i <= 1", "c1>1 "},
            {"i > 1.5", "c1>1 "},
            {"i < 1.5", "c1<2 "},
            {"f: 2.5", "c1[2.5,2.5] "},
            {"NOT f: 2.5", "not1 c1[2.5,2.5] "},
            {"f > 0", fmt::format("c1[{},inf] ", next_above(0))},
            {"f >= -0.0", "c1[0,inf] "},
            {"f < 1", fmt::format("c1[-inf,{}] ", next_below(1))},
            {"NOT f <= 1", "not1 c1[-inf,1] "},
            {"b: true", "c1=1 "},
            {"NOT b: true", "c1!1 "},
            // `clp-s` turns queries into an OR of ANDs.
            {"i: 1 AND (f: 2.5 OR b: false)", "or2 and2 c1=1 c2[2.5,2.5] and2 c1=1 c3=0 "},
            {"NOT (i: 1 AND b: false)", "or2 c1!1 c2!0 "},
            {"i: 1 OR i: *", ""}
    };
    for (auto const& [kql, expected] : cases) {
        CAPTURE(kql);
        Reader reader;
        REQUIRE(
                (CLP_COLUMNS_OK
                 == open(reader, {archive.get_path(), kql, {{"i", CLP_COLUMNS_COLUMN_INT64}}}).code)
        );
        REQUIRE((1 == reader.get_layout().num_conditions));
        auto const actual{describe(reader, 0)};
        CAPTURE(actual);
        CHECK((expected == actual));
    }

    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK == open(reader, {archive.get_path(), "*", {}, 1'679'456'094'577}).code)
    );
    CHECK(("c0}1679456094577000000 " == describe(reader, 0)));
    REQUIRE((1 == reader.get_layout().num_columns));
    CHECK((CLP_COLUMNS_COLUMN_TIMESTAMP == reader.get_layout().column_types[0]));
    REQUIRE((CLP_COLUMNS_OK == reader.next(10).code));
    CHECK((1'679'456'094'576'000'000 == reader.get_values<int64_t>(0)[0]));
    CHECK((1'679'456'094'577'000'000 == reader.get_values<int64_t>(0)[1]));
}

TEST_CASE("clp_columns-conditions-special_floats", "[clp_columns]") {
    constexpr double cNan{std::numeric_limits<double>::quiet_NaN()};
    std::vector<double> const
            values{cNan, -cNan, cInfinity, -cInfinity, 0.0, -0.0, 5e-324, -5e-324, 1.0, -1.0};
    TestArchive const archive{[&](clp_s::ArchiveWriter& writer) {
        for (size_t i{0}; i < values.size(); ++i) {
            append_event(
                    writer,
                    std::vector<Field>{
                            {.type = NodeType::Float, .key = "f", .value = values.at(i)},
                            {.type = NodeType::Integer, .key = "i", .value = int64_t{1} << i}
                    }
            );
        }
    }};
    for (std::string const operand : {"0", "-0.0", "1", "-1.0", "1.5", "1e308"}) {
        for (std::string const comparison : {": ", " > ", " >= ", " < ", " <= "}) {
            for (std::string const prefix : {"", "NOT "}) {
                // The sum of `i` tells which rows match. This also compares with Velox.
                auto query{create_query(archive.get_path(), "i", clp_velox::ColumnType::Int64)};
                query.kql = prefix + "f" + comparison + operand;
                auto const actual{clp_velox::tests::run(query)};
                query.filter_rows_in_clp_s = true;
                auto const expected{clp_velox::tests::run(query)};
                CAPTURE(query.kql, actual.message);
                REQUIRE((CLP_VELOX_OK == expected.status));
                CHECK((expected.values == actual.values));
            }
        }
    }
}

TEST_CASE("clp_columns-conditions-shared", "[clp_columns]") {
    std::vector<std::string> const events{
            R"({"x":1})",
            R"({"x":2,"y":1})",
            R"({"x":3,"z":1})",
            R"({"x":4,"y":1,"z":true})",
            R"({"y":5})",
            R"({"z":6})"
    };
    TestArchive const archive{events};
    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK
             == open(
                        reader,
                        {archive.get_path(),
                         "x > 1 OR y: *",
                         {{"x", CLP_COLUMNS_COLUMN_INT64}, {"y", CLP_COLUMNS_COLUMN_INT64}}}
             ).code)
    );
    // Tables with `x` but without `y`, and all tables with `y`. The table with only `z` is left
    // out.
    REQUIRE((2 == reader.get_layout().num_conditions));
    std::map<std::string, size_t> num_rows;
    while (true) {
        REQUIRE((CLP_COLUMNS_OK == reader.next(10).code));
        if (0 == reader.get_batch().num_rows) {
            break;
        }
        num_rows[describe(reader, reader.get_batch().condition)] += reader.get_batch().num_rows;
    }
    REQUIRE((std::map<std::string, size_t>{{"", 3}, {"c2>1 ", 2}} == num_rows));
    REQUIRE((5 == reader.get_stats().num_rows_scanned));
}

TEST_CASE("clp_columns-arrays-values", "[clp_columns]") {
    std::vector<std::string> events;
    for (int i{0}; i < 10; ++i) {
        events.emplace_back(fmt::format(R"({{"i":{},"f":{}.5,"b":{}}})", i, i, 0 == i % 3));
    }
    events.emplace_back(R"({"f":100.5})");
    for (std::optional<size_t> const min_table_size :
         {std::optional<size_t>{0}, std::optional<size_t>{std::numeric_limits<size_t>::max()}})
    {
        TestArchive const archive{events, {.column_stream_min_table_size = min_table_size}};
        Reader reader;
        REQUIRE(
                (CLP_COLUMNS_OK
                 == open(
                            reader,
                            {archive.get_path(),
                             "b: true OR i: 4 OR f > 100",
                             {{"i", CLP_COLUMNS_COLUMN_INT64},
                              {"missing", CLP_COLUMNS_COLUMN_FLOAT64},
                              {"f", CLP_COLUMNS_COLUMN_FLOAT64}}}
                 ).code)
        );
        std::vector<double> matches;
        size_t num_rows{0};
        size_t num_missing{0};
        while (true) {
            REQUIRE((CLP_COLUMNS_OK == reader.next(3).code));
            auto const num_batch_rows{reader.get_batch().num_rows};
            if (0 == num_batch_rows) {
                break;
            }
            REQUIRE((3 >= num_batch_rows));
            REQUIRE_FALSE(reader.has_column(1));
            for (size_t column_idx{0}; column_idx < reader.get_arrays().size(); ++column_idx) {
                auto const& array{reader.get_arrays().at(column_idx)};
                if (nullptr == array.release) {
                    continue;
                }
                REQUIRE((static_cast<int64_t>(num_batch_rows) == array.length));
                REQUIRE((0 == array.null_count));
                REQUIRE((0 == array.offset));
                REQUIRE((2 == array.n_buffers));
                REQUIRE((0 == array.n_children));
                REQUIRE((nullptr == array.buffers[0]));
                REQUIRE((nullptr == array.dictionary));
                auto const type{reader.get_layout().column_types[column_idx]};
                if (CLP_COLUMNS_COLUMN_BOOLEAN != type) {
                    REQUIRE((0 == reinterpret_cast<uintptr_t>(array.buffers[1]) % 8));
                }
            }
            for (size_t i{0}; i < num_batch_rows; ++i) {
                if (reader.matches(i)) {
                    matches.emplace_back(reader.get_values<double>(2)[i]);
                }
                if (false == reader.has_column(0)) {
                    ++num_missing;
                }
            }
            num_rows += num_batch_rows;
        }
        std::ranges::sort(matches);
        REQUIRE((std::vector{0.5, 3.5, 4.5, 6.5, 9.5, 100.5} == matches));
        REQUIRE((11 == num_rows));
        REQUIRE((1 == num_missing));
        // The end can be read again.
        REQUIRE((CLP_COLUMNS_OK == reader.next(3).code));
        REQUIRE((0 == reader.get_batch().num_rows));
    }
}

TEST_CASE("clp_columns-arrays-shared_buffer", "[clp_columns]") {
    TestArchive const archive{std::vector<std::string>{R"({"i":1})", R"({"i":2})"}};
    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK
             == open(
                        reader,
                        {archive.get_path(),
                         "i > 1",
                         {{"i", CLP_COLUMNS_COLUMN_INT64}, {"i", CLP_COLUMNS_COLUMN_INT64}}}
             ).code)
    );
    REQUIRE((3 == reader.get_layout().num_columns));
    REQUIRE((CLP_COLUMNS_OK == reader.next(std::numeric_limits<uint64_t>::max()).code));
    auto const* const data{reader.get_values<int64_t>(0).data()};
    REQUIRE((data == reader.get_values<int64_t>(1).data()));
    REQUIRE((data == reader.get_values<int64_t>(2).data()));
    REQUIRE((2 == reader.get_stats().num_values_viewed));

    // Each array counts as a view.
    for (size_t i{0}; i < 3; ++i) {
        std::vector<ArrowArray> arrays(3);
        REQUIRE((CLP_COLUMNS_IN_USE == reader.next_into(1, arrays).code));
        auto& array{reader.get_arrays().at(i)};
        array.release(&array);
    }
    REQUIRE((CLP_COLUMNS_OK == reader.next(1).code));
    REQUIRE((0 == reader.get_batch().num_rows));
}

TEST_CASE("clp_columns-arrays-in_use", "[clp_columns]") {
    std::vector<std::string> events;
    for (int i{0}; i < 6; ++i) {
        events.emplace_back(fmt::format(R"({{"i":{}}})", i));
    }
    for (int i{6}; i < 9; ++i) {
        events.emplace_back(fmt::format(R"({{"i":{},"other":1}})", i));
    }
    TestArchive const archive{events};
    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK
             == open(reader, {archive.get_path(), "*", {{"i", CLP_COLUMNS_COLUMN_INT64}}}).code)
    );

    std::vector<ArrowArray> first(1);
    std::vector<ArrowArray> second(1);
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(4, first).code));
    REQUIRE((4 == reader.get_batch().num_rows));
    // The next rows are in the same table.
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(4, second).code));
    REQUIRE((2 == reader.get_batch().num_rows));

    std::vector<ArrowArray> third(1);
    third.front().length = 42;
    for (auto* const arrays : {&first, &second}) {
        auto const status{reader.next_into(4, third)};
        REQUIRE((CLP_COLUMNS_IN_USE == status.code));
        REQUIRE_FALSE(status.message.empty());
        REQUIRE((42 == third.front().length));
        REQUIRE((2 == reader.get_batch().num_rows));
        auto const* const values{static_cast<int64_t const*>(arrays->front().buffers[1])};
        for (int64_t i{0}; i < arrays->front().length; ++i) {
            REQUIRE(((arrays == &first ? i : 4 + i) == values[i]));
        }
        std::jthread{[&] { release_all(*arrays); }}.join();
        REQUIRE((nullptr == arrays->front().release));
    }
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(4, third).code));
    REQUIRE((3 == reader.get_batch().num_rows));
    REQUIRE((6 == static_cast<int64_t const*>(third.front().buffers[1])[0]));

    // Also after the last table.
    REQUIRE((CLP_COLUMNS_IN_USE == reader.next_into(4, first).code));
    release_all(third);
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(4, first).code));
    REQUIRE((0 == reader.get_batch().num_rows));
}

TEST_CASE("clp_columns-arrays-copies", "[clp_columns]") {
    std::vector<std::string> events;
    for (int i{0}; i < 5; ++i) {
        events.emplace_back(fmt::format(R"({{"t":{},"d":1.{:020}1}})", 1'679'456'094'000 + i, i));
        events.emplace_back(
                fmt::format(R"({{"t":{},"d":1.{:020}1,"o":1}})", 1'679'456'095'000 + i, i)
        );
    }
    TestArchive const archive{events, {.timestamp_key = "t", .retain_float_format = true}};
    REQUIRE((std::vector{NodeType::DictionaryFloat} == archive.get_node_types("d")));
    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK
             == open(
                        reader,
                        {archive.get_path(),
                         "*",
                         {{"t", CLP_COLUMNS_COLUMN_TIMESTAMP}, {"d", CLP_COLUMNS_COLUMN_FLOAT64}}}
             ).code)
    );
    std::vector<ArrowArray> first(2);
    std::vector<ArrowArray> second(2);
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(10, first).code));
    REQUIRE((5 == reader.get_batch().num_rows));
    // Copies don't block the next table.
    REQUIRE((CLP_COLUMNS_OK == reader.next_into(10, second).code));
    REQUIRE((5 == reader.get_batch().num_rows));
    REQUIRE((0 == reader.get_stats().num_values_viewed));
    REQUIRE((20 == reader.get_stats().num_values_copied));
    reader.close();
    for (auto* const arrays : {&first, &second}) {
        auto const* const times{static_cast<int64_t const*>(arrays->at(0).buffers[1])};
        auto const* const floats{static_cast<double const*>(arrays->at(1).buffers[1])};
        for (int64_t i{0}; i < 5; ++i) {
            REQUIRE((i * 1'000'000 == times[i] % 1'000'000'000));
            REQUIRE((1.0 == std::round(floats[i])));
        }
        release_all(*arrays);
    }
}

TEST_CASE("clp_columns-arrays-outlive_reader", "[clp_columns]") {
    std::vector<std::string> events;
    for (int i{0}; i < 20'000; ++i) {
        events.emplace_back(fmt::format(R"({{"i":{}}})", i));
    }
    std::vector<ArrowArray> arrays(1);
    {
        TestArchive const archive{events};
        Reader reader;
        REQUIRE(
                (CLP_COLUMNS_OK
                 == open(reader, {archive.get_path(), "*", {{"i", CLP_COLUMNS_COLUMN_INT64}}}).code)
        );
        REQUIRE((CLP_COLUMNS_OK == reader.next_into(30'000, arrays).code));
        REQUIRE((20'000 == reader.get_batch().num_rows));
        REQUIRE((20'000 == reader.get_stats().num_values_viewed));
        reader.close();
    }
    std::vector<char> const other_memory(200'000, '\xff');
    // Arrow moves arrays by copying the structure and clearing the old one.
    auto moved_array{arrays.front()};
    arrays.front() = {};
    std::jthread{[&] {
        auto const* const values{static_cast<int64_t const*>(moved_array.buffers[1])};
        size_t num_wrong{0};
        for (int64_t i{0}; i < 20'000; ++i) {
            num_wrong += i == values[i] ? 0 : 1;
        }
        CHECK((0 == num_wrong));
        moved_array.release(&moved_array);
    }}.join();
    REQUIRE((nullptr == moved_array.release));
}

TEST_CASE("clp_columns-tables-counted", "[clp_columns]") {
    std::vector<std::string> const
            events{R"({"x":1})", R"({"x":2})", R"({"y":1})", R"({"y":"a","x":3})"};
    TestArchive const archive{events};
    Reader reader;
    REQUIRE((CLP_COLUMNS_OK == open(reader, {archive.get_path(), "*", {}}).code));
    REQUIRE((0 == reader.get_layout().num_columns));
    size_t num_rows{0};
    while (CLP_COLUMNS_OK == reader.next(1).code && 0 != reader.get_batch().num_rows) {
        num_rows += reader.get_batch().num_rows;
    }
    REQUIRE((4 == num_rows));
    auto stats{reader.get_stats()};
    REQUIRE((3 == stats.num_schemas_counted));
    REQUIRE((0 == stats.num_schemas_scanned));
    REQUIRE((4 == stats.num_batches));
    REQUIRE((0 == stats.num_table_bytes_read));

    Reader other_reader;
    REQUIRE((
            CLP_COLUMNS_OK
            == open(other_reader, {archive.get_path(), "*", {{"x", CLP_COLUMNS_COLUMN_INT64}}}).code
    ));
    while (CLP_COLUMNS_OK == other_reader.next(9).code && 0 != other_reader.get_batch().num_rows) {}
    stats = other_reader.get_stats();
    REQUIRE((1 == stats.num_schemas_counted));
    REQUIRE((2 == stats.num_schemas_scanned));
    REQUIRE((3 == stats.num_schemas_matched));
    REQUIRE((3 == stats.num_values_viewed));
    REQUIRE((0 < stats.open_nanos));
    REQUIRE((0 < stats.table_nanos));
    REQUIRE((0 < stats.column_nanos));
}

TEST_CASE("clp_columns-string_keys", "[clp_columns]") {
    using std::string_literals::operator""s;
    auto const single_file = GENERATE(true, false);
    // The JSON of a value, and the text of its key unless the value isn't a string.
    std::vector<std::pair<std::string, std::optional<std::string>>> const values{
            {R"("")", ""},
            {R"(" ")", " "},
            {R"("word")", "word"},
            {R"("123")", "123"},
            {R"("-0.50")", "-0.50"},
            {R"("no variables here")", "no variables here"},
            {R"("took 12 ms")", "took 12 ms"},
            {R"("took 13 ms")", "took 13 ms"},
            {R"("took 012 ms")", "took 012 ms"},
            {R"("took 1.50 ms by user7")", "took 1.50 ms by user7"},
            {R"("took 1.5 ms by user7")", "took 1.5 ms by user7"},
            {R"("a \\ b \\\\ c")", R"(a \ b \\ c)"},
            {R"("a\u0011 b\u0012 c\u0013 5")", "a\x11 b\x12 c\x13 5"},
            {R"("zero\u0000byte")", "zero\0byte"s},
            {R"("zero \u0000 byte")", "zero \0 byte"s},
            {R"("zero \u0000 byte 7")", "zero \0 byte 7"s},
            {R"("\u00e4\ud83d\ude00 \u20ac 3")", "\u00e4\U0001F600 \u20ac 3"},
            {"null", std::nullopt},
            {"12", std::nullopt},
            {"1.5", std::nullopt},
            {"true", std::nullopt},
            {R"({"k":"nested"})", std::nullopt},
            {R"(["array"])", std::nullopt},
            {"", std::nullopt}
    };
    std::vector<std::string> events;
    std::vector<std::optional<std::string>> expected;
    std::mt19937_64 random{7};
    for (size_t i{0}; i < 5000; ++i) {
        auto const& [json, text]{values[random() % values.size()]};
        auto const other{0 == random() % 2 ? R"(,"other":"x")" : ""};
        events.push_back(
                json.empty() ? fmt::format(R"({{"i":{}{}}})", i, other)
                             : fmt::format(R"({{"i":{},"k":{}{}}})", i, json, other)
        );
        expected.push_back(text);
    }
    TestArchive const archive{events, {.single_file = single_file}};

    for (auto const* kql : {"*", "k: *", "i >= 2500"}) {
        CAPTURE(kql);
        Reader reader;
        REQUIRE(
                (CLP_COLUMNS_OK
                 == open(reader,
                         {archive.get_path(),
                          kql,
                          {{"k", CLP_COLUMNS_COLUMN_STRING_KEY}, {"i", CLP_COLUMNS_COLUMN_INT64}}})
                            .code)
        );
        CHECK((CLP_COLUMNS_COLUMN_STRING_KEY == reader.get_layout().column_types[0]));
        std::map<int64_t, std::vector<int64_t>> id_to_rows;
        std::set<int64_t> rows_without_key;
        while (true) {
            REQUIRE((CLP_COLUMNS_OK == reader.next(100).code));
            if (0 == reader.get_batch().num_rows) {
                break;
            }
            for (size_t row{0}; row < reader.get_batch().num_rows; ++row) {
                auto const i{reader.get_values<int64_t>(1)[row]};
                if (reader.has_column(0)) {
                    id_to_rows[reader.get_values<int64_t>(0)[row]].push_back(i);
                } else {
                    rows_without_key.insert(i);
                }
            }
        }
        std::vector<int64_t> ids;
        for (auto const& [id, rows] : id_to_rows) {
            ids.push_back(id);
        }
        std::vector<std::string> texts;
        auto const status{reader.get_key_texts(ids, texts)};
        CAPTURE(status.message);
        REQUIRE((CLP_COLUMNS_OK == status.code));
        CHECK((17 == ids.size()));
        CHECK((ids.size() == std::set<std::string>(texts.begin(), texts.end()).size()));
        size_t num_wrong{0};
        for (size_t i{0}; i < ids.size(); ++i) {
            for (auto const row : id_to_rows[ids[i]]) {
                num_wrong += expected[row] == texts[i] ? 0 : 1;
            }
        }
        for (auto const row : rows_without_key) {
            num_wrong += expected[row].has_value() ? 1 : 0;
        }
        CHECK((0 == num_wrong));

        for (auto const id :
             {int64_t{1'000'000},
              (int64_t{1} << 62) | 1'000'000,
              std::numeric_limits<int64_t>::min() | 1'000'000,
              int64_t{-1}})
        {
            CAPTURE(id);
            CHECK((CLP_COLUMNS_ARCHIVE_READ == reader.get_key_texts({&id, 1}, texts).code));
        }
        CHECK((CLP_COLUMNS_OK == reader.get_key_texts({}, texts).code));
    }
}

TEST_CASE("clp_columns-errors-arguments", "[clp_columns][errors]") {
    TestArchive const archive{std::vector<std::string>{R"({"i":1})"}};
    REQUIRE((CLP_COLUMNS_OK == clp_columns_init(nullptr, nullptr)));
    clp_columns_reader* reader{nullptr};
    clp_columns_layout layout{};
    REQUIRE((CLP_COLUMNS_INVALID_ARGUMENT == clp_columns_open(nullptr, &reader, &layout, nullptr)));

    clp_columns_column const column{.path = to_c_string("i"), .type = 0, .reserved = 0};
    clp_columns_request request{};
    request.archive.location = to_c_string(archive.get_path());
    request.query = to_c_string("*");
    request.columns = &column;
    request.num_columns = 1;
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT == clp_columns_open(&request, nullptr, &layout, nullptr))
    );
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT == clp_columns_open(&request, &reader, nullptr, nullptr))
    );
    auto const fails = [&](auto const& change) {
        auto changed_request{request};
        change(changed_request);
        // NOLINTNEXTLINE(performance-no-int-to-ptr): the library must overwrite the pointer.
        reader = reinterpret_cast<clp_columns_reader*>(8);
        return CLP_COLUMNS_INVALID_ARGUMENT
                       == clp_columns_open(&changed_request, &reader, &layout, nullptr)
               && nullptr == reader;
    };
    REQUIRE(fails([](auto& r) { r.columns = nullptr; }));
    REQUIRE(fails([](auto& r) { r.reserved = 1; }));
    REQUIRE(fails([](auto& r) { r.flags = 8; }));
    clp_columns_column const boolean_column{
            .path = to_c_string("i"),
            .type = CLP_COLUMNS_COLUMN_BOOLEAN,
            .reserved = 0
    };
    REQUIRE(fails([&](auto& r) { r.columns = &boolean_column; }));

    REQUIRE((CLP_COLUMNS_OK == clp_columns_open(&request, &reader, &layout, nullptr)));
    REQUIRE((1 == layout.num_columns));
    clp_columns_batch batch{};
    ArrowArray array{};
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT
             == clp_columns_next_batch(nullptr, 1, &batch, &array, 1, nullptr))
    );
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT
             == clp_columns_next_batch(reader, 0, &batch, &array, 1, nullptr))
    );
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT
             == clp_columns_next_batch(reader, 1, nullptr, &array, 1, nullptr))
    );
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT
             == clp_columns_next_batch(reader, 1, &batch, nullptr, 1, nullptr))
    );
    REQUIRE(
            (CLP_COLUMNS_INVALID_ARGUMENT
             == clp_columns_next_batch(reader, 1, &batch, &array, 2, nullptr))
    );
    clp_columns_close(reader);
    clp_columns_close(nullptr);
    clp_columns_get_stats(nullptr, nullptr);

    // The message is cut at a character boundary.
    request.query = to_c_string("x: \xc3\xa4\xc3\xa4\xc3\xa4 (");
    std::array<char, 200> message{};
    clp_columns_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    REQUIRE((CLP_COLUMNS_INVALID_QUERY == clp_columns_open(&request, &reader, &layout, &error)));
    std::string const full_message{message.data(), error.size};
    auto const position{full_message.find('\xc3')};
    REQUIRE((std::string::npos != position));
    error.capacity = position + 1;
    REQUIRE((CLP_COLUMNS_INVALID_QUERY == clp_columns_open(&request, &reader, &layout, &error)));
    REQUIRE((position == error.size));
}

TEST_CASE("clp_columns-errors-second_table", "[clp_columns][errors]") {
    // The first table is intact, and the text of a number in the second one can't be converted.
    TestArchive const archive{[](clp_s::ArchiveWriter& writer) {
        for (int i{0}; i < 5; ++i) {
            append_event(
                    writer,
                    std::vector<Field>{{.type = NodeType::Float, .key = "x", .value = 1.5}}
            );
        }
        for (int i{0}; i < 4; ++i) {
            append_event(
                    writer,
                    std::vector<Field>{
                            {.type = NodeType::DictionaryFloat,
                             .key = "x",
                             .value = 3 == i ? "1.5x" : "2.5"}
                    }
            );
        }
    }};
    Reader reader;
    REQUIRE(
            (CLP_COLUMNS_OK
             == open(reader, {archive.get_path(), "*", {{"x", CLP_COLUMNS_COLUMN_FLOAT64}}}).code)
    );
    REQUIRE((CLP_COLUMNS_OK == reader.next(5).code));
    REQUIRE((5 == reader.get_batch().num_rows));
    REQUIRE((CLP_COLUMNS_OK == reader.next(2).code));
    REQUIRE((2 == reader.get_batch().num_rows));
    REQUIRE((2.5 == reader.get_values<double>(0)[1]));
    // The error stays, so that nobody can take a later call's result for the rest of the archive.
    for (int i{0}; i < 3; ++i) {
        auto const status{reader.next(2)};
        REQUIRE((CLP_COLUMNS_ARCHIVE_READ == status.code));
        REQUIRE(("a stored number couldn't be converted to a double" == status.message));
        REQUIRE_FALSE(reader.has_column(0));
    }
}

// Not a test of its own: `clp_columns-errors-flipped_bytes` runs it in new processes.
TEST_CASE("clp_columns-run_velox", "[.]") {
    auto const* const path{std::getenv(cDamagedArchiveEnvVar)};
    REQUIRE((nullptr != path));
    static_cast<void>(std::signal(SIGSEGV, SIG_DFL));
    static_cast<void>(std::signal(SIGABRT, SIG_DFL));
    alarm(cTimeoutSeconds);
    auto query{create_damage_query(path)};
    query.filter_rows_in_clp_s = true;
    _exit(clp_velox::tests::run(query).status);
}

TEST_CASE("clp_columns-errors-flipped_bytes", "[clp_columns][errors]") {
    constexpr size_t cNumCases{400};
    constexpr int cSame{0};
    constexpr int cSameError{1};
    constexpr int cDifferent{2};
    constexpr int cUndefined{3};

    std::vector<std::string> events;
    for (int64_t i{0}; i < 3000; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"x":{},"f":{}.25,"b":{},"{}":"v{}"}})",
                        i,
                        i % 50,
                        0 == i % 3,
                        0 == i % 2 ? "a" : "c",
                        i % 31
                )
        );
    }
    for (size_t const min_table_size : {size_t{0}, std::numeric_limits<size_t>::max()}) {
        TestArchive const archive{events, {.column_stream_min_table_size = min_table_size}};
        std::ifstream file{archive.get_path(), std::ios::binary};
        std::string const content{std::istreambuf_iterator<char>{file}, {}};
        TemporaryDirectory const directory;
        auto const path{(directory.get_path() / "archive").string()};
        auto const query{create_damage_query(path)};

        auto const run_in_child = [&](clp_velox::tests::Query const& child_query) {
            auto const pid{fork()};
            REQUIRE((0 <= pid));
            if (0 == pid) {
                static_cast<void>(std::signal(SIGSEGV, SIG_DFL));
                static_cast<void>(std::signal(SIGABRT, SIG_DFL));
                alarm(cTimeoutSeconds);
                auto const outcome{clp_velox::tests::run(child_query)};
                _exit(CLP_VELOX_OK == outcome.status ? cSame
                      : -1 == outcome.status         ? cDifferent
                                                     : cSameError);
            }
            int status{};
            REQUIRE((pid == waitpid(pid, &status, 0)));
            return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        };

        // Some damages make `clp-s` read past a buffer. The outcome then depends on where
        // `malloc` puts it, also if only Velox runs.
        auto const has_undefined_outcome = [&]() {
            constexpr int cNumRuns{16};
            std::set<int> outcomes;
            for (int i{0}; i < cNumRuns; ++i) {
                auto const pid{fork()};
                REQUIRE((0 <= pid));
                if (0 == pid) {
                    auto const tunables{fmt::format("glibc.malloc.tcache_count={}", i)};
                    setenv("GLIBC_TUNABLES", tunables.c_str(), 1);
                    setenv(cDamagedArchiveEnvVar, path.c_str(), 1);
                    execl("/proc/self/exe", "tests", cRunVeloxTestCase, nullptr);
                    _exit(cUndefined);
                }
                int status{};
                REQUIRE((pid == waitpid(pid, &status, 0)));
                outcomes.insert(WIFEXITED(status) ? WEXITSTATUS(status) : -1);
            }
            return 1 < outcomes.size();
        };

        // NOLINTNEXTLINE(cert-msc32-c,cert-msc51-cpp): the test must be reproducible.
        std::mt19937_64 generator{13};
        std::map<int, size_t> num_results;
        for (size_t i{0}; i < cNumCases; ++i) {
            auto const position{(content.size() * i + generator() % content.size()) / cNumCases};
            auto damaged_content{content};
            damaged_content.at(position) = static_cast<char>(
                    static_cast<uint8_t>(damaged_content.at(position)) ^ (1U << (generator() % 8))
            );
            {
                std::ofstream damaged_file{path, std::ios::binary | std::ios::trunc};
                damaged_file << damaged_content;
            }
            auto result{run_in_child(query)};
            if (cDifferent == result && has_undefined_outcome()) {
                result = cUndefined;
            }
            ++num_results[result];
            if (-1 == result) {
                auto velox_query{query};
                velox_query.filter_rows_in_clp_s = true;
                CAPTURE(position);
                CHECK((-1 == run_in_child(velox_query) || has_undefined_outcome()));
            }
        }
        WARN(num_results[cSame] << " same values, " << num_results[cSameError] << " same errors, "
                                << num_results[cDifferent] << " differ from Velox, "
                                << num_results[cUndefined] << " undefined also with Velox alone, "
                                << num_results[-1] << " crashes");
        CHECK((0 == num_results[cDifferent]));
        CHECK((0 < num_results[cSame]));
        CHECK((0 < num_results[cSameError]));
    }
}
}  // namespace clp_columns::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
