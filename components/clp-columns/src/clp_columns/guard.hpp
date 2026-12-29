#ifndef CLP_COLUMNS_GUARD_HPP
#define CLP_COLUMNS_GUARD_HPP

#include <cstdint>
#include <exception>
#include <new>
#include <string_view>

#include <clp_columns/clp_columns.h>
#include <clp_velox/RunError.hpp>

namespace clp_columns {
/**
 * Copies a message to the caller's buffer, cut at a character boundary.
 *
 * @param message
 * @param error May be nullptr.
 */
auto write_error(std::string_view message, clp_columns_error* error) noexcept -> void;

/**
 * Runs an entry point of the C interface, so that no exception leaves the library.
 *
 * @tparam FunctionType
 * @param error Returns the message of the exception, or an empty message on success. May be
 * nullptr.
 * @param function
 * @return CLP_COLUMNS_OK on success, or the status code of the exception.
 */
template <typename FunctionType>
[[nodiscard]] auto run_guarded(clp_columns_error* error, FunctionType const& function) noexcept
        -> int32_t {
    auto const fail{[&](clp_velox::StatusCode code, std::string_view message) -> int32_t {
        write_error(message, error);
        return static_cast<int32_t>(code);
    }};
    try {
        write_error({}, error);
        function();
        return CLP_COLUMNS_OK;
    } catch (clp_velox::RunError const& e) {
        return fail(e.get_code(), e.what());
    } catch (std::bad_alloc const&) {
        return fail(clp_velox::StatusCode::OutOfMemory, "out of memory");
    } catch (std::exception const& e) {
        return fail(clp_velox::StatusCode::Internal, e.what());
    } catch (...) {
        return fail(clp_velox::StatusCode::Internal, "unknown exception");
    }
}
}  // namespace clp_columns

#endif  // CLP_COLUMNS_GUARD_HPP
