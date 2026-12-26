//! The `clp-s` search of a single archive in a top-N hit batch whose searches share a cutoff while
//! they run.

use std::num::NonZeroU32;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::clp_config::package::config::HitRangeLimit;
use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
use clp_rust_utils::clp_config::package::config::StorageEngine;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::job_config::ReversedTimeRangeError;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::job_config::TimeRange;
use clp_rust_utils::task_io::query::top_n::HitSearch;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use spider_tdl::TaskContext;
use spider_tdl::r#std::List;
use spider_tdl::r#std::RankedRange;
use spider_tdl::r#std::int64;

use crate::common::clp_home;
use crate::common::runtime;
use crate::task::query::archive_input::ArchiveDescriptor;
use crate::task::query::search::build_clp_s_query_command;
use crate::task::query::search::build_clp_s_results_cache_output_args;
use crate::task::query::search::ensure_clp_s_succeeded;
use crate::task::query::top_n::read_cutoff;
use crate::task::utils::clp_binary_path;

/// One archive's search in a top-N hit batch.
///
/// # Type Parameters
///
/// * `'task` - The lifetime of the borrowed task context, config, and inputs.
pub(super) struct ArchiveHitSearch<'task> {
    pub(super) ctx: &'task TaskContext,
    pub(super) config: &'task SpiderTaskExecutorConfig,
    pub(super) input: &'task HitSearch,
    pub(super) dataset: &'task DatasetName,
    pub(super) archive_uuid: ArchiveUuid,

    /// The latest timestamp that an event of the archive can have.
    pub(super) timestamp_upper_bound_millisecs: i64,
}

