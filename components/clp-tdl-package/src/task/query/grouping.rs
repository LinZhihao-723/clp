//! The task that groups the events of a single archive.

use anyhow::Context;
use clp_aggregation_engine::DataFusionEngine;
use clp_aggregation_engine::Engine;
use clp_aggregation_engine::LoopEngine;
use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::clp_config::package::config::ArchiveOutputStorage;
use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
use clp_rust_utils::clp_config::package::config::StorageEngine;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::grouping::Error;
use clp_rust_utils::task_io::query::grouping::GroupPlan;
use spider_tdl::TaskContext;
use spider_tdl::task;

use crate::aggregator_map::AggregatorMap;
use crate::aggregator_map::MapSink;
use crate::columns;
use crate::columns::GroupRequest;
use crate::common::clp_home;
use crate::common::spider_task_executor_config;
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

/// Groups one archive with the query's engine and hands its maps to `sink`.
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
/// * [`MapSink::set_aggregator_map`]'s errors.
pub fn group_archive(
    ctx: &TaskContext,
    sink: &dyn MapSink,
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
    if num_maps != plan.aggregator_ids.len() {
        return Err(Error::InvalidNumAggregators {
            expected: num_maps,
            actual: plan.aggregator_ids.len(),
        }
        .into());
    }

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
    let num_maps = groups.maps.len();
    for (id, map) in plan.aggregator_ids.iter().zip(groups.maps) {
        sink.set_aggregator_map(*id, map)?;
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
