#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cstdio>
#include <iostream>

#include <catch2/catch_session.hpp>

/**
 * Runs the tests with a file as stdout, since the library must never write to its caller's stdout.
 *
 * @param argc
 * @param argv
 * @return 0 if all tests passed and stdout is empty.
 */
auto main(int argc, char** argv) -> int {
    Catch::Session session;
    session.configData().defaultOutputFilename = "%stderr";
    if (auto const return_code{session.applyCommandLine(argc, argv)}; 0 != return_code) {
        return return_code;
    }

    auto const stdout_fd{memfd_create("stdout", 0)};
    if (0 > stdout_fd || 0 > dup2(stdout_fd, STDOUT_FILENO)) {
        std::cerr << "failed to redirect stdout\n";
        return 1;
    }

    auto const num_failed{session.run()};

    std::cout.flush();
    static_cast<void>(std::fflush(stdout));
    struct stat stdout_stat{};
    if (0 != fstat(STDOUT_FILENO, &stdout_stat) || 0 != stdout_stat.st_size) {
        std::cerr << "FAILED: " << stdout_stat.st_size << " bytes were written to stdout\n";
        return 1;
    }
    return 0 == num_failed ? 0 : 1;
}
