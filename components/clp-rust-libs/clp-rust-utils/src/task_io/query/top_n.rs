//! Spider task graphs and continuation state for bounded results-cache searches.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use spider_core::task::AggregatorDescriptor;
use spider_core::task::AggregatorId;
use spider_core::task::AggregatorOperation;
use spider_core::task::AggregatorValueType;
use spider_core::task::DataTypeDescriptor;
use spider_core::task::ExecutionPolicy;
use spider_core::task::TaskDescriptor;
use spider_core::task::TaskGraph;
use spider_core::task::TdlContext;
use spider_core::task::TerminationTaskDescriptor;
use spider_core::task::ValueTypeDescriptor;
use spider_core::types::io::SharedInputId;
use spider_core::types::io::TaskGraphInput;
use spider_core::types::io::TaskGraphInputBuilder;

use crate::clp_config::package::config::HitRangeLimit;
use crate::clp_config::package::config::QueryCoordinator;
use crate::clp_config::package::config::TopNBatchPolicy;
use crate::clp_config::package::config::TopNHitAggregators;
use crate::dataset::DatasetName;
use crate::job_config::Aggregation;
use crate::job_config::QueryJobId;
use crate::job_config::QueryOutput;
use crate::job_config::ResultsCacheOutput;
use crate::job_config::ReversedTimeRangeError;
use crate::job_config::SearchQuery;
use crate::task_io::query::SelectedArchive;

/// An error building a top-N search graph.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot build a search graph without archives")]
    EmptySelection,

    #[error("cannot build a hit graph with no remaining batch levels")]
    ExhaustedDepth,

    #[error("hit batch budget {batches_left} exceeds the limit of {max_batches}")]
    BatchDepthExceeded {
        batches_left: usize,
        max_batches: usize,
    },

    #[error(transparent)]
    Graph(#[from] spider_core::task::Error),

    #[error(transparent)]
    Input(#[from] spider_core::types::io::TaskGraphInputError),

    #[error(transparent)]
    TimeRange(#[from] ReversedTimeRangeError),
}

/// What is known about a hit collection after a batch.
#[derive(Debug, Eq, PartialEq)]
pub enum HitProgress {
    /// No cutoff is known. `count` is less than N, and an estimate of the number of distinct search
    /// hits in the hit collection, which can hold N or more.
    BelowLimit { count: u32 },

    /// The hit collection holds at least N distinct search hits that aren't older than
    /// `nth_timestamp_millisecs`: the cutoff below which an unopened archive can't contribute. It's
    /// the timestamp of the Nth hit in the API's sort order (timestamp descending, then `_id`
    /// ascending), or an earlier one.
    AtLimit { nth_timestamp_millisecs: i64 },
}

impl HitProgress {
    /// # Returns
    ///
    /// The cutoff below which an unopened archive can't contribute, or [`None`] if none is known.
    #[must_use]
    pub const fn cutoff_timestamp_millisecs(&self) -> Option<i64> {
        match *self {
            Self::BelowLimit { .. } => None,
            Self::AtLimit {
                nth_timestamp_millisecs,
            } => Some(nth_timestamp_millisecs),
        }
    }
}

/// The values that the archive searches of a hit-batch chain share, as [`TopNHitAggregators`]
/// describes them, and their settings.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum HitAggregators {
    #[default]
    None,

    MinSum,
    Cutoff,
    NthLargest {
        max_hit_ranges: HitRangeLimit,
    },
}

impl HitAggregators {
    /// # Returns
    ///
    /// The number of aggregators that the chain's first batch defines.
    const fn num_aggregators(self) -> u32 {
        match self {
            Self::None => 0,
            Self::MinSum | Self::Cutoff | Self::NthLargest { .. } => 2,
        }
    }
}

/// The optional behaviours of a search's hit-batch chain.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HitBatchOptions {
    /// The values that the chain's archive searches share.
    pub aggregators: HitAggregators,

    /// How the width of each batch after the first one is chosen.
    pub batch_policy: TopNBatchPolicy,
}

impl From<&QueryCoordinator> for HitBatchOptions {
    fn from(config: &QueryCoordinator) -> Self {
        Self {
            aggregators: match config.top_n_hit_aggregators {
                TopNHitAggregators::None => HitAggregators::None,
                TopNHitAggregators::MinSum => HitAggregators::MinSum,
                TopNHitAggregators::Cutoff => HitAggregators::Cutoff,
                TopNHitAggregators::NthLargest => HitAggregators::NthLargest {
                    max_hit_ranges: config.top_n_max_hit_ranges,
                },
            },
            batch_policy: config.top_n_batch_policy,
        }
    }
}

/// Validated settings of a search's hit-batch chain.
#[derive(Debug, PartialEq, Eq)]
pub struct HitBatchConfig {
    /// The initial batch width W: the first batch's width and the floor of every later width.
    initial_batch_size: NonZeroUsize,

    /// The number of hit-batch levels the chain may use.
    max_batches: NonZeroUsize,

    options: HitBatchOptions,
}

impl HitBatchConfig {
    /// # Returns
    ///
    /// The batch settings for a root search, using as many levels as Spider permits.
    ///
    /// # Panics
    ///
    /// Panics if Spider's depth limit does not allow any hit batches.
    #[must_use]
    pub const fn for_root(
        initial_batch_size: NonZeroUsize,
        has_timeline: bool,
        options: HitBatchOptions,
    ) -> Self {
        let max_batches = if has_timeline {
            MAX_LAUNCHER_ROOT_BATCHES
        } else {
            MAX_HIT_ROOT_BATCHES
        };
        Self {
            initial_batch_size,
            max_batches: NonZeroUsize::new(max_batches)
                .expect("Spider permits at least one level of hit batches"),
            options,
        }
    }

    /// Factory function.
    ///
    /// # Returns
    ///
    /// The validated hit-batch settings on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::BatchDepthExceeded`] if `max_batches` exceeds the hit root's limit.
    pub const fn new(
        initial_batch_size: NonZeroUsize,
        max_batches: NonZeroUsize,
        options: HitBatchOptions,
    ) -> Result<Self, Error> {
        if max_batches.get() > MAX_HIT_ROOT_BATCHES {
            return Err(Error::BatchDepthExceeded {
                batches_left: max_batches.get(),
                max_batches: MAX_HIT_ROOT_BATCHES,
            });
        }
        Ok(Self {
            initial_batch_size,
            max_batches,
            options,
        })
    }
}

/// The input that the archive searches of a hit batch have in common, if they share aggregators.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HitSearch {
    pub query_job_id: QueryJobId,
    pub query: SearchQuery,

    /// The number of hits N that the top-N search keeps.
    pub limit: NonZeroU32,
}

/// Frozen search inputs and state for the unopened archive suffix.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TopNSearch {
    job_id: QueryJobId,
    query: SearchQuery,
    #[serde(deserialize_with = "TopNSearch::deserialize_ordered_archives")]
    archives: Vec<SelectedArchive>,
    archive_task_max_num_retry: u32,
    limit: NonZeroU32,
    initial_batch_size: NonZeroUsize,
    current_batch_size: NonZeroUsize,
    previous_hit_count: u32,
    cutoff_timestamp_millisecs: Option<i64>,
    batches_left: usize,

    /// A state serializes as an array, so this must stay the only field that can be left out, and
    /// the last one.
    #[serde(default, skip_serializing_if = "is_default")]
    options: HitBatchOptions,
}

impl TopNSearch {
    /// # Returns
    ///
    /// Search state with the archive selection ordered by descending upper bound.
    #[must_use]
    pub fn new(
        job_id: QueryJobId,
        query: SearchQuery,
        mut archives: Vec<SelectedArchive>,
        archive_task_max_num_retry: u32,
        limit: NonZeroU32,
        batch_config: &HitBatchConfig,
    ) -> Self {
        archives.sort_unstable_by_key(|archive| {
            std::cmp::Reverse(timestamp_upper_bound_millisecs(
                archive.end_timestamp_millisecs,
            ))
        });
        Self {
            job_id,
            query,
            archives,
            archive_task_max_num_retry,
            limit,
            initial_batch_size: batch_config.initial_batch_size,
            current_batch_size: batch_config.initial_batch_size,
            previous_hit_count: 0,
            cutoff_timestamp_millisecs: None,
            batches_left: batch_config.max_batches.get(),
            options: batch_config.options,
        }
    }

    /// # Returns
    ///
    /// The CLP query job ID.
    #[must_use]
    pub const fn job_id(&self) -> QueryJobId {
        self.job_id
    }

    /// # Returns
    ///
    /// The search's positive hit limit.
    #[must_use]
    pub const fn limit(&self) -> NonZeroU32 {
        self.limit
    }

    /// # Returns
    ///
    /// The number of archives in the unopened suffix.
    #[must_use]
    pub const fn num_remaining_archives(&self) -> usize {
        self.archives.len()
    }

    /// Checks whether the hit batch budget fits below the launcher root.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::BatchDepthExceeded`] if the remaining budget exceeds the launcher root's limit.
    pub const fn validate_launcher_root_depth(&self) -> Result<(), Error> {
        if self.batches_left > MAX_LAUNCHER_ROOT_BATCHES {
            return Err(Error::BatchDepthExceeded {
                batches_left: self.batches_left,
                max_batches: MAX_LAUNCHER_ROOT_BATCHES,
            });
        }
        Ok(())
    }

