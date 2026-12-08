//! Archive selection and task graph construction for search queries.

use std::sync::Arc;

use clp_rust_utils::job_config::QueryJobConfig;
use clp_rust_utils::job_config::QueryJobId;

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
/// * [`query_planner::plan`]'s errors.
pub async fn plan(
    context: Arc<JobHandleContext>,
    job_id: QueryJobId,
    query_job_config: QueryJobConfig,
    job_creation_timestamp_millisecs: i64,
) -> Result<Option<JobPlan>, Error> {
    let input = query_planner::SearchPlanningInput {
        query_job_id: job_id,
        query_job_config,
        job_creation_timestamp_millisecs,
        archive_selection_options: context.archive_selection_options,
        query_task_max_retry: context.spider_option.query_task_max_retry,
    };
    Ok(
        query_planner::plan(&context.db_pool, &context.db_config, &input, true)
            .await?
            .map(|(graph, input)| JobPlan { graph, input }),
    )
}
