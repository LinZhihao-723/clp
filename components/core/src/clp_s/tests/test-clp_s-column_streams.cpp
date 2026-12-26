#include <cstddef>
#include <cstdint>
#include <exception>
#include <filesystem>
#include <fstream>
#include <functional>
#include <iterator>
#include <limits>
#include <memory>
#include <optional>
#include <random>
#include <set>
#include <sstream>
#include <string>
#include <string_view>
#include <tuple>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp/ErrorCode.hpp>
#include <clp/FileReader.hpp>
#include <clp/ReaderInterface.hpp>
#include <clp_s/archive_constants.hpp>
#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ColumnReader.hpp>
#include <clp_s/Defs.hpp>
#include <clp_s/ErrorCode.hpp>
#include <clp_s/FileWriter.hpp>
#include <clp_s/InputConfig.hpp>
#include <clp_s/JsonConstructor.hpp>
#include <clp_s/SchemaReader.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_s/search/ast/EmptyExpr.hpp>
#include <clp_s/search/ast/Expression.hpp>
#include <clp_s/search/ast/SearchUtils.hpp>
#include <clp_s/search/EvaluateRangeIndexFilters.hpp>
#include <clp_s/search/EvaluateTimestampIndex.hpp>
#include <clp_s/search/kql/kql.hpp>
#include <clp_s/search/Output.hpp>
#include <clp_s/search/OutputHandler.hpp>
#include <clp_s/search/SchemaMatch.hpp>
#include <clp_s/SingleFileArchiveDefs.hpp>
#include <clp_s/TraceableException.hpp>
#include <clp_s/Utils.hpp>
#include <clp_s/ZstdCompressor.hpp>
#include <clp_s/ZstdDecompressor.hpp>

#include "clp_s_test_utils.hpp"
#include "TestOutputCleaner.hpp"

namespace {
constexpr std::string_view cTestDirectory{"test-clp-s-column-streams"};
constexpr size_t cNumEvents{1200};

/**
 * The contents of an archive's table metadata.
 */
struct TableMetadata {
    struct Stream {
        uint64_t file_offset{};
        uint64_t uncompressed_size{};
    };

    struct SplitTable {
        int32_t schema_id{};
        uint64_t num_messages{};
        uint64_t first_stream_id{};
        uint64_t num_columns{};
    };

    struct SharedTable {
        uint64_t stream_id{};
        uint64_t stream_offset{};
        int32_t schema_id{};
        uint64_t num_messages{};
    };

    static auto read(std::string const& archive_path) -> TableMetadata;

    auto write(std::string const& archive_path) const -> void;

    [[nodiscard]] auto get_shared_table_sizes() const -> std::vector<uint64_t>;

    std::vector<Stream> streams;
    std::vector<SplitTable> split_tables;
    std::vector<SharedTable> shared_tables;
};

/**
 * Collects what an output handler receives.
 */
class CollectingOutputHandler : public clp_s::search::OutputHandler {
public:
    using Result = std::tuple<std::string, clp_s::epochtime_t, int64_t>;

    CollectingOutputHandler(
            std::vector<Result>& results,
            bool should_output_metadata,
            bool should_marshal_records
    )
            : OutputHandler{should_output_metadata, should_marshal_records},
              m_results{&results} {}

    auto write(
            std::string_view message,
            clp_s::epochtime_t timestamp,
            [[maybe_unused]] std::string_view archive_id,
            int64_t log_event_idx
    ) -> clp_s::ErrorCode override {
        m_results->emplace_back(message, timestamp, log_event_idx);
        return clp_s::ErrorCodeSuccess;
    }

    auto write(std::string_view message) -> clp_s::ErrorCode override {
        m_results->emplace_back(message, 0, 0);
        return clp_s::ErrorCodeSuccess;
    }

private:
    std::vector<Result>* m_results;
};

/**
 * Captures the column readers of a table.
 */
class ColumnCapture : public clp_s::FilterClass {
public:
    auto init(
            clp_s::SchemaReader* /*reader*/,
            std::vector<clp_s::BaseColumnReader*> const& column_readers
    ) -> void override {
        m_columns = column_readers;
    }

    auto init(
            clp_s::SchemaReader* /*reader*/,
            std::unordered_map<int32_t, clp_s::BaseColumnReader*> const& column_map
    ) -> void override {
        m_column_map = column_map;
    }

    auto filter(uint64_t /*cur_message*/) -> bool override { return false; }

    std::vector<clp_s::BaseColumnReader*> m_columns;
    std::unordered_map<int32_t, clp_s::BaseColumnReader*> m_column_map;
};

/**
 * Reads a file that can't be sought backwards, like a network stream.
 */
class ForwardOnlyReader : public clp::ReaderInterface {
public:
    explicit ForwardOnlyReader(std::string const& path) : m_reader{path} {}

    auto try_read(char* buf, size_t num_bytes_to_read, size_t& num_bytes_read)
            -> clp::ErrorCode override {
        return m_reader.try_read(buf, num_bytes_to_read, num_bytes_read);
    }

    auto try_seek_from_begin(size_t pos) -> clp::ErrorCode override {
        if (pos < m_reader.get_pos()) {
            return clp::ErrorCode_Unsupported;
        }
        return m_reader.try_seek_from_begin(pos);
    }

