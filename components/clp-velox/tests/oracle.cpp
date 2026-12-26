#include "oracle.hpp"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <limits>
#include <span>
#include <stdexcept>
#include <variant>
#include <vector>

#include <boost/multiprecision/cpp_int.hpp>

#include <clp_velox/types.hpp>

namespace clp_velox::tests {
namespace {
using boost::multiprecision::cpp_int;

/**
 * @param value A finite number.
 * @return The value as an exact multiple of the smallest positive double.
 */
[[nodiscard]] auto to_exact_multiple(double value) -> cpp_int;

auto to_exact_multiple(double value) -> cpp_int {
    constexpr int cMantissaBits{std::numeric_limits<double>::digits};
    constexpr int cMinExponent{std::numeric_limits<double>::min_exponent - cMantissaBits};

    int exponent{};
    auto const mantissa{std::frexp(value, &exponent)};
    cpp_int const result{static_cast<int64_t>(std::ldexp(mantissa, cMantissaBits))};
    auto const shift{exponent - cMantissaBits - cMinExponent};
    if (0 <= shift) {
        return result << shift;
    }
    return result >> -shift;
}
}  // namespace

auto aggregate_integers(int64_t num_events, std::span<int64_t const> values) -> std::vector<Value> {
    if (values.empty()) {
        return {num_events, int64_t{0}, std::monostate{}, std::monostate{}, std::monostate{}};
    }
    cpp_int sum{0};
    for (auto const value : values) {
        sum += value;
    }
    if (std::numeric_limits<int64_t>::min() > sum || std::numeric_limits<int64_t>::max() < sum) {
        throw std::out_of_range{"the sum doesn't fit in an int64_t"};
    }
    return {num_events,
            static_cast<int64_t>(values.size()),
            static_cast<int64_t>(sum),
            *std::ranges::min_element(values),
            *std::ranges::max_element(values)};
}

auto is_accurate_sum(double sum, std::span<double const> values) -> bool {
    constexpr int cMaxErrorPercent{101};
    constexpr int cPercent{100};

    if (false == std::isfinite(sum)) {
        return false;
    }
    cpp_int exact_sum{0};
    cpp_int absolute_sum{0};
    for (auto const value : values) {
        auto const multiple{to_exact_multiple(value)};
        exact_sum += multiple;
        absolute_sum += abs(multiple);
    }
    // |error| <= (n - 1) * 2^-53 * sum(|x|) * 1.01
    cpp_int const error{abs(to_exact_multiple(sum) - exact_sum)};
    cpp_int const max_error{(values.size() - 1) * absolute_sum * cMaxErrorPercent};
    return ((error * cPercent) << std::numeric_limits<double>::digits) <= max_error;
}
}  // namespace clp_velox::tests