    /// Derives the hit collection's progress from the values that the chain's aggregators have
    /// after every search of the latest batch has reported.
    ///
    /// The hit collection itself may tell more, such as a later cutoff or the exact number of hits.
    /// Not knowing it only costs work, since a cutoff from the aggregators never excludes an
    /// archive that can contribute.
    ///
    /// # Returns
    ///
    /// The progress, or [`None`] if it must be read from the hit collection, because:
    ///
    /// * the chain has no aggregators; or
    /// * at least N hits were counted, and:
    ///   * `cutoff_timestamp_millisecs` is the minimum timestamp of the counted hits, which can be
    ///     far below the Nth hit's timestamp; or
    ///   * no search could read a cutoff.
    ///
    /// With [`HitAggregators::NthLargest`], the aggregators always determine the progress.
    #[must_use]
    pub fn progress_from_aggregators(
        &self,
        cutoff_timestamp_millisecs: Option<i64>,
        num_hits: Option<i64>,
    ) -> Option<HitProgress> {
        let count_below_limit = u32::try_from(num_hits.unwrap_or(0))
            .ok()
            .filter(|&count| count < self.limit.get());
        match (self.options.aggregators, cutoff_timestamp_millisecs) {
            (HitAggregators::None, _) => None,
            (
                HitAggregators::Cutoff | HitAggregators::NthLargest { .. },
                Some(nth_timestamp_millisecs),
            ) => Some(HitProgress::AtLimit {
                nth_timestamp_millisecs,
            }),
            (HitAggregators::MinSum, _) | (HitAggregators::Cutoff, None) => {
                count_below_limit.map(|count| HitProgress::BelowLimit { count })
            }
            (HitAggregators::NthLargest { .. }, None) => Some(HitProgress::BelowLimit {
                count: count_below_limit.unwrap_or_else(|| {
                    // Only a bug in Spider's aggregators leads here, since both get the same hits.
                    // Searching on without a cutoff keeps the results right, whereas a panic would
                    // abort the task executor.
                    tracing::warn!(
                        query_job_id = self.job_id,
                        num_hits,
                        limit = self.limit.get(),
                        "The aggregators counted enough hits, but have no cutoff."
                    );
                    self.limit.get() - 1
                }),
            }),
        }
    }

