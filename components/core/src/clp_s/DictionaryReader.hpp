// Code from CLP

#ifndef CLP_S_DICTIONARYREADER_HPP
#define CLP_S_DICTIONARYREADER_HPP

#include <iterator>
#include <string>
#include <string_view>
#include <unordered_set>
#include <utility>

#include <boost/algorithm/string/case_conv.hpp>
#include <string_utils/string_utils.hpp>

#include <clp/Defs.h>
#include <clp_s/ArchiveReaderAdaptor.hpp>
#include <clp_s/DictionaryEntry.hpp>
#include <clpp/Defs.hpp>

namespace clp_s {
template <typename DictionaryIdType, typename EntryType>
class DictionaryReader {
public:
    // Types
    class OperationFailed : public TraceableException {
    public:
        // Constructors
        OperationFailed(ErrorCode error_code, char const* const filename, int line_number)
                : TraceableException(error_code, filename, line_number) {}
    };

    using dictionary_id_t = DictionaryIdType;
    using Entry = EntryType;

    // Constructors
    /**
     * Binds this reader to a dictionary section; entries are loaded on the first `read_entries`, or
     * when another method first needs them.
     * @param adaptor The adaptor for the archive containing the dictionary; must outlive this
     * reader.
     * @param dictionary_path The archive section holding the dictionary.
     */
    DictionaryReader(ArchiveReaderAdaptor& adaptor, std::string dictionary_path)
            : m_adaptor(adaptor),
              m_dictionary_path(std::move(dictionary_path)) {}

    // Methods
    /**
     * Reads all entries from the archive, unless they have already been read successfully.
     * Subsequent calls are no-ops, even if `lazy` differs from the first call. After a failure,
     * discard the owning archive reader; partial loading is not retry-safe.
     * @param lazy Whether to defer entry decoding on the first load. Ignored after a successful
     * load.
     * @throws Propagates exceptions from section checkout, entry reading, and section check-in.
     */
    auto read_entries(bool lazy = false) const -> void;

    /**
     * @return Whether all entries have been read successfully (false does not imply retry safety).
     */
    [[nodiscard]] auto has_read_entries() const -> bool { return m_has_read_entries; }

    /**
     * @return All dictionary entries
     */
    std::vector<EntryType> const& get_entries() const {
        read_entries_if_needed();
        return m_entries;
    }

    /**
     * @param id
     * @return The entry with the given ID
     */
    EntryType& get_entry(DictionaryIdType id);

    /**
     * @param id
     * @return Value of the entry with the specified ID
     */
    std::string const& get_value(DictionaryIdType id) const;

    /**
     * Gets the entries matching the given search string
     * @param search_string
     * @param ignore_case
     * @return a vector of matching entries, or an empty vector if no entry matches.
     */
    std::vector<EntryType const*>
    get_entry_matching_value(std::string_view search_string, bool ignore_case) const;

    /**
     * Gets the entries that match a given wildcard string
     * @param wildcard_string
     * @param ignore_case
     * @param entries Set in which to store found entries
     */
    void get_entries_matching_wildcard_string(
            std::string_view wildcard_string,
            bool ignore_case,
            std::unordered_set<EntryType const*>& entries
    ) const;

protected:
    ArchiveReaderAdaptor& m_adaptor;
    std::string m_dictionary_path;
    mutable std::vector<EntryType> m_entries;

private:
    auto read_entries_if_needed() const -> void {
        if (false == m_has_read_entries) {
            read_entries(true);
        }
    }

    mutable bool m_has_read_entries{false};
};

using LogShapeDictionaryReader = DictionaryReader<clpp::log_shape_id_t, VariableDictionaryEntry>;
using VariableDictionaryReader
        = DictionaryReader<clp::variable_dictionary_id_t, VariableDictionaryEntry>;
using LogTypeDictionaryReader
        = DictionaryReader<clp::logtype_dictionary_id_t, LogTypeDictionaryEntry>;

template <typename DictionaryIdType, typename EntryType>
auto DictionaryReader<DictionaryIdType, EntryType>::read_entries(bool lazy) const -> void {
    if (m_has_read_entries) {
        return;
    }

    constexpr size_t cDecompressorFileReadBufferCapacity = 64 * 1024;  // 64 KiB
    auto dictionary_reader = m_adaptor.checkout_reader_for_section(m_dictionary_path);

    uint64_t num_dictionary_entries;
    dictionary_reader->read_numeric_value(num_dictionary_entries, false);
    ZstdDecompressor dictionary_decompressor;
    dictionary_decompressor.open(*dictionary_reader, cDecompressorFileReadBufferCapacity);

    // Read dictionary entries
    std::vector<EntryType> entries(num_dictionary_entries);
    for (size_t i = 0; i < num_dictionary_entries; ++i) {
        entries[i].read_from_file(dictionary_decompressor, i, lazy);
    }

    dictionary_decompressor.close();
    dictionary_reader.reset();
    m_adaptor.checkin_reader_for_section(m_dictionary_path);
    m_entries = std::move(entries);
    m_has_read_entries = true;
}

template <typename DictionaryIdType, typename EntryType>
auto DictionaryReader<DictionaryIdType, EntryType>::get_entry(DictionaryIdType id) -> EntryType& {
    read_entries_if_needed();
    if (id >= m_entries.size()) {
        throw OperationFailed(ErrorCodeBadParam, __FILENAME__, __LINE__);
    }

    return m_entries[id];
}

template <typename DictionaryIdType, typename EntryType>
std::string const&
DictionaryReader<DictionaryIdType, EntryType>::get_value(DictionaryIdType id) const {
    if (id >= m_entries.size()) {
        read_entries_if_needed();
        if (id >= m_entries.size()) {
            throw OperationFailed(ErrorCodeCorrupt, __FILENAME__, __LINE__);
        }
    }
    return m_entries[id].get_value();
}

template <typename DictionaryIdType, typename EntryType>
std::vector<EntryType const*>
DictionaryReader<DictionaryIdType, EntryType>::get_entry_matching_value(
        std::string_view search_string,
        bool ignore_case
) const {
    read_entries_if_needed();
    if (false == ignore_case) {
        // In case-sensitive match, there can be only one matched entry.
        if (auto const it = std::ranges::find_if(
                    m_entries,
                    [&](auto const& entry) { return entry.get_value() == search_string; }
            );
            m_entries.cend() != it)
        {
            return {&(*it)};
        }
        return {};
    }

    std::vector<EntryType const*> entries;
    std::string search_string_uppercase;
    std::ignore = boost::algorithm::to_upper_copy(
            std::back_inserter(search_string_uppercase),
            search_string
    );
    for (auto const& entry : m_entries) {
        if (boost::algorithm::to_upper_copy(entry.get_value()) == search_string_uppercase) {
            entries.push_back(&entry);
        }
    }
    return entries;
}

template <typename DictionaryIdType, typename EntryType>
void DictionaryReader<DictionaryIdType, EntryType>::get_entries_matching_wildcard_string(
        std::string_view wildcard_string,
        bool ignore_case,
        std::unordered_set<EntryType const*>& entries
) const {
    read_entries_if_needed();
    for (auto const& entry : m_entries) {
        if (clp::string_utils::wildcard_match_unsafe(
                    entry.get_value(),
                    wildcard_string,
                    !ignore_case
            ))
        {
            entries.insert(&entry);
        }
    }
}
}  // namespace clp_s

#endif  // CLP_S_DICTIONARYREADER_HPP
