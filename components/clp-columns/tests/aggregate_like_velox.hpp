#ifndef CLP_COLUMNS_TESTS_AGGREGATE_LIKE_VELOX_HPP
#define CLP_COLUMNS_TESTS_AGGREGATE_LIKE_VELOX_HPP

#include <clp_velox/clp_velox.h>

namespace clp_columns::tests {
/**
 * @return The statistics of the Velox library for the last archive that both libraries aggregated.
 */
[[nodiscard]] auto get_last_velox_stats() -> clp_velox_stats;

/**
 * Sets which library reads the next archives first, since the second one finds a warmer cache.
 *
 * @param runs_first
 */
auto set_velox_runs_first(bool runs_first) -> void;
}  // namespace clp_columns::tests

#endif  // CLP_COLUMNS_TESTS_AGGREGATE_LIKE_VELOX_HPP