    auto try_get_pos(size_t& pos) -> clp::ErrorCode override { return m_reader.try_get_pos(pos); }

private:
    clp::FileReader m_reader;
};

struct Options {
    bool single_file{false};
    bool structurize_arrays{false};
    bool retain_float_format{true};
    std::string timestamp_key{"ts"};
    bool record_log_order{true};
};

auto create_event(size_t i) -> std::string;

auto compress(
        std::string const& name,
        std::vector<std::string> const& events,
        Options const& options,
        std::optional<size_t> column_stream_min_table_size
) -> std::string;

auto open_reader(std::string const& archive_path) -> std::shared_ptr<clp_s::ArchiveReader>;

auto read_file(std::filesystem::path const& path) -> std::string;

auto decompress(std::string const& archive_path, bool ordered) -> std::string;

auto search(
        std::string const& archive_path,
        std::string const& query,
        bool should_output_metadata,
        bool should_marshal_records
) -> std::vector<CollectingOutputHandler::Result>;

auto search(
        std::shared_ptr<clp_s::ArchiveReader> const& reader,
        std::string const& query,
        bool should_output_metadata,
        bool should_marshal_records
) -> std::vector<CollectingOutputHandler::Result>;

auto read_all_columns(std::string const& archive_path) -> void;

auto check_equal(std::string const& expected_path, std::string const& actual_path) -> void;

auto TableMetadata::read(std::string const& archive_path) -> TableMetadata {
    clp_s::ZstdDecompressor decompressor;
    REQUIRE(clp_s::ErrorCodeSuccess
            == decompressor.open(
                    archive_path + std::string{clp_s::constants::cArchiveTableMetadataFile}
            ));
    auto const read_value = [&](auto& value) {
        REQUIRE(clp_s::ErrorCodeSuccess == decompressor.try_read_numeric_value(value));
    };
    TableMetadata metadata;
    uint64_t num_entries{};
    read_value(num_entries);
    for (uint64_t i{0}; i < num_entries; ++i) {
        auto& stream{metadata.streams.emplace_back()};
        read_value(stream.file_offset);
        read_value(stream.uncompressed_size);
    }
    read_value(num_entries);
    for (uint64_t i{0}; i < num_entries; ++i) {
        auto& table{metadata.split_tables.emplace_back()};
        read_value(table.schema_id);
        read_value(table.num_messages);
        read_value(table.first_stream_id);
        read_value(table.num_columns);
    }
    read_value(num_entries);
    for (uint64_t i{0}; i < num_entries; ++i) {
        auto& table{metadata.shared_tables.emplace_back()};
        read_value(table.stream_id);
        read_value(table.stream_offset);
        read_value(table.schema_id);
        read_value(table.num_messages);
    }
    decompressor.close();
    return metadata;
}

auto TableMetadata::write(std::string const& archive_path) const -> void {
    clp_s::FileWriter writer;
    writer.open(
            archive_path + std::string{clp_s::constants::cArchiveTableMetadataFile},
            clp_s::FileWriter::OpenMode::CreateForWriting
    );
    clp_s::ZstdCompressor compressor;
    compressor.open(writer);
    compressor.write_numeric_value(static_cast<uint64_t>(streams.size()));
    for (auto const& stream : streams) {
        compressor.write_numeric_value(stream.file_offset);
        compressor.write_numeric_value(stream.uncompressed_size);
    }
    compressor.write_numeric_value(static_cast<uint64_t>(split_tables.size()));
    for (auto const& table : split_tables) {
        compressor.write_numeric_value(table.schema_id);
        compressor.write_numeric_value(table.num_messages);
        compressor.write_numeric_value(table.first_stream_id);
        compressor.write_numeric_value(table.num_columns);
    }
    compressor.write_numeric_value(static_cast<uint64_t>(shared_tables.size()));
    for (auto const& table : shared_tables) {
        compressor.write_numeric_value(table.stream_id);
        compressor.write_numeric_value(table.stream_offset);
        compressor.write_numeric_value(table.schema_id);
        compressor.write_numeric_value(table.num_messages);
    }
    compressor.close();
    writer.close();
}

auto TableMetadata::get_shared_table_sizes() const -> std::vector<uint64_t> {
    std::vector<uint64_t> sizes;
    for (size_t i{0}; i < shared_tables.size(); ++i) {
        auto const& table{shared_tables.at(i)};
        auto const is_last{
                shared_tables.size() == i + 1
                || shared_tables.at(i + 1).stream_id != table.stream_id
        };
        auto const end{
                is_last ? streams.at(table.stream_id).uncompressed_size
                        : shared_tables.at(i + 1).stream_offset
        };
        sizes.emplace_back(end - table.stream_offset);
    }
    return sizes;
}

auto create_event(size_t i) -> std::string {
    auto event{fmt::format(
            R"({{"ts":"2023-03-22T12:34:{:02}.{:03}Z","i":{},"neg":{})",
            (i / 1000) % 60,
            i % 1000,
            (i * 37) % 501,
            -static_cast<int64_t>(i % 11)
    )};
    switch (i % 8) {
        case 0:
            event += fmt::format(R"(,"f":{}.5,"g":{}.250,"e":{}e-7)", i % 7, i % 9, 1 + i % 5);
            event += fmt::format(
                    R"(,"b":{},"s":"user {} logged in from {}")",
                    0 == i % 3,
                    i,
                    i % 5
            );
            break;
        case 1:
            event += fmt::format(
                    R"(,"v":"w{}","arr":[{},"x{}",{{"y":{}}},[1,2]])",
                    i % 17,
                    i % 6,
                    i % 4,
                    i % 3
            );
            break;
        case 2:
            event += fmt::format(
                    R"(,"n":null,"o":{{"p":{},"q":{{"r":"deep {}"}},"z":{{}}}})",
                    i % 13,
                    i % 19
            );
            break;
        case 3:
            event += fmt::format(R"(,"m":{})", i % 10);
            break;
        case 4:
            event += fmt::format(R"(,"m":{}.75,"b":true)", i % 10);
            break;
        case 5:
            event += fmt::format(
                    R"(,"m":"text {}","objs":[{{"k":{}}},{{"k":{}}}])",
                    i % 10,
                    i % 4,
                    i % 7
            );
            break;
        case 6:
            event += fmt::format(
                    R"(,"m":{},"empty":{{}},"none":[],"m2":"")",
                    0 == i % 4 ? "null" : "false"
            );
            break;
        default:
            if (0 == i % 5) {
                event += fmt::format(R"(,"rare{}":{})", i % 100, i);
            }
            break;
    }
    return event + "}";
}

auto compress(
        std::string const& name,
        std::vector<std::string> const& events,
        Options const& options,
        std::optional<size_t> column_stream_min_table_size
) -> std::string {
    auto const directory{std::filesystem::path{cTestDirectory} / name};
    std::filesystem::remove_all(directory);
    std::filesystem::create_directories(directory);
    auto const events_path{directory / "events.jsonl"};
    std::ofstream events_file{events_path};
    for (auto const& event : events) {
        events_file << event << '\n';
    }
    events_file.close();
    static_cast<void>(compress_archive(
            events_path.string(),
            (directory / "archives").string(),
            options.timestamp_key,
            options.retain_float_format,
            options.single_file,
            options.structurize_arrays,
            std::nullopt,
            std::nullopt,
            // The default may be another format.
            column_stream_min_table_size.value_or(std::numeric_limits<size_t>::max()),
            options.record_log_order
    ));
    std::filesystem::path archive_path;
    for (auto const& entry : std::filesystem::directory_iterator{directory / "archives"}) {
        REQUIRE(archive_path.empty());
        archive_path = entry.path();
    }
    // Both archives of a comparison need the same ID.
    auto const renamed_path{archive_path.parent_path() / "archive"};
    std::filesystem::rename(archive_path, renamed_path);
    return renamed_path.string();
}

auto open_reader(std::string const& archive_path) -> std::shared_ptr<clp_s::ArchiveReader> {
    return std::make_shared<clp_s::ArchiveReader>(
            clp_s::Path{.source = clp_s::InputSource::Filesystem, .path = archive_path},
            clp_s::ArchiveReader::Options{}
    );
}

auto read_file(std::filesystem::path const& path) -> std::string {
    std::ifstream file{path, std::ios::binary};
    REQUIRE(file.is_open());
    return {std::istreambuf_iterator<char>{file}, std::istreambuf_iterator<char>{}};
}

auto decompress(std::string const& archive_path, bool ordered) -> std::string {
    auto const output_directory{std::filesystem::path{cTestDirectory} / "output"};
    std::filesystem::remove_all(output_directory);
    std::filesystem::create_directories(output_directory);
    clp_s::JsonConstructorOption option{};
    option.archive_path
            = clp_s::Path{.source = clp_s::InputSource::Filesystem, .path = archive_path};
    option.output_dir = output_directory.string();
    option.ordered = ordered;
    {
        clp_s::JsonConstructor constructor{option};
        constructor.store();
    }
    std::string content;
    for (auto const& entry : std::filesystem::directory_iterator{output_directory}) {
        REQUIRE(content.empty());
        content = read_file(entry.path());
    }
    return content;
}

auto search(
        std::string const& archive_path,
        std::string const& query,
        bool should_output_metadata,
        bool should_marshal_records
) -> std::vector<CollectingOutputHandler::Result> {
    return search(
            open_reader(archive_path),
            query,
            should_output_metadata,
            should_marshal_records
    );
}

auto search(
        std::shared_ptr<clp_s::ArchiveReader> const& reader,
        std::string const& query,
        bool should_output_metadata,
        bool should_marshal_records
) -> std::vector<CollectingOutputHandler::Result> {
    using clp_s::search::ast::EmptyExpr;

    std::vector<CollectingOutputHandler::Result> results;
    std::istringstream stream{query};
    auto expr{clp_s::search::kql::parse_kql_expression(stream)};
    REQUIRE(nullptr != expr);
    expr = clp_s::search::ast::preprocess_query(expr);
    REQUIRE(nullptr == std::dynamic_pointer_cast<EmptyExpr>(expr));
    clp_s::search::EvaluateRangeIndexFilters range_index_filters{reader->get_range_index(), true};
    expr = range_index_filters.run(expr);
    if (nullptr != std::dynamic_pointer_cast<EmptyExpr>(expr)) {
        return results;
    }
    clp_s::search::EvaluateTimestampIndex timestamp_index{reader->get_timestamp_dictionary()};
    if (clp_s::EvaluatedValue::False == timestamp_index.run(expr)) {
        return results;
    }
    auto const match{std::make_shared<clp_s::search::SchemaMatch>(reader, true)};
    expr = match->run(expr);
    if (nullptr != std::dynamic_pointer_cast<EmptyExpr>(expr)) {
        return results;
    }
    clp_s::search::Output output{
            match,
            expr,
            reader,
            std::make_unique<CollectingOutputHandler>(
                    results,
                    should_output_metadata,
                    should_marshal_records
            ),
            false
    };
    auto const is_successful{output.filter()};
    REQUIRE(is_successful);
    return results;
}

auto read_all_columns(std::string const& archive_path) -> void {
    auto const reader{open_reader(archive_path)};
    reader->read_dictionaries_and_metadata();
    reader->open_packed_streams();
    std::string message;
    for (auto const schema_id : reader->get_schema_ids()) {
        auto& schema_reader{reader->read_schema_table(schema_id, true, true)};
        while (schema_reader.get_next_message(message)) {}
    }
}

auto check_equal(std::string const& expected_path, std::string const& actual_path) -> void {
    auto const expected_text{decompress(expected_path, false)};
    REQUIRE(false == expected_text.empty());
    REQUIRE((expected_text == decompress(actual_path, false)));
    REQUIRE((decompress(expected_path, true) == decompress(actual_path, true)));

    size_t num_with_results{0};
    std::vector<std::string> const queries{
            "*",
            "i > 100",
            "neg <= -5 AND i < 250",
            "f >= 1.5",
            "g: 2.25",
            "e < 0.0000003",
            "b: true",
            "NOT b: true",
            "s: \"user 1*\"",
            "s: \"*from 3\"",
            "v: w1*",
            "v: w1 OR neg: 0",
            "ts > timestamp(\"2023-03-22T12:34:00.900Z\")",
            "arr: 3",
            "arr.y: 2",
            "objs.k: 3",
            "n: null",
            "n: *",
            "o.p > 6",
            "o.q.r: \"deep 1\"",
            "o.*: 4",
            "m: 3",
            "m > 4",
            "m: \"text 5\"",
            "m: false",
            "NOT m: *",
            "empty: *",
            "*: 5",
            "*: *7",
            "*: w16",
            "NOT *: true",
            "rare15: *",
            "missing: 1",
            "i: 37 OR s: \"user 8 logged in from 3\" OR f: 0.5"
    };
    for (auto const& query : queries) {
        CAPTURE(query);
        for (auto const& [should_output_metadata, should_marshal_records] :
             std::vector<std::pair<bool, bool>>{
                     {true, true},
                     {false, true},
                     {true, false},
                     {false, false}
             })
        {
            CAPTURE(should_output_metadata, should_marshal_records);
            auto const expected{
                    search(expected_path, query, should_output_metadata, should_marshal_records)
            };
            auto const actual{
                    search(actual_path, query, should_output_metadata, should_marshal_records)
            };
            REQUIRE((expected == actual));
            num_with_results += expected.empty() ? 0 : 1;
        }
    }
    REQUIRE((num_with_results > 3 * queries.size()));
}

auto create_events(size_t num_events) -> std::vector<std::string> {
    std::vector<std::string> events;
    events.reserve(num_events);
    for (size_t i{0}; i < num_events; ++i) {
        events.emplace_back(create_event(i));
    }
    events.emplace_back("{}");
    return events;
}
}  // namespace

