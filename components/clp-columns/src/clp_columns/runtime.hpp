#ifndef CLP_COLUMNS_RUNTIME_HPP
#define CLP_COLUMNS_RUNTIME_HPP

#include <cstdint>
#include <optional>

namespace clp_columns {
/**
 * Initializes logging and `malloc`. Only the first call in a process does anything.
 *
 * @param log_level One of the `CLP_COLUMNS_LOG_*` constants, or std::nullopt if the caller's
 * options are invalid.
 * @param max_free_memory
 * @throws RunError if the first call failed.
 */
auto initialize(std::optional<int32_t> log_level, uint64_t max_free_memory) -> void;

/**
 * Returns the free memory above the limit that `initialize` got to the kernel.
 */
auto release_free_memory() noexcept -> void;

/**
 * @throws RunError with StatusCode::NotInitialized if `initialize` hasn't been called.
 * @throws RunError if `initialize` failed.
 */
auto require_initialized() -> void;
}  // namespace clp_columns

#endif  // CLP_COLUMNS_RUNTIME_HPP
