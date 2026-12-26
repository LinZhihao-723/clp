#ifndef CLP_S_TEST_UTILS_HPP
#define CLP_S_TEST_UTILS_HPP

#include <cstddef>
#include <filesystem>
#include <optional>
#include <string>
#include <vector>

#include <clp_s/ArchiveWriter.hpp>

constexpr size_t cDefaultTestTargetEncodedSize{8ULL * 1024 * 1024 * 1024};  // 8 GiB

/**
 * Compresses a file into an archive directory according to a given set of configuration options.
 *
 * This helper uses `REQUIRE...` statements to assert that compression was successful.
 *
 * @param file_path
 * @param archive_directory
 * @param timestamp_key
 * @param retain_float_format
 * @param single_file_archive
 * @param structurize_arrays
 * @param parsing_spec_path Path to a parsing specification file. When set, the archive is
 * compressed with the clpp flavour.
 * @param target_encoded_size The archive split threshold, or the default threshold if empty.
 * @param column_stream_min_table_size The size from which tables get a stream for each column, or
 * the value of `get_default_column_stream_min_table_size` if empty.
 * @param record_log_order
 * @return Statistics for every compressed archive.
 */
[[nodiscard]] auto compress_archive(
        std::string const& file_path,
        std::string const& archive_directory,
        std::optional<std::string> timestamp_key,
        bool retain_float_format,
        bool single_file_archive,
        bool structurize_arrays,
        std::optional<std::filesystem::path> parsing_spec_path = std::nullopt,
        std::optional<std::size_t> target_encoded_size = std::nullopt,
        std::optional<std::size_t> column_stream_min_table_size = std::nullopt,
        bool record_log_order = true
) -> std::vector<clp_s::ArchiveStats>;

/**
 * @return The value of the environment variable `CLP_S_TEST_COLUMN_STREAM_MIN_TABLE_SIZE`, which
 * runs the tests with another archive format, or std::nullopt if it isn't set.
 */
[[nodiscard]] auto get_default_column_stream_min_table_size() -> std::optional<std::size_t>;

[[nodiscard]] auto get_heuristic_parsing_spec_path() -> std::filesystem::path;
#endif  // CLP_S_TEST_UTILS_HPP