impl ArchiveHitSearch<'_> {
    /// Searches the archive, unless the hits that the chain's tasks have counted so far show that
    /// it can't contribute.
    ///
    /// # Returns
    ///
    /// The statistics of the hits this search stored on success, or [`None`] if it was skipped or
    /// has no statistics.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::search`]'s errors.
    pub(super) fn search_with_hit_stats(
        &self,
        min_timestamp_millisecs: Option<i64>,
        num_hits: Option<i64>,
    ) -> anyhow::Result<Option<HitStats>> {
        let cutoff_timestamp_millisecs =
            cutoff_from_counted_hits(min_timestamp_millisecs, num_hits, self.input.limit);
        let stats = self.search(
            cutoff_timestamp_millisecs,
            num_hits,
            &["--print-result-stats"],
        )?;
        if let Some(stats) = &stats {
            self.log_hit_stats(stats, None, None);
        }
        Ok(stats)
    }

    /// Searches the archive, unless the latest cutoff that the chain's tasks have read so far shows
    /// that it can't contribute.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The cutoff that this task read from the results cache after its search, or [`None`] if:
    ///   * the search was skipped or has no statistics;
    ///   * the results cache holds fewer than N hits; or
    ///   * the cutoff couldn't be read in time.
    /// * The number of hits this search stored, or [`None`] if it was skipped or has no statistics.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::search`]'s errors.
    pub(super) fn search_with_cutoff(
        &self,
        cutoff_timestamp_millisecs: Option<i64>,
    ) -> anyhow::Result<(Option<i64>, Option<i64>)> {
        let Some(stats) =
            self.search::<HitStats>(cutoff_timestamp_millisecs, None, &["--print-result-stats"])?
        else {
            return Ok((None, None));
        };
        let new_cutoff_timestamp_millisecs = runtime()
            .block_on(read_cutoff(self.input.query_job_id, self.input.limit))
            .unwrap_or_else(|e| {
                tracing::warn!(
                    job_id = % self.ctx.job_id(),
                    task_id = % self.ctx.task_id(),
                    task_instance_id = % self.ctx.task_instance_id(),
                    query_job_id = % self.input.query_job_id,
                    error = ? e,
                    "Failed to read the cutoff of the stored hits."
                );
                None
            });
        self.log_hit_stats(&stats, new_cutoff_timestamp_millisecs, None);
        Ok((
            new_cutoff_timestamp_millisecs,
            Some(i64::from(stats.num_results.get())),
        ))
    }

    /// Searches the archive, unless the hit ranges that the chain's tasks have reported so far show
    /// that it can't contribute.
    ///
    /// # Returns
    ///
    /// On success, [`None`] if the search was skipped or has no statistics, or a tuple containing:
    ///
    /// * At most `max_hit_ranges` ranges of the hits this search stored.
    /// * The number of these hits.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if clp-s printed an empty list of ranges.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::search`]'s errors.
    pub(super) fn search_with_hit_ranges(
        &self,
        max_hit_ranges: HitRangeLimit,
        cutoff_timestamp_millisecs: Option<i64>,
    ) -> anyhow::Result<Option<(List<RankedRange<int64>>, int64)>> {
        let Some(ranges) = self.search::<Vec<HitStats>>(
            cutoff_timestamp_millisecs,
            None,
            &["--print-result-ranges", &max_hit_ranges.to_string()],
        )?
        else {
            return Ok(None);
        };
        let Some(stats) = ranges.iter().copied().reduce(HitStats::merge) else {
            anyhow::bail!("clp-s printed an empty list of result ranges");
        };
        self.log_hit_stats(&stats, None, Some(ranges.len()));
        let ranges = ranges
            .into_iter()
            .map(|range| RankedRange {
                bound: range.min_timestamp_millisecs,
                count: int64::from(range.num_results.get()),
            })
            .collect();
        Ok(Some((ranges, int64::from(stats.num_results.get()))))
    }

    /// Logs why a search of this archive failed.
    pub(super) fn log_failure(&self, error: &anyhow::Error) {
        tracing::error!(
            job_id = % self.ctx.job_id(),
            task_id = % self.ctx.task_id(),
            task_instance_id = % self.ctx.task_instance_id(),
            query_job_id = % self.input.query_job_id,
            dataset = % self.dataset,
            archive_uuid = % self.archive_uuid,
            error = ? error,
            "CLP archive hit search task failed."
        );
    }

    /// Searches the part of the archive that the cutoff keeps with clp-s, or skips the archive if
    /// all of its events are older than the cutoff. `num_hits` is only logged. `stats_args` are the
    /// clp-s arguments that select the statistics to print.
    ///
    /// # Type Parameters
    ///
    /// * `StatsType` - The type of the printed statistics.
    ///
    /// # Returns
    ///
    /// The statistics of the hits this search stored on success, or [`None`] if it was skipped or
    /// has no statistics.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the configured storage engine is not [`StorageEngine::ClpS`].
    ///
    /// ## Forwarded from calls
    ///
    /// * [`apply_cutoff`]'s errors.
    /// * [`ArchiveDescriptor::resolve`]'s errors.
    /// * [`run_clp_s_hit_search`]'s errors.
    fn search<StatsType: DeserializeOwned>(
        &self,
        cutoff_timestamp_millisecs: Option<i64>,
        num_hits: Option<i64>,
        stats_args: &[&str],
    ) -> anyhow::Result<Option<StatsType>> {
        anyhow::ensure!(
            StorageEngine::ClpS == self.config.package.storage_engine,
            "the clp-s query task requires the `clp-s` storage engine"
        );
        let Some(time_range) = apply_cutoff(
            self.input.query.time_range,
            self.timestamp_upper_bound_millisecs,
            cutoff_timestamp_millisecs,
        )?
        else {
            tracing::info!(
                job_id = % self.ctx.job_id(),
                task_id = % self.ctx.task_id(),
                task_instance_id = % self.ctx.task_instance_id(),
                query_job_id = % self.input.query_job_id,
                dataset = % self.dataset,
                archive_uuid = % self.archive_uuid,
                timestamp_upper_bound_millisecs = self.timestamp_upper_bound_millisecs,
                cutoff_timestamp_millisecs,
                num_hits,
                "Skipped the archive."
            );
            return Ok(None);
        };

        tracing::info!(
            job_id = % self.ctx.job_id(),
            task_id = % self.ctx.task_id(),
            task_instance_id = % self.ctx.task_instance_id(),
            query_job_id = % self.input.query_job_id,
            dataset = % self.dataset,
            archive_uuid = % self.archive_uuid,
            "clp-s query task started."
        );
        if time_range != self.input.query.time_range {
            tracing::info!(
                job_id = % self.ctx.job_id(),
                task_id = % self.ctx.task_id(),
                task_instance_id = % self.ctx.task_instance_id(),
                query_job_id = % self.input.query_job_id,
                cutoff_timestamp_millisecs,
                "Narrowed the search to the cutoff."
            );
        }

        let clp_home = clp_home();
        let archive_descriptor = ArchiveDescriptor::resolve(
            &runtime(),
            clp_home,
            self.config,
            self.dataset,
            self.archive_uuid,
        )?;
        let mut command = build_clp_s_query_command(
            &clp_binary_path(clp_home, "clp-s"),
            &archive_descriptor,
            &SearchQuery {
                time_range,
                ..self.input.query.clone()
            },
        );
        command
            .args(build_clp_s_results_cache_output_args(
                &self.config.results_cache,
                Some(self.input.limit),
                &self.input.query_job_id.to_string(),
                self.dataset.as_str(),
            ))
            .args(stats_args);
        let stats = run_clp_s_hit_search(&mut command)?;

        tracing::info!(
            job_id = % self.ctx.job_id(),
            task_id = % self.ctx.task_id(),
            task_instance_id = % self.ctx.task_instance_id(),
            query_job_id = % self.input.query_job_id,
            "clp-s query task completed successfully."
        );
        Ok(stats)
    }

    /// Logs the hits that this search stored. `cutoff_timestamp_millisecs` is the cutoff that the
    /// task read after the search, if any, not the one that it applied. `num_hit_ranges` is the
    /// number of ranges that it reports, if it reports ranges.
    fn log_hit_stats(
        &self,
        stats: &HitStats,
        cutoff_timestamp_millisecs: Option<i64>,
        num_hit_ranges: Option<usize>,
    ) {
        tracing::info!(
            job_id = % self.ctx.job_id(),
            task_id = % self.ctx.task_id(),
            task_instance_id = % self.ctx.task_instance_id(),
            query_job_id = % self.input.query_job_id,
            num_results = stats.num_results.get(),
            min_timestamp_millisecs = stats.min_timestamp_millisecs,
            cutoff_timestamp_millisecs,
            num_hit_ranges,
            "Reported the archive's hits."
        );
    }
}

