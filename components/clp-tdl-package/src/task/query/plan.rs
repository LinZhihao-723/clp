//! Planning of search queries into child search jobs.

use anyhow::Context;
use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
use spider_tdl::TaskContext;
use sqlx::MySqlPool;
use tokio::sync::OnceCell;

use crate::task::utils::db_credentials_from_env;

/// Plans a search query and submits its search tasks as a child job of the planning task's job.
///
/// No child job is submitted if no archives match the query.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`clp_db_pool`]'s errors.
/// * [`query_planner::plan`]'s errors.
/// * [`TaskContext::create_child_job_submission`]'s errors.
pub(super) async fn plan_search(
    ctx: &TaskContext,
    config: &SpiderTaskExecutorConfig,
    input: &query_planner::SearchPlanningInput,
) -> anyhow::Result<()> {
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = % ctx.task_instance_id(),
        query_job_id = % input.query_job_id,
        "Search planning task started.",
    );

    let db_pool = clp_db_pool(config).await?;
    let Some((graph, graph_input)) = query_planner::plan(db_pool, &config.database, input, false)
        .await
        .context("failed to plan the search query")?
    else {
        tracing::info!(
            job_id = % ctx.job_id(),
            task_id = % ctx.task_id(),
            task_instance_id = % ctx.task_instance_id(),
            query_job_id = % input.query_job_id,
            "Search planning task found no archives to search.",
        );
        return Ok(());
    };
    ctx.create_child_job_submission(&graph, &graph_input)
        .context("failed to submit the search job")?;

    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = % ctx.task_instance_id(),
        query_job_id = % input.query_job_id,
        num_tasks = graph.get_num_tasks(),
        "Search planning task submitted the search job.",
    );
    Ok(())
}

/// # Returns
///
/// The process-wide CLP DB connection pool, created on first use, on success. The pool holds one
/// connection, which it keeps open while idle.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`OnceCell::get_or_try_init`]'s errors, which are the initializer's errors.
/// * [`db_credentials_from_env`]'s errors.
/// * [`sqlx::mysql::MySqlPoolOptions::connect_with`]'s errors.
async fn clp_db_pool(config: &SpiderTaskExecutorConfig) -> anyhow::Result<&'static MySqlPool> {
    static CLP_DB_POOL: OnceCell<MySqlPool> = OnceCell::const_new();

    CLP_DB_POOL
        .get_or_try_init(|| async {
            sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(1)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
                .connect_with(
                    clp_rust_utils::database::mysql::create_clp_db_mysql_connect_options(
                        &config.database,
                        &db_credentials_from_env()?,
                    ),
                )
                .await
                .context("failed to create the CLP DB connection pool")
        })
        .await
}
