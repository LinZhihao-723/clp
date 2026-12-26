#ifndef CLP_VELOX_TESTS_TEST_UTILS_HPP
#define CLP_VELOX_TESTS_TEST_UTILS_HPP

#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <functional>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include <clp_s/ArchiveWriter.hpp>
#include <clp_s/Defs.hpp>
#include <clp_s/SchemaTree.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

namespace clp_velox::tests {
/**
 * An empty directory that is removed at the end of the test.
 */
class TemporaryDirectory {
public:
    // Constructors
    TemporaryDirectory();

    // Delete copy constructor and assignment operator
    TemporaryDirectory(TemporaryDirectory const&) = delete;
    auto operator=(TemporaryDirectory const&) -> TemporaryDirectory& = delete;

    // Delete move constructor and assignment operator
    TemporaryDirectory(TemporaryDirectory&&) = delete;
    auto operator=(TemporaryDirectory&&) -> TemporaryDirectory& = delete;

    // Destructor
    ~TemporaryDirectory();

    // Methods
    [[nodiscard]] auto get_path() const -> std::filesystem::path const& { return m_path; }

private:
    // Variables
    std::filesystem::path m_path;
};

/**
 * An archive in a temporary directory.
 */
class TestArchive {
public:
    // Types
    struct Options {
        std::optional<std::string> timestamp_key{std::nullopt};
        bool retain_float_format{false};
        bool use_clpp_flavour{false};
        bool single_file{true};
        bool structurize_arrays{false};
        // Empty: the value of `get_default_column_stream_min_table_size`.
        std::optional<size_t> column_stream_min_table_size{std::nullopt};
    };

    // Constructors
    /**
     * Compresses events with the JSON parser of `clp-s`.
     *
     * @param events One JSON object per element.
     * @param options
     */
    TestArchive(std::span<std::string const> events, Options const& options);

    explicit TestArchive(std::span<std::string const> events) : TestArchive{events, Options{}} {}

    /**
     * Writes an archive without the JSON parser. The same events always give the same archive.
     *
     * @param write Adds the events.
     */
    explicit TestArchive(std::function<void(clp_s::ArchiveWriter&)> const& write);

    // Delete copy constructor and assignment operator
    TestArchive(TestArchive const&) = delete;
    auto operator=(TestArchive const&) -> TestArchive& = delete;

    // Delete move constructor and assignment operator
    TestArchive(TestArchive&&) = delete;
    auto operator=(TestArchive&&) -> TestArchive& = delete;

    // Destructor
    ~TestArchive() = default;

    // Methods
    [[nodiscard]] auto get_path() const -> std::string const& { return m_path; }

    /**
     * @param key
     * @return The types of the schema tree's nodes with the given key.
     */
    [[nodiscard]] auto get_node_types(std::string_view key) const -> std::vector<clp_s::NodeType>;

private:
    // Methods
    auto find_archive() -> void;

    // Variables
    TemporaryDirectory m_directory;
    std::string m_path;
};

/**
 * @return The value of the environment variable `CLP_S_TEST_COLUMN_STREAM_MIN_TABLE_SIZE`, which
 * runs the tests with another archive format, or std::nullopt if it isn't set.
 */
[[nodiscard]] auto get_default_column_stream_min_table_size() -> std::optional<size_t>;

struct Field {
    clp_s::NodeType type{};
    std::string key;
    // A timestamp is a pair of epoch nanoseconds and the ID of its pattern.
    std::variant<int64_t, double, std::string, std::pair<clp_s::epochtime_t, uint64_t>> value;
};

/**
 * Adds an event without the JSON parser.
 *
 * @param writer
 * @param fields
 */
auto append_event(clp_s::ArchiveWriter& writer, std::span<Field const> fields) -> void;

struct Query {
    std::string location;
    std::vector<Column> columns;
    std::vector<Aggregate> aggregates;
    std::string kql{"*"};
    std::optional<int64_t> begin_millisecs{std::nullopt};
    std::optional<int64_t> end_millisecs{std::nullopt};
    bool ignore_case{false};
    bool filter_rows_in_clp_s{false};
    uint32_t batch_rows{CLP_VELOX_DEFAULT_BATCH_ROWS};
};

struct Outcome {
    int32_t status{};
    std::string message;
    std::vector<Value> values;
    clp_velox_stats stats{};
};

/**
 * Initializes the library, and calls it through the C interface.
 *
 * @param query
 * @return What the library returned.
 */
[[nodiscard]] auto run(Query const& query) -> Outcome;

/**
 * Initializes the library. Can be called more than once.
 */
auto initialize_library() -> void;

/**
 * @param location
 * @param path
 * @param type
 * @return A query for COUNT(*), COUNT(x), SUM(x), MIN(x) and MAX(x).
 */
[[nodiscard]] auto
create_query(std::string const& location, std::string const& path, ColumnType type) -> Query;

[[nodiscard]] auto to_c_string(std::string_view value) -> clp_velox_string;
}  // namespace clp_velox::tests

#endif  // CLP_VELOX_TESTS_TEST_UTILS_HPP
