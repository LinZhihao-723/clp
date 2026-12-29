#include "StringKeys.hpp"

#include <cstddef>
#include <cstdint>
#include <span>
#include <string>

#include <clp/Defs.h>
#include <clp/EncodedVariableInterpreter.hpp>
#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ColumnReader.hpp>
#include <clp_s/ColumnWriter.hpp>
#include <clp_s/DictionaryEntry.hpp>
#include <clp_s/Utils.hpp>
#include <clp_velox/RunError.hpp>

using clp_velox::RunError;
using clp_velox::StatusCode;

namespace clp_columns {
namespace {
constexpr uint64_t cKindMask{3ULL << 62U};
constexpr uint64_t cVariable{0};
constexpr uint64_t cLogType{1ULL << 62U};
constexpr uint64_t cText{2ULL << 62U};

[[nodiscard]] auto
get_log_type(clp_s::ArchiveReader& archive_reader, clp::logtype_dictionary_id_t log_type_id)
        -> clp_s::LogTypeDictionaryEntry const& {
    auto& entry{archive_reader.get_log_type_dictionary()->get_entry(log_type_id)};
    if (false == entry.initialized()) {
        entry.decode_log_type();
    }
    return entry;
}

auto append_decoded(
        clp_s::LogTypeDictionaryEntry const& log_type,
        clp_s::UnalignedMemSpan<int64_t> const& encoded_vars,
        clp_s::ArchiveReader& archive_reader,
        std::string& text
) -> void {
    if (false
        == clp::EncodedVariableInterpreter::decode_variables_into_message(
                log_type,
                *archive_reader.get_variable_dictionary(),
                encoded_vars,
                text
        ))
    {
        throw RunError{StatusCode::ArchiveRead, "a stored string can't be decoded"};
    }
}
}  // namespace

auto StringKeys::get_ids(
        clp_s::ClpStringColumnReader const& reader,
        size_t begin_row_idx,
        clp_s::ArchiveReader& archive_reader,
        std::span<int64_t> ids
) -> void {
    auto const encoded_log_types{reader.get_encoded_log_types()};
    if (begin_row_idx + ids.size() > encoded_log_types.size()) {
        throw RunError{StatusCode::ArchiveRead, "a column has too few values"};
    }
    if (m_log_type_kinds.empty()) {
        m_log_type_kinds.resize(
                archive_reader.get_log_type_dictionary()->get_entries().size(),
                LogTypeKind::Unknown
        );
    }
    auto const all_encoded_vars{reader.get_all_encoded_vars()};

    std::string encoded;
    std::string text;
    for (size_t i{0}; i < ids.size(); ++i) {
        auto const encoded_log_type{encoded_log_types[begin_row_idx + i]};
        auto const log_type_id{
                clp_s::ClpStringColumnWriter::get_encoded_log_dict_id(encoded_log_type)
        };
        if (static_cast<size_t>(log_type_id) >= m_log_type_kinds.size()) {
            throw RunError{StatusCode::ArchiveRead, "a stored string has no log type"};
        }
        auto& kind{m_log_type_kinds[log_type_id]};
        if (LogTypeKind::Unknown == kind) {
            kind = 0 == get_log_type(archive_reader, log_type_id).get_num_variables()
                           ? LogTypeKind::WithoutVars
                           : LogTypeKind::WithVars;
        }
        if (LogTypeKind::WithoutVars == kind) {
            ids[i] = static_cast<int64_t>(cLogType | log_type_id);
            continue;
        }

        auto const& log_type{get_log_type(archive_reader, log_type_id)};
        auto const num_vars{log_type.get_num_variables()};
        auto const offset{clp_s::ClpStringColumnWriter::get_encoded_offset(encoded_log_type)};
        if (offset > all_encoded_vars.size() || num_vars > all_encoded_vars.size() - offset) {
            throw RunError{StatusCode::ArchiveRead, "a stored string has too few variables"};
        }
        auto const encoded_vars{all_encoded_vars.sub_span(offset, num_vars)};
        encoded.assign(reinterpret_cast<char const*>(&log_type_id), sizeof(log_type_id));
        encoded.append(encoded_vars.data(), num_vars * sizeof(int64_t));
        auto const [encoded_it, is_new]{m_encoded_to_id.try_emplace(encoded, 0)};
        if (is_new) {
            text.clear();
            append_decoded(log_type, encoded_vars, archive_reader, text);
            auto const [text_it, is_new_text]{
                    m_text_to_id.try_emplace(text, static_cast<int64_t>(cText | m_texts.size()))
            };
            if (is_new_text) {
                m_texts.push_back(&text_it->first);
            }
            encoded_it->second = text_it->second;
        }
        ids[i] = encoded_it->second;
    }
}

auto StringKeys::append_text(
        int64_t id,
        clp_s::ArchiveReader& archive_reader,
        std::string& text
) const -> void {
    auto const raw_id{static_cast<uint64_t>(id)};
    auto const value{raw_id & ~cKindMask};
    switch (raw_id & cKindMask) {
        case cVariable:
            text.append(archive_reader.get_variable_dictionary()->get_value(value));
            return;
        case cLogType:
            append_decoded(get_log_type(archive_reader, value), {}, archive_reader, text);
            return;
        case cText:
            if (value < m_texts.size()) {
                text.append(*m_texts[value]);
                return;
            }
            break;
        default:
            break;
    }
    throw RunError{StatusCode::ArchiveRead, "a string has an unknown ID"};
}
}  // namespace clp_columns
