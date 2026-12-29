//! The task that groups the events of a single archive.

use anyhow::Context;
use clp_aggregation_engine::DataFusionEngine;
use clp_aggregation_engine::Engine;
use clp_aggregation_engine::LoopEngine;
use clp_aggregation_engine::RawInstant;
use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::clp_config::package::config::ArchiveOutputStorage;
use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
use clp_rust_utils::clp_config::package::config::StorageEngine;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::grouping::Error;
use clp_rust_utils::task_io::query::grouping::GroupPlan;
use clp_rust_utils::task_io::query::grouping::MapDestination;
use spider_tdl::TaskContext;
use spider_tdl::task;

use crate::aggregator_map::AggregatorMap;
use crate::columns;
use crate::columns::GroupRequest;
use crate::common::clp_db_client;
use crate::common::clp_home;
use crate::common::runtime;
use crate::common::spider_task_executor_config;
use crate::task::query::group_maps_table::write_maps;
use crate::task::utils::into_tdl_error;

#[task(name = "query::clp_s_group")]
pub fn clp_s_group_task(
    ctx: TaskContext,
    plan: GroupPlan,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
) -> Result<(), TdlError> {
    group_archive(
        &ctx,
        spider_task_executor_config(),
        &plan,
        &dataset,
        archive_uuid,
    )
    .with_context(|| format!("failed to group archive {archive_uuid} of dataset `{dataset}`"))
    .inspect_err(|error| {
        tracing::error!(
            job_id = % ctx.job_id(),
            task_id = % ctx.task_id(),
            task_instance_id = ctx.task_instance_id(),
            error = ? error,
            "CLP archive grouping task failed."
        );
    })
    .map_err(into_tdl_error)
}

/// Groups one archive with the query's engine and hands in its maps where the plan says.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if:
///   * the configured storage engine isn't [`StorageEngine::ClpS`];
///   * the archives aren't on a filesystem; or
///   * the archive's path isn't valid Unicode.
/// * [`Error::InvalidNumAggregators`] if the plan doesn't have one aggregator per map.
///
/// ## Forwarded from calls
///
/// * [`columns::library`]'s errors.
/// * [`columns::ColumnsLibrary::group_archive`]'s errors.
/// * [`TaskContext::set_aggregator_map`]'s errors.
/// * [`clp_db_client`]'s errors.
/// * [`write_maps`]'s errors.
pub(super) fn group_archive(
    ctx: &TaskContext,
    config: &SpiderTaskExecutorConfig,
    plan: &GroupPlan,
    dataset: &DatasetName,
    archive_uuid: ArchiveUuid,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        StorageEngine::ClpS == config.package.storage_engine,
        "grouping requires the `clp-s` storage engine"
    );
    anyhow::ensure!(
        matches!(
            config.archive_output.storage,
            ArchiveOutputStorage::Fs { .. }
        ),
        "grouping supports only archives on a filesystem"
    );
    let query = &plan.query;
    let num_maps = query.maps().maps.len();
    if let MapDestination::Aggregators(ids) = &plan.destination
        && num_maps != ids.len()
    {
        return Err(Error::InvalidNumAggregators {
            expected: num_maps,
            actual: ids.len(),
        }
        .into());
    }

    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
        engine = % query.engine(),
        "CLP archive grouping task started."
    );
    let archive_id = archive_uuid.to_string();
    let location = config
        .abs_archive_output_staging(clp_home())
        .join(dataset.as_str())
        .join(&archive_id);
    let location = location
        .to_str()
        .context("the archive's path isn't valid Unicode")?;
    let library = columns::library(config.velox_aggregation.max_free_memory)?;
    let engine: &dyn Engine = if AggregationEngine::Loop == query.engine() {
        &LoopEngine::default()
    } else {
        &DataFusionEngine::default()
    };
    let groups = library.group_archive(
        &GroupRequest {
            location,
            archive_id: &archive_id,
            query,
        },
        engine,
    )?;
    let num_pairs: usize = groups.maps.iter().map(AggregatorMap::len).sum();
    let hand_in_start = RawInstant::now();
    match &plan.destination {
        MapDestination::Aggregators(ids) => {
            for (id, map) in ids.iter().zip(groups.maps) {
                ctx.set_aggregator_map(*id, map)?;
            }
        }
        MapDestination::Table => runtime().block_on(async {
            write_maps(
                clp_db_client().await?.pool(),
                ctx.job_id(),
                archive_uuid,
                &groups.maps,
            )
            .await
        })?,
    }

    let stats = groups.stats;
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
        engine = % query.engine(),
        num_maps,
        num_pairs,
        num_groups = groups.num_groups,
        text_nanos = groups.text_nanos,
        map_nanos = groups.map_nanos,
        hand_in_nanos = hand_in_start.elapsed_nanos(),
        num_schemas_matched = stats.num_schemas_matched,
        num_schemas_scanned = stats.num_schemas_scanned,
        num_rows_scanned = stats.num_rows_scanned,
        num_rows_matched = stats.num_rows_matched,
        num_batches = stats.num_batches,
        total_nanos = stats.total_nanos,
        open_nanos = stats.open_nanos,
        table_nanos = stats.table_nanos,
        filter_nanos = stats.filter_nanos,
        column_nanos = stats.column_nanos,
        aggregation_nanos = stats.aggregation_nanos,
        num_schemas_counted = stats.num_schemas_counted,
        num_values_viewed = stats.num_values_viewed,
        num_values_copied = stats.num_values_copied,
        num_table_bytes_decompressed = stats.num_table_bytes_decompressed,
        num_table_bytes_read = stats.num_table_bytes_read,
        max_free_memory = library.max_free_memory(),
        "CLP archive grouping task completed successfully."
    );
    Ok(())
}
