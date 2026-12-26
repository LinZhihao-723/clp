//! The tasks that aggregate a single archive with Velox, one for each number of aggregates.

use anyhow::Context;
use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::clp_config::package::config::ArchiveOutputStorage;
use clp_rust_utils::clp_config::package::config::SpiderTaskExecutorConfig;
use clp_rust_utils::clp_config::package::config::StorageEngine;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;
use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
use spider_tdl::TaskContext;
use spider_tdl::TdlError;
use spider_tdl::task;

use crate::common::clp_home;
use crate::common::spider_task_executor_config;
use crate::task::utils::into_tdl_error;
use crate::velox;
use crate::velox::ArchiveRequest;

/// Defines the task for each number of aggregates. A task's outputs are the archive's values, in
/// the order of the query's aggregates.
macro_rules! define_aggregation_tasks {
    ($($task:ident, $name:literal, $num_aggregates:literal => ($($output:ident),+);)+) => {
        $(
            #[task(name = $name)]
            pub fn $task(
                ctx: TaskContext,
                query: AggregationQuery,
                dataset: DatasetName,
                archive_uuid: ArchiveUuid,
            ) -> Result<($($output,)+), TdlError> {
                run_task::<$num_aggregates>(&ctx, &query, &dataset, archive_uuid).map(Into::into)
            }
        )+
    };
}

define_aggregation_tasks! {
    clp_s_aggregate_1_task, "query::clp_s_aggregate_1", 1 => (AggregateValue);
    clp_s_aggregate_2_task, "query::clp_s_aggregate_2", 2 => (AggregateValue, AggregateValue);
    clp_s_aggregate_3_task, "query::clp_s_aggregate_3", 3 => (
        AggregateValue, AggregateValue, AggregateValue
    );
    clp_s_aggregate_4_task, "query::clp_s_aggregate_4", 4 => (
        AggregateValue, AggregateValue, AggregateValue, AggregateValue
    );
    clp_s_aggregate_5_task, "query::clp_s_aggregate_5", 5 => (
        AggregateValue, AggregateValue, AggregateValue, AggregateValue, AggregateValue
    );
    clp_s_aggregate_6_task, "query::clp_s_aggregate_6", 6 => (
        AggregateValue, AggregateValue, AggregateValue, AggregateValue, AggregateValue,
        AggregateValue
    );
    clp_s_aggregate_7_task, "query::clp_s_aggregate_7", 7 => (
        AggregateValue, AggregateValue, AggregateValue, AggregateValue, AggregateValue,
        AggregateValue, AggregateValue
    );
    clp_s_aggregate_8_task, "query::clp_s_aggregate_8", 8 => (
        AggregateValue, AggregateValue, AggregateValue, AggregateValue, AggregateValue,
        AggregateValue, AggregateValue, AggregateValue
    );
}

