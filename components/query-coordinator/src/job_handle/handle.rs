//! A handle and planning context for jobs submitted to Spider.

use std::future::Future;
use std::time::Duration;

use clp_rust_utils::clp_config::package::config::Database;
use clp_rust_utils::job_config::QueryJobId;
use spider_core::task::TaskGraph;
use spider_core::types::id::JobId as SpiderJobId;
use spider_core::types::id::ResourceGroupId;
use spider_core::types::io::TaskGraphInput;
use sqlx::MySqlPool;

use super::lifecycle::JobLifecycle;
use crate::Error;
use crate::spider_job_submitter::SpiderJobSubmitter;

/// The task graph and positional inputs for a job submitted to Spider.
pub struct JobPlan {
    pub(super) graph: TaskGraph,
    pub(super) input: TaskGraphInput,
}

/// Drives one job in the query jobs table to a terminal status.
///
/// # Type Parameters
///
/// * `SubmitterType` - The type of the Spider job submitter.
pub struct JobHandle<SubmitterType: SpiderJobSubmitter> {
    lifecycle: JobLifecycle,
    submitter: SubmitterType,
    resource_group_id: ResourceGroupId,
}

impl<SubmitterType: SpiderJobSubmitter> JobHandle<SubmitterType> {
    /// Creates a handle to drive the given job.
    ///
    /// # Returns
    ///
    /// A new [`JobHandle`].
    #[must_use]
    pub const fn new(
        db_pool: MySqlPool,
        poll_interval: Duration,
        job_id: QueryJobId,
        submitter: SubmitterType,
        resource_group_id: ResourceGroupId,
    ) -> Self {
        Self {
            lifecycle: JobLifecycle::new(db_pool, poll_interval, job_id),
            submitter,
            resource_group_id,
        }
    }

    /// Plans and drives a dispatched pending job to completion.
    ///
    /// A planning future that resolves to [`None`] leaves no work to submit to Spider.
    ///
    /// # Type Parameters
    ///
    /// * `PlanFutureType` - The type of the future that produces a [`JobPlan`].
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`JobLifecycle::run`]'s errors.
    pub async fn run<PlanFutureType: Future<Output = Result<Option<JobPlan>, Error>> + Send>(
        self,
        plan: PlanFutureType,
    ) -> Result<(), Error> {
        self.lifecycle
            .run(&self.submitter, self.resource_group_id, plan)
            .await
    }

    /// Resumes a job that was already submitted to Spider and drives it to completion.
    ///
    /// The Spider job ID must be the one recorded for this job.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`JobLifecycle::recover`]'s errors.
    pub async fn recover(self, spider_job_id: SpiderJobId) -> Result<(), Error> {
        self.lifecycle.recover(&self.submitter, spider_job_id).await
    }
}

/// Options for a job running in Spider.
pub struct SpiderOption {
    pub poll_interval: Duration,
    pub query_task_max_retry: u32,
}

/// Resources shared by job planners.
pub struct JobHandleContext {
    pub db_pool: MySqlPool,
    pub db_config: Database,
    pub archive_selection_options: query_planner::ArchiveSelectionOptions,
    pub spider_option: SpiderOption,
}

impl JobHandleContext {
    /// # Returns
    ///
    /// The input for planning the given search query job with this context's planning options.
    pub const fn create_search_planning_input(
        &self,
        job_id: QueryJobId,
        query_job_config: clp_rust_utils::job_config::QueryJobConfig,
        job_creation_timestamp_millisecs: i64,
    ) -> query_planner::SearchPlanningInput {
        query_planner::SearchPlanningInput {
            query_job_id: job_id,
            query_job_config,
            job_creation_timestamp_millisecs,
            archive_selection_options: self.archive_selection_options,
            query_task_max_retry: self.spider_option.query_task_max_retry,
        }
    }
}