    /// Builds the root graph for this search.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The root task graph.
    /// * Its positional inputs.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::EmptySelection`] if there are no archives.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::build_first_hit_graph`]'s errors.
    /// * [`Self::validate_launcher_root_depth`]'s errors.
    /// * [`TaskGraph::new`]'s errors.
    /// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
    /// * [`TaskGraph::insert_task`]'s errors.
    /// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
    pub fn build_root_graph(
        self,
        aggregation: Option<Aggregation>,
    ) -> Result<(TaskGraph, TaskGraphInput), Error> {
        let Some(aggregation) = aggregation else {
            return self.build_first_hit_graph(true);
        };
        if self.archives.is_empty() {
            return Err(Error::EmptySelection);
        }
        self.validate_launcher_root_depth()?;
        let mut graph = TaskGraph::new(Some(timeline_commit_task()), None)?;
        graph.insert_task(TaskDescriptor {
            tdl_context: tdl_context("query::launch_top_n_query_subtrees"),
            execution_policy: Some(control_execution_policy()),
            inputs: vec![
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("TopNSearch")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name(
                    "Option<Aggregation>",
                )?),
            ],
            outputs: vec![],
            input_sources: None,
            wait_for: vec![],
        })?;
        let mut inputs = TaskGraphInputBuilder::new();
        inputs.append_task_input(&self)?;
        inputs.append_task_input(&Some(aggregation))?;
        Ok((graph, inputs.build()))
    }

    /// Builds the first hit batch of a chain, which defines the chain's aggregators.
    ///
    /// With [`HitAggregators::MinSum`] and [`HitAggregators::NthLargest`], the chain searches only
    /// one archive per UUID, the one with the highest upper bound: archives with the same UUID
    /// store the same hits, which must not be counted twice.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The hit batch graph.
    /// * Its positional inputs.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::build_batch_graph`]'s errors.
    pub fn build_first_hit_graph(
        mut self,
        publish_hits: bool,
    ) -> Result<(TaskGraph, TaskGraphInput), Error> {
        if matches!(
            self.options.aggregators,
            HitAggregators::MinSum | HitAggregators::NthLargest { .. }
        ) {
            let mut uuids = HashSet::with_capacity(self.archives.len());
            self.archives.retain(|archive| uuids.insert(archive.uuid));
        }
        self.build_batch_graph(publish_hits, false)
    }

    /// Applies the hit collection's progress after the latest batch, as [`Self::adapt_batch`]
    /// describes, then builds the next hit batch, which doesn't publish the hits. It must be a
    /// child of the latest batch, since it uses the aggregators that the first batch defines.
    ///
    /// # Returns
    ///
    /// On success, `None` if no eligible archive remains after applying `progress`, or a tuple
    /// containing:
    ///
    /// * The next hit batch graph.
    /// * Its positional inputs.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::EmptySelection`] if there are no remaining archives before applying `progress`.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::build_batch_graph`]'s errors.
    pub fn build_next_hit_graph(
        mut self,
        progress: &HitProgress,
    ) -> Result<Option<(TaskGraph, TaskGraphInput)>, Error> {
        if self.archives.is_empty() {
            return Err(Error::EmptySelection);
        }
        self.adapt_batch(progress);
        if self.archives.is_empty() {
            return Ok(None);
        }
        self.build_batch_graph(false, true).map(Some)
    }

    /// Builds the timeline child, which counts every selected archive's events by `aggregation`
    /// under the original query.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The timeline graph.
    /// * Its positional inputs.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::EmptySelection`] if there are no archives.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskGraph::new`]'s errors.
    /// * [`append_archive_tasks`]'s errors.
    pub fn build_timeline_graph(
        &self,
        aggregation: Aggregation,
    ) -> Result<(TaskGraph, TaskGraphInput), Error> {
        if self.archives.is_empty() {
            return Err(Error::EmptySelection);
        }
        let (graph, inputs) = append_archive_tasks(
            TaskGraph::new(None, None)?,
            self.job_id,
            &self.query,
            &QueryOutput::ResultsCache(ResultsCacheOutput {
                max_num_results: None,
                aggregation: Some(aggregation),
            }),
            "query::count_timeline",
            &self.archives,
            self.archive_task_max_num_retry,
        )?;
        Ok((graph, inputs.build()))
    }

    /// Updates the eligible archive suffix and the next hit batch width from observed progress.
    ///
    /// `progress` is what is known about the hit collection after the batch just dispatched. The
    /// algorithm uses these symbols:
    ///
    /// * N: the hit limit.
    /// * W: the initial batch size, the minimum width of every batch.
    /// * H: the number of archives in the batch just dispatched (`current_batch_size`).
    /// * C: the capped hit count in `progress`, which can be an estimate.
    /// * P: the capped hit count after the previous batch (`previous_hit_count`).
    /// * T: the cutoff in `progress`, once one is known: the Nth hit's timestamp or an earlier one.
    ///
    /// The next width is requested as follows:
    ///
    /// * Below N ([`HitProgress::BelowLimit`]) with new hits (C > P): forecast the archives needed
    ///   to reach N at the latest batch's yield, `ceil((N - C) * H / (C - P))`.
    /// * Below N without new hits (C <= P): there's no yield to extrapolate from, so request 4H.
    /// * At N ([`HitProgress::AtLimit`]):
    ///   * Drop every remaining archive whose timestamp upper bound is below T, since none of its
    ///     events can enter the top N. An archive whose upper bound equals T stays eligible, since
    ///     an event at T can still win the tie on `_id`.
    ///   * Record T as the cutoff. Later hit searches use a positive cutoff as an inclusive lower
    ///     timestamp bound.
    ///   * Request 2H.
    ///
    /// The request is then raised to at least W and capped at 4H (the cap wins if W exceeds 4H),
    /// and limited to the eligible archives that remain. With [`TopNBatchPolicy::AllRemaining`],
    /// the request is all of these archives instead. At the last permitted batch level,
    /// [`Self::build_next_hit_graph`] dispatches every remaining archive regardless of this width.
    /// Finally, C (N at the limit) becomes P for the next call.
    fn adapt_batch(&mut self, progress: &HitProgress) {
        const MAX_GROWTH_MULTIPLIER: usize = 4;
        const AT_LIMIT_GROWTH_MULTIPLIER: usize = 2;

        let previous_width = self.current_batch_size.get();
        let growth_cap = previous_width.saturating_mul(MAX_GROWTH_MULTIPLIER);
        let (count, raw_width) = match *progress {
            HitProgress::AtLimit {
                nth_timestamp_millisecs,
            } => {
                let eligible = self.archives.partition_point(|archive| {
                    timestamp_upper_bound_millisecs(archive.end_timestamp_millisecs)
                        >= nth_timestamp_millisecs
                });
                self.archives.truncate(eligible);
                self.cutoff_timestamp_millisecs = Some(nth_timestamp_millisecs);
                (
                    self.limit.get(),
                    previous_width.saturating_mul(AT_LIMIT_GROWTH_MULTIPLIER),
                )
            }
            HitProgress::BelowLimit { count } if count > self.previous_hit_count => {
                let deficit = self.limit.get().saturating_sub(count);
                let yield_count = count - self.previous_hit_count;
                let widened_previous_width =
                    u128::try_from(previous_width).expect("a `usize` always fits in a `u128`");
                let forecast = (u128::from(deficit) * widened_previous_width)
                    .div_ceil(u128::from(yield_count));
                (count, usize::try_from(forecast).unwrap_or(usize::MAX))
            }
            HitProgress::BelowLimit { count } => (count, growth_cap),
        };
        let requested = match self.options.batch_policy {
            TopNBatchPolicy::Adaptive => {
                raw_width.max(self.initial_batch_size.get()).min(growth_cap)
            }
            TopNBatchPolicy::AllRemaining => self.archives.len(),
        };
        if let Some(width) = NonZeroUsize::new(requested.min(self.archives.len())) {
            self.current_batch_size = width;
        }
        self.previous_hit_count = count;
    }

    /// Builds a hit batch from the head of the remaining archives, with a commit that publishes the
    /// hits if `publish_hits` is set. The batch uses the chain's aggregators of an ancestor job if
    /// `inherits_aggregators` is set, or defines them otherwise.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The hit batch graph.
    /// * Its positional inputs.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::EmptySelection`] if there are no remaining archives.
    /// * [`Error::ExhaustedDepth`] if there are no remaining batch levels.
    /// * [`Error::BatchDepthExceeded`] if the remaining budget exceeds the hit root's limit.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskGraph::new_child`]'s errors.
    /// * [`Self::append_batch_searches`]'s errors.
    /// * [`Self::append_finisher`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if a nonempty selection produces an empty batch.
    fn build_batch_graph(
        mut self,
        publish_hits: bool,
        inherits_aggregators: bool,
    ) -> Result<(TaskGraph, TaskGraphInput), Error> {
        if self.archives.is_empty() {
            return Err(Error::EmptySelection);
        }
        if self.batches_left == 0 {
            return Err(Error::ExhaustedDepth);
        }
        if self.batches_left > MAX_HIT_ROOT_BATCHES {
            return Err(Error::BatchDepthExceeded {
                batches_left: self.batches_left,
                max_batches: MAX_HIT_ROOT_BATCHES,
            });
        }

        let commit = publish_hits.then(|| TerminationTaskDescriptor {
            tdl_context: tdl_context("query::publish_hits"),
            execution_policy: Some(control_execution_policy()),
        });
        let first_aggregator_id = AggregatorId::new(if inherits_aggregators {
            self.options.aggregators.num_aggregators()
        } else {
            0
        });
        let batch_len = self.batch_len();
        let (mut graph, mut inputs) = self.append_batch_searches(
            TaskGraph::new_child(first_aggregator_id, commit, None)?,
            &self.archives[..batch_len],
            inherits_aggregators,
        )?;

        if batch_len < self.archives.len() || publish_hits {
            self.archives.drain(..batch_len);
            self.current_batch_size =
                NonZeroUsize::new(batch_len).expect("a nonempty batch was dispatched");
            self.batches_left -= 1;
            self.append_finisher(&mut graph, &mut inputs)?;
        }
        Ok((graph, inputs.build()))
    }

    /// Appends the searches of a hit batch's archives to a graph without tasks, connected to the
    /// chain's aggregators if there are any. These belong to an ancestor job if
    /// `inherits_aggregators` is set, or are defined in this graph otherwise.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The graph with the new search tasks.
    /// * The builder with the corresponding positional inputs.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`crate::job_config::TimeRange::narrow_to_cutoff`]'s errors.
    /// * [`append_archive_search_tasks`]'s errors.
    /// * [`TaskGraph::insert_aggregator`]'s errors.
    /// * [`append_hit_search_tasks`]'s errors.
    fn append_batch_searches(
        &self,
        mut graph: TaskGraph,
        archives: &[SelectedArchive],
        inherits_aggregators: bool,
    ) -> Result<(TaskGraph, TaskGraphInputBuilder), Error> {
        let time_range = self.query.time_range;
        let query = SearchQuery {
            time_range: match self.cutoff_timestamp_millisecs {
                Some(cutoff) => time_range.narrow_to_cutoff(cutoff)?,
                None => time_range,
            },
            ..self.query.clone()
        };
        let (task_function, operations, num_read_aggregators, max_hit_ranges) =
            match self.options.aggregators {
                HitAggregators::None => {
                    return append_archive_search_tasks(
                        graph,
                        self.job_id,
                        &query,
                        &QueryOutput::ResultsCache(ResultsCacheOutput {
                            max_num_results: Some(self.limit),
                            aggregation: None,
                        }),
                        archives,
                        self.archive_task_max_num_retry,
                    );
                }
                // The minimum must come first: tasks read the aggregators in descending order, so
                // the sum never includes hits that the minimum doesn't cover.
                HitAggregators::MinSum => (
                    "query::clp_s_top_n_search",
                    [AggregatorOperation::Min, AggregatorOperation::Sum],
                    2,
                    None,
                ),
                HitAggregators::Cutoff => (
                    "query::clp_s_top_n_search_with_cutoff",
                    [AggregatorOperation::Max, AggregatorOperation::Sum],
                    1,
                    None,
                ),
                HitAggregators::NthLargest { max_hit_ranges } => (
                    "query::clp_s_top_n_search_with_hit_ranges",
                    [
                        AggregatorOperation::NthLargest {
                            n: NonZeroU64::from(self.limit),
                        },
                        AggregatorOperation::Sum,
                    ],
                    1,
                    Some(max_hit_ranges),
                ),
            };
        if !inherits_aggregators {
            for operation in operations {
                graph.insert_aggregator(AggregatorDescriptor {
                    operation,
                    value_type: AggregatorValueType::Int64,
                })?;
            }
        }
        append_hit_search_tasks(
            graph,
            task_function,
            num_read_aggregators,
            &HitSearch {
                query_job_id: self.job_id,
                query,
                limit: self.limit,
            },
            max_hit_ranges,
            archives,
            self.archive_task_max_num_retry,
        )
    }

    /// # Returns
    ///
    /// The number of archives to dispatch in the next hit batch.
    fn batch_len(&self) -> usize {
        if self.batches_left == 1 {
            self.archives.len()
        } else {
            self.current_batch_size.get().min(self.archives.len())
        }
    }

    /// Appends the batch finisher, which reads all of the chain's aggregators, and its continuation
    /// input.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
    /// * [`TaskGraph::insert_task`]'s errors.
    /// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
    fn append_finisher(
        &self,
        graph: &mut TaskGraph,
        inputs: &mut TaskGraphInputBuilder,
    ) -> Result<(), Error> {
        // Keep task names and positional input order in sync with the TDL package.
        let task_function = match self.options.aggregators {
            HitAggregators::None => "query::finish_hit_batch",
            HitAggregators::MinSum | HitAggregators::Cutoff | HitAggregators::NthLargest { .. } => {
                "query::finish_hit_batch_with_aggregators"
            }
        };
        let mut input_types = vec![DataTypeDescriptor::Value(
            ValueTypeDescriptor::struct_from_name("TopNSearch")?,
        )];
        input_types.extend(aggregator_connections(graph));
        graph.insert_task(TaskDescriptor {
            tdl_context: tdl_context(task_function),
            execution_policy: Some(control_execution_policy()),
            inputs: input_types,
            outputs: vec![DataTypeDescriptor::Value(ValueTypeDescriptor::int32())],
            input_sources: None,
            wait_for: (0..graph.get_num_tasks()).collect(),
        })?;
        inputs.append_task_input(self)?;
        Ok(())
    }

    /// # Type Parameters
    ///
    /// * `'input` - Lifetime of the input data.
    /// * `DeserializerType` - The input deserializer type.
    ///
    /// # Returns
    ///
    /// Archives in descending upper-bound order on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`DeserializerType::Error`](Deserializer::Error) returned from
    ///   [`serde::de::Error::custom`] if an archive precedes one with a higher bound.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Vec::deserialize`]'s errors.
    fn deserialize_ordered_archives<'input, DeserializerType: Deserializer<'input>>(
        deserializer: DeserializerType,
    ) -> Result<Vec<SelectedArchive>, DeserializerType::Error> {
        let archives = Vec::<SelectedArchive>::deserialize(deserializer)?;
        if !archives.is_sorted_by(|left, right| {
            timestamp_upper_bound_millisecs(left.end_timestamp_millisecs)
                >= timestamp_upper_bound_millisecs(right.end_timestamp_millisecs)
        }) {
            return Err(serde::de::Error::custom(
                "archives must be ordered by descending upper bound",
            ));
        }
        Ok(archives)
    }
}

/// Appends a search task and positional inputs for each archive.
///
/// # Returns
///
/// A tuple on success, containing:
///
/// * The graph with the new archive tasks.
/// * The builder with the corresponding positional inputs.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`append_archive_tasks`]'s errors.
pub fn append_archive_search_tasks(
    graph: TaskGraph,
    job_id: QueryJobId,
    query: &SearchQuery,
    output: &QueryOutput,
    archives: &[SelectedArchive],
    max_num_retry: u32,
) -> Result<(TaskGraph, TaskGraphInputBuilder), Error> {
    append_archive_tasks(
        graph,
        job_id,
        query,
        output,
        "query::clp_s_search",
        archives,
        max_num_retry,
    )
}

/// # Returns
///
/// The commit task that publishes the query's completed timeline.
#[must_use]
pub fn timeline_commit_task() -> TerminationTaskDescriptor {
    TerminationTaskDescriptor {
        tdl_context: tdl_context("query::commit_timeline"),
        execution_policy: Some(control_execution_policy()),
    }
}

const MAX_LAUNCHER_ROOT_BATCHES: usize = spider_core::job::submission::MAX_DEPTH as usize;
const MAX_HIT_ROOT_BATCHES: usize = MAX_LAUNCHER_ROOT_BATCHES + 1;

