#ifndef CLP_VELOX_AGGREGATION_HPP
#define CLP_VELOX_AGGREGATION_HPP

#include <cstdint>

#include <velox/core/QueryConfig.h>

#include <clp_velox/types.hpp>

namespace clp_velox {
// 256 MiB
constexpr int64_t cDefaultMemoryLimit{256LL * 1024 * 1024};

/**
 * @param batch_rows The number of rows in a full batch.
 * @return The settings of the Velox queries that aggregate archives.
 */
[[nodiscard]] auto create_query_config(uint32_t batch_rows) -> facebook::velox::core::QueryConfig;

/**
 * Computes the partial aggregates of one archive on the calling thread.
 *
 * @param request A validated request.
 * @param memory_limit The number of bytes that Velox may allocate. Memory allocated by `clp_s`
 * isn't counted.
 * @return One value for each of the request's aggregates, and statistics without the total time.
 * @throws RunError if the archive can't be read or doesn't support the request.
 * @throws facebook::velox::VeloxException if Velox fails.
 */
[[nodiscard]] auto
aggregate_archive(AggregationRequest const& request, int64_t memory_limit = cDefaultMemoryLimit)
        -> AggregationResult;
}  // namespace clp_velox

#endif  // CLP_VELOX_AGGREGATION_HPP