TEST_CASE("clp-s-column-streams-same-results", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const structurize_arrays{GENERATE(false, true)};
    auto const retain_float_format{GENERATE(false, true)};
    auto const events{create_events(cNumEvents)};
    Options options{
            .single_file = false,
            .structurize_arrays = structurize_arrays,
            .retain_float_format = retain_float_format
    };

    auto const old_path{compress("old", events, options, std::nullopt)};
    REQUIRE(clp_s::cArchiveVersion == open_reader(old_path)->get_header().version);
    auto const old_metadata{TableMetadata::read(old_path)};
    auto const table_sizes{old_metadata.get_shared_table_sizes()};
    REQUIRE(old_metadata.split_tables.empty());
    REQUIRE((10 < table_sizes.size()));

    std::set<size_t> min_table_sizes{0, 1, table_sizes.front() + 1};
    for (auto const table_idx : {size_t{0}, size_t{4}, table_sizes.size() - 1}) {
        auto const size{table_sizes.at(table_idx)};
        min_table_sizes.insert({size - 1, size, size + 1});
    }
    for (auto const min_table_size : min_table_sizes) {
        size_t num_split_tables{0};
        for (auto const size : table_sizes) {
            num_split_tables += size >= min_table_size ? 1 : 0;
        }
        for (bool const single_file : {false, true}) {
            CAPTURE(min_table_size, single_file);
            options.single_file = single_file;
            auto const new_path{compress("new", events, options, min_table_size)};
            auto const version{open_reader(new_path)->get_header().version};
            REQUIRE((0 == num_split_tables ? clp_s::cArchiveVersion : clp_s::cColumnStreamsFormat)
                    == version);
            if (false == single_file) {
                auto const metadata{TableMetadata::read(new_path)};
                REQUIRE(num_split_tables == metadata.split_tables.size());
                REQUIRE(table_sizes.size() - num_split_tables == metadata.shared_tables.size());
            }
            check_equal(old_path, new_path);
        }
    }
}