/// The dataset names that the archive tasks of a graph take as shared inputs.
///
/// # Type Parameters
///
/// * `'archives` - The lifetime of the borrowed dataset names.
#[derive(Default)]
struct SharedDatasetInputs<'archives> {
    ids: HashMap<&'archives DatasetName, SharedInputId>,
}

impl<'archives> SharedDatasetInputs<'archives> {
    /// Appends `dataset` to the positional inputs, with one payload for all tasks that take it.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskGraphInputBuilder::create_shared_input_payload`]'s errors.
    /// * [`TaskGraphInputBuilder::append_shared_task_input`]'s errors.
    fn append_task_input(
        &mut self,
        inputs: &mut TaskGraphInputBuilder,
        dataset: &'archives DatasetName,
    ) -> Result<(), Error> {
        let id = match self.ids.entry(dataset) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(inputs.create_shared_input_payload(dataset)?),
        };
        inputs.append_shared_task_input(id)?;
        Ok(())
    }
}

/// Appends a regular task and positional inputs for each archive.
///
/// # Returns
///
/// A tuple on success, containing:
///
/// * The graph with the new archive tasks.
/// * The builder with the corresponding positional inputs.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskGraphInputBuilder::create_shared_input_payload`]'s errors.
/// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
/// * [`TaskGraph::insert_task`]'s errors.
/// * [`TaskGraphInputBuilder::append_shared_task_input`]'s errors.
/// * [`SharedDatasetInputs::append_task_input`]'s errors.
/// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
fn append_archive_tasks(
    mut graph: TaskGraph,
    job_id: QueryJobId,
    query: &SearchQuery,
    output: &QueryOutput,
    task_function: &str,
    archives: &[SelectedArchive],
    max_num_retry: u32,
) -> Result<(TaskGraph, TaskGraphInputBuilder), Error> {
    let mut inputs = TaskGraphInputBuilder::new();
    // Keep task names and positional input order in sync with the TDL package.
    let job_id_input = inputs.create_shared_input_payload(&job_id)?;
    let query_input = inputs.create_shared_input_payload(query)?;
    let output_input = inputs.create_shared_input_payload(output)?;
    let mut dataset_inputs = SharedDatasetInputs::default();
    for archive in archives {
        graph.insert_task(TaskDescriptor {
            tdl_context: tdl_context(task_function),
            execution_policy: Some(archive.execution_policy(max_num_retry)),
            inputs: vec![
                DataTypeDescriptor::Value(ValueTypeDescriptor::int32()),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("SearchQuery")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("DatasetName")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("NonEmptyString")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("QueryOutput")?),
            ],
            outputs: vec![],
            input_sources: None,
            wait_for: vec![],
        })?;
        inputs.append_shared_task_input(job_id_input)?;
        inputs.append_shared_task_input(query_input)?;
        dataset_inputs.append_task_input(&mut inputs, &archive.dataset)?;
        inputs.append_task_input(&archive.uuid)?;
        inputs.append_shared_task_input(output_input)?;
    }
    Ok((graph, inputs))
}

/// Appends an archive search for each archive. Its last inputs are connected to the chain's first
/// `num_read_aggregators` aggregators, and its outputs to all of them. `max_hit_ranges` is the
/// input before the connected ones, if it's given.
///
/// # Returns
///
/// A tuple on success, containing:
///
/// * The graph with the new search tasks.
/// * The builder with the corresponding positional inputs.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskGraphInputBuilder::create_shared_input_payload`]'s errors.
/// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
/// * [`TaskGraph::insert_task`]'s errors.
/// * [`TaskGraphInputBuilder::append_shared_task_input`]'s errors.
/// * [`SharedDatasetInputs::append_task_input`]'s errors.
/// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
fn append_hit_search_tasks(
    mut graph: TaskGraph,
    task_function: &str,
    num_read_aggregators: usize,
    search: &HitSearch,
    max_hit_ranges: Option<HitRangeLimit>,
    archives: &[SelectedArchive],
    max_num_retry: u32,
) -> Result<(TaskGraph, TaskGraphInputBuilder), Error> {
    let mut inputs = TaskGraphInputBuilder::new();
    // Keep task names and positional input order in sync with the TDL package.
    let search_input = inputs.create_shared_input_payload(search)?;
    let max_hit_ranges_input = max_hit_ranges
        .map(|max_hit_ranges| inputs.create_shared_input_payload(&max_hit_ranges))
        .transpose()?;
    let mut dataset_inputs = SharedDatasetInputs::default();
    let connections: Vec<_> = aggregator_connections(&graph).collect();
    for archive in archives {
        let mut input_types = vec![
            DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("HitSearch")?),
            DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("DatasetName")?),
            DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("NonEmptyString")?),
            DataTypeDescriptor::Value(ValueTypeDescriptor::int64()),
        ];
        if max_hit_ranges_input.is_some() {
            input_types.push(DataTypeDescriptor::Value(
                ValueTypeDescriptor::struct_from_name("HitRangeLimit")?,
            ));
        }
        input_types.extend_from_slice(&connections[..num_read_aggregators]);
        graph.insert_task(TaskDescriptor {
            tdl_context: tdl_context(task_function),
            execution_policy: Some(archive.execution_policy(max_num_retry)),
            inputs: input_types,
            outputs: connections.clone(),
            input_sources: None,
            wait_for: vec![],
        })?;
        inputs.append_shared_task_input(search_input)?;
        dataset_inputs.append_task_input(&mut inputs, &archive.dataset)?;
        inputs.append_task_input(&archive.uuid)?;
        inputs.append_task_input(&timestamp_upper_bound_millisecs(
            archive.end_timestamp_millisecs,
        ))?;
        if let Some(max_hit_ranges_input) = max_hit_ranges_input {
            inputs.append_shared_task_input(max_hit_ranges_input)?;
        }
    }
    Ok((graph, inputs))
}

/// # Returns
///
/// Connections to all aggregators that `graph` and the job's ancestors define, in the order of
/// their IDs.
fn aggregator_connections(graph: &TaskGraph) -> impl Iterator<Item = DataTypeDescriptor> {
    let num_ancestor_aggregators = graph.get_first_aggregator_id().get();
    let own_ids = (num_ancestor_aggregators..)
        .zip(graph.get_aggregators())
        .map(|(raw_id, _)| raw_id);
    (0..num_ancestor_aggregators)
        .chain(own_ids)
        .map(AggregatorId::new)
        .map(DataTypeDescriptor::Aggregator)
}

/// # Returns
///
/// The TDL context for a task function in the CLP package.
fn tdl_context(task_function: &str) -> TdlContext {
    TdlContext {
        package: "clp".to_owned(),
        task_func: task_function.to_owned(),
    }
}

/// # Returns
///
/// The execution policy for top-N control tasks and result publication tasks.
fn control_execution_policy() -> ExecutionPolicy {
    ExecutionPolicy {
        max_num_retry: 3,
        max_num_instances: 1,
        ..ExecutionPolicy::default()
    }
}

/// # Returns
///
/// The timestamp upper bound of an archive that ends at `end_timestamp_millisecs`: the end
/// timestamp, or 0 if it's negative.
fn timestamp_upper_bound_millisecs(end_timestamp_millisecs: i64) -> i64 {
    end_timestamp_millisecs.max(0)
}

/// # Type Parameters
///
/// * `ValueType` - The type of the value to compare with its default.
///
/// # Returns
///
/// Whether `value` is the default of its type.
fn is_default<ValueType: Default + PartialEq>(value: &ValueType) -> bool {
    ValueType::default() == *value
}

#[cfg(test)]
mod tests {
    use std::convert::identity;
    use std::num::NonZeroU32;
    use std::num::NonZeroU64;
    use std::num::NonZeroUsize;

    use spider_core::job::submission::MAX_DEPTH;
    use spider_core::task::AggregatorDescriptor;
    use spider_core::task::AggregatorId;
    use spider_core::task::AggregatorOperation;
    use spider_core::task::AggregatorValueType;
    use spider_core::types::io::TaskGraphInput;
    use spider_core::types::io::TaskGraphInputEntry;

    use super::HitAggregators;
    use super::HitBatchOptions;
    use super::HitProgress;
    use super::HitSearch;
    use super::TopNSearch;
    use crate::archive::ArchiveUuid;
    use crate::clp_config::package::config::HitRangeLimit;
    use crate::clp_config::package::config::QueryCoordinator;
    use crate::clp_config::package::config::TopNBatchPolicy;
    use crate::clp_config::package::config::TopNHitAggregators;
    use crate::job_config::SearchQuery;
    use crate::job_config::TimeRange;

    /// The task functions of a hit batch, and the aggregators that they share.
    struct BatchTasks {
        search_function: &'static str,
        finisher_function: &'static str,
        operations: &'static [AggregatorOperation],
        num_aggregators_read_by_searches: usize,
    }

