#include <algorithm>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <random>
#include <string>
#include <variant>
#include <vector>

#include <catch2/catch_test_macros.hpp>
#include <fmt/format.h>

#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "oracle.hpp"
#include "test_utils.hpp"

using clp_s::NodeType;

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace clp_velox::tests {
namespace {
constexpr double cInfinity{std::numeric_limits<double>::infinity()};
constexpr double cNan{std::numeric_limits<double>::quiet_NaN()};

[[nodiscard]] auto create_float_events(std::vector<std::string> const& numbers)
        -> std::vector<std::string>;

/**
 * @param values
 * @return The outcome of COUNT(*), COUNT(x), SUM(x), MIN(x) and MAX(x) over an archive that stores
 * the values without going through JSON.
 */
[[nodiscard]] auto aggregate_stored_floats(std::vector<double> const& values) -> Outcome;

auto create_float_events(std::vector<std::string> const& numbers) -> std::vector<std::string> {
    std::vector<std::string> events;
    events.reserve(numbers.size());
    for (auto const& number : numbers) {
        events.emplace_back(fmt::format(R"({{"x":{}}})", number));
    }
    return events;
}

auto aggregate_stored_floats(std::vector<double> const& values) -> Outcome {
    TestArchive const archive{[&](clp_s::ArchiveWriter& writer) {
        for (auto const value : values) {
            append_event(
                    writer,
                    std::vector<Field>{{.type = NodeType::Float, .key = "x", .value = value}}
            );
        }
    }};
    return run(create_query(archive.get_path(), "x", ColumnType::Float64));
}
}  // namespace

TEST_CASE("clp_velox-floats-order_of_sum", "[clp_velox][floats]") {
    TestArchive const cancels_last{create_float_events({"1e16", "1.0", "-1e16"})};
    auto outcome{run(create_query(cancels_last.get_path(), "x", ColumnType::Float64))};
    REQUIRE((std::vector<Value>{int64_t{3}, int64_t{3}, 0.0, -1e16, 1e16} == outcome.values));
    REQUIRE(is_accurate_sum(0.0, std::vector{1e16, 1.0, -1e16}));

    TestArchive const cancels_first{create_float_events({"1e16", "-1e16", "1.0"})};
    outcome = run(create_query(cancels_first.get_path(), "x", ColumnType::Float64));
    REQUIRE((std::vector<Value>{int64_t{3}, int64_t{3}, 1.0, -1e16, 1e16} == outcome.values));
}

TEST_CASE("clp_velox-floats-random", "[clp_velox][floats]") {
    constexpr size_t cNumEvents{100'000};
    // NOLINTNEXTLINE(cert-msc32-c,cert-msc51-cpp): the test must be reproducible.
    std::mt19937_64 generator{7};
    std::uniform_real_distribution<double> mantissa_distribution{-1.0, 1.0};
    std::uniform_int_distribution<int> exponent_distribution{-200, 200};
    std::vector<std::string> events;
    std::vector<double> values;
    for (size_t i{0}; i < cNumEvents; ++i) {
        auto const value{
                std::ldexp(mantissa_distribution(generator), exponent_distribution(generator))
        };
        values.emplace_back(value);
        events.emplace_back(
                fmt::format(R"({{"x":{:.17e},"schema_{}":true}})", value, generator() % 7)
        );
    }
    TestArchive const archive{events};
    auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Float64))};
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((7 == outcome.stats.num_schemas_scanned));
    REQUIRE((Value{static_cast<int64_t>(cNumEvents)} == outcome.values.at(1)));
    REQUIRE(is_accurate_sum(std::get<double>(outcome.values.at(2)), values));
    REQUIRE((Value{std::ranges::min(values)} == outcome.values.at(3)));
    REQUIRE((Value{std::ranges::max(values)} == outcome.values.at(4)));
}