TEST_CASE("clp-s-column-streams-tables-without-columns", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const single_file{GENERATE(false, true)};
    auto const min_table_size{
            GENERATE(std::optional<size_t>{}, std::optional<size_t>{0}, std::optional<size_t>{100})
    };
    std::vector<std::string> events{"{}", R"({"o":{}})", "{}", R"({"n":null})"};
    CAPTURE(single_file, min_table_size.has_value());
    for (auto const has_columns : {false, true}) {
        CAPTURE(has_columns);
        if (has_columns) {
            for (int i{0}; i < 100; ++i) {
                events.emplace_back(fmt::format(R"({{"a":{},"s":"w{}"}})", i, i));
            }
            events.emplace_back(R"({"b":1})");
        }
        auto const path{compress(
                "archive",
                events,
                {.single_file = single_file, .record_log_order = false},
                min_table_size
        )};
        std::multiset<std::string> actual;
        std::istringstream text{decompress(path, false)};
        for (std::string line; std::getline(text, line);) {
            actual.emplace(line);
        }
        REQUIRE((std::multiset<std::string>{events.begin(), events.end()} == actual));
        if (has_columns) {
            REQUIRE((99 == search(path, "a > 0", false, false).size()));
        }
    }
}

TEST_CASE("clp-s-column-streams-unused-option", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const events{create_events(cNumEvents)};
    auto const old_path{compress("old", events, {}, std::nullopt)};
    auto const new_path{compress("new", events, {}, size_t{1} << 40U)};
    for (auto const& entry : std::filesystem::directory_iterator{old_path}) {
        if (clp_s::constants::cArchiveHeaderFile == "/" + entry.path().filename().string()) {
            continue;
        }
        CAPTURE(entry.path());
        REQUIRE(
                (read_file(entry.path())
                 == read_file(std::filesystem::path{new_path} / entry.path().filename()))
        );
    }
}