    #[test]
    fn root_with_aggregation_launches_subtrees_and_commits_timeline() -> anyhow::Result<()> {
        use spider_core::types::io::TaskGraphInputEntry;

        use crate::job_config::Aggregation;
        use crate::types::PositiveI64;

        let end_timestamps_millisecs = [130, 110];
        let search = search(&end_timestamps_millisecs);
        let job_id = search.job_id();
        let aggregation = Some(Aggregation::CountByTime {
            bucket_size_millisecs: PositiveI64::new(60_000).expect("60,000 is positive"),
        });
        let (graph, inputs) = search.build_root_graph(aggregation)?;
        assert_eq!(graph.get_num_tasks(), 1);
        assert_eq!(
            graph
                .get_task(0)
                .expect("the root contains the launcher")
                .get_tdl_context()
                .task_func,
            "query::launch_top_n_query_subtrees"
        );
        assert_eq!(
            graph
                .get_commit_task_descriptor()
                .expect("the root publishes the merged timeline")
                .tdl_context
                .task_func,
            "query::commit_timeline"
        );
        let [
            TaskGraphInputEntry::ValuePayload(search_input),
            TaskGraphInputEntry::ValuePayload(aggregation_input),
        ] = inputs.get_positional_inputs()
        else {
            anyhow::bail!("expected search state and aggregation as positional values");
        };
        let search = rmp_serde::from_slice::<TopNSearch>(search_input)?;
        assert_eq!(search.job_id(), job_id);
        assert_eq!(
            search.num_remaining_archives(),
            end_timestamps_millisecs.len()
        );
        assert_eq!(
            rmp_serde::from_slice::<Option<Aggregation>>(aggregation_input)?,
            aggregation
        );
        Ok(())
    }

    #[test]
    fn hit_finisher_waits_for_all_archives_and_keeps_its_external_input() -> anyhow::Result<()> {
        use spider_core::types::io::TaskGraphInputEntry;

        let search = search(&[130, 110, 105, 104, 100, 99]);
        let (graph, inputs) = search.build_first_hit_graph(true)?;
        let graph = super::TaskGraph::from_zstd_compressed_json(&graph.to_zstd_compressed_json()?)?;
        let inputs =
            TaskGraphInput::from_zstd_compressed_bytes(&inputs.to_zstd_compressed_bytes()?)?;
        let finisher = graph
            .get_task(2)
            .expect("the finisher follows two searches");
        assert_eq!(
            finisher.get_tdl_context().task_func,
            "query::finish_hit_batch"
        );
        assert_eq!(finisher.get_parent_indices(), &[0, 1]);
        assert!(finisher.is_input_task());
        assert!(!finisher.is_entry_task());
        assert_eq!(finisher.get_input_dep_indices().len(), 1);
        assert_eq!(
            graph.get_task_graph_output_indices(),
            finisher.get_output_dep_indices()
        );
        assert_eq!(finisher.get_output_dep_indices().len(), 1);
        for (index, hard_timeout_ms) in [300_000, 300_001].into_iter().enumerate() {
            let task = graph
                .get_task(index)
                .expect("the batch contains both archive searches");
            assert_eq!(task.get_tdl_context().task_func, "query::clp_s_search");
            let policy = task.get_execution_policy();
            assert_eq!(policy.max_num_retry, 2);
            assert_eq!(policy.timeout_policy.hard_timeout_ms, hard_timeout_ms);
            assert!(task.is_entry_task());
            assert_eq!(task.get_child_indices(), &[2]);
            assert_eq!(task.get_output_dep_indices(), &Vec::<usize>::new());
        }
        assert_eq!(
            graph
                .get_commit_task_descriptor()
                .expect("the first hit child publishes all batches")
                .tdl_context
                .task_func,
            "query::publish_hits"
        );
        assert_eq!(inputs.get_num_shared_input_payloads(), 4);
        let [
            first_job,
            first_query,
            first_dataset,
            first_uuid,
            first_output,
            second_job,
            second_query,
            second_dataset,
            second_uuid,
            second_output,
            finisher_input,
        ] = inputs.get_positional_inputs()
        else {
            anyhow::bail!("two archive searches take five inputs each and the finisher takes one");
        };
        for (first, second) in [
            (first_job, second_job),
            (first_query, second_query),
            (first_dataset, second_dataset),
            (first_output, second_output),
        ] {
            assert!(matches!(first, TaskGraphInputEntry::SharedPayload(_)));
            assert_eq!(first, second);
        }
        assert!(matches!(first_uuid, TaskGraphInputEntry::ValuePayload(_)));
        assert!(matches!(second_uuid, TaskGraphInputEntry::ValuePayload(_)));
        assert!(matches!(
            finisher_input,
            TaskGraphInputEntry::ValuePayload(_)
        ));
        let values = inputs.into_positional_inputs(identity);
        assert_eq!(graph.get_task_graph_input_indices().len(), values.len());
        assert_eq!(rmp_serde::from_slice::<super::QueryJobId>(&values[0])?, 42);
        assert_eq!(
            rmp_serde::from_slice::<ArchiveUuid>(&values[3])?,
            "00000000-0000-0000-0000-000000000130".parse()?
        );
        assert_eq!(
            rmp_serde::from_slice::<ArchiveUuid>(&values[8])?,
            "00000000-0000-0000-0000-000000000110".parse()?
        );
        let continuation: TopNSearch = rmp_serde::from_slice(&values[10])?;
        assert_eq!(continuation.job_id(), 42);
        assert_eq!(
            timestamp_upper_bounds_millisecs(&continuation),
            [105, 104, 100, 99]
        );
        assert_eq!(continuation.archive_task_max_num_retry, 2);
        assert_eq!(continuation.initial_batch_size.get(), 2);
        assert_eq!(continuation.current_batch_size.get(), 2);
        assert_eq!(continuation.previous_hit_count, 0);
        assert_eq!(continuation.batches_left, 3);
        Ok(())
    }

    #[test]
    fn single_batch_publishes_and_carries_an_empty_suffix() -> anyhow::Result<()> {
        let (graph, inputs) = search(&[130]).build_first_hit_graph(true)?;
        let finisher = graph.get_task(1).expect("publication requires a finisher");
        assert_eq!(finisher.get_parent_indices(), &[0]);
        assert_eq!(
            graph.get_task_graph_output_indices(),
            finisher.get_output_dep_indices()
        );
        assert_eq!(finisher.get_output_dep_indices().len(), 1);
        assert_eq!(
            graph
                .get_commit_task_descriptor()
                .expect("the first hit graph has a commit")
                .tdl_context
                .task_func,
            "query::publish_hits"
        );
        let continuation: TopNSearch = continuation(inputs)?;
        assert_eq!(continuation.job_id(), 42);
        assert_eq!(
            timestamp_upper_bounds_millisecs(&continuation),
            Vec::<i64>::new()
        );
        assert_eq!(continuation.current_batch_size.get(), 1);
        assert_eq!(continuation.initial_batch_size.get(), 2);
        Ok(())
    }

    #[test]
    fn adaptive_batches_keep_the_archive_tied_at_the_nth_timestamp() -> anyhow::Result<()> {
        let search = search(&[99, 130, 100, 110, 105, 104]);
        assert_eq!(search.batch_len(), 2);
        let (_, inputs) = search.build_first_hit_graph(true)?;
        let (middle, inputs) = continuation(inputs)?
            .build_next_hit_graph(&HitProgress::BelowLimit { count: 2 })?
            .expect("archives remain below the hit limit");
        assert_eq!(middle.get_num_tasks(), 3);
        assert_eq!(middle.get_commit_task_descriptor(), None);
        let remaining = continuation(inputs)?;
        assert_eq!(remaining.current_batch_size.get(), 2);
        assert_eq!(remaining.previous_hit_count, 2);
        assert_eq!(remaining.cutoff_timestamp_millisecs, None);
        assert_eq!(timestamp_upper_bounds_millisecs(&remaining), [100, 99]);
        let (last, inputs) = remaining
            .build_next_hit_graph(&HitProgress::AtLimit {
                nth_timestamp_millisecs: 100,
            })?
            .expect("the archive tied at the Nth timestamp remains");
        assert_eq!(last.get_num_tasks(), 1);
        assert_eq!(last.get_commit_task_descriptor(), None);
        assert_eq!(last.get_task_graph_output_indices(), Vec::<usize>::new());
        let values = inputs.into_positional_inputs(identity);
        assert_eq!(
            rmp_serde::from_slice::<SearchQuery>(&values[1])?.time_range,
            TimeRange::new(Some(100), None)?
        );
        assert_eq!(
            rmp_serde::from_slice::<ArchiveUuid>(&values[3])?,
            "00000000-0000-0000-0000-000000000100".parse()?
        );
        Ok(())
    }

    #[test]
    fn forecasts_round_up_from_the_latest_yield_and_bound_growth() -> anyhow::Result<()> {
        let mut initial_search = search(&(1..=22).collect::<Vec<_>>());
        initial_search.limit = NonZeroU32::new(15).expect("15 is positive");
        let (_, inputs) = initial_search.build_first_hit_graph(true)?;
        let mut search = continuation(inputs)?;
        search.previous_hit_count = 6;
        search.adapt_batch(&HitProgress::BelowLimit { count: 9 });
        assert_eq!(search.batch_len(), 4);

        search.current_batch_size = NonZeroUsize::new(2).expect("2 is positive");
        search.previous_hit_count = 6;
        search.adapt_batch(&HitProgress::BelowLimit { count: 8 });
        assert_eq!(search.batch_len(), 7);

        search.current_batch_size = NonZeroUsize::new(2).expect("2 is positive");
        search.previous_hit_count = 0;
        search.adapt_batch(&HitProgress::BelowLimit { count: 1 });
        assert_eq!(search.batch_len(), 8);
        Ok(())
    }

