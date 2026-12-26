#include <sys/wait.h>
#include <unistd.h>

#include <array>
#include <csignal>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <fstream>
#include <functional>
#include <ios>
#include <iterator>
#include <limits>
#include <map>
#include <random>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <catch2/catch_message.hpp>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp_s/archive_constants.hpp>
#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/FileWriter.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_s/ZstdCompressor.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "test_utils.hpp"

using clp_s::NodeType;

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace clp_velox::tests {
namespace {
/**
 * A valid request, whose fields a test can change before it calls the library.
 */
struct RawRequest {
    std::array<clp_velox_column, 2> columns{};
    std::array<clp_velox_aggregate, 2> aggregates{};
    clp_velox_request request{};
    std::array<clp_velox_value, 2> values{};
    clp_velox_value* values_buffer{nullptr};
    uint64_t num_values{2};
    std::array<char, 1024> message{};
    clp_velox_error error{};
};

enum class ChildResult : uint8_t {
    CorrectValues = 0,
    WrongValues,
    Error,
    Crash
};

/**
 * Runs a query in a child process, so that a crash or a hang doesn't end the tests.
 *
 * @param query
 * @param expected
 * @return How the query ended.
 */
[[nodiscard]] auto run_in_child(Query const& query, std::vector<Value> const& expected)
        -> ChildResult;

[[nodiscard]] auto create_events() -> std::vector<std::string>;

/**
 * @param location
 * @param change Changes the request.
 * @return The status and the message of the call.
 */
[[nodiscard]] auto call(std::string const& location, std::function<void(RawRequest&)> const& change)
        -> Outcome;

/**
 * Replaces the schema tree of a directory archive by one whose first key claims to have 2^61 bytes.
 *
 * @param archive_path
 */
auto damage_schema_tree(std::filesystem::path const& archive_path) -> void;

[[nodiscard]] auto read_file(std::filesystem::path const& path) -> std::string;

auto write_file(std::filesystem::path const& path, std::string_view content) -> void;

auto run_in_child(Query const& query, std::vector<Value> const& expected) -> ChildResult {
    constexpr unsigned int cTimeoutSeconds{30};

    auto const pid{fork()};
    REQUIRE((0 <= pid));
    if (0 == pid) {
        // Catch2 would handle the signal and report a failure in the child.
        static_cast<void>(std::signal(SIGSEGV, SIG_DFL));
        alarm(cTimeoutSeconds);
        auto const outcome{run(query)};
        auto result{ChildResult::Error};
        if (CLP_VELOX_OK == outcome.status) {
            result = expected == outcome.values ? ChildResult::CorrectValues
                                                : ChildResult::WrongValues;
        }
        _exit(static_cast<int>(result));
    }
    int status{};
    REQUIRE((pid == waitpid(pid, &status, 0)));
    return WIFEXITED(status) ? static_cast<ChildResult>(WEXITSTATUS(status)) : ChildResult::Crash;
}

auto create_events() -> std::vector<std::string> {
    std::vector<std::string> events;
    for (int64_t i{0}; i < 5000; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"x":{},"s":"value {} of {}","{}":"v{}"}})",
                        i,
                        i % 97,
                        i % 13,
                        0 == i % 2 ? "a" : "b",
                        i % 31
                )
        );
    }
    return events;
}

auto call(std::string const& location, std::function<void(RawRequest&)> const& change) -> Outcome {
    initialize_library();
    RawRequest raw{
            .columns
            = {{{.path = to_c_string("x"), .type = CLP_VELOX_COLUMN_INT64, .reserved = 0},
                {.path = to_c_string("t"), .type = CLP_VELOX_COLUMN_TIMESTAMP, .reserved = 0}}},
            .aggregates
            = {{{.function = CLP_VELOX_FUNCTION_SUM, .column = 0},
                {.function = CLP_VELOX_FUNCTION_MAX, .column = 1}}}
    };
    raw.request.archive.source = CLP_VELOX_SOURCE_FILESYSTEM;
    raw.request.archive.location = to_c_string(location);
    raw.request.archive.archive_id = to_c_string("test");
    raw.request.query = to_c_string("*");
    raw.request.columns = raw.columns.data();
    raw.request.num_columns = raw.columns.size();
    raw.request.aggregates = raw.aggregates.data();
    raw.request.num_aggregates = raw.aggregates.size();
    raw.values_buffer = raw.values.data();
    raw.error = {.message = raw.message.data(), .capacity = raw.message.size(), .size = 0};
    change(raw);
    auto const status{clp_velox_aggregate_archive(
            &raw.request,
            raw.values_buffer,
            raw.num_values,
            nullptr,
            &raw.error
    )};
    REQUIRE(((CLP_VELOX_OK != status && nullptr != raw.error.message) == (0 < raw.error.size)));
    Outcome outcome;
    outcome.status = status;
    outcome.message.assign(raw.message.data(), raw.error.size);
    return outcome;
}