TEST_CASE("clp-s-column-streams-needed-columns", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    std::vector<std::string> events;
    for (int i{0}; i < 1000; ++i) {
        events.emplace_back(
                fmt::format(
                        R"({{"ts":{},"a":{},"b":{},"s":"w{}"}})",
                        1'679'000'000'000 + i,
                        i,
                        2 * i,
                        i % 7
                )
        );
    }
    auto const min_table_size{GENERATE(std::optional<size_t>{}, std::optional<size_t>{0})};
    auto const path{compress("archive", events, {}, min_table_size)};

    auto const reader{open_reader(path)};
    reader->read_dictionaries_and_metadata();
    reader->open_packed_streams();
    REQUIRE(1 == reader->get_schema_ids().size());
    auto const schema_id{reader->get_schema_ids().front()};
    std::unordered_map<std::string, int32_t> node_ids;
    for (auto const& node : reader->get_schema_tree()->get_nodes()) {
        node_ids.emplace(node.get_key_name(), node.get_id());
    }
    auto const a_id{node_ids.at("a")};
    std::unordered_set<int32_t> const needed_node_ids{a_id};
    auto const should_extract_timestamp{GENERATE(false, true)};
    auto& schema_reader{
            reader->read_schema_table(schema_id, should_extract_timestamp, false, &needed_node_ids)
    };

    ColumnCapture capture;
    schema_reader.initialize_filter(capture);
    schema_reader.initialize_filter_with_column_map(capture);
    REQUIRE(5 == capture.m_columns.size());
    auto const is_split{min_table_size.has_value()};
    size_t num_loaded{0};
    for (auto* const column : capture.m_columns) {
        auto const id{column->get_id()};
        CAPTURE(id);
        auto const is_loaded{
                false == is_split || a_id == id
                || (should_extract_timestamp && node_ids.at("b") != id && node_ids.at("s") != id)
        };
        num_loaded += is_loaded ? 1 : 0;
        REQUIRE(is_loaded == capture.m_column_map.contains(id));
        if (is_loaded) {
            REQUIRE_NOTHROW(column->extract_value(0));
            continue;
        }
        std::string buffer;
        REQUIRE_THROWS_AS(column->extract_value(0), clp_s::TraceableException);
        REQUIRE_THROWS_AS(
                column->extract_string_value_into_buffer(0, buffer),
                clp_s::TraceableException
        );
        REQUIRE_THROWS_AS(
                column->extract_escaped_string_value_into_buffer(0, buffer),
                clp_s::TraceableException
        );
    }
    REQUIRE((999 == std::get<int64_t>(capture.m_column_map.at(a_id)->extract_value(999))));

    size_t num_decompressed_bytes{0};
    for (auto const& stream : TableMetadata::read(path).streams) {
        num_decompressed_bytes += stream.uncompressed_size;
    }
    if (is_split) {
        REQUIRE((should_extract_timestamp ? 3 : 1) == num_loaded);
        // The timestamp has 16 bytes per row and every other column 8.
        num_decompressed_bytes = should_extract_timestamp ? 32'000 : 8000;
    }
    REQUIRE(num_decompressed_bytes == reader->get_num_decompressed_table_bytes());
    REQUIRE((0 < reader->get_num_compressed_table_bytes_read()));
    REQUIRE((
            reader->get_num_compressed_table_bytes_read()
            <= std::filesystem::file_size(path + std::string{clp_s::constants::cArchiveTablesFile})
    ));

    if (is_split && false == should_extract_timestamp) {
        REQUIRE_THROWS_AS(schema_reader.get_next_log_event_idx(), clp_s::TraceableException);
    } else {
        REQUIRE(0 == schema_reader.get_next_log_event_idx());
    }
    if (should_extract_timestamp) {
        REQUIRE(1'679'000'000'000 == schema_reader.get_next_timestamp());
    }
}