    #[test]
    fn zero_yield_quadruples_and_full_table_doubles_the_previous_width() -> anyhow::Result<()> {
        let (_, inputs) = search(&(1..=22).collect::<Vec<_>>()).build_first_hit_graph(true)?;
        let mut search = continuation(inputs)?;
        search.adapt_batch(&HitProgress::BelowLimit { count: 0 });
        assert_eq!(search.batch_len(), 8);
        search.adapt_batch(&HitProgress::AtLimit {
            nth_timestamp_millisecs: 3,
        });
        assert_eq!(search.batch_len(), 16);
        assert_eq!(search.num_remaining_archives(), 18);
        search.adapt_batch(&HitProgress::AtLimit {
            nth_timestamp_millisecs: 21,
        });
        assert_eq!(search.batch_len(), 0);
        Ok(())
    }

    #[test]
    fn large_growth_and_forecast_saturate_before_clipping_to_the_remainder() -> anyhow::Result<()> {
        let mut initial_search = search(&[140, 135, 130, 110, 105]);
        initial_search.limit = NonZeroU32::MAX;
        let (_, inputs) = initial_search.build_first_hit_graph(true)?;
        let mut search = continuation(inputs)?;
        search.current_batch_size = NonZeroUsize::MAX;
        search.adapt_batch(&HitProgress::BelowLimit { count: 1 });
        assert_eq!(search.batch_len(), 3);
        search.current_batch_size = NonZeroUsize::MAX;
        search.adapt_batch(&HitProgress::BelowLimit { count: 1 });
        assert_eq!(search.batch_len(), 3);
        search.current_batch_size = NonZeroUsize::MAX;
        search.adapt_batch(&HitProgress::AtLimit {
            nth_timestamp_millisecs: 110,
        });
        assert_eq!(search.batch_len(), 2);
        Ok(())
    }

    #[test]
    fn next_hit_graph_is_absent_when_the_cutoff_trims_every_archive() -> anyhow::Result<()> {
        let (_, inputs) = search(&[130, 110, 105]).build_first_hit_graph(true)?;
        let remaining = continuation(inputs)?;
        assert_eq!(timestamp_upper_bounds_millisecs(&remaining), [105]);
        assert_eq!(
            remaining.build_next_hit_graph(&HitProgress::AtLimit {
                nth_timestamp_millisecs: 106,
            })?,
            None
        );
        Ok(())
    }

    #[test]
    fn last_permitted_batch_consumes_all_eligible_archives() -> anyhow::Result<()> {
        let mut search = search(&(1..=20).collect::<Vec<_>>());
        search.batches_left = 2;
        let (_, inputs) = search.build_first_hit_graph(true)?;
        let (last, _inputs) = continuation(inputs)?
            .build_next_hit_graph(&HitProgress::AtLimit {
                nth_timestamp_millisecs: 5,
            })?
            .expect("archives at or above the cutoff remain");
        assert_eq!(last.get_num_tasks(), 14);
        assert_eq!(last.get_commit_task_descriptor(), None);
        assert_eq!(last.get_task_graph_output_indices(), Vec::<usize>::new());
        Ok(())
    }

    #[test]
    fn hit_graph_accepts_the_maximum_budget_but_rejects_one_more() -> anyhow::Result<()> {
        let max_batches = MAX_DEPTH as usize + 1;
        let mut at_limit = search(&[130, 110, 105]);
        at_limit.batches_left = max_batches;
        at_limit.build_first_hit_graph(false)?;

        let mut above_limit = search(&[130, 110, 105]);
        above_limit.batches_left = max_batches + 1;
        let error = above_limit
            .build_first_hit_graph(false)
            .expect_err("the hit-root budget exceeds the Spider depth limit");
        assert!(
            matches!(error, super::Error::BatchDepthExceeded { batches_left, max_batches: maximum }
            if batches_left == max_batches + 1 && maximum == max_batches),
            "unexpected error: {error:?}"
        );
        Ok(())
    }

    #[test]
    fn hit_batch_config_accepts_the_maximum_budget_but_rejects_one_more() -> anyhow::Result<()> {
        use super::HitBatchConfig;

        let max_batches = MAX_DEPTH as usize + 1;
        let initial_batch_size = NonZeroUsize::MIN;
        let at_limit = NonZeroUsize::new(max_batches).expect("the hit-root limit is positive");
        assert_eq!(
            HitBatchConfig::new(initial_batch_size, at_limit, HitBatchOptions::default())?,
            HitBatchConfig {
                initial_batch_size,
                max_batches: at_limit,
                options: HitBatchOptions::default(),
            }
        );

        let above_limit = at_limit.saturating_add(1);
        let error =
            HitBatchConfig::new(initial_batch_size, above_limit, HitBatchOptions::default())
                .expect_err("the budget exceeds the hit-root limit");
        assert!(
            matches!(error, super::Error::BatchDepthExceeded { batches_left, max_batches: maximum }
            if batches_left == max_batches + 1 && maximum == max_batches),
            "unexpected error: {error:?}"
        );
        Ok(())
    }

