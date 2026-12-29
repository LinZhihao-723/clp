#ifndef CLP_COLUMNS_TESTS_AGGREGATION_HPP
#define CLP_COLUMNS_TESTS_AGGREGATION_HPP

#include <cstdint>
#include <stdexcept>

#include <clp_velox/types.hpp>

// NOTE: This lets the tests of `clp-velox` compile. Those that use these functions only concern
// Velox, and don't run here.
namespace clp_velox {
struct QueryConfig {
    [[nodiscard]] auto preferredOutputBatchRows() const -> uint32_t { return 0; }

    [[nodiscard]] auto maxOutputBatchRows() const -> uint32_t { return 0; }

    [[nodiscard]] auto tableScanGetOutputTimeLimitMs() const -> uint32_t { return 0; }
};

[[nodiscard]] inline auto create_query_config([[maybe_unused]] uint32_t batch_rows) -> QueryConfig {
    return {};
}

[[nodiscard]] inline auto aggregate_archive(
        [[maybe_unused]] AggregationRequest const& request,
        [[maybe_unused]] int64_t memory_limit = 0
) -> AggregationResult {
    throw std::logic_error{"not available without Velox"};
}
}  // namespace clp_velox

#endif  // CLP_COLUMNS_TESTS_AGGREGATION_HPP