TEST_CASE("clp-s-lazy-dictionaries-searches", "[clp-s][column_streams][lazy_dictionaries]") {
    using ReadDictionaries = clp_s::ArchiveReader::ReadDictionaries;

    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const min_table_size{GENERATE(std::optional<size_t>{}, std::optional<size_t>{0})};
    auto const single_file{GENERATE(false, true)};
    CAPTURE(min_table_size.has_value(), single_file);
    auto const path{
            compress("archive", create_events(cNumEvents), {.single_file = single_file}, min_table_size)
    };

    std::vector<std::tuple<std::string, bool, ReadDictionaries>> const cases{
            {"*", false, {}},
            {"i > 100", false, {}},
            {"f >= 1.5 OR neg: 0", false, {}},
            {"NOT b: true", false, {}},
            {"n: null", false, {}},
            {"ts > timestamp(\"2023-03-22T12:34:00.900Z\")", false, {}},
            {"v: w1", false, {.var_dict = true}},
            {"s: \"user 1*\"", false, {.var_dict = true, .log_type_dict = true}},
            {"arr: 3", false, {.var_dict = true, .array_dict = true}},
            // The only string of these events is `deep <integer>`.
            {"n: null", true, {.log_type_dict = true}},
            {"v: w1", true, {.var_dict = true, .array_dict = true}},
            {"i > 100", true, {.var_dict = true, .log_type_dict = true, .array_dict = true}}
    };
    for (auto const& [query, should_marshal_records, expected] : cases) {
        for (auto const should_output_metadata : {false, true}) {
            CAPTURE(query, should_marshal_records, should_output_metadata);
            auto const reader{open_reader(path)};
            REQUIRE_FALSE(
                    search(reader, query, should_output_metadata, should_marshal_records).empty()
            );
            auto const actual{reader->get_read_dictionaries()};
            CAPTURE(actual.var_dict, actual.log_type_dict, actual.array_dict);
            REQUIRE((expected == actual));
        }
    }
}

TEST_CASE("clp-s-lazy-dictionaries-sources", "[clp-s][column_streams][lazy_dictionaries]") {
    using ReadDictionaries = clp_s::ArchiveReader::ReadDictionaries;

    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const min_table_size{GENERATE(std::optional<size_t>{}, std::optional<size_t>{0})};
    auto const events{create_events(cNumEvents)};
    auto const directory_path{compress("directory", events, {}, min_table_size)};
    auto const file_path{compress("file", events, {.single_file = true}, min_table_size)};

    auto const read_messages{[](clp_s::ArchiveReader& reader,
                                bool should_load_all_tables_first,
                                bool should_read_dictionaries_first) -> std::string {
        if (should_read_dictionaries_first) {
            reader.read_dictionaries_and_metadata();
        } else {
            REQUIRE_FALSE(reader.read_metadata().has_error());
        }
        reader.open_packed_streams();
        std::string text;
        std::string message;
        if (should_load_all_tables_first) {
            auto const tables{reader.read_all_tables()};
            REQUIRE((should_read_dictionaries_first
                     || ReadDictionaries{} == reader.get_read_dictionaries()));
            for (auto const& table : tables) {
                while (table->get_next_message(message)) {
                    text += message;
                }
            }
            return text;
        }
        for (auto const schema_id : reader.get_schema_ids()) {
            auto& table{reader.read_schema_table(schema_id, false, true)};
            while (table.get_next_message(message)) {
                text += message;
            }
        }
        return text;
    }};

    auto const expected{read_messages(*open_reader(directory_path), false, true)};
    REQUIRE((expected.size() > 100 * cNumEvents / 2));
    for (auto const should_load_all_tables_first : {false, true}) {
        CAPTURE(should_load_all_tables_first);
        for (auto const& path : {directory_path, file_path}) {
            CAPTURE(path);
            REQUIRE((expected
                     == read_messages(*open_reader(path), should_load_all_tables_first, false)));
        }
        clp_s::ArchiveReader forward_only_reader{
                std::make_shared<ForwardOnlyReader>(file_path),
                "archive",
                clp_s::ArchiveReader::Options{}
        };
        REQUIRE((expected
                 == read_messages(forward_only_reader, should_load_all_tables_first, false)));
    }
}

