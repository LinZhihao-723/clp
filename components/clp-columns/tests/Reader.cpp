#include "Reader.hpp"

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>
#include <stdexcept>
#include <string>
#include <vector>

#include <clp_columns/clp_columns.h>

namespace clp_columns::tests {
namespace {
constexpr size_t cMessageCapacity{1024};

[[nodiscard]] auto compare(int64_t left, int32_t comparison, int64_t right) -> bool {
    switch (comparison) {
        case CLP_COLUMNS_EQ:
            return left == right;
        case CLP_COLUMNS_NE:
            return left != right;
        case CLP_COLUMNS_LT:
            return left < right;
        case CLP_COLUMNS_LE:
            return left <= right;
        case CLP_COLUMNS_GT:
            return left > right;
        case CLP_COLUMNS_GE:
            return left >= right;
        default:
            throw std::logic_error{"unknown comparison"};
    }
}

/**
 * @param reader
 * @param nodes Starts with the condition's nodes. Returns the nodes behind them.
 * @param row_idx
 * @return The condition's value.
 */
[[nodiscard]] auto
evaluate(Reader const& reader, std::span<clp_columns_condition_node const>& nodes, size_t row_idx)
        -> bool {
    if (nodes.empty()) {
        throw std::logic_error{"a condition has too few nodes"};
    }
    auto const& node{nodes.front()};
    nodes = nodes.subspan(1);
    switch (node.kind) {
        case CLP_COLUMNS_NODE_AND:
        case CLP_COLUMNS_NODE_OR: {
            if (2 > node.num_operands) {
                throw std::logic_error{"an operator has too few operands"};
            }
            auto const is_and{CLP_COLUMNS_NODE_AND == node.kind};
            auto result{is_and};
            for (uint32_t i{0}; i < node.num_operands; ++i) {
                auto const operand{evaluate(reader, nodes, row_idx)};
                result = is_and ? (result && operand) : (result || operand);
            }
            return result;
        }
        case CLP_COLUMNS_NODE_NOT:
            if (1 != node.num_operands) {
                throw std::logic_error{"NOT doesn't have one operand"};
            }
            return false == evaluate(reader, nodes, row_idx);
        case CLP_COLUMNS_NODE_COMPARE_INTEGER: {
            if (false == reader.has_column(node.column)) {
                throw std::logic_error{"a condition refers to a missing column"};
            }
            auto const type{reader.get_layout().column_types[node.column]};
            if (CLP_COLUMNS_COLUMN_BOOLEAN == type) {
                return compare(
                        reader.get_values<uint8_t>(node.column)[row_idx],
                        node.comparison,
                        node.value
                );
            }
            if (CLP_COLUMNS_COLUMN_FLOAT64 == type) {
                throw std::logic_error{"an integer comparison refers to a float"};
            }
            return compare(
                    reader.get_values<int64_t>(node.column)[row_idx],
                    node.comparison,
                    node.value
            );
        }
        case CLP_COLUMNS_NODE_FLOAT64_RANGE: {
            if (false == reader.has_column(node.column)
                || CLP_COLUMNS_COLUMN_FLOAT64 != reader.get_layout().column_types[node.column])
            {
                throw std::logic_error{"a range doesn't refer to a float"};
            }
            auto const value{reader.get_values<double>(node.column)[row_idx]};
            return node.low <= value && value <= node.high;
        }
        default:
            throw std::logic_error{"unknown kind of node"};
    }
}
}  // namespace

auto Reader::open(clp_columns_request const& request) -> Status {
    std::array<char, cMessageCapacity> message{};
    clp_columns_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    auto const code{clp_columns_open(&request, &m_reader, &m_layout, &error)};
    if ((CLP_COLUMNS_OK == code) != (nullptr != m_reader)) {
        throw std::logic_error{"the reader doesn't fit the status"};
    }
    if (CLP_COLUMNS_OK == code) {
        m_arrays.assign(m_layout.num_columns, {});
    }
    return {.code = code, .message = {message.data(), error.size}};
}

auto Reader::next(uint64_t max_rows) -> Status {
    release();
    return next_into(max_rows, m_arrays);
}

auto Reader::next_into(uint64_t max_rows, std::span<ArrowArray> arrays) -> Status {
    std::array<char, cMessageCapacity> message{};
    clp_columns_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    auto const code{clp_columns_next_batch(
            m_reader,
            max_rows,
            &m_batch,
            arrays.data(),
            arrays.size(),
            &error
    )};
    return {.code = code, .message = {message.data(), error.size}};
}

auto Reader::get_key_texts(std::span<int64_t const> ids, std::vector<std::string>& texts)
        -> Status {
    std::array<char, cMessageCapacity> message{};
    clp_columns_error error{.message = message.data(), .capacity = message.size(), .size = 0};
    clp_columns_key_texts raw_texts{};
    auto const code{
            clp_columns_get_key_texts(m_reader, ids.data(), ids.size(), &raw_texts, &error)
    };
    texts.clear();
    if (CLP_COLUMNS_OK == code) {
        for (size_t i{0}; i < ids.size(); ++i) {
            texts.emplace_back(
                    raw_texts.data + raw_texts.offsets[i],
                    raw_texts.offsets[i + 1] - raw_texts.offsets[i]
            );
        }
    }
    return {.code = code, .message = {message.data(), error.size}};
}

auto Reader::release() -> void {
    for (auto& array : m_arrays) {
        if (nullptr != array.release) {
            array.release(&array);
            if (nullptr != array.release) {
                throw std::logic_error{"an array isn't marked as released"};
            }
        }
    }
}

auto Reader::close() -> void {
    clp_columns_close(m_reader);
    m_reader = nullptr;
}

auto Reader::matches(size_t row_idx) const -> bool {
    auto const& condition{m_layout.conditions[m_batch.condition]};
    std::span<clp_columns_condition_node const> nodes{condition.nodes, condition.num_nodes};
    if (nodes.empty()) {
        return true;
    }
    auto const result{evaluate(*this, nodes, row_idx)};
    if (false == nodes.empty()) {
        throw std::logic_error{"a condition has too many nodes"};
    }
    return result;
}

auto Reader::get_stats() const -> clp_columns_stats {
    clp_columns_stats stats{};
    clp_columns_get_stats(m_reader, &stats);
    return stats;
}
}  // namespace clp_columns::tests
