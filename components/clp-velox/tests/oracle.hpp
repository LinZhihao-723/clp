#ifndef CLP_VELOX_TESTS_ORACLE_HPP
#define CLP_VELOX_TESTS_ORACLE_HPP

#include <cstdint>
#include <span>
#include <vector>

#include <clp_velox/types.hpp>

namespace clp_velox::tests {
/**
 * @param num_events
 * @param values The values of the events that have the column.
 * @return The exact COUNT(*), COUNT(x), SUM(x), MIN(x) and MAX(x). The sum must fit in an int64_t.
 */
[[nodiscard]] auto aggregate_integers(int64_t num_events, std::span<int64_t const> values)
        -> std::vector<Value>;

/**
 * @param sum
 * @param values Finite numbers.
 * @return Whether `sum` is within the largest error that adding up `values` in any order can have,
 * compared with their exact sum.
 */
[[nodiscard]] auto is_accurate_sum(double sum, std::span<double const> values) -> bool;
}  // namespace clp_velox::tests

#endif  // CLP_VELOX_TESTS_ORACLE_HPP
