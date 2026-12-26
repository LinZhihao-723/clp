#include "test_utils.hpp"

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <functional>
#include <iterator>
#include <optional>
#include <span>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>
#include <variant>
#include <vector>

#include <boost/uuid/random_generator.hpp>
#include <boost/uuid/uuid.hpp>
#include <boost/uuid/uuid_io.hpp>
#include <catch2/catch_test_macros.hpp>
#include <fmt/format.h>

#include <clp_s/archive_constants.hpp>
#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/Defs.hpp>
#include <clp_s/InputConfig.hpp>
#include <clp_s/JsonParser.hpp>
#include <clp_s/ParsedMessage.hpp>
#include <clp_s/Schema.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

namespace clp_velox::tests {
namespace {
constexpr size_t cMinTableSize{1024ULL * 1024};
constexpr size_t cTargetEncodedSize{8ULL * 1024 * 1024 * 1024};
constexpr size_t cMaxDocumentSize{512ULL * 1024 * 1024};
constexpr size_t cMessageCapacity{1024};
constexpr int cCompressionLevel{3};

[[nodiscard]] auto to_value(clp_velox_value const& value) -> Value;

auto to_value(clp_velox_value const& value) -> Value {
    // Catch2's assertions aren't thread-safe, and tests call this from several threads.
    if (0 != value.reserved || (CLP_VELOX_VALUE_INT64 != value.kind && 0 != value.int64_value)
        || (CLP_VELOX_VALUE_FLOAT64 != value.kind && 0 != value.float64_value))
    {
        throw std::invalid_argument{"an unused field of a value isn't 0"};
    }
    switch (value.kind) {
        case CLP_VELOX_VALUE_NULL:
            return std::monostate{};
        case CLP_VELOX_VALUE_INT64:
            return value.int64_value;
        case CLP_VELOX_VALUE_FLOAT64:
            return value.float64_value;
        default:
            throw std::invalid_argument{fmt::format("unknown kind {}", value.kind)};
    }
}
}  // namespace

TemporaryDirectory::TemporaryDirectory()
        : m_path{std::filesystem::temp_directory_path()
                 / fmt::format(
                         "clp-velox-test-{}",
                         boost::uuids::to_string(boost::uuids::random_generator{}())
                 )} {
    std::filesystem::create_directory(m_path);
}

TemporaryDirectory::~TemporaryDirectory() {
    std::error_code error_code;
    std::filesystem::remove_all(m_path, error_code);
}

TestArchive::TestArchive(std::span<std::string const> events, Options const& options) {
    auto const events_path{(m_directory.get_path() / "events.jsonl").string()};
    {
        std::ofstream events_file{events_path};
        for (auto const& event : events) {
            events_file << event << '\n';
        }
        REQUIRE(events_file.good());
    }

    clp_s::JsonParserOption parser_option{};
    parser_option.input_paths_and_canonical_filenames.emplace_back(
            clp_s::Path{.source = clp_s::InputSource::Filesystem, .path = events_path},
            "events.jsonl"
    );
    parser_option.archives_dir = (m_directory.get_path() / "archives").string();
    std::filesystem::create_directory(parser_option.archives_dir);
    parser_option.target_encoded_size = cTargetEncodedSize;
    parser_option.max_document_size = cMaxDocumentSize;
    parser_option.min_table_size = cMinTableSize;
    parser_option.column_stream_min_table_size
            = options.column_stream_min_table_size.has_value()
                      ? options.column_stream_min_table_size
                      : get_default_column_stream_min_table_size();
    parser_option.compression_level = cCompressionLevel;
    parser_option.retain_float_format = options.retain_float_format;
    parser_option.single_file_archive = options.single_file;
    parser_option.structurize_arrays = options.structurize_arrays;
    parser_option.timestamp_key = options.timestamp_key.value_or("");
    if (options.use_clpp_flavour) {
        parser_option.flavour = clp_s::ClpFlavour::Clpp;
        parser_option.parsing_spec_path = clp_s::Path{
                .source = clp_s::InputSource::Filesystem,
                .path = (std::filesystem::path{__FILE__}.parent_path()
                         / "../../package-template/src/etc/parsing-spec.template.txt")
                                .string()
        };
    }

    clp_s::JsonParser parser{parser_option};
    REQUIRE(parser.ingest());
    static_cast<void>(parser.store());
    find_archive();
}

TestArchive::TestArchive(std::function<void(clp_s::ArchiveWriter&)> const& write) {
    auto const archives_dir{(m_directory.get_path() / "archives").string()};
    std::filesystem::create_directory(archives_dir);
    clp_s::ArchiveWriter writer;
    writer.open(
            {.id = boost::uuids::uuid{},
             .archives_dir = archives_dir,
             .compression_level = cCompressionLevel,
             .print_archive_stats = false,
             .single_file_archive = true,
             .min_table_size = cMinTableSize,
             .column_stream_min_table_size = get_default_column_stream_min_table_size(),
             .authoritative_timestamp = {},
             .authoritative_timestamp_namespace = {},
             .parsing_spec = {}}
    );
    write(writer);
    static_cast<void>(writer.close());
    find_archive();
}

auto TestArchive::get_node_types(std::string_view key) const -> std::vector<clp_s::NodeType> {
    clp_s::ArchiveReader const reader{
            clp_s::Path{.source = clp_s::InputSource::Filesystem, .path = m_path},
            clp_s::ArchiveReader::Options{}
    };
    std::vector<clp_s::NodeType> types;
    for (auto const& node : reader.get_schema_tree()->get_nodes()) {
        if (key == node.get_key_name()) {
            types.emplace_back(node.get_type());
        }
    }
    return types;
}

auto TestArchive::find_archive() -> void {
    for (auto const& entry :
         std::filesystem::directory_iterator{m_directory.get_path() / "archives"})
    {
        REQUIRE(m_path.empty());
        m_path = entry.path().string();
    }
    REQUIRE_FALSE(m_path.empty());
}

auto get_default_column_stream_min_table_size() -> std::optional<size_t> {
    // NOLINTNEXTLINE(concurrency-mt-unsafe): the tests don't change the environment.
    auto const* const value{std::getenv("CLP_S_TEST_COLUMN_STREAM_MIN_TABLE_SIZE")};
    if (nullptr == value) {
        return std::nullopt;
    }
    return std::stoull(value);
}

auto append_event(clp_s::ArchiveWriter& writer, std::span<Field const> fields) -> void {
    auto const root_id{writer.add_node(
            clp_s::constants::cRootNodeId,
            clp_s::NodeType::Object,
            std::data(clp_s::constants::cRootNodeName)
    )};
    clp_s::Schema schema;
    clp_s::ParsedMessage message;
    for (auto const& field : fields) {
        auto const node_id{writer.add_node(root_id, field.type, field.key)};
        schema.insert_ordered(node_id);
        std::visit([&](auto const& value) { message.add_value(node_id, value); }, field.value);
    }
    auto const schema_id{writer.add_schema(schema)};
    message.set_id(schema_id);
    writer.append_message(schema_id, schema, message);
}

auto run(Query const& query) -> Outcome {
    initialize_library();

    std::vector<clp_velox_column> columns;
    columns.reserve(query.columns.size());
    for (auto const& column : query.columns) {
        columns.push_back(
                {.path = to_c_string(column.path),
                 .type = static_cast<int32_t>(column.type),
                 .reserved = 0}
        );
    }
    std::vector<clp_velox_aggregate> aggregates;
    aggregates.reserve(query.aggregates.size());
    for (auto const& aggregate : query.aggregates) {
        aggregates.push_back(
                {.function = static_cast<int32_t>(aggregate.function),
                 .column = aggregate.column_idx.has_value()
                                   ? static_cast<int32_t>(aggregate.column_idx.value())
                                   : CLP_VELOX_ALL_ROWS}
        );
    }
    uint32_t flags{0};
    if (query.begin_millisecs.has_value()) {
        flags |= CLP_VELOX_HAS_BEGIN;
    }
    if (query.end_millisecs.has_value()) {
        flags |= CLP_VELOX_HAS_END;
    }
    if (query.ignore_case) {
        flags |= CLP_VELOX_IGNORE_CASE;
    }
    if (query.filter_rows_in_clp_s) {
        flags |= CLP_VELOX_FILTER_ROWS_IN_CLP_S;
    }
    clp_velox_request const request{
            .archive
            = {.source = CLP_VELOX_SOURCE_FILESYSTEM,
               .reserved = 0,
               .location = to_c_string(query.location),
               .archive_id = to_c_string("test")},
            .query = to_c_string(query.kql),
            .begin_millisecs = query.begin_millisecs.value_or(0),
            .end_millisecs = query.end_millisecs.value_or(0),
            .flags = flags,
            .batch_rows = query.batch_rows,
            .columns = columns.data(),
            .num_columns = columns.size(),
            .aggregates = aggregates.data(),
            .num_aggregates = aggregates.size()
    };

    std::vector<clp_velox_value> values(aggregates.size());
    std::array<char, cMessageCapacity> message{};
    clp_velox_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    Outcome outcome;
    outcome.status = clp_velox_aggregate_archive(
            &request,
            values.data(),
            values.size(),
            &outcome.stats,
            &error
    );
    outcome.message.assign(message.data(), error.size);
    if (CLP_VELOX_OK == outcome.status) {
        for (auto const& value : values) {
            outcome.values.emplace_back(to_value(value));
        }
    }
    return outcome;
}

auto initialize_library() -> void {
    if (CLP_VELOX_OK != clp_velox_init(nullptr, nullptr)) {
        throw std::runtime_error{"failed to initialize the library"};
    }
}

auto create_query(std::string const& location, std::string const& path, ColumnType type) -> Query {
    return {.location = location,
            .columns = {{.path = path, .type = type}},
            .aggregates
            = {{.function = AggregateFunction::Count, .column_idx = std::nullopt},
               {.function = AggregateFunction::Count, .column_idx = 0},
               {.function = AggregateFunction::Sum, .column_idx = 0},
               {.function = AggregateFunction::Min, .column_idx = 0},
               {.function = AggregateFunction::Max, .column_idx = 0}}};
}

auto to_c_string(std::string_view value) -> clp_velox_string {
    return {.data = value.data(), .size = value.size()};
}
}  // namespace clp_velox::tests
