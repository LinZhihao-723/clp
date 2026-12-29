//! The query tasks: the `#[task]` wrappers Spider invokes and their implementations.

use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::clp_config::package::config::HitRangeLimit;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::job_config::Aggregation;
use clp_rust_utils::job_config::QueryJobId;
use clp_rust_utils::job_config::QueryOutput;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::task_io::extraction::ExtractTaskInput;
use clp_rust_utils::task_io::query::top_n::HitProgress;
use clp_rust_utils::task_io::query::top_n::HitSearch;
use clp_rust_utils::task_io::query::top_n::TopNSearch;
use spider_tdl::TaskContext;
use spider_tdl::TdlError;
use spider_tdl::r#std::List;
use spider_tdl::r#std::RankedRange;
use spider_tdl::r#std::int64;
use spider_tdl::task;

use crate::task::utils::into_tdl_error;

pub mod aggregation;
mod archive_input;
mod commit;
mod extract;
mod group_maps_table;
pub mod grouping;
mod results_cache;
mod search;
mod top_n;
mod top_n_search;

#[task(name = "query::clp_s_search")]
pub(crate) fn clp_s_search_task(
    ctx: TaskContext,
    query_job_id: QueryJobId,
    query: SearchQuery,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
    output: QueryOutput,
) -> Result<(), TdlError> {
    search::search(
        &ctx,
        crate::common::spider_task_executor_config(),
        query_job_id,
        &query,
        archive_uuid,
        &dataset,
        &output,
    )
    .map_err(into_tdl_error)
}

#[task(name = "query::clp_s_top_n_search")]
pub(crate) fn clp_s_top_n_search_task(
    ctx: TaskContext,
    search: HitSearch,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
    timestamp_upper_bound_millisecs: int64,
    min_timestamp_millisecs: Option<int64>,
    num_hits: Option<int64>,
) -> Result<(Option<int64>, Option<int64>), TdlError> {
    let archive_search = top_n_search::ArchiveHitSearch {
        ctx: &ctx,
        config: crate::common::spider_task_executor_config(),
        input: &search,
        dataset: &dataset,
        archive_uuid,
        timestamp_upper_bound_millisecs,
    };
    let stats = archive_search
        .search_with_hit_stats(min_timestamp_millisecs, num_hits)
        .inspect_err(|error| archive_search.log_failure(error))
        .map_err(into_tdl_error)?;
    Ok(stats
        .map(|stats| {
            (
                stats.min_timestamp_millisecs,
                int64::from(stats.num_results.get()),
            )
        })
        .unzip())
}

#[task(name = "query::clp_s_top_n_search_with_cutoff")]
pub(crate) fn clp_s_top_n_search_with_cutoff_task(
    ctx: TaskContext,
    search: HitSearch,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
    timestamp_upper_bound_millisecs: int64,
    cutoff_timestamp_millisecs: Option<int64>,
) -> Result<(Option<int64>, Option<int64>), TdlError> {
    let archive_search = top_n_search::ArchiveHitSearch {
        ctx: &ctx,
        config: crate::common::spider_task_executor_config(),
        input: &search,
        dataset: &dataset,
        archive_uuid,
        timestamp_upper_bound_millisecs,
    };
    archive_search
        .search_with_cutoff(cutoff_timestamp_millisecs)
        .inspect_err(|error| archive_search.log_failure(error))
        .map_err(into_tdl_error)
}

#[task(name = "query::clp_s_top_n_search_with_hit_ranges")]
pub(crate) fn clp_s_top_n_search_with_hit_ranges_task(
    ctx: TaskContext,
    search: HitSearch,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
    timestamp_upper_bound_millisecs: int64,
    max_hit_ranges: HitRangeLimit,
    cutoff_timestamp_millisecs: Option<int64>,
) -> Result<(Option<List<RankedRange<int64>>>, Option<int64>), TdlError> {
    let archive_search = top_n_search::ArchiveHitSearch {
        ctx: &ctx,
        config: crate::common::spider_task_executor_config(),
        input: &search,
        dataset: &dataset,
        archive_uuid,
        timestamp_upper_bound_millisecs,
    };
    let report = archive_search
        .search_with_hit_ranges(max_hit_ranges, cutoff_timestamp_millisecs)
        .inspect_err(|error| archive_search.log_failure(error))
        .map_err(into_tdl_error)?;
    Ok(report.unzip())
}

#[task(name = "query::clp_s_extract_json")]
pub(crate) fn clp_s_extract_json_task(
    ctx: TaskContext,
    input: ExtractTaskInput,
) -> Result<(), TdlError> {
    extract::extract(
        &crate::common::runtime(),
        crate::common::clp_home(),
        crate::common::spider_task_executor_config(),
        ctx.task_instance_id(),
        &input,
    )
    .inspect_err(|error| {
        tracing::error!(
            job_id = % ctx.job_id(),
            task_id = % ctx.task_id(),
            task_instance_id = ctx.task_instance_id(),
            query_job_id = input.job_id,
            error = ? error,
            "CLP extraction task failed."
        );
    })
    .map_err(into_tdl_error)
}

