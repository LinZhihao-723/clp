#include "guard.hpp"

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <string_view>

#include <clp/utf8_utils.hpp>
#include <clp_columns/clp_columns.h>

namespace clp_columns {
namespace {
[[nodiscard]] auto is_utf8_continuation_byte(char c) noexcept -> bool;

auto is_utf8_continuation_byte(char c) noexcept -> bool {
    return clp::cUtf8ContinuationByteHeader
           == (static_cast<uint8_t>(c) & clp::cUtf8ContinuationByteMask);
}
}  // namespace

auto write_error(std::string_view message, clp_columns_error* error) noexcept -> void {
    if (nullptr == error) {
        return;
    }
    error->size = 0;
    if (nullptr == error->message) {
        return;
    }

    while (false == message.empty() && '\n' == message.back()) {
        message.remove_suffix(1);
    }
    auto size{std::min<size_t>(message.size(), error->capacity)};
    if (size < message.size()) {
        while (0 < size && is_utf8_continuation_byte(message[size])) {
            --size;
        }
    }
    std::ranges::copy(message.substr(0, size), error->message);
    error->size = size;
}
}  // namespace clp_columns