/// Aggregates one archive and logs the outcome.
///
/// # Type Parameters
///
/// * `NUM_AGGREGATES` - The number of the task's outputs.
///
/// # Returns
///
/// The archive's values, in the order of the query's aggregates, on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`aggregate_archive`]'s errors, as [`TdlError`].
fn run_task<const NUM_AGGREGATES: usize>(
    ctx: &TaskContext,
    query: &AggregationQuery,
    dataset: &DatasetName,
    archive_uuid: ArchiveUuid,
) -> Result<[AggregateValue; NUM_AGGREGATES], TdlError> {
    aggregate_archive(
        ctx,
        spider_task_executor_config(),
        query,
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

/// Aggregates one archive with Velox.
///
/// # Type Parameters
///
/// * `NUM_AGGREGATES` - The number of values to return.
///
/// # Returns
///
/// The archive's values, in the order of the query's aggregates, on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if:
///   * the configured storage engine isn't [`StorageEngine::ClpS`];
///   * the archives aren't on a filesystem;
///   * the archive's path isn't valid Unicode; or
///   * the query doesn't have `NUM_AGGREGATES` aggregates.
///
/// ## Forwarded from calls
///
/// * [`velox::library`]'s errors.
/// * [`velox::VeloxLibrary::aggregate_archive`]'s errors.
///
/// # Panics
///
/// Panics if the library returns another number of values than the query has aggregates (should be
/// unreachable).
fn aggregate_archive<const NUM_AGGREGATES: usize>(
    ctx: &TaskContext,
    config: &SpiderTaskExecutorConfig,
    query: &AggregationQuery,
    dataset: &DatasetName,
    archive_uuid: ArchiveUuid,
) -> anyhow::Result<[AggregateValue; NUM_AGGREGATES]> {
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
    let num_aggregates = query.aggregates().len();
    anyhow::ensure!(
        NUM_AGGREGATES == num_aggregates,
        "the task returns {NUM_AGGREGATES} values, but the query has {num_aggregates} aggregates"
    );

    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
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
    let library = velox::library(config.velox_aggregation.max_free_memory)?;
    let aggregates = library.aggregate_archive(&ArchiveRequest {
        location,
        archive_id: &archive_id,
        query,
    })?;

    let stats = aggregates.stats;
    tracing::info!(
        job_id = % ctx.job_id(),
        task_id = % ctx.task_id(),
        task_instance_id = ctx.task_instance_id(),
        dataset = % dataset,
        archive_uuid = % archive_uuid,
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
        "CLP archive aggregation task completed successfully."
    );
    Ok(aggregates
        .values
        .try_into()
        .expect("the library returns one value per aggregate"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Command;

    use clp_rust_utils::archive::ArchiveUuid;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::aggregation::Aggregate;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
    use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
    use clp_rust_utils::task_io::query::aggregation::MAX_NUM_AGGREGATES;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::TaskContext;
    use spider_core::types::id::JobId;
    use spider_core::types::id::ResourceGroupId;
    use spider_core::types::id::TaskId;
    use spider_core::types::io::TaskInputsSerializer;
    use spider_core::types::io::TaskOutput;
    use spider_core::types::io::TaskOutputsSerializer;
    use spider_tdl::ExecutionSuccessOutcome;
    use spider_tdl::TdlError;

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
    fn registered_tasks_report_the_values_of_the_archive_or_fail() -> anyhow::Result<()> {
        if !is_child() {
            return run_in_child_process(
                "registered_tasks_report_the_values_of_the_archive_or_fail",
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
            let outputs = execute(num_aggregates, vec![Aggregate::CountAll; num_aggregates])?
                .expect("the archive has a value for each aggregate");
            let outputs: Vec<i64> = outputs
                .iter()
                .map(|output| rmp_serde::from_slice(output))
                .collect::<Result<_, _>>()?;
            assert!(
                outputs.iter().copied().eq((0..).take(num_aggregates)),
                "{outputs:?}"
            );
        }

        fs::write(&archive_path, "values null float64 0.5")?;
        let column = AggregateColumn {
            path: NonEmptyString::from_static_str("a"),
            column_type: AggregateColumnType::Double,
        };
        let outputs = execute(
            2,
            vec![Aggregate::Min(column.clone()), Aggregate::Sum(column)],
        )?
        .expect("NULL is a value of a minimum");
        assert_eq!(rmp_serde::from_slice::<Option<f64>>(&outputs[0])?, None);
        assert_eq!(
            rmp_serde::from_slice::<Option<f64>>(&outputs[1])?,
            Some(0.5)
        );

        fs::write(&archive_path, "status ARCHIVE_READ a table is cut off")?;
        assert_eq!(
            execution_error(1, 1)?,
            format!(
                "failed to aggregate archive {ARCHIVE_UUID} of dataset `default`: ARCHIVE_READ: a \
                 table is cut off"
            )
        );
        fs::write(&archive_path, "values null")?;
        let error = execution_error(1, 1)?;
        assert!(
            error.ends_with(
                ": the Velox library returned an invalid value: `count(*)` has no value, although \
                 every archive has a count"
            ),
            "{error}"
        );
        fs::write(&archive_path, "values int64 1 int64 2")?;
        let error = execution_error(1, 2)?;
        assert!(
            error.contains("returns 1 values, but the query has 2 aggregates"),
            "{error}"
        );
        fs::remove_file(&archive_path)?;
        let error = execution_error(1, 1)?;
        assert!(
            error.contains("ARCHIVE_READ: can't open the archive"),
            "{error}"
        );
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
        let error = execution_error(1, 1)?;
        assert!(
            error.contains("this worker was built without Velox"),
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

        let error = execution_error(1, 1)?;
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

        let error = execution_error(1, 1)?;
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

    /// Executes the registered task with `num_outputs` outputs for the archive.
    ///
    /// # Returns
    ///
    /// The serialized outputs of the task, or the task's error, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`crate::common::init_config`]'s errors.
    /// * [`crate::common::init_clp_home`]'s errors.
    /// * [`NonEmptyDatasetNames::try_from`]'s errors.
    /// * [`AggregationQuery::new`]'s errors.
    /// * [`TaskInputsSerializer::append_serialize`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`TaskContext::new`]'s errors.
    /// * [`rmp_serde::to_vec`]'s errors.
    /// * [`ExecutionSuccessOutcome::from_wire`]'s errors.
    /// * [`TaskOutputsSerializer::deserialize`]'s errors.
    /// * [`rmp_serde::from_slice`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if the task isn't registered.
    fn execute(
        num_outputs: usize,
        aggregates: Vec<Aggregate>,
    ) -> anyhow::Result<Result<Vec<TaskOutput>, TdlError>> {
        crate::common::init_config()?;
        crate::common::init_clp_home()?;
        let query = AggregationQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])?,
                query_string: NonEmptyString::from_static_str("*"),
                time_range: TimeRange::default(),
                ignore_case: false,
            },
            aggregates,
        )?;
        let mut inputs = TaskInputsSerializer::new();
        inputs.append_serialize(&query)?;
        inputs.append_serialize(&DatasetName::default())?;
        inputs.append_serialize(&ARCHIVE_UUID.parse::<ArchiveUuid>()?)?;
        let context = TaskContext::new(
            JobId::random(),
            TaskId::Index(0),
            0,
            ResourceGroupId::random(),
            None,
        )?;
        let result = crate::__SPIDER_TDL_REGISTRY
            .get(format!("query::clp_s_aggregate_{num_outputs}").as_str())
            .expect("the task must be registered")
            .execute_raw(&rmp_serde::to_vec(&context)?, &inputs.release());
        Ok(match result {
            Ok(outcome) => {
                let outcome = ExecutionSuccessOutcome::from_wire(outcome)?;
                Ok(TaskOutputsSerializer::deserialize(outcome.outputs())?)
            }
            Err(error) => Err(rmp_serde::from_slice(&error)?),
        })
    }

    /// Executes the registered task with `num_outputs` outputs for a query that counts all events
    /// `num_aggregates` times, which must fail.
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
    /// * [`execute`]'s errors.
    fn execution_error(num_outputs: usize, num_aggregates: usize) -> anyhow::Result<String> {
        match execute(num_outputs, vec![Aggregate::CountAll; num_aggregates])? {
            Err(TdlError::ExecutionError(message)) => Ok(message),
            result => anyhow::bail!("expected an execution error, got {result:?}"),
        }
    }
}
