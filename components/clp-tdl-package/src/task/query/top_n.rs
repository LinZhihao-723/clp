//! Top-N search tasks: launching a query's hit-batch chain and optional timeline, advancing the hit
//! batches, and publishing the completed hits.

use std::num::NonZeroU32;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use clp_rust_utils::clp_config::package::config::ResultsCache;
use clp_rust_utils::job_config::Aggregation;
use clp_rust_utils::job_config::QueryJobId;
use clp_rust_utils::search_results::HITS_READY_MARKER_ID;
use clp_rust_utils::search_results::search_document_filter;
use clp_rust_utils::search_results::search_document_sort;
use clp_rust_utils::task_io::query::top_n::HitProgress;
use clp_rust_utils::task_io::query::top_n::TopNSearch;
use mongodb::Client;
use mongodb::Collection;
use mongodb::Database;
use mongodb::bson::Document;
use mongodb::bson::doc;
use mongodb::options::ReadConcern;
use mongodb::options::ReadPreference;
use mongodb::options::SelectionCriteria;
use spider_core::types::io::TaskOutput;
use spider_tdl::TaskContext;
use spider_tdl::TdlError;
use tokio::sync::OnceCell;

use crate::common::spider_task_executor_config;
use crate::task::query::results_cache::parse_results_cache_uri;

/// # Returns
///
/// The query job ID carried by the sole task output on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`TdlError::ExecutionError`] if:
///   * `outputs` is `None`; or
///   * `outputs` doesn't contain exactly one element.
///
/// ## Forwarded from calls
///
/// * [`rmp_serde::from_slice`]'s errors, as [`TdlError::DeserializationError`].
pub(super) fn decode_query_job_id(outputs: Option<&[TaskOutput]>) -> Result<QueryJobId, TdlError> {
    let outputs = outputs.ok_or_else(|| {
        TdlError::ExecutionError("hit publication requires a commit task".to_owned())
    })?;
    let [output] = outputs else {
        return Err(TdlError::ExecutionError(
            "hit publication requires exactly one query job ID".to_owned(),
        ));
    };
    rmp_serde::from_slice(output).map_err(|error| TdlError::DeserializationError(error.to_string()))
}

/// Marks the completed search hits ready in the results cache.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`hits_collection`]'s errors.
/// * [`Collection::replace_one`]'s errors.
pub(super) async fn publish_hits(
    query_job_id: QueryJobId,
    results_cache: &ResultsCache,
) -> anyhow::Result<()> {
    let collection = hits_collection(query_job_id, results_cache).await?;
    let marker = doc! { "_id": HITS_READY_MARKER_ID };
    collection
        .replace_one(marker.clone(), marker)
        .upsert(true)
        .await
        .with_context(|| format!("failed to publish hits for CLP query job {query_job_id}"))?;
    Ok(())
}

/// Prepares the hit child of a search, and its timeline child if an aggregation is given.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskContext::create_child_job_submission`]'s errors.
/// * [`TopNSearch::build_timeline_graph`]'s errors.
/// * [`TopNSearch::build_first_hit_graph`]'s errors.
/// * [`TopNSearch::validate_launcher_root_depth`]'s errors.
pub(super) fn launch_top_n_query_subtrees(
    ctx: &TaskContext,
    search: TopNSearch,
    aggregation: Option<Aggregation>,
) -> anyhow::Result<()> {
    search.validate_launcher_root_depth()?;
    if let Some(aggregation) = aggregation {
        let (timeline_graph, timeline_inputs) = search.build_timeline_graph(aggregation)?;
        ctx.create_child_job_submission(&timeline_graph, &timeline_inputs)?;
    }
    let (hit_graph, hit_inputs) = search.build_first_hit_graph(true)?;
    ctx.create_child_job_submission(&hit_graph, &hit_inputs)?;
    Ok(())
}