TEST_CASE("clp_velox-floats-special_values", "[clp_velox][floats]") {
    auto outcome{aggregate_stored_floats({1e308, 1e308})};
    REQUIRE(
            (std::vector<Value>{int64_t{2}, int64_t{2}, cInfinity, 1e308, 1e308} == outcome.values)
    );

    outcome = aggregate_stored_floats({1.5, cNan, -cInfinity, cInfinity, -0.0});
    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((Value{int64_t{5}} == outcome.values.at(1)));
    REQUIRE(std::isnan(std::get<double>(outcome.values.at(2))));
    REQUIRE((Value{-cInfinity} == outcome.values.at(3)));
    REQUIRE(std::isnan(std::get<double>(outcome.values.at(4))));

    outcome = aggregate_stored_floats({cNan, 2.0, 1.0});
    REQUIRE((Value{1.0} == outcome.values.at(3)));
    REQUIRE(std::isnan(std::get<double>(outcome.values.at(4))));

    outcome = aggregate_stored_floats({cNan, cNan});
    REQUIRE((Value{int64_t{2}} == outcome.values.at(1)));
    REQUIRE(std::isnan(std::get<double>(outcome.values.at(3))));
    REQUIRE(std::isnan(std::get<double>(outcome.values.at(4))));

    outcome = aggregate_stored_floats({cInfinity, 1.0});
    REQUIRE((
            std::vector<Value>{int64_t{2}, int64_t{2}, cInfinity, 1.0, cInfinity} == outcome.values
    ));

    outcome = aggregate_stored_floats({-0.0});
    REQUIRE((0.0 == std::get<double>(outcome.values.at(3))));
    REQUIRE(std::signbit(std::get<double>(outcome.values.at(3))));
}

TEST_CASE("clp_velox-floats-encodings", "[clp_velox][floats]") {
    std::vector<Value> const expected{int64_t{3}, int64_t{3}, 1497.75, -2.5, 1500.0};
    auto const events{create_float_events({"1.50e3", "-2.5", "0.25"})};

    TestArchive const float_archive{events};
    REQUIRE((std::vector{NodeType::Float} == float_archive.get_node_types("x")));
    REQUIRE((
            expected == run(create_query(float_archive.get_path(), "x", ColumnType::Float64)).values
    ));

    TestArchive const formatted_archive{events, {.retain_float_format = true}};
    REQUIRE((std::vector{NodeType::FormattedFloat} == formatted_archive.get_node_types("x")));
    REQUIRE(
            (expected
             == run(create_query(formatted_archive.get_path(), "x", ColumnType::Float64)).values)
    );

    TestArchive const dictionary_archive{
            create_float_events(
                    {"1500.0000000000000000000000",
                     "-2.50000000000000000000000000",
                     "0.2500000000000000000000000001"}
            ),
            {.retain_float_format = true}
    };
    REQUIRE((std::vector{NodeType::DictionaryFloat} == dictionary_archive.get_node_types("x")));
    REQUIRE(
            (expected
             == run(create_query(dictionary_archive.get_path(), "x", ColumnType::Float64)).values)
    );
}

TEST_CASE("clp_velox-floats-subnormal", "[clp_velox][floats][errors]") {
    TestArchive const archive{
            create_float_events({"1.0000000000000000000000e-320"}),
            {.retain_float_format = true}
    };
    REQUIRE((std::vector{NodeType::DictionaryFloat} == archive.get_node_types("x")));
    auto query{create_query(archive.get_path(), "x", ColumnType::Float64)};
    REQUIRE((
            std::vector<Value>{int64_t{1}, int64_t{1}, 1e-320, 1e-320, 1e-320} == run(query).values
    ));

    // `clp-s` can't convert the number for the filter.
    query.kql = "x > 0.5";
    REQUIRE((std::vector<Value>{int64_t{0}, int64_t{0}, {}, {}, {}} == run(query).values));
    query.filter_rows_in_clp_s = true;
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_ARCHIVE_READ == outcome.status));
    REQUIRE((std::string::npos != outcome.message.find("converted to a double")));
}

TEST_CASE("clp_velox-floats-mixed_with_integers", "[clp_velox][floats][integers]") {
    std::vector<std::string> const events{
            R"({"x":5})",
            R"({"x":5.5})",
            R"({"x":7,"y":1})",
            R"({"x":-1.25,"y":1})",
            R"({"x":5.0})",
            R"({"y":1})"
    };
    for (auto const retain_float_format : {false, true}) {
        TestArchive const archive{events, {.retain_float_format = retain_float_format}};
        REQUIRE(
                (std::vector<Value>{int64_t{6}, int64_t{2}, int64_t{12}, int64_t{5}, int64_t{7}}
                 == run(create_query(archive.get_path(), "x", ColumnType::Int64)).values)
        );
        REQUIRE(
                (std::vector<Value>{int64_t{6}, int64_t{3}, 9.25, -1.25, 5.5}
                 == run(create_query(archive.get_path(), "x", ColumnType::Float64)).values)
        );
    }
}
}  // namespace clp_velox::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
