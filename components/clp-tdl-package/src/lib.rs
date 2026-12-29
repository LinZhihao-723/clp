//! Spider TDL package `clp`, providing CLP compression and query tasks for Spider task executors.

mod aggregator_map;
mod columns;
pub mod common;
mod task;
#[cfg(test)]
mod test_utils;
mod velox;

use spider_tdl::TdlError;

/// Initializes this package's process-global state.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`check_cpu`]'s errors.
/// * [`common::init_runtime`]'s errors, as [`TdlError::ExecutionError`].
/// * [`common::init_config`]'s errors, as [`TdlError::ExecutionError`].
/// * [`common::init_clp_home`]'s errors, as [`TdlError::ExecutionError`].
/// * [`common::init_stderr_tracing_subscriber`]'s errors, as [`TdlError::ExecutionError`].
fn package_init() -> Result<(), TdlError> {
    check_cpu()?;
    common::init_runtime().map_err(|e| TdlError::ExecutionError(format!("{e:#}")))?;
    common::init_config().map_err(|e| TdlError::ExecutionError(format!("{e:#}")))?;
    common::init_clp_home().map_err(|e| TdlError::ExecutionError(format!("{e:#}")))?;
    common::init_stderr_tracing_subscriber().map_err(|e| {
        TdlError::ExecutionError(format!("failed to install the tracing subscriber: {e}"))
    })?;
    Ok(())
}

/// Checks that the CPU has the features that this package is compiled for.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`TdlError::ExecutionError`] if the CPU lacks one of the features.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
fn check_cpu() -> Result<(), TdlError> {
    velox::cpu_features()
        .into_iter()
        .find(|(_, is_supported)| !is_supported)
        .map_or(Ok(()), |(feature, _)| {
            Err(TdlError::ExecutionError(format!(
                "this package needs a CPU with `{feature}`"
            )))
        })
}

/// Does nothing, since the package isn't compiled for special features.
#[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
#[expect(clippy::unnecessary_wraps, reason = "for builds with special features")]
const fn check_cpu() -> Result<(), TdlError> {
    Ok(())
}