auto damage_schema_tree(std::filesystem::path const& archive_path) -> void {
    clp_s::FileWriter writer;
    writer.open(
            archive_path.string() + std::data(clp_s::constants::cArchiveSchemaTreeFile),
            clp_s::FileWriter::OpenMode::CreateForWriting
    );
    clp_s::ZstdCompressor compressor;
    compressor.open(writer);
    compressor.write_numeric_value(uint64_t{1});
    compressor.write_numeric_value(clp_s::constants::cRootNodeId);
    compressor.write_numeric_value(uint64_t{1} << 61U);
    compressor.close();
    writer.close();
}

auto read_file(std::filesystem::path const& path) -> std::string {
    std::ifstream file{path, std::ios::binary};
    return {std::istreambuf_iterator<char>{file}, std::istreambuf_iterator<char>{}};
}

auto write_file(std::filesystem::path const& path, std::string_view content) -> void {
    std::ofstream file{path, std::ios::binary | std::ios::trunc};
    file.write(content.data(), static_cast<std::streamsize>(content.size()));
    REQUIRE(file.good());
}
}  // namespace

TEST_CASE("clp_velox-errors-invalid_arguments", "[clp_velox][errors]") {
    TestArchive const archive{create_events()};
    auto const& location{archive.get_path()};
    REQUIRE((CLP_VELOX_OK == call(location, [](RawRequest&) {}).status));

    using Change = std::pair<std::string_view, std::function<void(RawRequest&)>>;
    std::string const zero_byte_location{location + '\0' + "suffix"};
    std::vector<Change> const changes{
            {"location without data", [](auto& r) { r.request.archive.location.data = nullptr; }},
            {"empty location", [](auto& r) { r.request.archive.location.size = 0; }},
            {"zero byte in the location",
             [&](auto& r) { r.request.archive.location = to_c_string(zero_byte_location); }},
            {"invalid UTF-8", [](auto& r) { r.request.query = to_c_string("s: \"\xff\""); }},
            {"query without data", [](auto& r) { r.request.query = {nullptr, 1}; }},
            {"archive ID without data",
             [](auto& r) { r.request.archive.archive_id = {nullptr, 1}; }},
            {"unknown source", [](auto& r) { r.request.archive.source = 1; }},
            {"reserved field of the archive", [](auto& r) { r.request.archive.reserved = 1; }},
            {"unknown flag", [](auto& r) { r.request.flags = 16; }},
            {"begin without its flag", [](auto& r) { r.request.begin_millisecs = 1; }},
            {"end without its flag", [](auto& r) { r.request.end_millisecs = 1; }},
            {"begin after end",
             [](auto& r) {
                 r.request.flags = CLP_VELOX_HAS_BEGIN | CLP_VELOX_HAS_END;
                 r.request.begin_millisecs = 2;
                 r.request.end_millisecs = 1;
             }},
            {"begin out of range",
             [](auto& r) {
                 r.request.flags = CLP_VELOX_HAS_BEGIN;
                 r.request.begin_millisecs = std::numeric_limits<int64_t>::min() / 1'000'000 - 1;
             }},
            {"end out of range",
             [](auto& r) {
                 r.request.flags = CLP_VELOX_HAS_END;
                 r.request.end_millisecs = std::numeric_limits<int64_t>::max() / 1'000'000 + 1;
             }},
            {"too many rows per batch", [](auto& r) { r.request.batch_rows = 1'048'577; }},
            {"columns without data", [](auto& r) { r.request.columns = nullptr; }},
            {"aggregates without data", [](auto& r) { r.request.aggregates = nullptr; }},
            {"no aggregates",
             [](auto& r) {
                 r.request.num_aggregates = 0;
                 r.num_values = 0;
             }},
            {"unknown column type", [](auto& r) { r.columns[0].type = 3; }},
            {"negative column type", [](auto& r) { r.columns[0].type = -1; }},
            {"reserved field of a column", [](auto& r) { r.columns[1].reserved = 1; }},
            {"path without data", [](auto& r) { r.columns[0].path.data = nullptr; }},
            {"empty path", [](auto& r) { r.columns[0].path.size = 0; }},
            {"wildcard path", [](auto& r) { r.columns[0].path = to_c_string("*"); }},
            {"nested wildcard path", [](auto& r) { r.columns[0].path = to_c_string("a.*.b"); }},
            {"path with a namespace", [](auto& r) { r.columns[0].path = to_c_string("@x"); }},
            {"path with an empty key", [](auto& r) { r.columns[0].path = to_c_string("a..b"); }},
            {"path with an incomplete escape sequence",
             [](auto& r) { r.columns[0].path = to_c_string("a\\"); }},
            {"unknown function", [](auto& r) { r.aggregates[0].function = 4; }},
            {"negative function", [](auto& r) { r.aggregates[0].function = -1; }},
            {"column index out of range", [](auto& r) { r.aggregates[0].column = 2; }},
            {"negative column index", [](auto& r) { r.aggregates[0].column = -2; }},
            {"sum of all rows", [](auto& r) { r.aggregates[0].column = CLP_VELOX_ALL_ROWS; }},
            {"sum of a timestamp", [](auto& r) { r.aggregates[0].column = 1; }},
            {"fewer values than aggregates", [](auto& r) { r.num_values = 1; }},
            {"error without a buffer", [](auto& r) { r.error.message = nullptr; }}
    };
    for (auto const& [name, change] : changes) {
        CAPTURE(name);
        REQUIRE((CLP_VELOX_INVALID_ARGUMENT == call(location, change).status));
    }

    auto const outcome{call(location, [](auto& r) { r.values_buffer = nullptr; })};
    REQUIRE((CLP_VELOX_INVALID_ARGUMENT == outcome.status));
    REQUIRE(("there is no buffer for the values" == outcome.message));

    clp_velox_value value{};
    REQUIRE(
            (CLP_VELOX_INVALID_ARGUMENT
             == clp_velox_aggregate_archive(nullptr, &value, 1, nullptr, nullptr))
    );
}