TEST_CASE("clp-s-lazy-dictionaries-damaged", "[clp-s][column_streams][lazy_dictionaries]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const min_table_size{GENERATE(std::optional<size_t>{}, std::optional<size_t>{0})};
    auto const single_file{GENERATE(false, true)};
    auto const [section, query, key]{GENERATE(
            std::tuple{clp_s::constants::cArchiveVarDictFile, "v: w1", "v"},
            std::tuple{clp_s::constants::cArchiveLogDictFile, "s: \"user 1*\"", "s"},
            std::tuple{clp_s::constants::cArchiveArrayDictFile, "arr: 3", "arr"}
    )};
    CAPTURE(min_table_size.has_value(), single_file, query);

    auto const events{create_events(cNumEvents)};
    auto const directory_path{compress("directory", events, {}, min_table_size)};
    auto const dictionary_path{directory_path + std::string{section}};
    auto const dictionary{read_file(dictionary_path)};
    auto const path{
            single_file ? compress("file", events, {.single_file = true}, min_table_size)
                        : directory_path
    };
    auto const num_results{search(path, "i > 100", true, false).size()};
    REQUIRE((0 < num_results));

    // The number of entries stays as it is.
    std::string const damage(dictionary.size() - sizeof(uint64_t), '\xff');
    auto const damaged_path{single_file ? path : dictionary_path};
    auto content{read_file(damaged_path)};
    auto const begin_pos{content.find(dictionary)};
    REQUIRE((std::string::npos != begin_pos));
    content.replace(begin_pos + sizeof(uint64_t), damage.size(), damage);
    std::ofstream{damaged_path, std::ios::binary | std::ios::trunc} << content;

    REQUIRE((num_results == search(path, "i > 100", true, false).size()));
    REQUIRE_THROWS_AS(search(path, query, true, false), clp_s::TraceableException);
    REQUIRE_THROWS_AS(search(path, "i > 100", true, true), clp_s::TraceableException);

    auto const reader{open_reader(path)};
    REQUIRE_FALSE(reader->read_metadata().has_error());
    reader->open_packed_streams();
    size_t num_columns{0};
    for (auto const schema_id : reader->get_schema_ids()) {
        ColumnCapture capture;
        reader->read_schema_table(schema_id, false, false).initialize_filter(capture);
        for (auto* const column : capture.m_columns) {
            if (key != reader->get_schema_tree()->get_node(column->get_id()).get_key_name()) {
                continue;
            }
            ++num_columns;
            std::string buffer;
            for (size_t i{0}; i < 3; ++i) {
                REQUIRE_THROWS_AS(column->extract_value(0), clp_s::TraceableException);
                REQUIRE_THROWS_AS(
                        column->extract_escaped_string_value_into_buffer(0, buffer),
                        clp_s::TraceableException
                );
                REQUIRE(buffer.empty());
            }
        }
    }
    REQUIRE((0 < num_columns));
}