/// The statistics of the hits that clp-s stored from one archive, or of one range of them, as it
/// prints them. It prints none if it stored no hits or can't count them, since the archive has no
/// log order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct HitStats {
    pub(super) num_results: NonZeroU32,

    #[serde(rename = "min_timestamp")]
    pub(super) min_timestamp_millisecs: i64,
}

impl HitStats {
    /// # Returns
    ///
    /// The statistics of the hits of both ranges.
    fn merge(self, other: Self) -> Self {
        Self {
            num_results: self.num_results.saturating_add(other.num_results.get()),
            min_timestamp_millisecs: self
                .min_timestamp_millisecs
                .min(other.min_timestamp_millisecs),
        }
    }
}

/// # Returns
///
/// The minimum timestamp of the hits that the chain's tasks have counted so far, or [`None`] if
/// these are fewer than `limit`.
fn cutoff_from_counted_hits(
    min_timestamp_millisecs: Option<i64>,
    num_hits: Option<i64>,
    limit: NonZeroU32,
) -> Option<i64> {
    min_timestamp_millisecs
        .filter(|_| num_hits.is_some_and(|num_hits| num_hits >= i64::from(limit.get())))
}

/// Applies a cutoff to the time range that a search of an archive covers. An archive that ends
/// exactly at the cutoff is searched, since its hits can still win a tie by their ID.
///
/// # Returns
///
/// The time range to search on success, or [`None`] if every event of the archive is older than the
/// cutoff.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TimeRange::narrow_to_cutoff`]'s errors.
fn apply_cutoff(
    time_range: TimeRange,
    timestamp_upper_bound_millisecs: i64,
    cutoff_timestamp_millisecs: Option<i64>,
) -> Result<Option<TimeRange>, ReversedTimeRangeError> {
    match cutoff_timestamp_millisecs {
        None => Ok(Some(time_range)),
        Some(cutoff) if timestamp_upper_bound_millisecs < cutoff => Ok(None),
        Some(cutoff) => time_range.narrow_to_cutoff(cutoff).map(Some),
    }
}

