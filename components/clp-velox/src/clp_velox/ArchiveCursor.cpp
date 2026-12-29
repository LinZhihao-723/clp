#include "ArchiveCursor.hpp"

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <memory>
#include <new>
#include <span>
#include <sstream>
#include <string>
#include <string_view>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include <fmt/format.h>

#include <clp_s/ArchiveReader.hpp>
#include <clp_s/ColumnReader.hpp>
#include <clp_s/Defs.hpp>
#include <clp_s/InputConfig.hpp>
#include <clp_s/SchemaReader.hpp>
#include <clp_s/search/AddTimestampConditions.hpp>
#include <clp_s/search/ast/ColumnDescriptor.hpp>
#include <clp_s/search/ast/EmptyExpr.hpp>
#include <clp_s/search/ast/Expression.hpp>
#include <clp_s/search/ast/Literal.hpp>
#include <clp_s/search/ast/SearchUtils.hpp>
#include <clp_s/search/ast/SetTimestampLiteralPrecision.hpp>
#include <clp_s/search/ast/TimestampLiteral.hpp>
#include <clp_s/search/EvaluateRangeIndexFilters.hpp>
#include <clp_s/search/EvaluateTimestampIndex.hpp>
#include <clp_s/search/kql/kql.hpp>
#include <clp_s/search/Projection.hpp>
#include <clp_s/search/QueryRunner.hpp>
#include <clp_s/search/SchemaMatch.hpp>
#include <clp_s/TraceableException.hpp>
#include <clp_s/Utils.hpp>
#include <clp_velox/clp_velox.h>
#include <clp_velox/row_filter.hpp>
#include <clp_velox/RunError.hpp>
#include <clp_velox/ScopedTimer.hpp>
#include <clp_velox/types.hpp>

using clp_s::ArchiveReader;
using clp_s::BaseColumnReader;
using clp_s::EvaluatedValue;
using clp_s::search::ast::ColumnDescriptor;
using clp_s::search::ast::EmptyExpr;
using clp_s::search::ast::Expression;
using clp_s::search::ast::literal_type_bitmask_t;
using clp_s::search::ast::LiteralType;
using clp_s::search::EvaluateTimestampIndex;
using clp_s::search::Projection;
using clp_s::search::QueryRunner;
using clp_s::search::SchemaMatch;

namespace clp_velox {
namespace {
/**
 * Captures a table's column readers, which `clp_s::SchemaReader` only gives to a filter.
 */
class ColumnMapCapture final : public clp_s::FilterClass {
public:
    // Constructors
    ColumnMapCapture() = default;

    // Delete copy constructor and assignment operator
    ColumnMapCapture(ColumnMapCapture const&) = delete;
    auto operator=(ColumnMapCapture const&) -> ColumnMapCapture& = delete;

    // Delete move constructor and assignment operator
    ColumnMapCapture(ColumnMapCapture&&) = delete;
    auto operator=(ColumnMapCapture&&) -> ColumnMapCapture& = delete;

    // Destructor
    ~ColumnMapCapture() = default;

    // Methods implementing `clp_s::FilterClass`
    auto init(
            [[maybe_unused]] clp_s::SchemaReader* reader,
            [[maybe_unused]] std::vector<BaseColumnReader*> const& column_readers
    ) -> void override {}

    auto init(
            [[maybe_unused]] clp_s::SchemaReader* reader,
            std::unordered_map<int32_t, BaseColumnReader*> const& column_map
    ) -> void override {
        m_column_map = &column_map;
    }

    auto filter([[maybe_unused]] uint64_t cur_message) -> bool override { return false; }