/// Decides whether to prepare a successor to a completed hit batch. `aggregated_progress` is the
/// batch's progress, if the chain's aggregators determine it. Otherwise, it's read from the results
/// cache.
///
/// # Returns
///
/// The CLP query job ID on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`hits_collection`]'s errors.
/// * [`read_hit_progress`]'s errors.
/// * [`TopNSearch::build_next_hit_graph`]'s errors.
/// * [`TaskContext::create_child_job_submission`]'s errors.
pub(super) async fn finish_hit_batch(
    ctx: &TaskContext,
    search: TopNSearch,
    aggregated_progress: Option<HitProgress>,
    results_cache: &ResultsCache,
) -> anyhow::Result<QueryJobId> {
    let query_job_id = search.job_id();
    if search.num_remaining_archives() == 0 {
        return Ok(query_job_id);
    }

    let start = Instant::now();
    let (progress, source) = if let Some(progress) = aggregated_progress {
        (progress, "aggregators")
    } else {
        let collection = hits_collection(query_job_id, results_cache).await?;
        let progress = read_hit_progress(&collection, search.limit())
            .await
            .with_context(|| format!("failed to read hits for CLP query job {query_job_id}"))?;
        (progress, "results_cache")
    };
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = % ctx.task_instance_id(),
        query_job_id = % query_job_id,
        source,
        progress = ? progress,
        elapsed_seconds = start.elapsed().as_secs_f64(),
        "Read the hit batch's progress."
    );
    if let Some((graph, inputs)) = search.build_next_hit_graph(&progress)? {
        ctx.create_child_job_submission(&graph, &inputs)?;
    }
    Ok(query_job_id)
}

/// Reads the cutoff of a search's stored hits, without waiting for long: a cutoff only saves work.
///
/// # Returns
///
/// The timestamp of the Nth hit on success, or [`None`] if fewer than `limit` hits are stored.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`tokio::task::JoinError`] if the query panics.
///
/// ## Forwarded from calls
///
/// * [`tokio::time::timeout`]'s errors.
/// * [`read_shared_hit_progress`]'s errors.
pub(super) async fn read_cutoff(
    query_job_id: QueryJobId,
    limit: NonZeroU32,
) -> anyhow::Result<Option<i64>> {
    const TIMEOUT: Duration = Duration::from_secs(1);

    // The MongoDB driver may misbehave if one of its futures is dropped before it's ready, so the
    // query runs to its end even if nobody waits for it anymore.
    let progress = tokio::time::timeout(
        TIMEOUT,
        tokio::spawn(read_shared_hit_progress(query_job_id, limit)),
    )
    .await
    .with_context(|| format!("the results cache didn't answer within {TIMEOUT:?}"))?
    .context("the query of the stored hits didn't complete")??;
    Ok(progress.cutoff_timestamp_millisecs())
}

/// Reads the progress of a search's hits through a process-wide client of the results cache in the
/// Spider task executor config.
///
/// # Returns
///
/// The hit collection's capped count or its Nth hit's timestamp on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`hits_database`]'s errors.
/// * [`OnceCell::get_or_try_init`]'s errors, which are the errors above on first use.
/// * [`read_hit_progress`]'s errors.
async fn read_shared_hit_progress(
    query_job_id: QueryJobId,
    limit: NonZeroU32,
) -> anyhow::Result<HitProgress> {
    static HITS_DATABASE: OnceCell<Database> = OnceCell::const_new();

    let collection = HITS_DATABASE
        .get_or_try_init(|| hits_database(&spider_task_executor_config().results_cache))
        .await?
        .collection(&query_job_id.to_string());
    read_hit_progress(&collection, limit).await
}

/// # Returns
///
/// The query's hit collection, configured to read from the primary with local read concern, on
/// success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`hits_database`]'s errors.
async fn hits_collection(
    query_job_id: QueryJobId,
    results_cache: &ResultsCache,
) -> anyhow::Result<Collection<Document>> {
    Ok(hits_database(results_cache)
        .await?
        .collection(&query_job_id.to_string()))
}

/// # Returns
///
/// The database that holds the hit collections, configured to read from the primary with local read
/// concern, on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`parse_results_cache_uri`]'s errors.
/// * [`Client::with_options`]'s errors.
async fn hits_database(results_cache: &ResultsCache) -> anyhow::Result<Database> {
    let (mut options, database_name) = parse_results_cache_uri(results_cache.uri().as_str())
        .await?
        .into_parts();
    options.read_concern = Some(ReadConcern::local());
    options.selection_criteria = Some(SelectionCriteria::ReadPreference(ReadPreference::Primary));
    Ok(Client::with_options(options)?.database(&database_name))
}

