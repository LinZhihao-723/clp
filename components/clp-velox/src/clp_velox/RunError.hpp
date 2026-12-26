#ifndef CLP_VELOX_RUNERROR_HPP
#define CLP_VELOX_RUNERROR_HPP

#include <cstdint>
#include <stdexcept>
#include <string>

#include <clp_velox/clp_velox.h>

namespace clp_velox {
enum class StatusCode : uint8_t {
    InvalidArgument = CLP_VELOX_INVALID_ARGUMENT,
    InvalidQuery = CLP_VELOX_INVALID_QUERY,
    Unsupported = CLP_VELOX_UNSUPPORTED,
    ArchiveRead = CLP_VELOX_ARCHIVE_READ,
    NumericOverflow = CLP_VELOX_NUMERIC_OVERFLOW,
    OutOfMemory = CLP_VELOX_OUT_OF_MEMORY,
    Internal = CLP_VELOX_INTERNAL,
    NotInitialized = CLP_VELOX_NOT_INITIALIZED
};

/**
 * An error that is reported to the caller of the C interface with its status code and message.
 */
class RunError : public std::runtime_error {
public:
    // Constructors
    RunError(StatusCode code, std::string const& message)
            : std::runtime_error{message},
              m_code{code} {}

    // Default copy constructor and assignment operator
    RunError(RunError const&) = default;
    auto operator=(RunError const&) -> RunError& = default;

    // Default move constructor and assignment operator
    RunError(RunError&&) noexcept = default;
    auto operator=(RunError&&) noexcept -> RunError& = default;

    // Destructor
    ~RunError() override = default;

    // Methods
    [[nodiscard]] auto get_code() const -> StatusCode { return m_code; }

private:
    // Variables
    StatusCode m_code;
};
}  // namespace clp_velox

#endif  // CLP_VELOX_RUNERROR_HPP
