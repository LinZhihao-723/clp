//! Archive selection and task graph construction for search queries.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use clp_rust_utils::job_config::Aggregation;
use clp_rust_utils::job_config::QueryJobConfig;
use clp_rust_utils::job_config::QueryJobId;
use clp_rust_utils::job_config::QueryOutput;
use clp_rust_utils::job_config::ResultsCacheOutput;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::task_io::query::SelectedArchive;
use clp_rust_utils::task_io::query::top_n::HitBatchConfig;
use clp_rust_utils::task_io::query::top_n::TopNSearch;

use super::shared_table_archive_selector::ArchiveSelector;
use super::task_graph::build_query_task_graph;
use crate::Error;
use crate::job_handle::JobHandleContext;
use crate::job_handle::JobPlan;

/// Selects the archives to search and builds the query task graph.
///
/// # Returns
///
/// A [`JobPlan`] on success, or [`None`] if no archives matched and no timeline was requested.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`clp_db::ClpDbClient::begin`]'s errors.
/// * [`ArchiveSelector::select`]'s errors.
/// * [`clp_db::ClpDbTransaction::commit`]'s errors.
/// * [`build_top_n_plan`]'s errors.
/// * [`JobHandleContext::create_search_results_index`]'s errors.
/// * [`build_query_task_graph`]'s errors.
pub async fn plan(
    context: Arc<JobHandleContext>,
    job_id: QueryJobId,
    query_job_config: QueryJobConfig,
    job_creation_timestamp_millisecs: i64,
) -> Result<Option<JobPlan>, Error> {
    let archive_task_max_num_retry = context.spider_option.query_task_max_retry;
    let mut tx = context.clp_db.begin().await?;
    let selected_archives = ArchiveSelector::new(&mut tx, &context.archive_selection_options)
        .select(&query_job_config.query, job_creation_timestamp_millisecs)
        .await?;
    tx.commit().await?;

    // A timeline still needs a commit task to publish an empty result.
    if selected_archives.is_empty() && !query_job_config.output.has_timeline() {
        return Ok(None);
    }

    let plan = match &query_job_config.output {
        QueryOutput::ResultsCache(ResultsCacheOutput {
            max_num_results: Some(limit),
            aggregation,
        }) if is_top_n_search(
            selected_archives.len(),
            context.top_n_initial_batch_size,
            aggregation.is_some(),
        ) =>
        {
            let plan = build_top_n_plan(
                job_id,
                query_job_config.query,
                *limit,
                *aggregation,
                selected_archives,
                &HitBatchConfig::for_root(
                    context.top_n_initial_batch_size,
                    aggregation.is_some(),
                    context.hit_batch_options,
                ),
                archive_task_max_num_retry,
            )?;
            context.create_search_results_index(job_id).await?;
            plan
        }
        output => {
            let (graph, input) = build_query_task_graph(
                job_id,
                &query_job_config.query,
                output,
                &selected_archives,
                archive_task_max_num_retry,
            )?;
            JobPlan { graph, input }
        }
    };
    Ok(Some(plan))
}

/// # Returns
///
/// Whether a finite results-cache search with the given archive count should use a top-N tree.
fn is_top_n_search(
    archive_count: usize,
    initial_batch_size: NonZeroUsize,
    has_aggregation: bool,
) -> bool {
    const MAX_ARCHIVES: usize = 32_768;

    (1..=MAX_ARCHIVES).contains(&archive_count)
        && (has_aggregation || archive_count > initial_batch_size.get())
}

