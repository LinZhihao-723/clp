#include <sys/syscall.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <ctime>
#include <string>
#include <thread>
#include <vector>

#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <fmt/format.h>

#include <clp_velox/clp_velox.h>
#include <clp_velox/types.hpp>

#include "test_utils.hpp"

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace {
constexpr int64_t cNanosPerSecond{1'000'000'000};

// How much faster than real time `CLOCK_MONOTONIC` runs after `fast_clock_begin`, if that isn't 0.
constexpr int64_t cFastClockRate{1000};
// NOLINTNEXTLINE(cppcoreguidelines-avoid-non-const-global-variables): used by `clock_gettime`.
std::atomic_int64_t fast_clock_begin{0};

[[nodiscard]] auto get_real_nanos(clockid_t clock_id) -> int64_t {
    timespec time{};
    static_cast<void>(syscall(SYS_clock_gettime, clock_id, &time));
    return time.tv_sec * cNanosPerSecond + time.tv_nsec;
}

/**
 * Speeds up `CLOCK_MONOTONIC` for the whole process while it exists.
 */
class FastMonotonicClock {
public:
    // Constructors
    FastMonotonicClock() { fast_clock_begin = get_real_nanos(CLOCK_MONOTONIC); }

    // Delete copy constructor and assignment operator
    FastMonotonicClock(FastMonotonicClock const&) = delete;
    auto operator=(FastMonotonicClock const&) -> FastMonotonicClock& = delete;

    // Delete move constructor and assignment operator
    FastMonotonicClock(FastMonotonicClock&&) = delete;
    auto operator=(FastMonotonicClock&&) -> FastMonotonicClock& = delete;

    // Destructor
    ~FastMonotonicClock() { fast_clock_begin = 0; }
};
}  // namespace

/**
 * Replaces the function of the C library, also for `std::chrono` and Velox.
 */
extern "C" auto clock_gettime(clockid_t clock_id, timespec* time) noexcept -> int {
    if (auto const return_code{static_cast<int>(syscall(SYS_clock_gettime, clock_id, time))};
        0 != return_code)
    {
        return return_code;
    }
    if (int64_t const begin{fast_clock_begin}; CLOCK_MONOTONIC == clock_id && 0 != begin) {
        auto const now{time->tv_sec * cNanosPerSecond + time->tv_nsec};
        auto const fast_now{begin + ((now - begin) * cFastClockRate)};
        time->tv_sec = fast_now / cNanosPerSecond;
        time->tv_nsec = fast_now % cNanosPerSecond;
    }
    return 0;
}

namespace clp_velox::tests {
TEST_CASE("clp_velox-timers-clock_rate", "[clp_velox][stats]") {
    std::vector<std::string> events;
    for (int64_t i{0}; i < 50'000; ++i) {
        events.emplace_back(fmt::format(R"({{"x":{}}})", i));
    }
    TestArchive const archive{events};
    auto query{create_query(archive.get_path(), "x", ColumnType::Int64)};
    query.kql = "x >= 100";
    query.filter_rows_in_clp_s = GENERATE(false, true);

    FastMonotonicClock const fast_clock;
    auto const steady_begin{std::chrono::steady_clock::now()};
    auto const raw_begin{get_real_nanos(CLOCK_MONOTONIC_RAW)};
    auto const outcome{run(query)};
    std::this_thread::sleep_for(std::chrono::milliseconds{1});
    auto const raw_elapsed{static_cast<uint64_t>(get_real_nanos(CLOCK_MONOTONIC_RAW) - raw_begin)};

    // Otherwise the clock wasn't replaced, and the test would show nothing.
    REQUIRE(
            (std::chrono::steady_clock::now() - steady_begin
             > std::chrono::nanoseconds{raw_elapsed} * (cFastClockRate / 2))
    );

    REQUIRE((CLP_VELOX_OK == outcome.status));
    REQUIRE((49'900 == outcome.stats.num_rows_matched));
    REQUIRE((0 < outcome.stats.filter_nanos));
    REQUIRE((0 < outcome.stats.aggregation_nanos));
    REQUIRE((outcome.stats.total_nanos <= raw_elapsed));
    REQUIRE(
            (outcome.stats.open_nanos + outcome.stats.table_nanos + outcome.stats.filter_nanos
                     + outcome.stats.column_nanos + outcome.stats.aggregation_nanos
             <= outcome.stats.total_nanos)
    );
}
}  // namespace clp_velox::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
