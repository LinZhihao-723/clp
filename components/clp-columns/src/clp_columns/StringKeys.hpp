#ifndef CLP_COLUMNS_STRINGKEYS_HPP
#define CLP_COLUMNS_STRINGKEYS_HPP

#include <cstddef>
#include <cstdint>
#include <span>
#include <string>
#include <unordered_map>
#include <vector>

#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ColumnReader.hpp>

namespace clp_columns {
/**
 * The IDs of an archive's strings. The two highest bits tell what the others are: the ID of an
 * entry in the variable dictionary, the ID of a log type without variables, or an index into the
 * texts that this class has collected.
 */
class StringKeys {
public:
    // Methods
    /**
     * @param reader
     * @param begin_row_idx
     * @param archive_reader The archive of `reader`.
     * @param ids Returns the IDs of the rows from `begin_row_idx`.
     * @throws clp_velox::RunError with StatusCode::ArchiveRead if a stored string is invalid.
     */
    auto get_ids(
            clp_s::ClpStringColumnReader const& reader,
            size_t begin_row_idx,
            clp_s::ArchiveReader& archive_reader,
            std::span<int64_t> ids
    ) -> void;

    /**
     * Appends the text of an ID to `text`.
     *
     * @param id
     * @param archive_reader The archive that `id` is from.
     * @param text
     * @throws clp_velox::RunError with StatusCode::ArchiveRead if there is no such text.
     */
    auto append_text(int64_t id, clp_s::ArchiveReader& archive_reader, std::string& text) const
            -> void;

private:
    // Types
    enum class LogTypeKind : uint8_t {
        Unknown,
        WithoutVars,
        WithVars
    };

    // Variables
    std::vector<LogTypeKind> m_log_type_kinds;
    // The log type ID and the encoded variables.
    std::unordered_map<std::string, int64_t> m_encoded_to_id;
    std::unordered_map<std::string, int64_t> m_text_to_id;
    std::vector<std::string const*> m_texts;
};
}  // namespace clp_columns

#endif  // CLP_COLUMNS_STRINGKEYS_HPP
