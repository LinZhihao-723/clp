//! The task that aggregates a single archive.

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
use clp_rust_utils::task_io::query::aggregation::AggregationPlan;
use spider_tdl::TaskContext;
use spider_tdl::TdlError;
use spider_tdl::task;

use crate::columns;
use crate::common::clp_home;
use crate::common::spider_task_executor_config;
use crate::task::utils::into_tdl_error;
use crate::velox;
use crate::velox::ArchiveRequest;

#[task(name = "query::clp_s_aggregate")]
pub fn clp_s_aggregate_task(
    ctx: TaskContext,
    plan: AggregationPlan,
    dataset: DatasetName,
    archive_uuid: ArchiveUuid,
) -> Result<(), TdlError> {
    run_task(&ctx, &plan, &dataset, archive_uuid)
}

/// Aggregates one archive, contributes its values to the plan's aggregators and logs the outcome.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`aggregate_archive`]'s errors, as [`TdlError`].
fn run_task(
    ctx: &TaskContext,
    plan: &AggregationPlan,
    dataset: &DatasetName,
    archive_uuid: ArchiveUuid,
) -> Result<(), TdlError> {
    aggregate_archive(
        ctx,
        spider_task_executor_config(),
        plan,
        dataset,
        archive_uuid,
    )
    .with_context(|| format!("failed to aggregate archive {archive_uuid} of dataset `{dataset}`"))
    .inspect_err(|error| {
        tracing::error!(
            job_id = % ctx.job_id(),
            task_id = % ctx.task_id(),
            task_instance_id = ctx.task_instance_id(),
            error = ? error,
            "CLP archive aggregation task failed."
        );
    })
    .map_err(into_tdl_error)
}