TEST_CASE("clp_velox-errors-invalid_queries", "[clp_velox][errors]") {
    TestArchive const archive{create_events()};
    for (auto const& [kql, expected_start] :
         std::vector<std::pair<std::string, std::string>>{
                 {"x: (", "the query isn't a valid KQL expression: "},
                 {"x >", "the query isn't a valid KQL expression: "},
                 {"AND", "the query isn't a valid KQL expression: "},
                 {"shape(x): \"a\"", "invalid query or damaged archive: "},
                 {"s < \"c\"", "the query compares a column with a value in a way that"},
                 {"NOT s < \"c\"", "the query compares a column with a value in a way that"},
                 {"x: 1 AND s < \"c\"", "the query compares a column with a value in a way that"},
                 {"x < 1e400", "the query compares a column with a value in a way that"},
                 {"x < true", "the query compares a column with a value in a way that"}
         })
    {
        CAPTURE(kql);
        auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
        query.kql = kql;
        auto const outcome{run(query)};
        CAPTURE(outcome.message);
        CHECK((CLP_VELOX_INVALID_QUERY == outcome.status));
        CHECK(outcome.message.starts_with(expected_start));
    }
}

TEST_CASE("clp_velox-errors-clpp_archive", "[clp_velox][errors]") {
    TestArchive const archive{create_events(), {.use_clpp_flavour = true}};
    auto const outcome{run(create_query(archive.get_path(), "x", ColumnType::Int64))};
    REQUIRE((CLP_VELOX_UNSUPPORTED == outcome.status));
}