    #[test]
    fn launcher_root_accepts_the_maximum_budget_but_rejects_one_more() {
        let max_batches = MAX_DEPTH as usize;
        let mut search = search(&[130, 110, 105]);
        search.batches_left = max_batches;
        search
            .validate_launcher_root_depth()
            .expect("the budget fits below the launcher root");

        search.batches_left = max_batches + 1;
        let error = search
            .validate_launcher_root_depth()
            .expect_err("the budget exceeds the launcher-root limit");
        assert!(
            matches!(error, super::Error::BatchDepthExceeded { batches_left, max_batches: maximum }
            if batches_left == max_batches + 1 && maximum == max_batches),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn only_hit_searches_inherit_the_inclusive_cutoff_and_limit() -> anyhow::Result<()> {
        use crate::job_config::QueryOutput;
        use crate::job_config::ResultsCacheOutput;

        let aggregation = crate::job_config::Aggregation::CountByTime {
            bucket_size_millisecs: crate::types::PositiveI64::new(60_000)
                .expect("60,000 is positive"),
        };
        let end_timestamps_millisecs = [130, 110, 105];
        for (user_begin_timestamp_millisecs, expected_hit_begin_timestamp_millisecs) in
            [(None, 100), (Some(90), 100), (Some(110), 110)]
        {
            let mut search = search(&end_timestamps_millisecs);
            search.query.time_range = TimeRange::new(user_begin_timestamp_millisecs, Some(150))?;
            search.adapt_batch(&HitProgress::AtLimit {
                nth_timestamp_millisecs: 100,
            });
            let (timeline, inputs) = search.build_timeline_graph(aggregation)?;
            assert_eq!(timeline.get_num_tasks(), end_timestamps_millisecs.len());
            assert_eq!(timeline.get_commit_task_descriptor(), None);
            let values = inputs.into_positional_inputs(identity);
            let (archive_inputs, remainder) = values.as_chunks::<5>();
            assert_eq!(remainder, &[] as &[Vec<u8>]);
            assert_eq!(archive_inputs.len(), end_timestamps_millisecs.len());
            for (index, inputs) in archive_inputs.iter().enumerate() {
                let task = timeline
                    .get_task(index)
                    .expect("timeline counts every selected archive");
                assert_eq!(task.get_tdl_context().task_func, "query::count_timeline");
                assert!(task.is_entry_task());
                assert_eq!(
                    rmp_serde::from_slice::<SearchQuery>(&inputs[1])?,
                    search.query
                );
                assert_eq!(
                    rmp_serde::from_slice::<QueryOutput>(&inputs[4])?,
                    QueryOutput::ResultsCache(ResultsCacheOutput {
                        max_num_results: None,
                        aggregation: Some(aggregation),
                    })
                );
            }
            let limit = search.limit;
            let (_, inputs) = search.build_batch_graph(false, true)?;
            let values = inputs.into_positional_inputs(identity);
            let (archive_inputs, remainder) = values.as_chunks::<5>();
            assert_eq!(remainder, &[] as &[Vec<u8>]);
            assert_eq!(archive_inputs.len(), end_timestamps_millisecs.len());
            for inputs in archive_inputs {
                let query: SearchQuery = rmp_serde::from_slice(&inputs[1])?;
                assert_eq!(
                    query.time_range,
                    TimeRange::new(Some(expected_hit_begin_timestamp_millisecs), Some(150))?
                );
                assert_eq!(
                    rmp_serde::from_slice::<QueryOutput>(&inputs[4])?,
                    QueryOutput::ResultsCache(ResultsCacheOutput {
                        max_num_results: Some(limit),
                        aggregation: None,
                    })
                );
            }
        }
        Ok(())
    }

    #[test]
    fn nonpositive_cutoffs_leave_zero_bound_archives_unbounded() -> anyhow::Result<()> {
        for nth_timestamp_millisecs in [0, -1] {
            let (_, inputs) = search(&[0])
                .build_next_hit_graph(&HitProgress::AtLimit {
                    nth_timestamp_millisecs,
                })?
                .expect("a zero-bound archive stays eligible at a nonpositive cutoff");
            let values = inputs.into_positional_inputs(identity);
            let query: SearchQuery = rmp_serde::from_slice(&values[1])?;
            assert_eq!(
                query.time_range,
                TimeRange::default(),
                "cutoff {nth_timestamp_millisecs}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_a_collection_at_the_limit_has_a_cutoff() {
        assert_eq!(
            HitProgress::BelowLimit { count: 49 }.cutoff_timestamp_millisecs(),
            None
        );
        assert_eq!(
            HitProgress::AtLimit {
                nth_timestamp_millisecs: -5
            }
            .cutoff_timestamp_millisecs(),
            Some(-5)
        );
    }

    #[test]
    fn aggregators_tell_the_progress_unless_only_a_weak_or_no_cutoff_is_known() {
        let limit = search(&[130]).limit.get();
        let num_hits = i64::from(limit);
        let below_limit = |count| Some(HitProgress::BelowLimit { count });
        let at_limit = |nth_timestamp_millisecs| {
            Some(HitProgress::AtLimit {
                nth_timestamp_millisecs,
            })
        };
        let almost_at_limit = || below_limit(limit - 1);
        for (cutoff, num_hits, expected_min_sum, expected_cutoff, expected_nth_largest) in [
            (None, None, below_limit(0), below_limit(0), below_limit(0)),
            (
                None,
                Some(num_hits - 1),
                almost_at_limit(),
                almost_at_limit(),
                almost_at_limit(),
            ),
            (
                Some(100),
                Some(num_hits - 1),
                almost_at_limit(),
                at_limit(100),
                at_limit(100),
            ),
            (
                Some(100),
                Some(num_hits),
                None,
                at_limit(100),
                at_limit(100),
            ),
            (
                Some(-5),
                Some(i64::from(u32::MAX) + 1),
                None,
                at_limit(-5),
                at_limit(-5),
            ),
            (None, Some(num_hits), None, None, almost_at_limit()),
            (
                None,
                Some(i64::from(u32::MAX) + 1),
                None,
                None,
                almost_at_limit(),
            ),
        ] {
            for (aggregators, expected) in [
                (HitAggregators::None, None),
                (HitAggregators::MinSum, expected_min_sum),
                (HitAggregators::Cutoff, expected_cutoff),
                (nth_largest(), expected_nth_largest),
            ] {
                let search = search_with_options(
                    &[130],
                    HitBatchOptions {
                        aggregators,
                        ..HitBatchOptions::default()
                    },
                );
                assert_eq!(
                    search.progress_from_aggregators(cutoff, num_hits),
                    expected,
                    "{aggregators:?}, cutoff: {cutoff:?}, number: {num_hits:?}"
                );
            }
        }
    }

    #[test]
    fn default_options_keep_the_ten_field_state_and_batches_without_aggregators()
    -> anyhow::Result<()> {
        let search = search(&[130, 110, 105]);
        let state = rmp_serde::to_vec(&search)?;
        // The marker of a msgpack array with ten elements.
        assert_eq!(state[0], 0x9a);

        let (first, _) = search.build_first_hit_graph(true)?;
        let (next, _) = rmp_serde::from_slice::<TopNSearch>(&state)?
            .build_next_hit_graph(&HitProgress::BelowLimit { count: 0 })?
            .expect("archives remain below the hit limit");
        for graph in [first, next] {
            assert_eq!(graph.get_aggregators(), &[]);
            let task = graph
                .get_task(0)
                .expect("the batch contains an archive search");
            assert_eq!(task.get_tdl_context().task_func, "query::clp_s_search");
        }
        Ok(())
    }

    #[test]
    fn hit_batches_define_ordered_aggregators_once_and_connect_every_task() -> anyhow::Result<()> {
        let aggregation = crate::job_config::Aggregation::CountByTime {
            bucket_size_millisecs: crate::types::PositiveI64::new(60_000)
                .expect("60,000 is positive"),
        };
        for (aggregators, tasks) in [
            (
                HitAggregators::None,
                BatchTasks {
                    search_function: "query::clp_s_search",
                    finisher_function: "query::finish_hit_batch",
                    operations: &[],
                    num_aggregators_read_by_searches: 0,
                },
            ),
            (
                HitAggregators::MinSum,
                BatchTasks {
                    search_function: "query::clp_s_top_n_search",
                    finisher_function: "query::finish_hit_batch_with_aggregators",
                    operations: &[AggregatorOperation::Min, AggregatorOperation::Sum],
                    num_aggregators_read_by_searches: 2,
                },
            ),
            (
                HitAggregators::Cutoff,
                BatchTasks {
                    search_function: "query::clp_s_top_n_search_with_cutoff",
                    finisher_function: "query::finish_hit_batch_with_aggregators",
                    operations: &[AggregatorOperation::Max, AggregatorOperation::Sum],
                    num_aggregators_read_by_searches: 1,
                },
            ),
            (
                nth_largest(),
                BatchTasks {
                    search_function: "query::clp_s_top_n_search_with_hit_ranges",
                    finisher_function: "query::finish_hit_batch_with_aggregators",
                    operations: const {
                        &[
                            AggregatorOperation::NthLargest {
                                n: NonZeroU64::new(3).expect("3 is positive"),
                            },
                            AggregatorOperation::Sum,
                        ]
                    },
                    num_aggregators_read_by_searches: 1,
                },
            ),
        ] {
            for (has_timeline, publish_hits) in [(false, true), (false, false), (true, true)] {
                let mut search = search_with_options(
                    &[130, 110, 105, 104, 100],
                    HitBatchOptions {
                        aggregators,
                        ..HitBatchOptions::default()
                    },
                );
                if has_timeline {
                    let (launcher, inputs) = search.build_root_graph(Some(aggregation))?;
                    assert_eq!(launcher.get_aggregators(), &[]);
                    let values = inputs.into_positional_inputs(identity);
                    search = rmp_serde::from_slice(&values[0])?;
                    let (timeline, _) = search.build_timeline_graph(aggregation)?;
                    assert_eq!(timeline.get_aggregators(), &[]);
                }
                let (first, inputs) = search.build_first_hit_graph(publish_hits)?;
                assert_two_searches_and_finisher(&first, &tasks, true);
                let (next, _) = continuation(inputs)?
                    .build_next_hit_graph(&HitProgress::BelowLimit { count: 2 })?
                    .expect("archives remain below the hit limit");
                assert_two_searches_and_finisher(&next, &tasks, false);
            }
        }
        Ok(())
    }

    #[test]
    fn aggregating_searches_receive_the_narrowed_query_and_upper_bounds() -> anyhow::Result<()> {
        use crate::dataset::DatasetName;

        let mut search = search_with_options(
            &[130, 110, 105],
            HitBatchOptions {
                aggregators: HitAggregators::MinSum,
                ..HitBatchOptions::default()
            },
        );
        let other_dataset: DatasetName = "other".parse()?;
        search.archives[1].dataset = other_dataset.clone();
        search.archives[2].end_timestamp_millisecs = -5;
        search.query.time_range = TimeRange::new(None, Some(150))?;
        search.cutoff_timestamp_millisecs = Some(100);
        search.batches_left = 1;
        let expected_query = SearchQuery {
            time_range: TimeRange::new(Some(100), Some(150))?,
            ..search.query.clone()
        };
        let limit = search.limit;

        let (_, inputs) = search.build_first_hit_graph(false)?;
        // The search and the two dataset names.
        assert_eq!(inputs.get_num_shared_input_payloads(), 3);
        let values = inputs.into_positional_inputs(identity);
        let (archive_inputs, remainder) = values.as_chunks::<4>();
        assert_eq!(remainder, &[] as &[Vec<u8>]);
        assert_eq!(archive_inputs.len(), 3);
        let default_dataset = DatasetName::default();
        for (
            [search, dataset, uuid, upper_bound],
            (expected_dataset, expected_uuid, expected_upper_bound),
        ) in archive_inputs.iter().zip([
            (
                &default_dataset,
                "00000000-0000-0000-0000-000000000130",
                130,
            ),
            (&other_dataset, "00000000-0000-0000-0000-000000000110", 110),
            (&default_dataset, "00000000-0000-0000-0000-000000000105", 0),
        ]) {
            let search: HitSearch = rmp_serde::from_slice(search)?;
            assert_eq!(search.query_job_id, 42);
            assert_eq!(search.query, expected_query);
            assert_eq!(search.limit, limit);
            assert_eq!(
                &rmp_serde::from_slice::<DatasetName>(dataset)?,
                expected_dataset
            );
            assert_eq!(
                rmp_serde::from_slice::<ArchiveUuid>(uuid)?,
                expected_uuid.parse()?
            );
            assert_eq!(
                rmp_serde::from_slice::<i64>(upper_bound)?,
                expected_upper_bound
            );
        }
        Ok(())
    }

    #[test]
    fn searches_that_report_hit_ranges_receive_the_configured_limit_in_every_batch()
    -> anyhow::Result<()> {
        for max_hit_ranges in [1, 8] {
            let max_hit_ranges = HitRangeLimit::try_from(
                NonZeroUsize::new(max_hit_ranges).expect("the limit is positive"),
            )?;
            let options = HitBatchOptions::from(&QueryCoordinator {
                top_n_hit_aggregators: TopNHitAggregators::NthLargest,
                top_n_max_hit_ranges: max_hit_ranges,
                ..QueryCoordinator::default()
            });
            let (_, first_inputs) = search_with_options(&[130, 110, 105, 104, 100], options)
                .build_first_hit_graph(true)?;
            let (_, next_inputs) = continuation(first_inputs.clone())?
                .build_next_hit_graph(&HitProgress::BelowLimit { count: 2 })?
                .expect("archives remain below the hit limit");
            for (inputs, expected_upper_bounds) in
                [(first_inputs, [130_i64, 110]), (next_inputs, [105, 104])]
            {
                let (archive_entries, _) = inputs.get_positional_inputs().as_chunks::<5>();
                for [.., limit] in archive_entries {
                    assert!(matches!(limit, TaskGraphInputEntry::SharedPayload(_)));
                    assert_eq!(*limit, archive_entries[0][4]);
                }
                let values = inputs.into_positional_inputs(identity);
                let (archive_inputs, finisher_inputs) = values.as_chunks::<5>();
                assert_eq!(finisher_inputs.len(), 1);
                assert_eq!(archive_inputs.len(), expected_upper_bounds.len());
                for ([search, _, _, upper_bound, limit], expected_upper_bound) in
                    archive_inputs.iter().zip(expected_upper_bounds)
                {
                    assert_eq!(rmp_serde::from_slice::<HitSearch>(search)?.limit.get(), 3);
                    assert_eq!(
                        rmp_serde::from_slice::<i64>(upper_bound)?,
                        expected_upper_bound
                    );
                    assert_eq!(
                        rmp_serde::from_slice::<HitRangeLimit>(limit)?,
                        max_hit_ranges
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn all_remaining_policy_dispatches_every_eligible_archive_in_the_second_batch()
    -> anyhow::Result<()> {
        for (progress, expected_archive_count) in [
            (HitProgress::BelowLimit { count: 0 }, 18),
            (HitProgress::BelowLimit { count: 2 }, 18),
            (
                HitProgress::AtLimit {
                    nth_timestamp_millisecs: 5,
                },
                14,
            ),
        ] {
            let search = search_with_options(
                &(1..=20).collect::<Vec<_>>(),
                HitBatchOptions {
                    batch_policy: TopNBatchPolicy::AllRemaining,
                    ..HitBatchOptions::default()
                },
            );
            assert_eq!(search.batch_len(), 2);
            let (_, inputs) = search.build_first_hit_graph(true)?;
            let (last, _) = continuation(inputs)?
                .build_next_hit_graph(&progress)?
                .expect("eligible archives remain");
            assert_eq!(last.get_num_tasks(), expected_archive_count);
            assert_eq!(last.get_task_graph_output_indices(), Vec::<usize>::new());
        }
        Ok(())
    }

    #[test]
    fn only_counted_hit_searches_skip_repeated_archive_uuids() -> anyhow::Result<()> {
        let aggregation = crate::job_config::Aggregation::CountByTime {
            bucket_size_millisecs: crate::types::PositiveI64::new(60_000)
                .expect("60,000 is positive"),
        };
        for (aggregators, expected_upper_bounds_millisecs) in [
            (HitAggregators::None, [130, 110, 105].as_slice()),
            (HitAggregators::MinSum, &[130, 110]),
            (HitAggregators::Cutoff, &[130, 110, 105]),
            (nth_largest(), &[130, 110]),
        ] {
            let mut search = search_with_options(
                &[130, 110, 105],
                HitBatchOptions {
                    aggregators,
                    ..HitBatchOptions::default()
                },
            );
            search.archives[2].uuid = search.archives[0].uuid;
            search.archives[2].dataset = "other".parse()?;
            search.initial_batch_size = NonZeroUsize::MIN;
            search.current_batch_size = NonZeroUsize::MIN;

            let (timeline, _) = search.build_timeline_graph(aggregation)?;
            assert_eq!(timeline.get_num_tasks(), 3, "{aggregators:?}");
            let (_, inputs) = search.build_first_hit_graph(true)?;
            assert_eq!(
                timestamp_upper_bounds_millisecs(&continuation(inputs)?),
                expected_upper_bounds_millisecs[1..],
                "{aggregators:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn decoding_search_state_rejects_an_unordered_suffix() -> anyhow::Result<()> {
        let mut search = search(&[130, 110, 99]);
        search.archives.swap(0, 1);
        let error = rmp_serde::from_slice::<TopNSearch>(&rmp_serde::to_vec(&search)?)
            .expect_err("only a descending suffix can be used for cutoff pruning");
        assert!(
            error
                .to_string()
                .contains("archives must be ordered by descending upper bound")
        );
        Ok(())
    }

    #[test]
    fn negative_end_timestamps_bound_archives_at_zero() -> anyhow::Result<()> {
        let mut search = search(&[10, 1, 0]);
        search.archives[1].end_timestamp_millisecs = -5;
        let mut search = rmp_serde::from_slice::<TopNSearch>(&rmp_serde::to_vec(&search)?)?;
        assert_eq!(timestamp_upper_bounds_millisecs(&search), [10, 0, 0]);
        search.adapt_batch(&HitProgress::AtLimit {
            nth_timestamp_millisecs: 0,
        });
        assert_eq!(search.num_remaining_archives(), 3);
        Ok(())
    }

    /// Asserts that a hit batch consists of two archive searches and a finisher that waits for
    /// them, that these tasks read and update aggregators as `tasks` describes, that only the first
    /// batch defines aggregators, and that only the finisher has a job output.
    ///
    /// # Panics
    ///
    /// Panics if an assertion fails.
    fn assert_two_searches_and_finisher(
        graph: &super::TaskGraph,
        tasks: &BatchTasks,
        is_first_batch: bool,
    ) {
        let ids: Vec<_> = (0..)
            .take(tasks.operations.len())
            .map(AggregatorId::new)
            .collect();
        let (expected_first_id, defined_operations) = if is_first_batch {
            (0, tasks.operations)
        } else {
            (ids.len(), [].as_slice())
        };
        let expected_aggregators: Vec<_> = defined_operations
            .iter()
            .map(|&operation| AggregatorDescriptor {
                operation,
                value_type: AggregatorValueType::Int64,
            })
            .collect();
        assert_eq!(
            usize::try_from(graph.get_first_aggregator_id().get()).ok(),
            Some(expected_first_id)
        );
        assert_eq!(graph.get_aggregators(), expected_aggregators);
        assert_eq!(graph.get_num_tasks(), 3);
        for index in 0..2 {
            let search = graph
                .get_task(index)
                .expect("the batch contains two archive searches");
            assert_eq!(search.get_tdl_context().task_func, tasks.search_function);
            let connections = search.get_aggregator_connections();
            assert_eq!(
                connections.get_inputs(),
                &ids[..tasks.num_aggregators_read_by_searches]
            );
            assert_eq!(connections.get_outputs(), ids);
        }
        let finisher = graph
            .get_task(2)
            .expect("the finisher follows the searches");
        assert_eq!(
            finisher.get_tdl_context().task_func,
            tasks.finisher_function
        );
        assert_eq!(finisher.get_parent_indices(), &[0, 1]);
        assert_eq!(finisher.get_input_dep_indices().len(), 1);
        assert_eq!(finisher.get_aggregator_connections().get_inputs(), ids);
        assert_eq!(finisher.get_aggregator_connections().get_outputs(), &[]);
        assert_eq!(finisher.get_output_dep_indices().len(), 1);
        assert_eq!(
            graph.get_task_graph_output_indices(),
            finisher.get_output_dep_indices()
        );
    }

    /// # Returns
    ///
    /// The variant with ranked ranges of hits, at their default limit.
    fn nth_largest() -> HitAggregators {
        HitAggregators::NthLargest {
            max_hit_ranges: HitRangeLimit::default(),
        }
    }

    /// # Returns
    ///
    /// A search with archives at the supplied end timestamps and the default options.
    fn search(end_timestamps_millisecs: &[i64]) -> TopNSearch {
        search_with_options(end_timestamps_millisecs, HitBatchOptions::default())
    }

    /// # Returns
    ///
    /// A search with archives at the supplied end timestamps.
    ///
    /// # Panics
    ///
    /// Panics if an end timestamp cannot be represented as a nonnegative twelve-digit UUID suffix.
    /// Also panics if an archive index is too large for its hard timeout.
    fn search_with_options(
        end_timestamps_millisecs: &[i64],
        options: HitBatchOptions,
    ) -> TopNSearch {
        use crate::types::non_empty_string::ExpectedNonEmpty;

        let dataset = crate::dataset::DatasetName::default();
        let query = SearchQuery {
            datasets: crate::dataset::NonEmptyDatasetNames::try_from(vec![dataset.clone()])
                .expect("the fixture contains one dataset"),
            query_string: non_empty_string::NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        };
        let archives = end_timestamps_millisecs
            .iter()
            .enumerate()
            .map(|(index, &end_timestamp_millisecs)| super::SelectedArchive {
                dataset: dataset.clone(),
                uuid: format!("00000000-0000-0000-0000-{end_timestamp_millisecs:012}")
                    .parse()
                    .expect("the end timestamp must form a valid UUID suffix"),
                end_timestamp_millisecs,
                timeout_policy: spider_core::task::TimeoutPolicy {
                    soft_timeout_ms: 150_000,
                    hard_timeout_ms: 300_000
                        + u64::try_from(index).expect("the archive index must fit in a u64"),
                },
            })
            .collect();
        TopNSearch::new(
            42,
            query,
            archives,
            2,
            NonZeroU32::new(3).expect("3 is positive"),
            &super::HitBatchConfig::new(
                NonZeroUsize::new(2).expect("2 is positive"),
                NonZeroUsize::new(4).expect("4 is positive"),
                options,
            )
            .expect("4 batches fit below the hit root"),
        )
    }

    /// # Returns
    ///
    /// The continuation carried by the finisher's last graph input on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`rmp_serde::from_slice`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the graph inputs are empty.
    fn continuation(inputs: TaskGraphInput) -> anyhow::Result<TopNSearch> {
        let values = inputs.into_positional_inputs(identity);
        Ok(rmp_serde::from_slice(
            values.last().expect("a finisher has a continuation input"),
        )?)
    }

    /// # Returns
    ///
    /// The ordered timestamp upper bounds of the archives remaining in the search.
    fn timestamp_upper_bounds_millisecs(search: &TopNSearch) -> Vec<i64> {
        search
            .archives
            .iter()
            .map(|archive| super::timestamp_upper_bound_millisecs(archive.end_timestamp_millisecs))
            .collect()
    }
}
