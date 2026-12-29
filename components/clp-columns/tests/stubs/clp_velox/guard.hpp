#ifndef CLP_COLUMNS_TESTS_GUARD_HPP
#define CLP_COLUMNS_TESTS_GUARD_HPP

#include <cstdint>

#include <clp_velox/clp_velox.h>

namespace clp_velox {
template <typename FunctionType>
[[nodiscard]] auto
run_guarded([[maybe_unused]] clp_velox_error* error, FunctionType const& function) -> int32_t {
    function();
    return CLP_VELOX_OK;
}
}  // namespace clp_velox

#endif  // CLP_COLUMNS_TESTS_GUARD_HPP