TEST_CASE("clp-s-column-streams-damaged-metadata", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    constexpr auto cMax{std::numeric_limits<uint64_t>::max()};
    auto const events{create_events(cNumEvents)};
    auto const old_path{compress("old", events, {}, std::nullopt)};
    auto const table_sizes{TableMetadata::read(old_path).get_shared_table_sizes()};
    auto const path{compress("archive", events, {}, table_sizes.at(4))};
    auto const intact{TableMetadata::read(path)};
    REQUIRE((1 < intact.split_tables.size()));
    REQUIRE((1 < intact.shared_tables.size()));
    intact.write(path);
    REQUIRE_NOTHROW(read_all_columns(path));

    std::vector<std::pair<std::string, std::function<void(TableMetadata&)>>> const damages{
            {"first stream isn't 0", [](auto& m) { m.split_tables[0].first_stream_id = 1; }},
            {"gap", [](auto& m) { ++m.split_tables[1].first_stream_id; }},
            {"overlap", [](auto& m) { --m.split_tables[1].first_stream_id; }},
            {"huge first stream", [](auto& m) { m.split_tables[1].first_stream_id = cMax; }},
            {"no columns", [](auto& m) { m.split_tables[0].num_columns = 0; }},
            {"too many columns", [](auto& m) { m.split_tables.back().num_columns = cMax; }},
            {"one more column", [](auto& m) { ++m.split_tables.back().num_columns; }},
            {"one column less", [](auto& m) { --m.split_tables.back().num_columns; }},
            {"other schema",
             [](auto& m) { std::swap(m.split_tables[0].schema_id, m.split_tables[1].schema_id); }},
            {"unknown schema", [](auto& m) { m.split_tables[0].schema_id = 1'000'000; }},
            {"schema twice",
             [](auto& m) { m.split_tables[1].schema_id = m.split_tables[0].schema_id; }},
            {"schema is also shared",
             [](auto& m) { m.shared_tables[0].schema_id = m.split_tables[0].schema_id; }},
            {"schema is also the last shared one",
             [](auto& m) { m.shared_tables.back().schema_id = m.split_tables[0].schema_id; }},
            {"shared table in a column's stream",
             [](auto& m) {
                 m.shared_tables[0].stream_id = 0;
                 m.shared_tables[0].stream_offset = 0;
             }},
            {"more messages", [](auto& m) { ++m.split_tables[0].num_messages; }},
            {"fewer messages", [](auto& m) { --m.split_tables[0].num_messages; }},
            {"huge number of messages", [](auto& m) { m.split_tables[0].num_messages = cMax; }},
            {"no messages", [](auto& m) { m.split_tables[0].num_messages = 0; }},
            {"longer column", [](auto& m) { ++m.streams[1].uncompressed_size; }},
            {"shorter column", [](auto& m) { --m.streams[1].uncompressed_size; }},
            {"empty column", [](auto& m) { m.streams[1].uncompressed_size = 0; }},
            {"huge column", [](auto& m) { m.streams[1].uncompressed_size = cMax; }},
            {"columns whose sizes overflow",
             [](auto& m) {
                 m.streams[0].uncompressed_size = cMax / 2;
                 m.streams[1].uncompressed_size = cMax / 2;
                 m.streams[2].uncompressed_size = cMax / 2;
             }},
            {"column behind the end", [](auto& m) { m.streams[1].file_offset = 1ULL << 40U; }},
            {"column with a wrong start", [](auto& m) { m.streams[1].file_offset += 3; }},
            {"fewer streams", [](auto& m) { m.streams.resize(2); }},
            {"no streams", [](auto& m) { m.streams.clear(); }},
            {"stream without a table", [](auto& m) { m.shared_tables.clear(); }},
            {"no tables", [](auto& m) {
                 m.split_tables.clear();
                 m.shared_tables.clear();
             }}
    };
    for (auto const& [name, damage] : damages) {
        CAPTURE(name);
        auto metadata{intact};
        damage(metadata);
        metadata.write(path);
        REQUIRE_THROWS(read_all_columns(path));
    }

    // Some of these changes, such as in the order of two columns, can't be detected.
    std::mt19937_64 generator{7};
    size_t num_errors{0};
    constexpr size_t cNumRandomDamages{2000};
    for (size_t i{0}; i < cNumRandomDamages; ++i) {
        auto metadata{intact};
        auto const pick = [&](size_t size) { return static_cast<size_t>(generator() % size); };
        std::vector<uint64_t*> fields;
        auto& stream{metadata.streams.at(pick(metadata.streams.size()))};
        auto& split_table{metadata.split_tables.at(pick(metadata.split_tables.size()))};
        auto& shared_table{metadata.shared_tables.at(pick(metadata.shared_tables.size()))};
        for (auto* const field :
             {&stream.file_offset,
              &stream.uncompressed_size,
              &split_table.num_messages,
              &split_table.first_stream_id,
              &split_table.num_columns,
              &shared_table.stream_id,
              &shared_table.stream_offset,
              &shared_table.num_messages})
        {
            fields.emplace_back(field);
        }
        auto& field{*fields.at(pick(fields.size()))};
        std::vector<uint64_t> const values{
                0,
                1,
                field + 1,
                field - 1,
                2 * field,
                field / 2,
                generator() % 10'000,
                cMax / 2 + 1,
                cMax
        };
        field = values.at(pick(values.size()));
        metadata.write(path);
        try {
            read_all_columns(path);
        } catch (std::exception const&) {
            ++num_errors;
        }
    }
    REQUIRE((cNumRandomDamages / 2 < num_errors));

    intact.write(path);
    auto const metadata_path{path + std::string{clp_s::constants::cArchiveTableMetadataFile}};
    auto const content{read_file(metadata_path)};
    for (size_t size{0}; size + 8 < content.size(); size += 7) {
        CAPTURE(size, content.size());
        std::ofstream{metadata_path, std::ios::binary} << content.substr(0, size);
        REQUIRE_THROWS(read_all_columns(path));
    }
    intact.write(path);

    auto const tables_path{path + std::string{clp_s::constants::cArchiveTablesFile}};
    auto const tables{read_file(tables_path)};
    for (size_t size{0}; size + 100 < tables.size(); size += tables.size() / 50) {
        CAPTURE(size, tables.size());
        std::ofstream{tables_path, std::ios::binary} << tables.substr(0, size);
        REQUIRE_THROWS(read_all_columns(path));
    }
}

TEST_CASE("clp-s-column-streams-version-without-column-streams", "[clp-s][column_streams]") {
    TestOutputCleaner const cleaner{{std::string{cTestDirectory}}};
    auto const path{compress("archive", create_events(100), {}, 0)};
    REQUIRE_NOTHROW(read_all_columns(path));
    auto const header_path{path + std::string{clp_s::constants::cArchiveHeaderFile}};
    auto content{read_file(header_path)};
    auto const version{clp_s::cArchiveVersion};
    content.replace(
            offsetof(clp_s::ArchiveHeader, version),
            sizeof(version),
            reinterpret_cast<char const*>(&version),
            sizeof(version)
    );
    std::ofstream{header_path, std::ios::binary} << content;
    REQUIRE_THROWS_AS(read_all_columns(path), clp_s::TraceableException);
}
