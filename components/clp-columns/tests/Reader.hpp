#ifndef CLP_COLUMNS_TESTS_READER_HPP
#define CLP_COLUMNS_TESTS_READER_HPP

#include <cstddef>
#include <cstdint>
#include <span>
#include <string>
#include <vector>

#include <clp_columns/clp_columns.h>

namespace clp_columns::tests {
struct Status {
    int32_t code{};
    std::string message;
};

/**
 * Owns a `clp_columns_reader` and the arrays of its last batch.
 */
class Reader {
public:
    // Constructors
    Reader() = default;

    // Delete copy constructor and assignment operator
    Reader(Reader const&) = delete;
    auto operator=(Reader const&) -> Reader& = delete;

    // Delete move constructor and assignment operator
    Reader(Reader&&) = delete;
    auto operator=(Reader&&) -> Reader& = delete;

    // Destructor
    ~Reader() {
        release();
        close();
    }

    // Methods
    [[nodiscard]] auto open(clp_columns_request const& request) -> Status;

    /**
     * Releases the arrays of the last batch and reads the next one.
     *
     * @param max_rows
     * @return The call's status.
     */
    [[nodiscard]] auto next(uint64_t max_rows) -> Status;

    /**
     * Reads the next batch into other arrays.
     *
     * @param max_rows
     * @param arrays
     * @return The call's status.
     */
    [[nodiscard]] auto next_into(uint64_t max_rows, std::span<ArrowArray> arrays) -> Status;

    /**
     * @param ids
     * @param texts Returns the texts of the IDs.
     * @return The call's status.
     */
    [[nodiscard]] auto
    get_key_texts(std::span<int64_t const> ids, std::vector<std::string>& texts) -> Status;

    auto release() -> void;

    auto close() -> void;

    /**
     * @param row_idx The index of a row in the last batch.
     * @return Whether the row matches the condition of its table.
     */
    [[nodiscard]] auto matches(size_t row_idx) const -> bool;

    [[nodiscard]] auto has_column(size_t column_idx) const -> bool {
        return nullptr != m_arrays.at(column_idx).release;
    }

    template <typename ValueType>
    [[nodiscard]] auto get_values(size_t column_idx) const -> std::span<ValueType const> {
        auto const& array{m_arrays.at(column_idx)};
        return {static_cast<ValueType const*>(array.buffers[1]), static_cast<size_t>(array.length)};
    }

    [[nodiscard]] auto get_layout() const -> clp_columns_layout const& { return m_layout; }

    [[nodiscard]] auto get_batch() const -> clp_columns_batch const& { return m_batch; }

    [[nodiscard]] auto get_arrays() -> std::vector<ArrowArray>& { return m_arrays; }

    [[nodiscard]] auto get_stats() const -> clp_columns_stats;

private:
    // Variables
    clp_columns_reader* m_reader{nullptr};
    clp_columns_layout m_layout{};
    clp_columns_batch m_batch{};
    std::vector<ArrowArray> m_arrays;
};
}  // namespace clp_columns::tests

#endif  // CLP_COLUMNS_TESTS_READER_HPP
