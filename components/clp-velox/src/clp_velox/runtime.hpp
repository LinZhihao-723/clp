#ifndef CLP_VELOX_RUNTIME_HPP
#define CLP_VELOX_RUNTIME_HPP

#include <cstdint>
#include <optional>

namespace clp_velox {
/**
 * Initializes logging, `malloc`, Velox and the connector. Only the first call in a process does
 * anything: a Velox that is partly initialized can't be repaired.
 *
 * @param log_level One of the `CLP_VELOX_LOG_*` constants, or std::nullopt if the caller's options
 * are invalid.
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
}  // namespace clp_velox

#endif  // CLP_VELOX_RUNTIME_HPP
