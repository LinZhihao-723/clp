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
    let input = context.create_search_planning_input(
        job_id,
        query_job_config,
        job_creation_timestamp_millisecs,
    );
    Ok(
        query_planner::plan(&context.db_pool, &context.db_config, &input, true)
            .await?
            .map(|(graph, input)| JobPlan { graph, input }),
    )
}

/// Builds the root task graph of a job tree that selects the archives to search and submits the
/// query task graph from within Spider.
///
/// # Returns
///
/// The root [`JobPlan`] on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`query_planner::build_search_planning_task_graph`]'s errors.
pub fn plan_in_job_tree(
    context: &JobHandleContext,
    job_id: QueryJobId,
    query_job_config: QueryJobConfig,
    job_creation_timestamp_millisecs: i64,
) -> Result<JobPlan, Error> {
    let (graph, input) =
        query_planner::build_search_planning_task_graph(&context.create_search_planning_input(
            job_id,
            query_job_config,
            job_creation_timestamp_millisecs,
        ))?;
    Ok(JobPlan { graph, input })
}
