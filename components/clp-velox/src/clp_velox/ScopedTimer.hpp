#ifndef CLP_VELOX_SCOPEDTIMER_HPP
#define CLP_VELOX_SCOPEDTIMER_HPP

#include <chrono>
#include <cstdint>
#include <ctime>

namespace clp_velox {
/**
 * @return The time of `CLOCK_MONOTONIC_RAW`, whose rate is never adjusted.
 */
[[nodiscard]] inline auto get_raw_nanos() -> uint64_t {
    constexpr uint64_t cNanosPerSecond{1'000'000'000};
    timespec time{};
    // NOTE: This can't fail, since Linux has had this clock since 2.6.28.
    static_cast<void>(clock_gettime(CLOCK_MONOTONIC_RAW, &time));
    return static_cast<uint64_t>(time.tv_sec) * cNanosPerSecond
           + static_cast<uint64_t>(time.tv_nsec);
}

/**
 * Adds the time between its construction and destruction to a counter.
 */
class ScopedTimer {
public:
    // Constructors
    explicit ScopedTimer(uint64_t& nanos) : m_nanos{&nanos}, m_begin{get_raw_nanos()} {}

    // Delete copy constructor and assignment operator
    ScopedTimer(ScopedTimer const&) = delete;
    auto operator=(ScopedTimer const&) -> ScopedTimer& = delete;

    // Delete move constructor and assignment operator
    ScopedTimer(ScopedTimer&&) = delete;
    auto operator=(ScopedTimer&&) -> ScopedTimer& = delete;

    // Destructor
    ~ScopedTimer() { *m_nanos += get_raw_nanos() - m_begin; }

private:
    // Variables
    uint64_t* m_nanos;
    uint64_t m_begin;
};

/**
 * Converts durations that Velox measured with `std::chrono::steady_clock` to the clock of
 * `ScopedTimer`. The kernel may adjust the rate of the former, by more than 5 % under WSL2.
 */
class SteadyClockConverter {
public:
    // Methods
    /**
     * @param steady_nanos A duration that was measured since the construction.
     * @return The duration by `CLOCK_MONOTONIC_RAW`, with the average ratio since the construction.
     */
    [[nodiscard]] auto to_raw_nanos(uint64_t steady_nanos) const -> uint64_t {
        std::chrono::duration<double, std::nano> const steady_elapsed{
                std::chrono::steady_clock::now() - m_steady_begin
        };
        auto const raw_elapsed{static_cast<double>(get_raw_nanos() - m_raw_begin)};
        if (0 >= steady_elapsed.count()) {
            return steady_nanos;
        }
        return static_cast<uint64_t>(
                static_cast<double>(steady_nanos) * (raw_elapsed / steady_elapsed.count())
        );
    }

private:
    // Variables
    std::chrono::steady_clock::time_point m_steady_begin{std::chrono::steady_clock::now()};
    uint64_t m_raw_begin{get_raw_nanos()};
};
}  // namespace clp_velox

#endif  // CLP_VELOX_SCOPEDTIMER_HPP