/// # Returns
///
/// The hit collection's capped count or its Nth hit's timestamp on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`Collection::aggregate`]'s errors.
/// * [`futures::TryStreamExt::try_next`]'s errors.
async fn read_hit_progress(
    collection: &Collection<Document>,
    limit: NonZeroU32,
) -> anyhow::Result<HitProgress> {
    use futures::TryStreamExt;

    #[derive(serde::Deserialize)]
    struct Statistics {
        count: u32,
        nth_timestamp_millisecs: i64,
    }

    let pipeline = [
        doc! { "$match": search_document_filter() },
        doc! { "$sort": search_document_sort() },
        doc! { "$limit": i64::from(limit.get()) },
        doc! { "$group": {
            "_id": null,
            "count": { "$sum": 1 },
            "nth_timestamp_millisecs": { "$last": "$timestamp" },
        } },
    ];
    let mut cursor = collection
        .aggregate(pipeline)
        .with_type::<Statistics>()
        .await?;
    let Some(statistics) = cursor.try_next().await? else {
        return Ok(HitProgress::BelowLimit { count: 0 });
    };
    if statistics.count == limit.get() {
        Ok(HitProgress::AtLimit {
            nth_timestamp_millisecs: statistics.nth_timestamp_millisecs,
        })
    } else {
        Ok(HitProgress::BelowLimit {
            count: statistics.count,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::convert::identity;
    use std::num::NonZeroUsize;

    use anyhow::Context;
    use clp_rust_utils::clp_config::package::config::HitRangeLimit;
    use clp_rust_utils::clp_config::package::config::ResultsCache;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::top_n::HitAggregators;
    use clp_rust_utils::task_io::query::top_n::HitSearch;
    use clp_rust_utils::task_io::query::top_n::TopNSearch;
    use spider_core::task::TaskGraph;
    use spider_core::types::io::TaskGraphInput;
    use spider_tdl::TaskContextBuilder;
    use spider_tdl::TdlError;

    use super::decode_query_job_id;
    use super::finish_hit_batch;
    use super::launch_top_n_query_subtrees;
    use crate::test_utils::start_results_cache_stand_in;

    #[test]
    fn launch_top_n_query_subtrees_prepares_a_publishing_hit_batch_and_the_full_timeline()
    -> anyhow::Result<()> {
        let (ctx, submissions) = TaskContextBuilder::index(0).build()?;
        let max_batches = NonZeroUsize::new(2).expect("2 is positive");
        let aggregation = clp_rust_utils::job_config::Aggregation::CountByTime {
            bucket_size_millisecs: clp_rust_utils::types::PositiveI64::new(60_000)
                .expect("60,000 is positive"),
        };
        launch_top_n_query_subtrees(&ctx, search(&[3, 2, 1], max_batches), Some(aggregation))?;

        let children = submissions.take();
        let [timeline, hits] = children.as_slice() else {
            anyhow::bail!("expected two child submissions, got {}", children.len());
        };
        let timeline =
            TaskGraph::from_zstd_compressed_json(&timeline.compressed_serialized_task_graph)?;
        let hits = TaskGraph::from_zstd_compressed_json(&hits.compressed_serialized_task_graph)?;
        assert_eq!(
            timeline
                .get_task(0)
                .expect("the timeline has a task per archive")
                .get_tdl_context()
                .task_func,
            "query::count_timeline"
        );
        assert_eq!(
            hits.get_commit_task_descriptor()
                .expect("the first hit batch publishes the hit subtree")
                .tdl_context
                .task_func,
            "query::publish_hits"
        );
        Ok(())
    }

    #[test]
    fn launch_top_n_query_subtrees_without_an_aggregation_submits_only_the_hit_batch()
    -> anyhow::Result<()> {
        let (ctx, submissions) = TaskContextBuilder::index(0).build()?;
        let max_batches = NonZeroUsize::new(2).expect("2 is positive");
        launch_top_n_query_subtrees(&ctx, search(&[3, 2, 1], max_batches), None)?;

        let children = submissions.take();
        let [hits] = children.as_slice() else {
            anyhow::bail!("expected one child submission, got {}", children.len());
        };
        let hits = TaskGraph::from_zstd_compressed_json(&hits.compressed_serialized_task_graph)?;
        assert_eq!(
            hits.get_commit_task_descriptor()
                .expect("the first hit batch publishes the hit subtree")
                .tdl_context
                .task_func,
            "query::publish_hits"
        );
        Ok(())
    }

    #[test]
    fn launch_top_n_query_subtrees_rejects_an_over_budget_launcher_root_before_submitting_children()
    -> anyhow::Result<()> {
        use clp_rust_utils::task_io::query::top_n::Error;

        let (ctx, submissions) = TaskContextBuilder::index(0).build()?;
        let max_launcher_root_batches = spider_core::job::submission::MAX_DEPTH as usize;
        let max_batches = NonZeroUsize::new(max_launcher_root_batches + 1)
            .expect("the launcher-root limit plus one is positive");
        let error = launch_top_n_query_subtrees(&ctx, search(&[3, 2, 1], max_batches), None)
            .expect_err("the over-budget root must be rejected before graph construction");
        assert!(
            matches!(
                error.downcast_ref::<Error>(),
                Some(&Error::BatchDepthExceeded {
                    batches_left,
                    max_batches: maximum,
                }) if batches_left == max_launcher_root_batches + 1
                    && maximum == max_launcher_root_batches
            ),
            "unexpected error: {error:#}"
        );
        assert_eq!(submissions.take(), []);
        Ok(())
    }

    #[tokio::test]
    async fn finish_hit_batch_returns_the_query_id_without_submitting_an_empty_suffix()
    -> anyhow::Result<()> {
        let (ctx, submissions) = TaskContextBuilder::index(1).build()?;
        let max_batches = NonZeroUsize::new(2).expect("2 is positive");
        let search = search(&[], max_batches);
        let query_job_id = search.job_id();
        assert_eq!(
            finish_hit_batch(&ctx, search, None, &ResultsCache::default()).await?,
            query_job_id
        );
        assert_eq!(submissions.take(), []);
        Ok(())
    }

    #[tokio::test]
    async fn finish_hit_batch_uses_the_results_cache_only_without_progress_from_aggregators()
    -> anyhow::Result<()> {
        use HitAggregators::Cutoff;
        use HitAggregators::MinSum;

        let nth_largest = HitAggregators::NthLargest {
            max_hit_ranges: HitRangeLimit::default(),
        };
        // Without a database name, the creation of a client fails.
        let unusable = ResultsCache {
            db_name: String::new(),
            ..ResultsCache::default()
        };
        let at_limit =
            start_results_cache_stand_in(HashMap::from([(42, vec![130, 110, 105, 104])]))?;
        let below_limit = start_results_cache_stand_in(HashMap::from([(42, vec![130, 110])]))?;
        for (aggregators, cutoff, num_hits, results_cache, expected_num_tasks, expected_begin) in [
            (MinSum, None, None, &unusable, 4, None),
            (MinSum, Some(100), Some(2), &unusable, 2, None),
            (Cutoff, None, Some(2), &unusable, 2, None),
            (Cutoff, Some(120), Some(3), &unusable, 1, Some(120)),
            (nth_largest, None, None, &unusable, 4, None),
            (nth_largest, None, Some(2), &unusable, 2, None),
            (nth_largest, Some(120), Some(3), &unusable, 1, Some(120)),
            (MinSum, Some(100), Some(3), &at_limit, 2, Some(105)),
            (Cutoff, None, Some(3), &at_limit, 2, Some(105)),
            (HitAggregators::None, None, None, &at_limit, 2, Some(105)),
            (HitAggregators::None, None, None, &below_limit, 2, None),
        ] {
            let case = format!(
                "{aggregators:?}, cutoff: {cutoff:?}, number: {num_hits:?}, expected bound: \
                 {expected_begin:?}"
            );
            let (ctx, submissions) = TaskContextBuilder::index(1).build()?;
            let search = search_with_aggregators(
                &[130, 110, 104, 103],
                NonZeroUsize::new(3).expect("3 is positive"),
                aggregators,
            );
            let progress = search.progress_from_aggregators(cutoff, num_hits);
            finish_hit_batch(&ctx, search, progress, results_cache)
                .await
                .with_context(|| case.clone())?;

            let children = submissions.take();
            let [next] = children.as_slice() else {
                anyhow::bail!("expected one child submission, got {}", children.len());
            };
            let graph =
                TaskGraph::from_zstd_compressed_json(&next.compressed_serialized_task_graph)?;
            assert_eq!(graph.get_num_tasks(), expected_num_tasks, "{case}");
            let values =
                TaskGraphInput::from_zstd_compressed_bytes(&next.compressed_serialized_job_inputs)?
                    .into_positional_inputs(identity);
            let query = if HitAggregators::None == aggregators {
                rmp_serde::from_slice::<SearchQuery>(&values[1])?
            } else {
                rmp_serde::from_slice::<HitSearch>(&values[0])?.query
            };
            assert_eq!(
                query.time_range,
                TimeRange::new(expected_begin, None)?,
                "{case}"
            );
        }
        Ok(())
    }

    #[test]
    fn decode_query_job_id_returns_the_sole_id() -> anyhow::Result<()> {
        let query_job_id: clp_rust_utils::job_config::QueryJobId = 42;
        let outputs = [rmp_serde::to_vec(&query_job_id)?];
        assert_eq!(decode_query_job_id(Some(&outputs))?, query_job_id);
        Ok(())
    }

    #[test]
    fn decode_query_job_id_rejects_absent_outputs() {
        let error = decode_query_job_id(None).expect_err("publication requires commit outputs");
        let expected = "hit publication requires a commit task";
        assert!(matches!(error, TdlError::ExecutionError(message) if message == expected));
    }

    #[test]
    fn decode_query_job_id_requires_exactly_one_output() -> anyhow::Result<()> {
        let outputs = [rmp_serde::to_vec(&42_i32)?, rmp_serde::to_vec(&43_i32)?];
        let expected = "hit publication requires exactly one query job ID";
        for invalid_outputs in [outputs.as_slice(), &[]] {
            let error = decode_query_job_id(Some(invalid_outputs))
                .expect_err("publication requires one query job ID");
            assert!(matches!(error, TdlError::ExecutionError(message) if message == expected));
        }
        Ok(())
    }

    #[test]
    fn decode_query_job_id_rejects_non_integer_output() -> anyhow::Result<()> {
        let outputs = [rmp_serde::to_vec("not a query job ID")?];
        let error = decode_query_job_id(Some(&outputs))
            .expect_err("publication requires an integer query job ID");
        assert!(matches!(error, TdlError::DeserializationError(_)));
        Ok(())
    }

    /// # Returns
    ///
    /// A search without aggregators, with archives at the supplied end timestamps.
    fn search(end_timestamps_millisecs: &[i64], max_batches: NonZeroUsize) -> TopNSearch {
        search_with_aggregators(end_timestamps_millisecs, max_batches, HitAggregators::None)
    }

    /// # Returns
    ///
    /// A search for the three newest hits, with archives at the supplied end timestamps.
    ///
    /// # Panics
    ///
    /// Panics if an end timestamp cannot be represented as a nonnegative twelve-digit UUID suffix.
    /// Also panics if `max_batches` exceeds the hit root's limit.
    fn search_with_aggregators(
        end_timestamps_millisecs: &[i64],
        max_batches: NonZeroUsize,
        aggregators: HitAggregators,
    ) -> TopNSearch {
        use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;

        let dataset = clp_rust_utils::dataset::DatasetName::default();
        let query = SearchQuery {
            datasets: clp_rust_utils::dataset::NonEmptyDatasetNames::try_from(vec![
                dataset.clone(),
            ])
            .expect("the fixture contains one dataset"),
            query_string: non_empty_string::NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        };
        let archives = end_timestamps_millisecs
            .iter()
            .map(
                |&end_timestamp_millisecs| clp_rust_utils::task_io::query::SelectedArchive {
                    dataset: dataset.clone(),
                    uuid: format!("00000000-0000-0000-0000-{end_timestamp_millisecs:012}")
                        .parse()
                        .expect("the end timestamp must form a valid UUID suffix"),
                    end_timestamp_millisecs,
                    timeout_policy: spider_core::task::TimeoutPolicy::default(),
                },
            )
            .collect();
        TopNSearch::new(
            42,
            query,
            archives,
            0,
            std::num::NonZeroU32::new(3).expect("3 is positive"),
            &clp_rust_utils::task_io::query::top_n::HitBatchConfig::new(
                NonZeroUsize::MIN,
                max_batches,
                clp_rust_utils::task_io::query::top_n::HitBatchOptions {
                    aggregators,
                    ..Default::default()
                },
            )
            .expect("the batch budget must fit below the hit root"),
        )
    }
}