/// Aggregates one archive with the query's engine and contributes its values to the plan's
/// aggregators.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if:
///   * the configured storage engine isn't [`StorageEngine::ClpS`];
///   * the archives aren't on a filesystem; or
///   * the archive's path isn't valid Unicode.
///
/// ## Forwarded from calls
///
/// * [`AggregationPlan::aggregator_id`]'s errors.
/// * [`velox::library`]'s errors.
/// * [`velox::VeloxLibrary::aggregate_archive`]'s errors.
/// * [`columns::library`]'s errors.
/// * [`columns::ColumnsLibrary::aggregate_archive`]'s errors.
/// * [`TaskContext::set_aggregator_update`]'s errors.
///
/// # Panics
///
/// Panics if the library returns another number of values than the query has aggregates (should be
/// unreachable).
fn aggregate_archive(
    ctx: &TaskContext,
    config: &SpiderTaskExecutorConfig,
    plan: &AggregationPlan,
    dataset: &DatasetName,
    archive_uuid: ArchiveUuid,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        StorageEngine::ClpS == config.package.storage_engine,
        "aggregation requires the `clp-s` storage engine"
    );
    anyhow::ensure!(
        matches!(
            config.archive_output.storage,
            ArchiveOutputStorage::Fs { .. }
        ),
        "aggregation supports only archives on a filesystem"
    );
    let query = &plan.query;
    let aggregator_ids = query
        .aggregates()
        .iter()
        .map(|aggregate| plan.aggregator_id(aggregate))
        .collect::<Result<Vec<_>, _>>()?;

    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
        engine = % query.engine(),
        row_filter = % query.row_filter(),
        "CLP archive aggregation task started."
    );
    let clp_home = clp_home();
    let archive_id = archive_uuid.to_string();
    let location = config
        .abs_archive_output_staging(clp_home)
        .join(dataset.as_str())
        .join(&archive_id);
    let Some(location) = location.to_str() else {
        anyhow::bail!("the archive's path isn't valid Unicode");
    };
    let request = ArchiveRequest {
        location,
        archive_id: &archive_id,
        query,
    };
    let max_free_memory = config.velox_aggregation.max_free_memory;
    let (aggregates, max_free_memory) = match query.engine() {
        AggregationEngine::Velox => {
            let library = velox::library(max_free_memory)?;
            (
                library.aggregate_archive(&request)?,
                library.max_free_memory(),
            )
        }
        engine @ (AggregationEngine::DataFusion | AggregationEngine::Loop) => {
            let library = columns::library(max_free_memory)?;
            let engine: &dyn Engine = if AggregationEngine::Loop == engine {
                &LoopEngine::default()
            } else {
                &DataFusionEngine::default()
            };
            (
                library.aggregate_archive(&request, engine)?,
                library.max_free_memory(),
            )
        }
    };
    assert_eq!(
        aggregates.values.len(),
        aggregator_ids.len(),
        "the library returns one value per aggregate"
    );
    for (aggregator_id, value) in aggregator_ids.into_iter().zip(aggregates.values) {
        ctx.set_aggregator_update(aggregator_id, value)?;
    }

    let stats = aggregates.stats;
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
        engine = % query.engine(),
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
        max_free_memory,
        "CLP archive aggregation task completed successfully."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Command;

    use clp_rust_utils::archive::ArchiveUuid;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::SelectedArchive;
    use clp_rust_utils::task_io::query::aggregation::Aggregate;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
    use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
    use clp_rust_utils::task_io::query::aggregation::AggregationPlan;
    use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
    use clp_rust_utils::task_io::query::aggregation::MAX_NUM_AGGREGATES;
    use clp_rust_utils::task_io::query::aggregation::RowFilter;
    use clp_rust_utils::task_io::query::grouping::GroupAggregate;
    use clp_rust_utils::task_io::query::grouping::GroupPlan;
    use clp_rust_utils::task_io::query::grouping::GroupQuery;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::AggregatorId;
    use spider_core::task::AggregatorUpdateValue;
    use spider_core::task::AggregatorUpdates;
    use spider_core::task::TaskContext;
    use spider_core::task::TimeoutPolicy;
    use spider_core::types::id::JobId;
    use spider_core::types::id::ResourceGroupId;
    use spider_core::types::id::TaskId;
    use spider_core::types::io::TaskInputsSerializer;
    use spider_core::types::io::TaskOutputsSerializer;
    use spider_tdl::ExecutionSuccessOutcome;
    use spider_tdl::TaskContextBuilder;
    use spider_tdl::TdlError;

    use crate::aggregator_map::AggregatorMap;
    use crate::aggregator_map::MapError;
    use crate::aggregator_map::MapSink;
    use crate::task::query::grouping::group_archive;
    use crate::test_utils::build_columns_stub;
    use crate::test_utils::build_velox_stub;

    const ARCHIVE_UUID: &str = "018e90e5-8b2a-4a61-a2fc-cac799936caf";
    const CLP_HOME_ENV_VAR: &str = "CLP_HOME";
    const FS_CONFIG: &str = "archive_output: {storage: {type: fs, directory: var/data/archives}}";
    const IS_CHILD_ENV_VAR: &str = "CLP_TDL_PACKAGE_TEST_IS_CHILD";

    #[test]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        ignore = "the Velox library needs an x86-64 CPU"
    )]
    fn registered_task_updates_the_aggregators_of_the_plan() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "registered_task_updates_the_aggregators_of_the_plan",
                FS_CONFIG,
                true,
            );
        }

        let archive_path = archive_path()?;
        for num_aggregates in 1..=MAX_NUM_AGGREGATES {
            let values: Vec<_> = (0..num_aggregates)
                .map(|index| format!("int64 {index}"))
                .collect();
            fs::write(&archive_path, format!("values {}", values.join(" ")))?;
            let aggregates = distinct_counts(num_aggregates);
            assert_eq!(
                execute(&plan(aggregates.clone())?, u32::try_from(num_aggregates)?)?
                    .expect("the archive has a value for each aggregate"),
                (0..)
                    .take(num_aggregates)
                    .map(|index| {
                        (
                            AggregatorId::new(index),
                            AggregatorUpdateValue::Int64(i64::from(index)),
                        )
                    })
                    .collect::<Vec<_>>()
            );

            let first_id = 3;
            let end_id = first_id + u32::try_from(num_aggregates)?;
            let plan = AggregationPlan {
                query: query(aggregates.clone())?,
                aggregator_ids: aggregates
                    .into_iter()
                    .zip((first_id..end_id).rev().map(AggregatorId::new))
                    .collect(),
            };
            assert_eq!(
                execute(&plan, end_id)?.expect("the job can use all aggregators"),
                (first_id..end_id)
                    .map(|id| {
                        (
                            AggregatorId::new(id),
                            AggregatorUpdateValue::Int64(i64::from(end_id - 1 - id)),
                        )
                    })
                    .collect::<Vec<_>>()
            );
        }

        fs::write(&archive_path, "values null float64 0.5 null")?;
        let column = AggregateColumn {
            path: NonEmptyString::from_static_str("a"),
            column_type: AggregateColumnType::Double,
        };
        let min = Aggregate::Min(column.clone());
        assert_eq!(
            execute(&plan(vec![min.clone(), Aggregate::Sum(column), min])?, 2)?
                .expect("NULL is a value of a minimum"),
            [
                (AggregatorId::new(0), AggregatorUpdateValue::Null),
                (AggregatorId::new(1), AggregatorUpdateValue::Float64(0.5)),
            ]
        );

        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        ignore = "the Velox library needs an x86-64 CPU"
    )]
    fn archive_or_plan_that_cannot_be_used_fails_the_task() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "archive_or_plan_that_cannot_be_used_fails_the_task",
                FS_CONFIG,
                true,
            );
        }

        let archive_path = archive_path()?;
        fs::write(&archive_path, "status ARCHIVE_READ a table is cut off")?;
        assert_eq!(
            execution_error(&plan(vec![Aggregate::CountAll])?)?,
            format!(
                "failed to aggregate archive {ARCHIVE_UUID} of dataset `default`: ARCHIVE_READ: a \
                 table is cut off"
            )
        );
        fs::write(&archive_path, "values null")?;
        let error = execution_error(&plan(vec![Aggregate::CountAll])?)?;
        assert!(
            error.ends_with(
                ": the Velox library returned an invalid value: `count(*)` has no value, although \
                 every archive has a count"
            ),
            "{error}"
        );
        fs::write(&archive_path, "values int64 1 int64 2")?;
        let mut incomplete_plan = plan(distinct_counts(2))?;
        incomplete_plan
            .aggregator_ids
            .remove(&distinct_counts(2)[1]);
        let error = execution_error(&incomplete_plan)?;
        assert!(
            error.ends_with(": the plan has no aggregator for `count(c1:bigint)`"),
            "{error}"
        );
        let result = execute(&plan(distinct_counts(2))?, 1)?;
        assert!(
            matches!(
                result,
                Err(TdlError::UnknownAggregator {
                    aggregator,
                    num_aggregators: 1,
                }) if AggregatorId::new(1) == aggregator
            ),
            "{result:?}"
        );
        fs::remove_file(&archive_path)?;
        let error = execution_error(&plan(vec![Aggregate::CountAll])?)?;
        assert!(
            error.contains("ARCHIVE_READ: can't open the archive"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        ignore = "the library for columns needs an x86-64 CPU"
    )]
    fn engine_of_the_query_aggregates_the_archive() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "engine_of_the_query_aggregates_the_archive",
                FS_CONFIG,
                true,
            );
        }

        // The other engines must work without Velox.
        fs::remove_file(Path::new(&std::env::var(CLP_HOME_ENV_VAR)?).join("lib/libclp_velox.so"))?;
        let archive_path = archive_path()?;
        let column = AggregateColumn {
            path: NonEmptyString::from_static_str("a"),
            column_type: AggregateColumnType::Bigint,
        };
        for engine in [AggregationEngine::DataFusion, AggregationEngine::Loop] {
            let mut plan = plan(vec![
                Aggregate::Max(column.clone()),
                Aggregate::CountAll,
                Aggregate::Min(column.clone()),
            ])?;
            plan.query = plan.query.with_engine(engine, RowFilter::Velox)?;

            fs::write(
                &archive_path,
                "condition int:0:2:0\ntable 0 3 -1,2,-3\ntable 0 1 -7",
            )?;
            assert_eq!(
                execute(&plan, 3)?.expect("the archive can be aggregated"),
                [
                    (AggregatorId::new(0), AggregatorUpdateValue::Int64(-1)),
                    (AggregatorId::new(1), AggregatorUpdateValue::Int64(3)),
                    (AggregatorId::new(2), AggregatorUpdateValue::Int64(-7)),
                ]
            );
            fs::write(
                &archive_path,
                "condition int:0:5:0\ntable 0 2 -1,-2\ntable 0 1 -7",
            )?;
            assert_eq!(
                execute(&plan, 3)?.expect("the archive can be aggregated"),
                [
                    (AggregatorId::new(0), AggregatorUpdateValue::Null),
                    (AggregatorId::new(1), AggregatorUpdateValue::Int64(0)),
                    (AggregatorId::new(2), AggregatorUpdateValue::Null),
                ]
            );
            fs::write(
                &archive_path,
                "condition\ntable 0 2 -1,-2\nfail 4 a table is cut off",
            )?;
            assert_eq!(
                execution_error(&plan)?,
                format!(
                    "failed to aggregate archive {ARCHIVE_UUID} of dataset `default`: \
                     ARCHIVE_READ: a table is cut off"
                )
            );
        }
        Ok(())
    }

    /// Collects the maps of a task in the order of their keys.
    #[derive(Default)]
    struct CollectedMaps(RefCell<Vec<(AggregatorId, Vec<(Vec<u8>, i64)>)>>);

    impl MapSink for CollectedMaps {
        fn set_aggregator_map(&self, id: AggregatorId, map: AggregatorMap) -> Result<(), MapError> {
            let mut pairs: Vec<_> = map
                .iter()
                .map(|(key, number)| (key.to_vec(), number))
                .collect();
            pairs.sort_unstable();
            self.0.borrow_mut().push((id, pairs));
            Ok(())
        }
    }

    #[test]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        ignore = "the library for columns needs an x86-64 CPU"
    )]
    fn grouping_hands_in_a_map_for_each_aggregator() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "grouping_hands_in_a_map_for_each_aggregator",
                FS_CONFIG,
                true,
            );
        }

        crate::common::init_config()?;
        crate::common::init_clp_home()?;
        fs::write(archive_path()?, "condition\ntable 0 3 5,6,5 1,-2,3")?;
        let dataset = DatasetName::default();
        let archive_uuid = ARCHIVE_UUID.parse::<ArchiveUuid>()?;
        let context = TaskContext::new(
            JobId::random(),
            TaskId::Index(0),
            0,
            ResourceGroupId::random(),
            None,
        )?;
        for engine in [AggregationEngine::DataFusion, AggregationEngine::Loop] {
            let mut plan = GroupPlan {
                query: GroupQuery::new(
                    query(vec![Aggregate::CountAll])?.query().clone(),
                    vec![NonEmptyString::from_static_str("g")],
                    vec![GroupAggregate::Sum(NonEmptyString::from_static_str("x"))],
                    None,
                    None,
                    engine,
                )?,
                aggregator_ids: vec![AggregatorId::new(4), AggregatorId::new(2)],
            };
            let run = |plan: &GroupPlan| {
                let maps = CollectedMaps::default();
                group_archive(
                    &TaskContextBuilder::index(0).build()?.0,
                    &maps,
                    crate::common::spider_task_executor_config(),
                    plan,
                    &dataset,
                    archive_uuid,
                )
                .map(|()| maps.0.into_inner())
            };
            let pairs = |numbers: [i64; 2]| {
                [b"key 5\0\x01".to_vec(), b"key 6\0\x01".to_vec()]
                    .into_iter()
                    .zip(numbers)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                run(&plan)?,
                [
                    (AggregatorId::new(4), pairs([4, -2])),
                    (AggregatorId::new(2), pairs([2, 1])),
                ]
            );

            let mut inputs = TaskInputsSerializer::new();
            inputs.append_serialize(&plan)?;
            inputs.append_serialize(&dataset)?;
            inputs.append_serialize(&archive_uuid)?;
            let error = crate::__SPIDER_TDL_REGISTRY
                .get("query::clp_s_group")
                .expect("the task must be registered")
                .execute_raw(&rmp_serde::to_vec(&context)?, &inputs.release())
                .err()
                .expect("Spider doesn't take maps yet");
            let error: TdlError = rmp_serde::from_slice(&error)?;
            assert!(
                error
                    .to_string()
                    .contains("doesn't have aggregators of maps"),
                "{error}"
            );

            plan.aggregator_ids.pop();
            assert_eq!(
                run(&plan)
                    .expect_err("an aggregator is missing")
                    .to_string(),
                "the plan has 1 aggregators for 2 maps"
            );
        }
        Ok(())
    }

    #[test]
    fn worker_without_the_library_fails_the_task() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "worker_without_the_library_fails_the_task",
                FS_CONFIG,
                false,
            );
        }

        fs::write(archive_path()?, "values int64 1")?;
        let error = execution_error(&plan(vec![Aggregate::CountAll])?)?;
        assert!(
            error.contains("this worker was built without Velox"),
            "{error}"
        );
        let mut plan = plan(vec![Aggregate::CountAll])?;
        plan.query = plan
            .query
            .with_engine(AggregationEngine::Loop, RowFilter::Velox)?;
        let error = execution_error(&plan)?;
        assert!(
            error.contains("this worker was built without the library for columns"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn archives_on_s3_are_refused_before_the_library_is_loaded() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "archives_on_s3_are_refused_before_the_library_is_loaded",
                "archive_output: {storage: {type: s3, s3_config: {bucket: bucket, key_prefix: a/, \
                 region_code: us-east-2, aws_authentication: {type: default}}}}\n",
                false,
            );
        }

        let error = execution_error(&plan(vec![Aggregate::CountAll])?)?;
        assert!(
            error.contains("aggregation supports only archives on a filesystem"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn archives_of_another_storage_engine_are_refused() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "archives_of_another_storage_engine_are_refused",
                &format!("{FS_CONFIG}\npackage: {{storage_engine: clp}}"),
                false,
            );
        }

        let error = execution_error(&plan(vec![Aggregate::CountAll])?)?;
        assert!(
            error.contains("aggregation requires the `clp-s` storage engine"),
            "{error}"
        );
        Ok(())
    }

    /// # Returns
    ///
    /// Whether this process was started by [`run_in_child_process`].
    fn is_child() -> bool {
        std::env::var_os(IS_CHILD_ENV_VAR).is_some()
    }

    /// Runs a test of this module again in a child process with an environment of its own, since
    /// the package reads it only once per process.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`tempfile::tempdir`]'s errors.
    /// * [`fs::create_dir_all`]'s errors.
    /// * [`build_velox_stub`]'s errors.
    /// * [`build_columns_stub`]'s errors.
    /// * [`fs::write`]'s errors.
    /// * [`std::env::current_exe`]'s errors.
    /// * [`Command::output`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the test fails in the child process, or if there is no test with this name.
    fn run_in_child_process(name: &str, config: &str, has_library: bool) -> anyhow::Result<()> {
        let clp_home = tempfile::tempdir()?;
        let library_directory = clp_home.path().join("lib");
        fs::create_dir_all(&library_directory)?;
        if has_library {
            build_velox_stub(&library_directory, "clp_velox", &[])?;
            build_columns_stub(&library_directory, "clp_columns", &[])?;
        }
        let archive_directory = clp_home.path().join("var/data/archives/default");
        fs::create_dir_all(archive_directory)?;
        let config_path = clp_home.path().join("clp-config.yaml");
        fs::write(&config_path, config)?;

        let test_name = format!("task::query::aggregation::tests::{name}");
        let output = Command::new(std::env::current_exe()?)
            .args([&test_name, "--exact", "--nocapture"])
            .env(IS_CHILD_ENV_VAR, "")
            .env(CLP_HOME_ENV_VAR, clp_home.path())
            .env("CLP_CONFIG_PATH", config_path)
            .env("RUST_LOG", "info")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// # Returns
    ///
    /// The path at which the tasks look for the archive on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`std::env::var`]'s errors.
    fn archive_path() -> anyhow::Result<PathBuf> {
        Ok(Path::new(&std::env::var(CLP_HOME_ENV_VAR)?)
            .join("var/data/archives/default")
            .join(ARCHIVE_UUID))
    }

    /// # Returns
    ///
    /// The numbers of values in `num_aggregates` different columns, `c0`, `c1` and so on.
    ///
    /// # Panics
    ///
    /// Panics if a column has no name (should be unreachable).
    fn distinct_counts(num_aggregates: usize) -> Vec<Aggregate> {
        (0..num_aggregates)
            .map(|index| {
                Aggregate::Count(AggregateColumn {
                    path: NonEmptyString::new(format!("c{index}")).expect("the path isn't empty"),
                    column_type: AggregateColumnType::Bigint,
                })
            })
            .collect()
    }

    /// # Returns
    ///
    /// A query for `aggregates` over all events of the default dataset on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`NonEmptyDatasetNames::try_from`]'s errors.
    /// * [`AggregationQuery::new`]'s errors.
    fn query(aggregates: Vec<Aggregate>) -> anyhow::Result<AggregationQuery> {
        Ok(AggregationQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])?,
                query_string: NonEmptyString::from_static_str("*"),
                time_range: TimeRange::default(),
                ignore_case: false,
            },
            aggregates,
        )?)
    }

    /// # Returns
    ///
    /// The plan that the client makes for `aggregates` over the archive on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`query`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`AggregationQuery::build_graph`]'s errors.
    fn plan(aggregates: Vec<Aggregate>) -> anyhow::Result<AggregationPlan> {
        let archive = SelectedArchive {
            dataset: DatasetName::default(),
            uuid: ARCHIVE_UUID.parse()?,
            end_timestamp_millisecs: 0,
            timeout_policy: TimeoutPolicy::default(),
        };
        let (plan, ..) = query(aggregates)?.build_graph(&[archive], 0)?;
        Ok(plan)
    }

    /// Executes the registered task for the archive, in a job that can use `num_aggregators`
    /// aggregators.
    ///
    /// # Returns
    ///
    /// The task's aggregator updates, or the task's error, on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the task has outputs.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`crate::common::init_config`]'s errors.
    /// * [`crate::common::init_clp_home`]'s errors.
    /// * [`TaskInputsSerializer::append_serialize`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`TaskContext::new`]'s errors.
    /// * [`TaskContext::with_num_aggregators`]'s errors.
    /// * [`rmp_serde::to_vec`]'s errors.
    /// * [`ExecutionSuccessOutcome::from_wire`]'s errors.
    /// * [`TaskOutputsSerializer::deserialize`]'s errors.
    /// * [`AggregatorUpdates::from_bytes`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the task isn't registered.
    fn execute(
        plan: &AggregationPlan,
        num_aggregators: u32,
    ) -> anyhow::Result<Result<Vec<(AggregatorId, AggregatorUpdateValue)>, TdlError>> {
        crate::common::init_config()?;
        crate::common::init_clp_home()?;
        let mut inputs = TaskInputsSerializer::new();
        inputs.append_serialize(plan)?;
        inputs.append_serialize(&DatasetName::default())?;
        inputs.append_serialize(&ARCHIVE_UUID.parse::<ArchiveUuid>()?)?;
        let context = TaskContext::new(
            JobId::random(),
            TaskId::Index(0),
            0,
            ResourceGroupId::random(),
            None,
        )?
        .with_num_aggregators(num_aggregators)?;
        let result = crate::__SPIDER_TDL_REGISTRY
            .get("query::clp_s_aggregate")
            .expect("the task must be registered")
            .execute_raw(&rmp_serde::to_vec(&context)?, &inputs.release());
        Ok(match result {
            Ok(outcome) => {
                let outcome = ExecutionSuccessOutcome::from_wire(outcome)?;
                let outputs = TaskOutputsSerializer::deserialize(outcome.outputs())?;
                anyhow::ensure!(outputs.is_empty(), "the task has outputs: {outputs:?}");
                let updates = outcome.serialized_aggregator_updates();
                Ok(AggregatorUpdates::from_bytes(updates)?.as_slice().to_vec())
            }
            Err(error) => Err(rmp_serde::from_slice(&error)?),
        })
    }

    /// Executes the registered task for a plan with which it must fail, in a job that can use the
    /// aggregators of [`MAX_NUM_AGGREGATES`] aggregates.
    ///
    /// # Returns
    ///
    /// The message of the task's error on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the task doesn't fail with an execution error.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`u32::try_from`]'s errors.
    /// * [`execute`]'s errors.
    fn execution_error(plan: &AggregationPlan) -> anyhow::Result<String> {
        match execute(plan, u32::try_from(MAX_NUM_AGGREGATES)?)? {
            Err(TdlError::ExecutionError(message)) => Ok(message),
            result => anyhow::bail!("expected an execution error, got {result:?}"),
        }
    }
}