TEST_CASE("clp_velox-errors-missing_archive", "[clp_velox][errors]") {
    TemporaryDirectory const directory;
    auto const path{directory.get_path() / "archive"};
    auto const query{create_query(path.string(), "x", ColumnType::Int64)};
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_ARCHIVE_READ == outcome.status));
    CAPTURE(outcome.message);
    REQUIRE((std::string::npos != outcome.message.find(" src/clp_s/ArchiveReader.cpp:")));

    std::filesystem::create_directory(path);
    REQUIRE((CLP_VELOX_ARCHIVE_READ == run(query).status));
    std::filesystem::remove(path);

    write_file(path, "");
    REQUIRE((CLP_VELOX_ARCHIVE_READ == run(query).status));

    write_file(path, "This isn't an archive, but it is longer than the header of an archive.");
    REQUIRE((CLP_VELOX_ARCHIVE_READ == run(query).status));
}

TEST_CASE("clp_velox-errors-truncated_archive", "[clp_velox][errors]") {
    TestArchive const archive{create_events()};
    auto const content{read_file(archive.get_path())};
    TemporaryDirectory const directory;
    auto const path{directory.get_path() / "archive"};
    auto const query{create_query(path.string(), "x", ColumnType::Int64)};

    write_file(path, content);
    auto const intact_outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == intact_outcome.status));

    std::vector<size_t> sizes{content.size() - 1, content.size() - 100};
    for (size_t i{1}; i < 10; ++i) {
        sizes.emplace_back(content.size() * i / 10);
    }
    for (auto const size : sizes) {
        CAPTURE(size, content.size());
        write_file(path, std::string_view{content}.substr(0, size));
        auto const outcome{run(query)};
        if (get_default_column_stream_min_table_size().has_value()
            && CLP_VELOX_OK == outcome.status)
        {
            // The missing bytes can belong to columns that the query doesn't need.
            REQUIRE((intact_outcome.values == outcome.values));
            continue;
        }
        REQUIRE((CLP_VELOX_ARCHIVE_READ == outcome.status));
        REQUIRE_FALSE(outcome.message.empty());
    }
}

TEST_CASE("clp_velox-errors-damaged_dictionaries", "[clp_velox][errors]") {
    std::vector<std::string> events;
    for (int64_t i{0}; i < 1000; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"x":{},"y":{}.5,"d":1.{:020}1,"s":"id{} of {}","v":"v{}","a":["w{}",{}]}})",
                        i,
                        i % 7,
                        i,
                        i % 97,
                        i % 13,
                        i % 31,
                        i % 5,
                        i
                )
        );
    }
    auto const single_file{GENERATE(false, true)};
    auto const min_table_size{GENERATE(size_t{0}, std::numeric_limits<size_t>::max())};
    CAPTURE(single_file, min_table_size);
    TestArchive::Options options{
            .retain_float_format = true,
            .single_file = false,
            .column_stream_min_table_size = min_table_size
    };
    TestArchive const directory_archive{events, options};
    options.single_file = single_file;
    TestArchive const archive{events, options};
    REQUIRE((std::vector{NodeType::DictionaryFloat} == archive.get_node_types("d")));

    std::vector<std::pair<std::string, Outcome>> expected;
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    for (auto const filter_rows_in_clp_s : {false, true}) {
        query.filter_rows_in_clp_s = filter_rows_in_clp_s;
        for (auto const* const kql : {"*", "x > 10", "y > 3.0 AND x < 500", "NOT x: 7"}) {
            query.kql = kql;
            expected.emplace_back(kql, run(query));
            REQUIRE((CLP_VELOX_OK == expected.back().second.status));
            REQUIRE((0 < expected.back().second.stats.num_rows_matched));
        }
    }
    query.filter_rows_in_clp_s = true;
    std::vector<std::string> const string_queries{"v: v1", "s: \"id1*\"", "a: w1"};
    for (auto const& kql : string_queries) {
        query.kql = kql;
        REQUIRE((CLP_VELOX_OK == run(query).status));
    }
    auto float_query{create_query(archive.get_path(), "d", ColumnType::Float64)};
    REQUIRE((CLP_VELOX_OK == run(float_query).status));

    for (auto const* const section :
         {clp_s::constants::cArchiveVarDictFile,
          clp_s::constants::cArchiveLogDictFile,
          clp_s::constants::cArchiveArrayDictFile})
    {
        auto const dictionary{read_file(directory_archive.get_path() + section)};
        auto const path{single_file ? archive.get_path() : archive.get_path() + section};
        auto content{read_file(path)};
        auto const begin_pos{content.find(dictionary)};
        REQUIRE((std::string::npos != begin_pos));
        // The number of entries stays as it is.
        std::string const damage(dictionary.size() - sizeof(uint64_t), '\xff');
        content.replace(begin_pos + sizeof(uint64_t), damage.size(), damage);
        write_file(path, content);
    }

    for (size_t i{0}; i < expected.size(); ++i) {
        query.filter_rows_in_clp_s = i >= expected.size() / 2;
        query.kql = expected.at(i).first;
        CAPTURE(query.kql, query.filter_rows_in_clp_s);
        auto const outcome{run(query)};
        CAPTURE(outcome.message);
        REQUIRE((CLP_VELOX_OK == outcome.status));
        REQUIRE((expected.at(i).second.values == outcome.values));
    }
    query.filter_rows_in_clp_s = true;
    for (auto const& kql : string_queries) {
        CAPTURE(kql);
        query.kql = kql;
        REQUIRE((CLP_VELOX_ARCHIVE_READ == run(query).status));
    }
    REQUIRE((CLP_VELOX_ARCHIVE_READ == run(float_query).status));
}