    // Methods
    /**
     * @param node_id
     * @return The node's column reader, or nullptr if there is none.
     */
    [[nodiscard]] auto find(int32_t node_id) const -> BaseColumnReader* {
        if (nullptr == m_column_map) {
            return nullptr;
        }
        auto const it{m_column_map->find(node_id)};
        return m_column_map->end() == it ? nullptr : it->second;
    }

private:
    // Variables
    std::unordered_map<int32_t, BaseColumnReader*> const* m_column_map{nullptr};
};

[[nodiscard]] auto is_empty(std::shared_ptr<Expression> const& expr) -> bool;

/**
 * Runs a step whose failures are mistakes in the query.
 *
 * @tparam StepType
 * @param step
 * @param failure What a failure means, for the error message.
 * @return Forwards `step`'s return value.
 * @throws RunError with StatusCode::InvalidQuery if `step` throws another exception than those
 * below.
 * @throws std::bad_alloc if `step` throws it.
 * @throws ArchiveReader::OperationFailed if `step` throws it.
 */
template <typename StepType>
[[nodiscard]] auto run_query_step(StepType const& step, std::string_view failure = "invalid query")
        -> decltype(step());

/**
 * @param query
 * @return The query's search AST.
 * @throws RunError with StatusCode::InvalidQuery if the query can't be parsed.
 */
[[nodiscard]] auto parse_query(std::string const& query) -> std::shared_ptr<Expression>;

/**
 * Applies the steps of a `clp-s` search that come before schema matching.
 *
 * @param scan
 * @param archive_reader
 * @param expr
 * @return The resulting search AST, or nullptr if nothing in the archive can match.
 * @throws RunError with StatusCode::Unsupported if there is a time range but the archive has no
 * authoritative timestamp column.
 * @throws RunError with StatusCode::InvalidQuery if a search with `clp-s` refuses the query.
 */
[[nodiscard]] auto narrow_query(
        ArchiveScan const& scan,
        ArchiveReader& archive_reader,
        std::shared_ptr<Expression> expr
) -> std::shared_ptr<Expression>;

[[nodiscard]] auto get_literal_type(ColumnType type) -> literal_type_bitmask_t;

auto is_empty(std::shared_ptr<Expression> const& expr) -> bool {
    return nullptr != std::dynamic_pointer_cast<EmptyExpr>(expr);
}

template <typename StepType>
auto run_query_step(StepType const& step, std::string_view failure) -> decltype(step()) {
    try {
        return step();
    } catch (std::bad_alloc const&) {
        throw;
    } catch (ArchiveReader::OperationFailed const&) {
        throw;
    } catch (std::exception const& e) {
        throw RunError{StatusCode::InvalidQuery, fmt::format("{}: {}", failure, e.what())};
    }
}

auto parse_query(std::string const& query) -> std::shared_ptr<Expression> {
    std::istringstream stream{query};
    auto expr{run_query_step([&] { return clp_s::search::kql::parse_kql_expression(stream); })};
    if (nullptr == expr) {
        throw RunError{
                StatusCode::InvalidQuery,
                fmt::format("the query isn't a valid KQL expression: {}", query)
        };
    }
    return expr;
}

auto narrow_query(
        ArchiveScan const& scan,
        ArchiveReader& archive_reader,
        std::shared_ptr<Expression> expr
) -> std::shared_ptr<Expression> {
    auto const timestamp_dict{archive_reader.get_timestamp_dictionary()};
    auto const timestamp_column{timestamp_dict->get_authoritative_timestamp_tokenized_column()};
    if ((scan.begin_millisecs.has_value() || scan.end_millisecs.has_value())
        && false == timestamp_column.has_value())
    {
        throw RunError{
                StatusCode::Unsupported,
                "the request has a time range, but the archive has no authoritative timestamp"
                " column"
        };
    }
    clp_s::search::AddTimestampConditions add_timestamp_conditions{
            timestamp_column,
            scan.begin_millisecs,
            scan.end_millisecs
    };
    expr = add_timestamp_conditions.run(expr);

    expr = run_query_step([&] { return clp_s::search::ast::preprocess_query(expr); });
    if (is_empty(expr)) {
        throw RunError{
                StatusCode::InvalidQuery,
                fmt::format(
                        "the query compares a column with a value in a way that no type of column"
                        " supports: {}",
                        scan.query
                )
        };
    }

    clp_s::search::EvaluateRangeIndexFilters evaluate_range_index_filters{
            archive_reader.get_range_index(),
            false == scan.ignore_case
    };
    expr = evaluate_range_index_filters.run(expr);
    if (is_empty(expr)) {
        return nullptr;
    }

    EvaluateTimestampIndex evaluate_timestamp_index{timestamp_dict};
    if (EvaluatedValue::False == evaluate_timestamp_index.run(expr)) {
        return nullptr;
    }

    if (archive_reader.has_deprecated_timestamp_format()) {
        clp_s::search::ast::SetTimestampLiteralPrecision set_timestamp_literal_precision{
                clp_s::search::ast::TimestampLiteral::Precision::Milliseconds
        };
        expr = set_timestamp_literal_precision.run(expr);
    }
    return expr;
}

auto get_literal_type(ColumnType type) -> literal_type_bitmask_t {
    switch (type) {
        case ColumnType::Int64:
            return LiteralType::IntegerT;
        case ColumnType::Float64:
            return LiteralType::FloatT;
        case ColumnType::Timestamp:
            return LiteralType::TimestampT;
        case ColumnType::StringKey:
            return LiteralType::StringT;
        default:
            break;
    }
    throw RunError{StatusCode::Internal, "unknown column type"};
}
}  // namespace

auto ArchiveCursor::open(
        ArchiveScan const& scan,
        std::span<Column const> columns,
        clp_velox_stats& stats
) -> std::unique_ptr<ArchiveCursor> {
    ScopedTimer const timer{stats.open_nanos};
    std::unique_ptr<ArchiveCursor> cursor{new ArchiveCursor{stats}};
    cursor->initialize(scan, columns);
    return cursor;
}

auto ArchiveCursor::fetch_next(size_t max_num_rows) -> RowBatch {
    if (false == m_filter_rows_in_clp_s) {
        if (is_table_finished() && false == load_next_table()) {
            return {};
        }
        auto const begin_row_idx{m_next_row_idx};
        m_next_row_idx = std::min<uint64_t>(m_num_table_rows, begin_row_idx + max_num_rows);
        ++m_stats->num_batches;
        return {.num_rows = m_next_row_idx - begin_row_idx,
                .begin_row_idx = begin_row_idx,
                .row_indices = {},
                .condition_idx = m_condition_idx};
    }

    m_row_indices.clear();
    while (m_row_indices.empty()) {
        if (m_next_row_idx >= m_num_table_rows && false == load_next_table()) {
            return {};
        }

        ScopedTimer const timer{m_stats->filter_nanos};
        while (m_next_row_idx < m_num_table_rows && m_row_indices.size() < max_num_rows) {
            if (m_filter->filter(m_next_row_idx)) {
                m_row_indices.push_back(m_next_row_idx);
            }
            ++m_next_row_idx;
        }
    }
    m_stats->num_rows_matched += m_row_indices.size();
    ++m_stats->num_batches;
    return {.num_rows = m_row_indices.size(), .begin_row_idx = 0, .row_indices = m_row_indices};
}

auto ArchiveCursor::initialize(ArchiveScan const& scan, std::span<Column const> columns) -> void {
    m_projection = std::make_unique<Projection>(Projection::Mode::Explicit, true);
    for (auto const& column : columns) {
        m_projection->add_column(create_column_descriptor(column));
    }
    m_num_columns = columns.size();
    m_column_readers.resize(m_num_columns, nullptr);
    m_filter_rows_in_clp_s = scan.filter_rows_in_clp_s;

    auto expr{parse_query(scan.query)};

    m_archive_reader = std::make_shared<ArchiveReader>(
            clp_s::Path{.source = clp_s::InputSource::Filesystem, .path = scan.location},
            ArchiveReader::Options{}
    );
    if (clp_s::ClpFlavour::Clps != m_archive_reader->flavour()) {
        throw RunError{
                StatusCode::Unsupported,
                "aggregation doesn't support archives of the clpp flavour"
        };
    }
    if (m_archive_reader->has_deprecated_timestamp_format()
        && std::ranges::any_of(
                columns,
                [](auto const& column) { return ColumnType::Timestamp == column.type; }
        ))
    {
        throw RunError{
                StatusCode::Unsupported,
                "the archive's format is too old to read timestamps in nanoseconds"
        };
    }

    expr = narrow_query(scan, *m_archive_reader, std::move(expr));
    if (nullptr == expr) {
        return;
    }

    auto const schema_match{
            std::make_shared<SchemaMatch>(m_archive_reader, false == scan.ignore_case)
    };
    expr = run_query_step(
            [&] { return schema_match->run(expr); },
            "invalid query or damaged archive"
    );
    if (is_empty(expr)) {
        return;
    }

    m_projection->resolve_columns(*m_archive_reader->get_schema_tree());
    for (size_t column_idx{0}; column_idx < m_num_columns; ++column_idx) {
        auto const node_ids{m_projection->get_matched_nodes(column_idx)};
        m_needed_node_ids.insert(node_ids.begin(), node_ids.end());
    }

    if (auto const result{m_archive_reader->read_metadata()}; result.has_error()) {
        auto const error{result.error()};
        throw RunError{
                StatusCode::ArchiveRead,
                fmt::format(
                        "failed to read the archive's metadata: {} - {}",
                        error.category().name(),
                        error.message()
                )
        };
    }

    std::vector<int32_t> matched_schema_ids;
    for (auto const schema_id : m_archive_reader->get_schema_ids()) {
        if (schema_match->schema_matched(schema_id)) {
            matched_schema_ids.push_back(schema_id);
        }
    }
    if (matched_schema_ids.empty()) {
        return;
    }
    EvaluateTimestampIndex evaluate_timestamp_index{m_archive_reader->get_timestamp_dictionary()};
    if (EvaluatedValue::False == evaluate_timestamp_index.run(expr)) {
        return;
    }

    if (false == m_filter_rows_in_clp_s) {
        m_row_filter = create_row_filter(
                schema_match->release_schema_expressions(),
                *m_archive_reader->get_schema_tree()
        );
        m_column_readers.resize(m_num_columns + m_row_filter.columns.size(), nullptr);
        for (auto const& column : m_row_filter.columns) {
            m_needed_node_ids.emplace(column.node_id);
        }
        m_archive_reader->open_packed_streams();
        m_matched_schema_ids = std::move(matched_schema_ids);
        m_stats->num_schemas_matched += m_matched_schema_ids.size();
        return;
    }

    m_query_runner
            = std::make_unique<QueryRunner>(schema_match, expr, m_archive_reader, scan.ignore_case);
    m_query_runner->global_init();
    m_archive_reader->open_packed_streams();
    m_matched_schema_ids = std::move(matched_schema_ids);
    m_stats->num_schemas_matched += m_matched_schema_ids.size();
}

auto ArchiveCursor::load_next_table() -> bool {
    while (m_next_schema_idx < m_matched_schema_ids.size()) {
        auto const schema_id{m_matched_schema_ids.at(m_next_schema_idx)};
        ++m_next_schema_idx;
        clp_s::SchemaReader* schema_reader{nullptr};

        if (false == m_filter_rows_in_clp_s) {
            auto const it{m_row_filter.condition_indices.find(schema_id)};
            if (m_row_filter.condition_indices.end() == it) {
                continue;
            }
            m_condition_idx = it->second;
            m_num_table_rows = m_archive_reader->get_num_messages_for_schema(schema_id);
            m_next_row_idx = 0;
            m_stats->num_rows_scanned += m_num_table_rows;
            if (false == m_row_filter.needs_columns(schema_id) && false == has_columns(schema_id)) {
                std::ranges::fill(m_column_readers, nullptr);
                ++m_stats->num_schemas_counted;
            } else {
                schema_reader = &read_table(schema_id, m_needed_node_ids);
                find_columns(schema_id, *schema_reader);
                ++m_stats->num_schemas_scanned;
            }
            if (0 == m_num_table_rows) {
                continue;
            }
            return true;
        }

        {
            ScopedTimer const timer{m_stats->filter_nanos};
            if (EvaluatedValue::False == m_query_runner->schema_init(schema_id)) {
                continue;
            }
        }

        auto node_ids{m_query_runner->get_needed_node_ids()};
        node_ids.insert(m_needed_node_ids.begin(), m_needed_node_ids.end());
        schema_reader = &read_table(schema_id, node_ids);
        find_columns(schema_id, *schema_reader);
        {
            ScopedTimer const timer{m_stats->filter_nanos};
            m_filter = &m_query_runner->prepare_filter(*schema_reader);
        }

        m_num_table_rows = schema_reader->get_num_messages();
        m_next_row_idx = 0;
        ++m_stats->num_schemas_scanned;
        m_stats->num_rows_scanned += m_num_table_rows;
        return true;
    }
    return false;
}

auto ArchiveCursor::read_table(int32_t schema_id, std::unordered_set<int32_t> const& node_ids)
        -> clp_s::SchemaReader& {
    ScopedTimer const timer{m_stats->table_nanos};
    auto const num_compressed_bytes{m_archive_reader->get_num_compressed_table_bytes_read()};
    auto const num_decompressed_bytes{m_archive_reader->get_num_decompressed_table_bytes()};
    auto& schema_reader{m_archive_reader->read_schema_table(schema_id, false, false, &node_ids)};
    m_stats->num_table_bytes_read
            += m_archive_reader->get_num_compressed_table_bytes_read() - num_compressed_bytes;
    m_stats->num_table_bytes_decompressed
            += m_archive_reader->get_num_decompressed_table_bytes() - num_decompressed_bytes;
    return schema_reader;
}

auto ArchiveCursor::find_columns(int32_t schema_id, clp_s::SchemaReader& schema_reader) -> void {
    ColumnMapCapture column_map;
    schema_reader.initialize_filter_with_column_map(column_map);

    auto const schema{m_archive_reader->get_schema_map()->at(schema_id).get_view()};
    for (size_t column_idx{0}; column_idx < m_num_columns; ++column_idx) {
        auto& column_reader{m_column_readers.at(column_idx)};
        column_reader = nullptr;
        for (auto const node_id : m_projection->get_matched_nodes(column_idx)) {
            column_reader = column_map.find(node_id);
            if (nullptr != column_reader) {
                break;
            }
            if (schema.any_node_id([&](auto const schema_node_id) {
                    return schema_node_id == node_id;
                }))
            {
                throw RunError{
                        StatusCode::Unsupported,
                        fmt::format("schema {} has a column that can't be read", schema_id)
                };
            }
        }
    }
    for (size_t i{0}; i < m_row_filter.columns.size(); ++i) {
        auto const node_id{m_row_filter.columns.at(i).node_id};
        auto* const column_reader{column_map.find(node_id)};
        if (nullptr == column_reader && schema.any_node_id([&](auto const schema_node_id) {
                return schema_node_id == node_id;
            }))
        {
            throw RunError{
                    StatusCode::Unsupported,
                    fmt::format("schema {} has a filtered column that can't be read", schema_id)
            };
        }
        m_column_readers.at(m_num_columns + i) = column_reader;
    }
}

auto ArchiveCursor::has_columns(int32_t schema_id) const -> bool {
    auto const schema{m_archive_reader->get_schema_map()->at(schema_id).get_view()};
    for (size_t column_idx{0}; column_idx < m_num_columns; ++column_idx) {
        for (auto const node_id : m_projection->get_matched_nodes(column_idx)) {
            if (schema.any_node_id([&](auto const schema_node_id) {
                    return schema_node_id == node_id;
                }))
            {
                return true;
            }
        }
    }
    return false;
}

auto create_column_descriptor(Column const& column) -> std::shared_ptr<ColumnDescriptor> {
    std::vector<std::string> tokens;
    std::string descriptor_namespace;
    if (false
        == clp_s::search::ast::tokenize_column_descriptor(
                column.path,
                tokens,
                descriptor_namespace
        ))
    {
        throw RunError{
                StatusCode::InvalidArgument,
                fmt::format("invalid column path: {}", column.path)
        };
    }
    if (false == descriptor_namespace.empty()) {
        throw RunError{
                StatusCode::InvalidArgument,
                fmt::format("a column path can't have a namespace: {}", column.path)
        };
    }
    std::shared_ptr<ColumnDescriptor> descriptor;
    try {
        descriptor = ColumnDescriptor::create_from_escaped_tokens(tokens, descriptor_namespace);
    } catch (clp_s::TraceableException const&) {
        throw RunError{
                StatusCode::InvalidArgument,
                fmt::format("invalid column path: {}", column.path)
        };
    }
    if (descriptor->is_unresolved_descriptor()) {
        throw RunError{
                StatusCode::InvalidArgument,
                fmt::format("a column path can't contain a wildcard: {}", column.path)
        };
    }
    descriptor->set_matching_types(get_literal_type(column.type));
    return descriptor;
}
}  // namespace clp_velox