#[task(name = "query::commit_timeline")]
pub(crate) fn commit_timeline_task(ctx: TaskContext) -> Result<(), TdlError> {
    crate::common::runtime()
        .block_on(commit::commit_timeline_results(
            ctx.job_id(),
            crate::common::spider_task_executor_config(),
        ))
        .map_err(into_tdl_error)
}

#[task(name = "query::count_timeline")]
pub(crate) fn count_timeline_task(
    ctx: TaskContext,
    query_job_id: QueryJobId,
    query: SearchQuery,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
    output: QueryOutput,
) -> Result<(), TdlError> {
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        query_job_id,
        dataset = % dataset,
        archive_uuid = % archive_uuid,
        "Started the timeline count task."
    );
    search::count_timeline(
        crate::common::spider_task_executor_config(),
        query_job_id,
        &query,
        archive_uuid,
        &dataset,
        &output,
    )
    .inspect_err(|error| {
        tracing::error!(
            job_id = % ctx.job_id(),
            task_id = % ctx.task_id(),
            task_instance_id = ctx.task_instance_id(),
            query_job_id,
            dataset = % dataset,
            archive_uuid = % archive_uuid,
            error = ? error,
            "CLP archive count task failed."
        );
    })
    .map_err(into_tdl_error)
}

#[task(name = "query::publish_hits")]
pub(crate) fn publish_hits_task(ctx: TaskContext) -> Result<(), TdlError> {
    let query_job_id = ctx
        .get_task_graph_outputs()
        .and_then(|outputs| top_n::decode_query_job_id(outputs.as_deref()))
        .inspect_err(|error| {
            tracing::error!(
                job_id = % ctx.job_id(),
                task_id = % ctx.task_id(),
                task_instance_id = ctx.task_instance_id(),
                error = ? error,
                "Failed to decode the query job ID of the hit publication task."
            );
        })?;
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        query_job_id,
        "Started the hit publication task."
    );
    let results_cache = &crate::common::spider_task_executor_config().results_cache;
    crate::common::runtime()
        .block_on(top_n::publish_hits(query_job_id, results_cache))
        .inspect_err(|error| {
            tracing::error!(
                job_id = % ctx.job_id(),
                task_id = % ctx.task_id(),
                task_instance_id = ctx.task_instance_id(),
                query_job_id,
                error = ? error,
                "CLP hit publication task failed."
            );
        })
        .map_err(into_tdl_error)
}

#[task(name = "query::launch_top_n_query_subtrees")]
pub(crate) fn launch_top_n_query_subtrees_task(
    ctx: TaskContext,
    search: TopNSearch,
    aggregation: Option<Aggregation>,
) -> Result<(), TdlError> {
    let query_job_id = search.job_id();
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        query_job_id,
        has_timeline = aggregation.is_some(),
        "Started the top-N query subtrees launch task."
    );
    top_n::launch_top_n_query_subtrees(&ctx, search, aggregation)
        .inspect_err(|error| {
            tracing::error!(
                job_id = % ctx.job_id(),
                task_id = % ctx.task_id(),
                task_instance_id = ctx.task_instance_id(),
                query_job_id,
                error = ? error,
                "CLP top-N query subtrees launch task failed."
            );
        })
        .map_err(into_tdl_error)
}

#[task(name = "query::finish_hit_batch")]
pub(crate) fn finish_hit_batch_task(
    ctx: TaskContext,
    search: TopNSearch,
) -> Result<QueryJobId, TdlError> {
    run_hit_batch_finisher(&ctx, search, None)
}

#[task(name = "query::finish_hit_batch_with_aggregators")]
pub(crate) fn finish_hit_batch_with_aggregators_task(
    ctx: TaskContext,
    search: TopNSearch,
    cutoff_timestamp_millisecs: Option<int64>,
    num_hits: Option<int64>,
) -> Result<QueryJobId, TdlError> {
    let progress = search.progress_from_aggregators(cutoff_timestamp_millisecs, num_hits);
    run_hit_batch_finisher(&ctx, search, progress)
}

/// Runs the finisher of a hit batch. `aggregated_progress` is the batch's progress, if the chain's
/// aggregators determine it.
///
/// # Returns
///
/// The CLP query job ID on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`top_n::finish_hit_batch`]'s errors, as [`TdlError`].
fn run_hit_batch_finisher(
    ctx: &TaskContext,
    search: TopNSearch,
    aggregated_progress: Option<HitProgress>,
) -> Result<QueryJobId, TdlError> {
    let query_job_id = search.job_id();
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        query_job_id,
        "Started the hit batch finisher task."
    );
    let results_cache = &crate::common::spider_task_executor_config().results_cache;
    crate::common::runtime()
        .block_on(top_n::finish_hit_batch(
            ctx,
            search,
            aggregated_progress,
            results_cache,
        ))
        .inspect_err(|error| {
            tracing::error!(
                job_id = % ctx.job_id(),
                task_id = % ctx.task_id(),
                task_instance_id = ctx.task_instance_id(),
                query_job_id,
                error = ? error,
                "CLP hit batch finisher task failed."
            );
        })
        .map_err(into_tdl_error)
}