TEST_CASE("clp_velox-errors-damaged_length", "[clp_velox][errors]") {
    TestArchive const archive{create_events(), {.single_file = false}};
    auto const query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    REQUIRE((CLP_VELOX_OK == run(query).status));

    damage_schema_tree(archive.get_path());
    auto const outcome{run(query)};
    REQUIRE((CLP_VELOX_OUT_OF_MEMORY == outcome.status));
    REQUIRE(("out of memory while reading the archive, which may be damaged" == outcome.message));
}

TEST_CASE("clp_velox-errors-flipped_bytes", "[clp_velox][errors]") {
    constexpr size_t cNumCases{300};
    TestArchive const archive{[](clp_s::ArchiveWriter& writer) {
        for (int64_t i{0}; i < 5000; ++i) {
            append_event(
                    writer,
                    std::vector<Field>{
                            {.type = NodeType::Integer, .key = "x", .value = i},
                            {.type = NodeType::ClpString,
                             .key = "s",
                             .value = fmt::format("value {} of {}", i % 97, i % 13)},
                            {.type = NodeType::VarString,
                             .key = 0 == i % 2 ? "a" : "b",
                             .value = fmt::format("v{}", i % 31)}
                    }
            );
        }
    }};
    auto const content{read_file(archive.get_path())};
    TemporaryDirectory const directory;
    auto const path{directory.get_path() / "archive"};
    auto query{create_query(path.string(), "x", ColumnType::Int64)};
    query.kql = "s: \"value 1*\" OR a: v2";
    query.filter_rows_in_clp_s = true;
    write_file(path, content);
    auto const intact_outcome{run(query)};
    REQUIRE((CLP_VELOX_OK == intact_outcome.status));
    REQUIRE((0 < intact_outcome.stats.num_rows_matched));

    // NOLINTNEXTLINE(cert-msc32-c,cert-msc51-cpp): the test must be reproducible.
    std::mt19937_64 generator{11};
    std::map<ChildResult, size_t> num_results;
    for (size_t i{0}; i < cNumCases; ++i) {
        // Spread the positions over the whole file, so that they cover each of its sections.
        auto const position{(content.size() * i + generator() % content.size()) / cNumCases};
        auto damaged_content{content};
        damaged_content.at(position) = static_cast<char>(
                static_cast<uint8_t>(damaged_content.at(position)) ^ (1U << (generator() % 8))
        );
        write_file(path, damaged_content);
        ++num_results[run_in_child(query, intact_outcome.values)];
    }
    // `clp_s` reads out of bounds for some damaged archives, for which `clp-s` crashes too.
    CHECK_NOFAIL((0 == num_results[ChildResult::Crash]));
    // The archive format has no checksums, so some of the results are wrong.
    WARN(num_results[ChildResult::Error]
         << " errors, " << num_results[ChildResult::Crash] << " crashes, "
         << num_results[ChildResult::CorrectValues] << " correct results and "
         << num_results[ChildResult::WrongValues] << " wrong results");
    REQUIRE((0 < num_results[ChildResult::Error]));
}
}  // namespace clp_velox::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