/// # Returns
///
/// A top-N tree job plan on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TopNSearch::build_root_graph`]'s errors.
fn build_top_n_plan(
    job_id: QueryJobId,
    query: SearchQuery,
    limit: NonZeroU32,
    aggregation: Option<Aggregation>,
    archives: Vec<SelectedArchive>,
    batch_config: &HitBatchConfig,
    archive_task_max_num_retry: u32,
) -> Result<JobPlan, Error> {
    let search = TopNSearch::new(
        job_id,
        query,
        archives,
        archive_task_max_num_retry,
        limit,
        batch_config,
    );
    let (graph, input) = search.build_root_graph(aggregation)?;
    Ok(JobPlan { graph, input })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::num::NonZeroU64;
    use std::num::NonZeroUsize;

    use clp_rust_utils::clp_config::package::config::HitRangeLimit;
    use clp_rust_utils::clp_config::package::config::QueryCoordinator;
    use clp_rust_utils::clp_config::package::config::TopNBatchPolicy;
    use clp_rust_utils::clp_config::package::config::TopNHitAggregators;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::SelectedArchive;
    use clp_rust_utils::task_io::query::top_n::HitBatchConfig;
    use clp_rust_utils::task_io::query::top_n::HitBatchOptions;
    use clp_rust_utils::task_io::query::top_n::HitProgress;
    use clp_rust_utils::task_io::query::top_n::TopNSearch;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::AggregatorOperation;
    use spider_core::task::TimeoutPolicy;

    use super::build_top_n_plan;
    use super::is_top_n_search;

    const LIMIT: NonZeroU32 = NonZeroU32::new(50).expect("50 is positive");

    #[test]
    fn archive_count_bounds_tree_admission() {
        const INITIAL_BATCH_SIZE: NonZeroUsize = NonZeroUsize::new(2).expect("2 is positive");

        assert!(!is_top_n_search(0, INITIAL_BATCH_SIZE, false));
        assert!(!is_top_n_search(0, INITIAL_BATCH_SIZE, true));
        assert!(!is_top_n_search(2, INITIAL_BATCH_SIZE, false));
        assert!(is_top_n_search(2, INITIAL_BATCH_SIZE, true));
        assert!(is_top_n_search(3, INITIAL_BATCH_SIZE, false));
        assert!(is_top_n_search(32_768, INITIAL_BATCH_SIZE, false));
        assert!(!is_top_n_search(32_769, INITIAL_BATCH_SIZE, false));
        assert!(!is_top_n_search(32_769, INITIAL_BATCH_SIZE, true));
    }

    #[test]
    fn top_n_plan_follows_the_configured_aggregators_and_batch_policy() -> anyhow::Result<()> {
        let max_hit_ranges = HitRangeLimit::try_from(NonZeroUsize::new(5).expect("5 is positive"))?;
        for (aggregators, first_operation, expected_max_hit_ranges) in [
            (TopNHitAggregators::MinSum, AggregatorOperation::Min, None),
            (TopNHitAggregators::Cutoff, AggregatorOperation::Max, None),
            (
                TopNHitAggregators::NthLargest,
                AggregatorOperation::NthLargest {
                    n: NonZeroU64::from(LIMIT),
                },
                Some(max_hit_ranges),
            ),
        ] {
            assert_plan_follows_config(
                &QueryCoordinator {
                    top_n_batch_policy: TopNBatchPolicy::AllRemaining,
                    top_n_hit_aggregators: aggregators,
                    top_n_initial_batch_size: NonZeroUsize::new(2).expect("2 is positive"),
                    top_n_max_hit_ranges: max_hit_ranges,
                    ..QueryCoordinator::default()
                },
                first_operation,
                expected_max_hit_ranges,
            )?;
        }
        Ok(())
    }

    /// Asserts that the plan of a top-N search has two aggregators, of which the first one has
    /// `first_operation`, that its searches take `expected_max_hit_ranges` as an input if it's
    /// given, and that its second batch has all remaining archives.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`str::parse`]'s errors.
    /// * [`NonEmptyDatasetNames::try_from`]'s errors.
    /// * [`build_top_n_plan`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    /// * [`TopNSearch::build_next_hit_graph`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if an assertion fails.
    fn assert_plan_follows_config(
        coordinator_config: &QueryCoordinator,
        first_operation: AggregatorOperation,
        expected_max_hit_ranges: Option<HitRangeLimit>,
    ) -> anyhow::Result<()> {
        const NUM_ARCHIVES: usize = 20;

        let dataset = DatasetName::default();
        let archives = (0..NUM_ARCHIVES)
            .map(|index| {
                Ok(SelectedArchive {
                    dataset: dataset.clone(),
                    uuid: format!("00000000-0000-0000-0000-{index:012}").parse()?,
                    end_timestamp_millisecs: 100,
                    timeout_policy: TimeoutPolicy::default(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let plan = build_top_n_plan(
            42,
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![dataset])?,
                query_string: NonEmptyString::from_static_str("*"),
                time_range: TimeRange::default(),
                ignore_case: false,
            },
            LIMIT,
            None,
            archives,
            &HitBatchConfig::for_root(
                coordinator_config.top_n_initial_batch_size,
                false,
                HitBatchOptions::from(coordinator_config),
            ),
            1,
        )?;

        let operations: Vec<_> = plan
            .graph
            .get_aggregators()
            .iter()
            .map(|aggregator| aggregator.operation)
            .collect();
        assert_eq!(operations, [first_operation, AggregatorOperation::Sum]);
        let inputs = plan.input.into_positional_inputs(std::convert::identity);
        if let Some(expected_max_hit_ranges) = expected_max_hit_ranges {
            assert_eq!(
                rmp_serde::from_slice::<HitRangeLimit>(&inputs[4])?,
                expected_max_hit_ranges
            );
        }
        let continuation: TopNSearch =
            rmp_serde::from_slice(inputs.last().expect("the finisher has an input"))?;
        let (next_batch, _) = continuation
            .build_next_hit_graph(&HitProgress::BelowLimit { count: 0 })?
            .expect("archives remain after the first batch");
        assert_eq!(
            next_batch.get_num_tasks(),
            NUM_ARCHIVES - coordinator_config.top_n_initial_batch_size.get()
        );
        Ok(())
    }
}