/// Runs a clp-s search command that prints the statistics of its results, blocking until it exits.
///
/// # Type Parameters
///
/// * `StatsType` - The type of the printed statistics.
///
/// # Returns
///
/// The printed statistics on success, or [`None`] if clp-s printed none.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`Command::output`]'s errors.
/// * [`ensure_clp_s_succeeded`]'s errors.
/// * [`parse_hit_stats`]'s errors.
fn run_clp_s_hit_search<StatsType: DeserializeOwned>(
    command: &mut Command,
) -> anyhow::Result<Option<StatsType>> {
    let output = command.stdin(Stdio::null()).output().with_context(|| {
        format!(
            "failed to run clp-s at {}",
            Path::new(command.get_program()).display()
        )
    })?;
    ensure_clp_s_succeeded(output.status, &String::from_utf8_lossy(&output.stderr))?;
    parse_hit_stats(&output.stdout)
}

/// # Type Parameters
///
/// * `StatsType` - The type of the printed statistics.
///
/// # Returns
///
/// The statistics that a successful clp-s search printed on success, or [`None`] if it printed
/// none.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`serde_json::from_slice`]'s errors, which include more than one line of output.
fn parse_hit_stats<StatsType: DeserializeOwned>(
    stdout: &[u8],
) -> anyhow::Result<Option<StatsType>> {
    if stdout.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(stdout)
        .with_context(|| {
            format!(
                "failed to parse the result statistics of clp-s: {:?}",
                String::from_utf8_lossy(stdout)
            )
        })
        .map(Some)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::process::Command;

    use clp_rust_utils::clp_config::package::config::HitRangeLimit;
    use clp_rust_utils::clp_config::package::config::Package;
    use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
    use clp_rust_utils::clp_config::package::config::StorageEngine;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::top_n::HitSearch;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_tdl::TaskContextBuilder;

    use super::ArchiveHitSearch;
    use super::HitStats;
    use super::apply_cutoff;
    use super::cutoff_from_counted_hits;
    use super::parse_hit_stats;
    use super::run_clp_s_hit_search;

    #[test]
    fn cutoff_from_counted_hits_requires_the_limit() {
        let limit = NonZeroU32::new(50).expect("50 is positive");
        for (min_timestamp_millisecs, num_hits, expected) in [
            (None, None, None),
            (Some(100), Some(49), None),
            (Some(100), Some(50), Some(100)),
            (Some(-1), Some(51), Some(-1)),
        ] {
            assert_eq!(
                cutoff_from_counted_hits(min_timestamp_millisecs, num_hits, limit),
                expected,
                "minimum: {min_timestamp_millisecs:?}, number: {num_hits:?}"
            );
        }
    }

    #[test]
    fn apply_cutoff_skips_only_older_archives_and_narrows_the_others() -> anyhow::Result<()> {
        for (begin, upper_bound, cutoff, expected_begin) in [
            (None, 0, None, Some(None)),
            (Some(90), 99, None, Some(Some(90))),
            (None, 99, Some(100), None),
            (Some(90), 99, Some(100), None),
            (None, 100, Some(100), Some(Some(100))),
            (Some(90), 101, Some(100), Some(Some(100))),
            (Some(110), 120, Some(100), Some(Some(110))),
            (None, 0, Some(1), None),
            (None, 0, Some(0), Some(None)),
            (None, 0, Some(-1), Some(None)),
        ] {
            let expected = match expected_begin {
                Some(expected_begin) => Some(TimeRange::new(expected_begin, Some(150))?),
                None => None,
            };
            assert_eq!(
                apply_cutoff(TimeRange::new(begin, Some(150))?, upper_bound, cutoff)?,
                expected,
                "begin: {begin:?}, upper bound: {upper_bound}, cutoff: {cutoff:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn parse_hit_stats_accepts_at_most_one_line() -> anyhow::Result<()> {
        const VALID_LINE: &str = "{\"min_timestamp\":-5,\"num_results\":50}\n";

        assert_eq!(parse_hit_stats::<HitStats>(b"")?, None);
        assert_eq!(
            parse_hit_stats(VALID_LINE.as_bytes())?,
            Some(HitStats {
                num_results: NonZeroU32::new(50).expect("50 is positive"),
                min_timestamp_millisecs: -5,
            })
        );
        for invalid_output in [
            "\n",
            "garbage\n",
            "{\"min_timestamp\":100}\n",
            "{\"min_timestamp\":100,\"num_results\":0}\n",
            &VALID_LINE.repeat(2),
        ] {
            let error = parse_hit_stats::<HitStats>(invalid_output.as_bytes())
                .expect_err("only one complete line is valid");
            assert!(
                error
                    .to_string()
                    .contains("failed to parse the result statistics"),
                "unexpected error for {invalid_output:?}: {error:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn run_clp_s_hit_search_rejects_the_statistics_of_a_failed_search() -> anyhow::Result<()> {
        const PRINT_STATS: &str = r#"echo '{"min_timestamp":100,"num_results":1}'"#;

        assert_eq!(
            run_clp_s_hit_search(Command::new("sh").arg("-c").arg(PRINT_STATS))?,
            Some(HitStats {
                num_results: NonZeroU32::MIN,
                min_timestamp_millisecs: 100,
            })
        );
        let error = run_clp_s_hit_search::<HitStats>(
            Command::new("sh")
                .arg("-c")
                .arg(format!("{PRINT_STATS}; exit 1")),
        )
        .expect_err("a failed search must not report hits");
        assert!(error.to_string().contains("clp-s exited on error"));
        Ok(())
    }

    #[test]
    fn older_archives_are_skipped_without_opening_them() -> anyhow::Result<()> {
        let config = SpiderTaskExecutorConfig {
            package: Package {
                storage_engine: StorageEngine::ClpS,
            },
            ..SpiderTaskExecutorConfig::default()
        };
        let (ctx, _child_job_submission_handle) = TaskContextBuilder::index(0).build()?;
        let dataset = DatasetName::default();
        let search = ArchiveHitSearch {
            ctx: &ctx,
            config: &config,
            input: &HitSearch {
                query_job_id: 42,
                query: SearchQuery {
                    datasets: NonEmptyDatasetNames::try_from(vec![dataset.clone()])?,
                    query_string: NonEmptyString::from_static_str("*"),
                    time_range: TimeRange::default(),
                    ignore_case: false,
                },
                limit: NonZeroU32::new(50).expect("50 is positive"),
            },
            dataset: &dataset,
            archive_uuid: "00000000-0000-0000-0000-000000000001".parse()?,
            timestamp_upper_bound_millisecs: 99,
        };
        assert_eq!(search.search_with_hit_stats(Some(100), Some(50))?, None);
        assert_eq!(search.search_with_cutoff(Some(100))?, (None, None));
        assert_eq!(
            search.search_with_hit_ranges(HitRangeLimit::default(), Some(100))?,
            None
        );
        Ok(())
    }
}
