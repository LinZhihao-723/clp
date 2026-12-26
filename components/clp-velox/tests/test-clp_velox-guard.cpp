#include <array>
#include <cstdint>
#include <new>
#include <stdexcept>
#include <string>
#include <string_view>

#include <catch2/catch_test_macros.hpp>
#include <velox/common/base/Exceptions.h>
#include <velox/common/base/VeloxException.h>

#include <clp_velox/clp_velox.h>
#include <clp_velox/guard.hpp>
#include <clp_velox/RunError.hpp>

extern "C" auto get_abi_version_from_c() -> uint32_t;

// NOLINTBEGIN(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers): test data
namespace clp_velox::tests {
namespace {
/**
 * @param message
 * @param capacity
 * @return What `write_error` stores in a buffer of the given capacity.
 */
[[nodiscard]] auto write_to_buffer(std::string_view message, uint64_t capacity) -> std::string;

auto write_to_buffer(std::string_view message, uint64_t capacity) -> std::string {
    std::array<char, 64> buffer{};
    buffer.fill('#');
    clp_velox_error error{.message = buffer.data(), .capacity = capacity, .size = 42};
    write_error(message, &error);
    REQUIRE((error.size <= capacity));
    REQUIRE(('#' == buffer.at(error.size)));
    return {buffer.data(), error.size};
}
}  // namespace

TEST_CASE("clp_velox-guard-exceptions", "[clp_velox][errors]") {
    std::array<char, 1024> buffer{};
    clp_velox_error error{.message = buffer.data(), .capacity = buffer.size(), .size = 0};
    auto const get_message{[&] { return std::string{buffer.data(), error.size}; }};

    REQUIRE((CLP_VELOX_OK == run_guarded(&error, [] {})));
    REQUIRE(get_message().empty());
    REQUIRE((CLP_VELOX_UNSUPPORTED == run_guarded(&error, [] {
                 throw RunError{StatusCode::Unsupported, "a message"};
             })));
    REQUIRE(("a message" == get_message()));
    REQUIRE((CLP_VELOX_OUT_OF_MEMORY == run_guarded(&error, [] { throw std::bad_alloc{}; })));
    REQUIRE((CLP_VELOX_INTERNAL == run_guarded(&error, [] {
                 throw std::runtime_error{"another message"};
             })));
    REQUIRE(("another message" == get_message()));
    REQUIRE((CLP_VELOX_INTERNAL == run_guarded(&error, [] { throw 42; })));
    REQUIRE_FALSE(get_message().empty());
    REQUIRE((CLP_VELOX_NUMERIC_OVERFLOW == run_guarded(&error, [] {
                 VELOX_ARITHMETIC_ERROR("overflow");
             })));
    REQUIRE(("overflow" == get_message()));
    REQUIRE((CLP_VELOX_OUT_OF_MEMORY == run_guarded(&error, [] {
                 _VELOX_THROW(
                         facebook::velox::VeloxRuntimeError,
                         facebook::velox::error_source::kErrorSourceRuntime.c_str(),
                         facebook::velox::error_code::kMemCapExceeded.c_str(),
                         true,
                         "too much"
                 );
             })));
    REQUIRE((CLP_VELOX_INTERNAL == run_guarded(&error, [] { VELOX_USER_FAIL("a user error"); })));
    REQUIRE((CLP_VELOX_INTERNAL == run_guarded(nullptr, [] { VELOX_FAIL("a failure"); })));
}

TEST_CASE("clp_velox-guard-error_buffer", "[clp_velox][errors]") {
    REQUIRE(("abc" == write_to_buffer("abc", 5)));
    REQUIRE(("abcde" == write_to_buffer("abcde", 5)));
    REQUIRE(("abcde" == write_to_buffer("abcdef", 5)));
    REQUIRE(("abcd" == write_to_buffer("abcd\u00e9f", 5)));
    REQUIRE(("abc\u00e9" == write_to_buffer("abc\u00e9f", 5)));
    REQUIRE(("abc" == write_to_buffer("abc\U0001f600", 5)));
    REQUIRE(write_to_buffer("\U0001f600", 3).empty());
    REQUIRE(write_to_buffer("abc", 0).empty());
    REQUIRE(("abc" == write_to_buffer("abc\n", 5)));

    clp_velox_error error{.message = nullptr, .capacity = 0, .size = 42};
    write_error("abc", &error);
    REQUIRE((0 == error.size));
    write_error("abc", nullptr);
}

TEST_CASE("clp_velox-interface-version", "[clp_velox]") {
    REQUIRE((CLP_VELOX_ABI_VERSION == clp_velox_abi_version()));
    REQUIRE((CLP_VELOX_ABI_VERSION == get_abi_version_from_c()));
    auto const [data, size]{clp_velox_build_info()};
    std::string_view const build_info{data, size};
    REQUIRE(build_info.starts_with("clp "));
    REQUIRE((std::string_view::npos != build_info.find(", velox ")));
    REQUIRE((std::string_view::npos == build_info.find("unknown")));
}
}  // namespace clp_velox::tests

// NOLINTEND(cppcoreguidelines-avoid-magic-numbers,readability-magic-numbers)
