//! Archive selection and task graph construction for search queries.

use clp_rust_utils::clp_config::package::config::Database;
use clp_rust_utils::job_config::QueryJobConfig;
use clp_rust_utils::job_config::QueryJobId;
use spider_core::task::TaskGraph;
use spider_core::types::io::TaskGraphInput;
use sqlx::MySqlPool;

use crate::ArchiveSelectionOptions;
use crate::Error;
use crate::archive_selector::ArchiveSelector;
use crate::task_graph::build_plan;

/// The inputs for planning a search query job.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct SearchPlanningInput {
    pub query_job_id: QueryJobId,
    pub query_job_config: QueryJobConfig,
    pub job_creation_timestamp_millisecs: i64,
    pub archive_selection_options: ArchiveSelectionOptions,
    pub query_task_max_retry: u32,
}

/// Selects the archives to search and builds the query task graph.
///
/// # Returns
///
/// [`None`] on success if no archives matched and no timeline is committed; otherwise, a tuple on
/// success, containing:
///
/// * The constructed task graph.
/// * The task graph's positional input.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`ArchiveSelector::select`]'s errors.
/// * [`build_plan`]'s errors.
pub async fn plan(
    db_pool: &MySqlPool,
    db_config: &Database,
    input: &SearchPlanningInput,
    commits_timeline: bool,
) -> Result<Option<(TaskGraph, TaskGraphInput)>, Error> {
    let archives_to_search =
        ArchiveSelector::new(db_pool, db_config, &input.archive_selection_options)
            .select(
                &input.query_job_config.query,
                input.job_creation_timestamp_millisecs,
                input.query_task_max_retry,
            )
            .await?;
    build_plan(input, archives_to_search, commits_timeline)
}