spider_tdl::register_tdl_package! {
    package_name: "clp",
    init: package_init,
    tasks: [
        task::compression::s3_compress_task,
        task::compression::fs_compress_task,
        task::compression::commit_task,
        task::query::clp_s_search_task,
        task::query::clp_s_top_n_search_task,
        task::query::clp_s_top_n_search_with_cutoff_task,
        task::query::clp_s_top_n_search_with_hit_ranges_task,
        task::query::count_timeline_task,
        task::query::aggregation::clp_s_aggregate_task,
        task::query::grouping::clp_s_group_task,
        task::query::clp_s_extract_json_task,
        task::query::commit_timeline_task,
        task::query::launch_top_n_query_subtrees_task,
        task::query::finish_hit_batch_task,
        task::query::finish_hit_batch_with_aggregators_task,
        task::query::publish_hits_task,
    ],
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::convert::identity;
    use std::fs;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::num::NonZeroU32;
    use std::num::NonZeroUsize;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use clp_rust_utils::archive::ArchiveUuid;
    use clp_rust_utils::clp_config::package::config::HitRangeLimit;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::QueryJobId;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::SelectedArchive;
    use clp_rust_utils::task_io::query::top_n::HitAggregators;
    use clp_rust_utils::task_io::query::top_n::HitBatchConfig;
    use clp_rust_utils::task_io::query::top_n::HitBatchOptions;
    use clp_rust_utils::task_io::query::top_n::HitSearch;
    use clp_rust_utils::task_io::query::top_n::TopNSearch;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::TaskContext;
    use spider_core::task::TimeoutPolicy;
    use spider_core::types::id::JobId;
    use spider_core::types::id::ResourceGroupId;
    use spider_core::types::id::TaskId;
    use spider_core::types::io::TaskGraphInput;
    use spider_core::types::io::TaskInputsSerializer;
    use spider_core::types::io::TaskOutput;
    use spider_core::types::io::TaskOutputsSerializer;
    use spider_tdl::ExecutionSuccessOutcome;
    use spider_tdl::TdlError;
    use spider_tdl::r#std::List;
    use spider_tdl::r#std::RankedRange;
    use spider_tdl::r#std::int64;

    use super::test_utils::start_results_cache_stand_in;

    const ARCHIVE_UUID: &str = "018e90e5-8b2a-4a61-a2fc-cac799936caf";
    const CLP_HOME_ENV_VAR: &str = "CLP_HOME";
    const RESULTS_CACHE_PORT_ENV_VAR: &str = "CLP_TDL_PACKAGE_TEST_RESULTS_CACHE_PORT";
    const EMPTY_LIST_QUERY: &str = "empty-list";
    const UNPARSABLE_QUERY: &str = "unparsable";

    #[test]
    fn registered_top_n_tasks_run_clp_s_and_use_their_aggregators() -> anyhow::Result<()> {
        const TEST_NAME: &str = "tests::registered_top_n_tasks_run_clp_s_and_use_their_aggregators";

        if let Ok(results_cache_port) = std::env::var(RESULTS_CACHE_PORT_ENV_VAR) {
            run_registered_top_n_searches(&results_cache_port)?;
            return run_registered_finisher(HitAggregators::Cutoff, Some(100), Some(50), 100);
        }

        // It accepts connections, but never answers.
        let results_cache = TcpListener::bind("127.0.0.1:0")?;
        let stderr = run_in_child_process(TEST_NAME, results_cache.local_addr()?.port())?;
        let events: Vec<_> = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|mut line| line["fields"].take())
            .filter(|fields| fields["query_job_id"] == "42")
            .collect();
        assert_eq!(
            events
                .iter()
                .map(|fields| &fields["message"])
                .collect::<Vec<_>>(),
            [
                "clp-s query task started.",
                "Narrowed the search to the cutoff.",
                "clp-s query task completed successfully.",
                "Reported the archive's hits.",
                "clp-s query task started.",
                "CLP archive hit search task failed.",
                "clp-s query task started.",
                "Narrowed the search to the cutoff.",
                "clp-s query task completed successfully.",
                "Failed to read the cutoff of the stored hits.",
                "Reported the archive's hits.",
                "clp-s query task started.",
                "CLP archive hit search task failed.",
                "Read the hit batch's progress.",
            ]
        );
        let progress = events.last().expect("the finisher logs the progress");
        assert_eq!(progress["source"], "aggregators");
        assert!(progress["elapsed_seconds"].is_f64(), "{progress}");
        Ok(())
    }

    #[test]
    fn registered_search_with_cutoff_reports_the_timestamp_of_the_nth_stored_hit()
    -> anyhow::Result<()> {
        const TEST_NAME: &str =
            "tests::registered_search_with_cutoff_reports_the_timestamp_of_the_nth_stored_hit";

        if std::env::var_os(RESULTS_CACHE_PORT_ENV_VAR).is_none() {
            let results_cache = start_results_cache_stand_in(HashMap::from([
                (42, (99..=150).collect()),
                (43, (102..=150).collect()),
            ]))?;
            run_in_child_process(TEST_NAME, results_cache.port)?;
            return Ok(());
        }

        super::package_init().map_err(|e| anyhow::anyhow!("{e}"))?;
        for (query_job_id, expected_cutoff) in [(42, Some(101)), (43, None)] {
            let outputs = execute_search(
                "query::clp_s_top_n_search_with_cutoff",
                query_job_id,
                "*",
                &[Some(90)],
            )?
            .expect("the search succeeds");
            assert_eq!(
                outputs,
                [expected_cutoff, Some(3)],
                "query job: {query_job_id}"
            );
        }
        Ok(())
    }

    #[test]
    fn registered_tasks_with_hit_ranges_never_contact_the_results_cache() -> anyhow::Result<()> {
        const TEST_NAME: &str =
            "tests::registered_tasks_with_hit_ranges_never_contact_the_results_cache";

        if let Ok(results_cache_port) = std::env::var(RESULTS_CACHE_PORT_ENV_VAR) {
            let max_hit_ranges =
                HitRangeLimit::try_from(NonZeroUsize::new(2).expect("2 is positive"))?;
            run_registered_searches_with_hit_ranges(&results_cache_port, max_hit_ranges)?;
            for (cutoff, num_hits, expected_begin) in [
                (Some(100), Some(50), 100),
                (None, Some(49), 80),
                (None, None, 80),
                (None, Some(50), 80),
            ] {
                run_registered_finisher(
                    HitAggregators::NthLargest { max_hit_ranges },
                    cutoff,
                    num_hits,
                    expected_begin,
                )?;
            }
            return Ok(());
        }

        // It closes every connection.
        let results_cache = TcpListener::bind("127.0.0.1:0")?;
        let address = results_cache.local_addr()?;
        let (peer_sender, peers) = mpsc::channel();
        thread::spawn(move || {
            while let Ok((_, peer)) = results_cache.accept() {
                if peer_sender.send(peer).is_err() {
                    break;
                }
            }
        });
        let stderr = run_in_child_process(TEST_NAME, address.port())?;
        let own_connection = TcpStream::connect(address)?;
        assert_eq!(
            peers.recv()?,
            own_connection.local_addr()?,
            "a task connected to the results cache"
        );
        let lines: Vec<_> = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let sources: Vec<_> = lines
            .iter()
            .map(|line| &line["fields"])
            .filter(|fields| fields["message"] == "Read the hit batch's progress.")
            .map(|fields| &fields["source"])
            .collect();
        assert_eq!(sources, ["aggregators"; 4]);
        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line["level"] == "WARN")
            .map(|line| &line["fields"])
            .collect();
        assert_eq!(
            warnings,
            [&serde_json::json!({
                "message": "The aggregators counted enough hits, but have no cutoff.",
                "query_job_id": 42,
                "num_hits": 50,
                "limit": 50,
            })]
        );
        Ok(())
    }

    /// Runs one of the tests above again in a child process with the environment that the package
    /// needs, since the package reads it only once per process.
    ///
    /// # Returns
    ///
    /// What the child process wrote to stderr on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`tempfile::tempdir`]'s errors.
    /// * [`install_stand_in`]'s errors.
    /// * [`fs::write`]'s errors.
    /// * [`std::env::current_exe`]'s errors.
    /// * [`Command::output`]'s errors.
    /// * [`String::from_utf8`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the test fails in the child process.
    fn run_in_child_process(test_name: &str, results_cache_port: u16) -> anyhow::Result<String> {
        let clp_home = tempfile::tempdir()?;
        install_stand_in(clp_home.path())?;
        let config_path = clp_home.path().join("clp-config.yaml");
        fs::write(
            &config_path,
            format!("results_cache: {{host: \"127.0.0.1\", port: {results_cache_port}}}\n"),
        )?;

        let output = Command::new(std::env::current_exe()?)
            .args([test_name, "--exact", "--nocapture"])
            .env(CLP_HOME_ENV_VAR, clp_home.path())
            .env("CLP_CONFIG_PATH", config_path)
            .env(RESULTS_CACHE_PORT_ENV_VAR, results_cache_port.to_string())
            .env("RUST_LOG", "info")
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            output.status.success(),
            "the child process failed: {}\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        Ok(stderr)
    }

    /// Runs the registered top-N search tasks with a results cache that never answers, and checks
    /// their clp-s commands and outputs.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`super::package_init`]'s errors.
    /// * [`std::env::var`]'s errors.
    /// * [`execute_search`]'s errors.
    /// * [`fs::read_to_string`]'s errors.
    /// * [`fs::remove_file`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if an assertion fails.
    fn run_registered_top_n_searches(results_cache_port: &str) -> anyhow::Result<()> {
        const NO_VALUE: Option<i64> = None;

        super::package_init().map_err(|e| anyhow::anyhow!("{e}"))?;
        let clp_home = PathBuf::from(std::env::var(CLP_HOME_ENV_VAR)?);
        let expected_args =
            expected_clp_s_args(&clp_home, results_cache_port, "90", "--print-result-stats");
        let args_path = clp_home.join("args");

        let outputs = execute_search("query::clp_s_top_n_search", 42, "*", &[Some(90), Some(50)])?
            .expect("the search succeeds");
        assert_eq!(fs::read_to_string(&args_path)?.trim_end(), expected_args);
        assert_eq!(outputs, [Some(100), Some(3)]);
        execute_search(
            "query::clp_s_top_n_search",
            42,
            UNPARSABLE_QUERY,
            &[NO_VALUE, NO_VALUE],
        )?
        .expect_err("the statistics can't be parsed");

        fs::remove_file(&args_path)?;
        let start = Instant::now();
        let outputs = execute_search(
            "query::clp_s_top_n_search_with_cutoff",
            42,
            "*",
            &[Some(90)],
        )?
        .expect("the stored hits don't depend on the cutoff");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "waited for the cutoff for {:?}",
            start.elapsed()
        );
        assert_eq!(fs::read_to_string(&args_path)?.trim_end(), expected_args);
        assert_eq!(outputs, [None, Some(3)]);
        execute_search(
            "query::clp_s_top_n_search_with_cutoff",
            42,
            UNPARSABLE_QUERY,
            &[NO_VALUE],
        )?
        .expect_err("the statistics can't be parsed");
        Ok(())
    }

    /// Runs the registered top-N search task that reports hit ranges, and checks its clp-s commands
    /// and outputs.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if a task doesn't have two outputs.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`super::package_init`]'s errors.
    /// * [`std::env::var`]'s errors.
    /// * [`execute_raw_search`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    /// * [`fs::read_to_string`]'s errors.
    /// * [`fs::remove_file`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if an assertion fails.
    fn run_registered_searches_with_hit_ranges(
        results_cache_port: &str,
        max_hit_ranges: HitRangeLimit,
    ) -> anyhow::Result<()> {
        super::package_init().map_err(|e| anyhow::anyhow!("{e}"))?;
        let clp_home = PathBuf::from(std::env::var(CLP_HOME_ENV_VAR)?);
        let args_path = clp_home.join("args");
        let search = |query_string, cutoff| {
            execute_raw_search(
                "query::clp_s_top_n_search_with_hit_ranges",
                42,
                query_string,
                Some(max_hit_ranges),
                &[cutoff],
            )
        };

        let ranges = vec![
            RankedRange {
                bound: 105,
                count: 2,
            },
            RankedRange {
                bound: 100,
                count: 1,
            },
        ];
        // The archive ends at 120.
        for (cutoff, expected_begin, expected_ranges, expected_num_hits) in [
            (None, Some("80"), Some(&ranges), Some(3)),
            (Some(90), Some("90"), Some(&ranges), Some(3)),
            (Some(120), Some("120"), Some(&ranges), Some(3)),
            (Some(121), None, None, None),
        ] {
            let outputs = search("*", cutoff)?.expect("the search succeeds");
            let [reported_ranges, num_hits] = outputs.as_slice() else {
                anyhow::bail!("expected two outputs, got {}", outputs.len());
            };
            assert_eq!(
                rmp_serde::from_slice::<Option<List<RankedRange<int64>>>>(reported_ranges)?
                    .as_ref(),
                expected_ranges,
                "cutoff: {cutoff:?}"
            );
            assert_eq!(
                rmp_serde::from_slice::<Option<int64>>(num_hits)?,
                expected_num_hits,
                "cutoff: {cutoff:?}"
            );
            assert_eq!(
                args_path.exists(),
                expected_begin.is_some(),
                "cutoff: {cutoff:?}"
            );
            if let Some(expected_begin) = expected_begin {
                assert_eq!(
                    fs::read_to_string(&args_path)?.trim_end(),
                    expected_clp_s_args(
                        &clp_home,
                        results_cache_port,
                        expected_begin,
                        "--print-result-ranges\n2"
                    )
                );
                fs::remove_file(&args_path)?;
            }
        }
        for invalid_query in [EMPTY_LIST_QUERY, UNPARSABLE_QUERY] {
            search(invalid_query, None)?.expect_err("clp-s printed no valid ranges");
        }
        Ok(())
    }

    /// # Returns
    ///
    /// The arguments, one per line, with which a search of [`execute_raw_search`] for query job 42
    /// and the query `*` runs clp-s. `stats_args` are the last ones.
    fn expected_clp_s_args(
        clp_home: &Path,
        results_cache_port: &str,
        begin_timestamp_millisecs: &str,
        stats_args: &str,
    ) -> String {
        let archives_path = super::common::spider_task_executor_config()
            .abs_archive_output_staging(clp_home)
            .join("default");
        [
            "s",
            &archives_path.to_string_lossy(),
            "--archive-id",
            ARCHIVE_UUID,
            "*",
            "--tge",
            begin_timestamp_millisecs,
            "--tle",
            "150",
            "results-cache",
            "--uri",
            &format!("mongodb://127.0.0.1:{results_cache_port}/clp-query-results"),
            "--collection",
            "42",
            "--max-num-results",
            "50",
            "--dataset",
            "default",
            stats_args,
        ]
        .join("\n")
    }

    /// Runs the registered finisher after a batch whose aggregators have the given values, and
    /// checks that the next batch searches from `expected_begin_timestamp_millisecs` on.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the task returns an unexpected number of outputs or child jobs.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskInputsSerializer::append_serialize`]'s errors.
    /// * [`HitBatchConfig::new`]'s errors.
    /// * [`search_query`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`execute_task`]'s errors.
    /// * [`TaskOutputsSerializer::deserialize`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    /// * [`TaskGraphInput::from_zstd_compressed_bytes`]'s errors.
    /// * [`TimeRange::new`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if an assertion fails.
    fn run_registered_finisher(
        aggregators: HitAggregators,
        cutoff_timestamp_millisecs: Option<i64>,
        num_hits: Option<i64>,
        expected_begin_timestamp_millisecs: i64,
    ) -> anyhow::Result<()> {
        let mut inputs = TaskInputsSerializer::new();
        inputs.append_serialize(&TopNSearch::new(
            42,
            search_query("*")?,
            vec![SelectedArchive {
                dataset: DatasetName::default(),
                uuid: ARCHIVE_UUID.parse()?,
                end_timestamp_millisecs: 110,
                timeout_policy: TimeoutPolicy::default(),
            }],
            0,
            NonZeroU32::new(50).expect("50 is positive"),
            &HitBatchConfig::new(
                NonZeroUsize::MIN,
                NonZeroUsize::MIN,
                HitBatchOptions {
                    aggregators,
                    ..HitBatchOptions::default()
                },
            )?,
        ))?;
        inputs.append_serialize(&cutoff_timestamp_millisecs)?;
        inputs.append_serialize(&num_hits)?;
        let (outputs, children, ..) =
            execute_task("query::finish_hit_batch_with_aggregators", inputs)?
                .expect("the finisher succeeds")
                .into_parts();

        let outputs = TaskOutputsSerializer::deserialize(&outputs)?;
        let [query_job_id] = outputs.as_slice() else {
            anyhow::bail!("expected one output, got {}", outputs.len());
        };
        assert_eq!(rmp_serde::from_slice::<QueryJobId>(query_job_id)?, 42);
        let [next] = children.as_slice() else {
            anyhow::bail!("expected one child submission, got {}", children.len());
        };
        let values =
            TaskGraphInput::from_zstd_compressed_bytes(&next.compressed_serialized_job_inputs)?
                .into_positional_inputs(identity);
        assert_eq!(
            rmp_serde::from_slice::<HitSearch>(&values[0])?
                .query
                .time_range,
            TimeRange::new(Some(expected_begin_timestamp_millisecs), Some(150))?
        );
        Ok(())
    }

    /// Executes a registered top-N search task as [`execute_raw_search`] does, without a limit of
    /// hit ranges.
    ///
    /// # Returns
    ///
    /// The integers that the task has for its aggregators, or the task's error, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`execute_raw_search`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    fn execute_search(
        task_name: &str,
        query_job_id: QueryJobId,
        query_string: &'static str,
        aggregator_values: &[Option<i64>],
    ) -> anyhow::Result<Result<Vec<Option<i64>>, TdlError>> {
        let outputs = execute_raw_search(
            task_name,
            query_job_id,
            query_string,
            None,
            aggregator_values,
        )?;
        Ok(match outputs {
            Ok(outputs) => Ok(outputs
                .iter()
                .map(|output| rmp_serde::from_slice(output))
                .collect::<Result<_, _>>()?),
            Err(error) => Err(error),
        })
    }

    /// Executes a registered top-N search task for the 50 newest hits from 80 to 150, on an archive
    /// that ends at 120.
    ///
    /// # Returns
    ///
    /// The serialized outputs that the task has for its aggregators, or the task's error, on
    /// success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskInputsSerializer::append_serialize`]'s errors.
    /// * [`search_query`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`execute_task`]'s errors.
    /// * [`TaskOutputsSerializer::deserialize`]'s errors.
    fn execute_raw_search(
        task_name: &str,
        query_job_id: QueryJobId,
        query_string: &'static str,
        max_hit_ranges: Option<HitRangeLimit>,
        aggregator_values: &[Option<i64>],
    ) -> anyhow::Result<Result<Vec<TaskOutput>, TdlError>> {
        let mut inputs = TaskInputsSerializer::new();
        inputs.append_serialize(&HitSearch {
            query_job_id,
            query: search_query(query_string)?,
            limit: NonZeroU32::new(50).expect("50 is positive"),
        })?;
        inputs.append_serialize(&DatasetName::default())?;
        inputs.append_serialize(&ARCHIVE_UUID.parse::<ArchiveUuid>()?)?;
        inputs.append_serialize(&120_i64)?;
        if let Some(max_hit_ranges) = max_hit_ranges {
            inputs.append_serialize(&max_hit_ranges)?;
        }
        for value in aggregator_values {
            inputs.append_serialize(value)?;
        }
        Ok(match execute_task(task_name, inputs)? {
            Ok(outcome) => Ok(TaskOutputsSerializer::deserialize(outcome.outputs())?),
            Err(error) => Err(error),
        })
    }

    /// # Returns
    ///
    /// A query on the default dataset for events from 80 to 150 on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`NonEmptyDatasetNames::try_from`]'s errors.
    /// * [`TimeRange::new`]'s errors.
    fn search_query(query_string: &'static str) -> anyhow::Result<SearchQuery> {
        Ok(SearchQuery {
            datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])?,
            query_string: NonEmptyString::from_static_str(query_string),
            time_range: TimeRange::new(Some(80), Some(150))?,
            ignore_case: false,
        })
    }

    /// Executes a registered task.
    ///
    /// # Returns
    ///
    /// The task's result on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskContext::new`]'s errors.
    /// * [`rmp_serde::to_vec`]'s errors.
    /// * [`ExecutionSuccessOutcome::from_wire`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the task isn't registered.
    fn execute_task(
        task_name: &str,
        inputs: TaskInputsSerializer,
    ) -> anyhow::Result<Result<ExecutionSuccessOutcome, TdlError>> {
        let context = TaskContext::new(
            JobId::random(),
            TaskId::Index(0),
            0,
            ResourceGroupId::random(),
            None,
        )?;
        let result = super::__SPIDER_TDL_REGISTRY
            .get(task_name)
            .expect("the task must be registered")
            .execute_raw(&rmp_serde::to_vec(&context)?, &inputs.release());
        Ok(match result {
            Ok(outcome) => Ok(ExecutionSuccessOutcome::from_wire(outcome)?),
            Err(error) => Err(rmp_serde::from_slice(&error)?),
        })
    }

    /// Installs a stand-in for clp-s that writes its arguments to `clp_home` and prints statistics.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`fs::create_dir`]'s errors.
    /// * [`fs::write`]'s errors.
    /// * [`fs::set_permissions`]'s errors.
    fn install_stand_in(clp_home: &Path) -> anyhow::Result<()> {
        let bin_directory = clp_home.join("bin");
        let clp_s_path = bin_directory.join("clp-s");
        fs::create_dir(bin_directory)?;
        fs::write(
            &clp_s_path,
            format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$CLP_HOME/args"
case "$5 $*" in
    {UNPARSABLE_QUERY}\ *) echo {UNPARSABLE_QUERY} ;;
    {EMPTY_LIST_QUERY}\ *) echo '[]' ;;
    *--print-result-ranges*)
        echo '[{{"min_timestamp":105,"num_results":2}},{{"min_timestamp":100,"num_results":1}}]'
        ;;
    *) echo '{{"min_timestamp":100,"num_results":3}}' ;;
esac
"#
            ),
        )?;
        fs::set_permissions(clp_s_path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }
}
