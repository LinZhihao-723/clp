#ifndef CLP_VELOX_GUARD_HPP
#define CLP_VELOX_GUARD_HPP

#include <cstdint>
#include <exception>
#include <new>
#include <string_view>

#include <velox/common/base/VeloxException.h>

#include <clp_velox/clp_velox.h>
#include <clp_velox/RunError.hpp>

namespace clp_velox {
/**
 * Copies a message to the caller's buffer, cut at a character boundary.
 *
 * @param message
 * @param error May be nullptr.
 */
auto write_error(std::string_view message, clp_velox_error* error) noexcept -> void;

[[nodiscard]] auto get_status_code(facebook::velox::VeloxException const& exception) noexcept
        -> StatusCode;

/**
 * Runs an entry point of the C interface, so that no exception leaves the library.
 *
 * @tparam FunctionType
 * @param error Returns the message of the exception, or an empty message on success. May be
 * nullptr.
 * @param function
 * @return CLP_VELOX_OK on success, or the status code of the exception.
 */
template <typename FunctionType>
[[nodiscard]] auto run_guarded(clp_velox_error* error, FunctionType const& function) noexcept
        -> int32_t {
    auto const fail{[&](StatusCode code, std::string_view message) -> int32_t {
        write_error(message, error);
        return static_cast<int32_t>(code);
    }};
    try {
        write_error({}, error);
        function();
        return CLP_VELOX_OK;
    } catch (RunError const& e) {
        return fail(e.get_code(), e.what());
    } catch (facebook::velox::VeloxException const& e) {
        return fail(get_status_code(e), e.message());
    } catch (std::bad_alloc const&) {
        return fail(StatusCode::OutOfMemory, "out of memory");
    } catch (std::exception const& e) {
        return fail(StatusCode::Internal, e.what());
    } catch (...) {
        return fail(StatusCode::Internal, "unknown exception");
    }
}
}  // namespace clp_velox

#endif  // CLP_VELOX_GUARD_HPP
