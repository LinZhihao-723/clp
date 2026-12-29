#include "runtime.hpp"

#include <malloc.h>
#include <unistd.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <fstream>
#include <mutex>
#include <optional>
#include <variant>

#include <fmt/format.h>
#include <spdlog/common.h>
#include <spdlog/sinks/stdout_sinks.h>
#include <spdlog/spdlog.h>

#include <clp_columns/clp_columns.h>
#include <clp_velox/RunError.hpp>

using clp_velox::RunError;
using clp_velox::StatusCode;

namespace clp_columns {
namespace {
struct Uninitialized {};

struct Initialized {};

class Runtime {
public:
    // Static methods
    [[nodiscard]] static auto get() -> Runtime& {
        static Runtime runtime;
        return runtime;
    }

    // Delete copy constructor and assignment operator
    Runtime(Runtime const&) = delete;
    auto operator=(Runtime const&) -> Runtime& = delete;

    // Delete move constructor and assignment operator
    Runtime(Runtime&&) = delete;
    auto operator=(Runtime&&) -> Runtime& = delete;

    // Destructor
    ~Runtime() = default;

    // Methods
    auto initialize(std::optional<int32_t> log_level, uint64_t max_free_memory) -> void;

    auto require_initialized() -> void;

    auto release_free_memory() noexcept -> void;

private:
    // Constructors
    Runtime() = default;

    // Variables
    std::mutex m_mutex;
    std::variant<Uninitialized, Initialized, RunError> m_state;
    std::atomic_size_t m_max_free_memory{CLP_COLUMNS_UNCHANGED_MALLOC};
    // The resident memory at the initialization that wasn't in use as blocks of `malloc`.
    std::atomic_size_t m_other_memory{0};
};

/**
 * Sends all logs to stderr. The task executor uses stdout to talk to its parent process.
 *
 * @param log_level
 * @throws RunError with StatusCode::InvalidArgument if `log_level` is unknown.
 */
auto initialize_logging(int32_t log_level) -> void;

/**
 * Makes `malloc` keep memory for the next archive's tables. By default, it maps each large buffer
 * anew, and every page of it costs a page fault.
 *
 * @param max_free_memory
 * @throws RunError with StatusCode::InvalidArgument if `max_free_memory` is too large.
 * @throws RunError with StatusCode::Internal if `malloc` refuses the settings.
 */
auto initialize_malloc(uint64_t max_free_memory) -> void;

/**
 * @return The bytes of resident anonymous memory that aren't in use as blocks of `malloc`.
 */
[[nodiscard]] auto get_memory_outside_of_blocks() noexcept -> size_t;

auto Runtime::initialize(std::optional<int32_t> log_level, uint64_t max_free_memory) -> void {
    std::lock_guard const lock{m_mutex};
    if (std::holds_alternative<Uninitialized>(m_state)) {
        try {
            if (false == log_level.has_value()) {
                throw RunError{StatusCode::InvalidArgument, "invalid initialization options"};
            }
            initialize_logging(log_level.value());
            initialize_malloc(max_free_memory);
            m_other_memory = get_memory_outside_of_blocks();
            m_max_free_memory = max_free_memory;
            m_state = Initialized{};
        } catch (RunError const& e) {
            m_state = e;
        } catch (std::exception const& e) {
            m_state = RunError{
                    StatusCode::Internal,
                    fmt::format("failed to initialize: {}", e.what())
            };
        }
    }
    if (auto const* const error{std::get_if<RunError>(&m_state)}; nullptr != error) {
        throw RunError{*error};
    }
}

auto Runtime::require_initialized() -> void {
    std::lock_guard const lock{m_mutex};
    if (std::holds_alternative<Uninitialized>(m_state)) {
        throw RunError{StatusCode::NotInitialized, "clp_columns_init hasn't been called"};
    }
    if (auto const* const error{std::get_if<RunError>(&m_state)}; nullptr != error) {
        throw RunError{*error};
    }
}

auto Runtime::release_free_memory() noexcept -> void {
    auto const max_free_memory{m_max_free_memory.load()};
    if (CLP_COLUMNS_UNCHANGED_MALLOC == max_free_memory) {
        return;
    }
    if (get_memory_outside_of_blocks() > m_other_memory + max_free_memory) {
        static_cast<void>(malloc_trim(max_free_memory));
    }
}

auto initialize_logging(int32_t log_level) -> void {
    auto spdlog_level{spdlog::level::warn};
    switch (log_level) {
        case CLP_COLUMNS_LOG_INFO:
            spdlog_level = spdlog::level::info;
            break;
        case CLP_COLUMNS_LOG_WARNING:
            break;
        case CLP_COLUMNS_LOG_ERROR:
            spdlog_level = spdlog::level::err;
            break;
        default:
            throw RunError{
                    StatusCode::InvalidArgument,
                    fmt::format("unknown log level: {}", log_level)
            };
    }

    auto const logger{spdlog::stderr_logger_mt("clp_columns")};
    logger->set_level(spdlog_level);
    logger->set_pattern("%Y-%m-%dT%H:%M:%S.%e%z [%l] %v");
    spdlog::set_default_logger(logger);
}

auto initialize_malloc(uint64_t max_free_memory) -> void {
    if (CLP_COLUMNS_LIMIT_MAX_FREE_MEMORY < max_free_memory) {
        throw RunError{
                StatusCode::InvalidArgument,
                fmt::format(
                        "max_free_memory is {}, but it can be at most {} bytes",
                        max_free_memory,
                        CLP_COLUMNS_LIMIT_MAX_FREE_MEMORY
                )
        };
    }
    if (CLP_COLUMNS_UNCHANGED_MALLOC != max_free_memory) {
        auto const limit{static_cast<int>(max_free_memory)};
        if (0 == mallopt(M_MMAP_MAX, 0) || 0 == mallopt(M_TRIM_THRESHOLD, limit)
            || 0 == mallopt(M_TOP_PAD, limit))
        {
            throw RunError{StatusCode::Internal, "malloc refuses the limit for free memory"};
        }
    }
    auto const logger{spdlog::default_logger()};
    auto const level{logger->level()};
    logger->set_level(spdlog::level::info);
    logger->info("clp_columns max_free_memory: {} bytes", max_free_memory);
    logger->set_level(level);
}

auto get_memory_outside_of_blocks() noexcept -> size_t {
    size_t num_pages{0};
    size_t num_resident_pages{0};
    size_t num_shared_pages{0};
    std::ifstream{"/proc/self/statm"} >> num_pages >> num_resident_pages >> num_shared_pages;
    auto const num_resident_bytes{
            (num_resident_pages - num_shared_pages) * static_cast<size_t>(sysconf(_SC_PAGESIZE))
    };
    auto const num_bytes_in_use{mallinfo2().uordblks};
    return num_resident_bytes > num_bytes_in_use ? num_resident_bytes - num_bytes_in_use : 0;
}
}  // namespace

auto initialize(std::optional<int32_t> log_level, uint64_t max_free_memory) -> void {
    Runtime::get().initialize(log_level, max_free_memory);
}

auto require_initialized() -> void {
    Runtime::get().require_initialized();
}

auto release_free_memory() noexcept -> void {
    Runtime::get().release_free_memory();
}
}  // namespace clp_columns
