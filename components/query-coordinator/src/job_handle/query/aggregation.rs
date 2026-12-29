//! Aggregations over the archives of a dataset, which run as Spider jobs outside of the query jobs
//! table.

use std::collections::HashSet;
use std::fmt::Write;
use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use clp_db::ClpDbClient;
use clp_db::ColumnType;
use clp_db::DatasetLookup;
use clp_db::MetadataStatistics;
use clp_rust_utils::clp_config::package::config::ArchiveOutputStorage;
use clp_rust_utils::clp_config::package::config::Config;
use clp_rust_utils::clp_config::package::credentials;
use clp_rust_utils::dataset::DatasetId;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::dataset::NonEmptyDatasetNames;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::job_config::TimeRange;
use clp_rust_utils::task_io::query::SelectedArchive;
use clp_rust_utils::task_io::query::aggregation::Aggregate;
use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
use clp_rust_utils::task_io::query::aggregation::RowFilter;
use clp_rust_utils::task_io::query::grouping::GroupQuery;
use clp_rust_utils::task_io::query::grouping::MapDestination;
use non_empty_string::NonEmptyString;
use spider_client::SpiderClient;
use spider_core::task::AggregatorId;
use spider_core::task::AggregatorValue;
use spider_core::task::TaskGraph;
use spider_core::types::id::JobId as SpiderJobId;
use spider_core::types::id::ResourceGroupId;
use spider_core::types::io::TaskGraphInput;
use spider_core::types::resource_group::ExternalResourceGroupCredentials;
use tokio_util::sync::CancellationToken;
use tonic::transport::Endpoint;

use super::group_table::AggregatorMaps;
use super::group_table::EmptyMaps;
use super::group_table::GroupTable;
use super::group_table::GroupTableError;
use super::group_table::TableMaps;
use super::group_table::read_group_table;
use super::grouping::GroupRequest;
use super::shared_table_archive_selector::ArchiveSelector;
use crate::job_handle::ArchiveSelectionOptions;
use crate::raw_clock::RawInstant;
use crate::spider_job_submitter::JobOutcome;
use crate::spider_job_submitter::SpiderJobSubmitter;
use crate::spider_job_submitter::repeat_failed_read;

/// An error running an aggregation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Aggregation(#[from] clp_rust_utils::task_io::query::aggregation::Error),

    #[error(transparent)]
    Grouping(#[from] clp_rust_utils::task_io::query::grouping::Error),

    #[error(transparent)]
    GroupTable(#[from] GroupTableError),

    #[error(transparent)]
    InvalidColumn(#[from] ParseAggregateSpecError),

    #[error(
        "`{path}` has several types that `{function}` can aggregate: {}. Append one of them, as in \
         `{path}:{}`",
        candidates.join(", "),
        candidates[0]
    )]
    AmbiguousColumnType {
        function: AggregateFunction,
        path: NonEmptyString,
        candidates: Vec<String>,
    },

    #[error(transparent)]
    Coordinator(#[from] crate::Error),

    #[error("the aggregation was interrupted")]
    Interrupted,

    #[error(
        "{reason}; the Spider job {spider_job_id} may still run, since its end wasn't confirmed"
    )]
    JobAbandoned {
        spider_job_id: SpiderJobId,
        reason: Box<Self>,
    },

    #[error("the Spider job was cancelled by someone else")]
    JobCancelled,

    #[error("the Spider job failed: {error_message}")]
    JobFailed { error_message: String },

    #[error("the configuration has no `{section}`")]
    MissingConfiguration { section: &'static str },

    #[error(
        "`{path}` has no type that `{function}` can aggregate{}. Its types in the dataset: {}",
        requested_type.map_or_else(String::new, |requested_type| format!(" as {requested_type}")),
        if actual_types.is_empty() { "none, the column doesn't exist".to_owned() } else {
            actual_types.join(", ")
        }
    )]
    NoColumnType {
        function: AggregateFunction,
        path: NonEmptyString,
        requested_type: Option<AggregateColumnType>,
        actual_types: Vec<&'static str>,
    },

    #[error(
        "`{path}` has no strings to group by. Its types in the dataset: {}",
        if actual_types.is_empty() { "none, the column doesn't exist".to_owned() } else {
            actual_types.join(", ")
        }
    )]
    NoStrings {
        path: NonEmptyString,
        actual_types: Vec<&'static str>,
    },

    #[error("the aggregation didn't finish within {timeout_secs} seconds")]
    TimedOut { timeout_secs: NonZeroU64 },

    #[error("the dataset `{dataset}` doesn't exist")]
    UnknownDataset { dataset: DatasetName },

    #[error("aggregation supports only archives on a filesystem")]
    UnsupportedStorage,
}

/// An error parsing an [`AggregateSpec`].
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum ParseAggregateSpecError {
    #[error("`{spec}` isn't `count(*)`, or `count`, `sum`, `min` or `max` of a column")]
    InvalidFormat { spec: String },

    #[error("`{path}` isn't a valid column: {reason}")]
    InvalidPath { path: String, reason: &'static str },
}

/// An aggregate as a user writes it: `count(*)`, or a function of `path` or `path:type`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AggregateSpec {
    CountAll,
    Column(ColumnAggregateSpec),
}

impl FromStr for AggregateSpec {
    type Err = ParseAggregateSpecError;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let invalid_format = || ParseAggregateSpecError::InvalidFormat {
            spec: spec.to_owned(),
        };

        let (function, argument) = spec
            .strip_suffix(')')
            .and_then(|spec| spec.split_once('('))
            .ok_or_else(invalid_format)?;
        let function = function
            .parse::<AggregateFunction>()
            .map_err(|_| invalid_format())?;
        if AggregateFunction::Count == function && "*" == argument {
            return Ok(Self::CountAll);
        }

        // A key may contain a colon, so only the name of a type ends the path.
        let (path, column_type) = argument
            .rsplit_once(':')
            .and_then(|(path, column_type)| Some((path, Some(column_type.parse().ok()?))))
            .unwrap_or((argument, None));
        let metadata_name = column_metadata_name(path)?;
        Ok(Self::Column(ColumnAggregateSpec {
            function,
            path: NonEmptyString::new(path.to_owned()).map_err(|_| invalid_format())?,
            metadata_name,
            column_type,
        }))
    }
}

/// A function of a column, whose type may still be open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnAggregateSpec {
    function: AggregateFunction,

    /// The column's path, escaped as in KQL.
    path: NonEmptyString,

    /// The column's name in the CLP database.
    metadata_name: String,

    column_type: Option<AggregateColumnType>,
}

impl ColumnAggregateSpec {
    #[must_use]
    pub const fn function(&self) -> AggregateFunction {
        self.function
    }

    #[must_use]
    pub const fn path(&self) -> &NonEmptyString {
        &self.path
    }

    #[must_use]
    pub const fn column_type(&self) -> Option<AggregateColumnType> {
        self.column_type
    }

    /// # Returns
    ///
    /// Whether the column can have the given type, as far as the user has restricted it.
    fn allows(&self, column_type: AggregateColumnType) -> bool {
        self.function.accepts(column_type)
            && self
                .column_type
                .is_none_or(|requested_type| column_type == requested_type)
    }

    /// Chooses the column's type among those that the dataset has.
    ///
    /// # Returns
    ///
    /// The aggregate on success, or [`None`] if the dataset has no type that the user allows.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::AmbiguousColumnType`] if the dataset has several such types.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Aggregate::of_column`]'s errors.
    fn resolve(&self, columns: &[TypedColumns]) -> Result<Option<Aggregate>, Error> {
        let candidates: Vec<_> = columns
            .iter()
            .filter(|columns| {
                self.allows(columns.column_type) && columns.names.contains(&self.metadata_name)
            })
            .map(|columns| columns.column_type)
            .collect();
        match candidates.as_slice() {
            [] => Ok(None),
            [column_type] => Ok(Some(Aggregate::of_column(
                self.function,
                AggregateColumn {
                    path: self.path.clone(),
                    column_type: *column_type,
                },
            )?)),
            _ => Err(Error::AmbiguousColumnType {
                function: self.function,
                path: self.path.clone(),
                candidates: candidates.iter().map(ToString::to_string).collect(),
            }),
        }
    }
}

/// An aggregation to run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AggregationRequest {
    pub dataset: DatasetName,
    pub aggregates: Vec<AggregateSpec>,

    /// The KQL query that selects the events.
    pub query_string: NonEmptyString,

    pub time_range: TimeRange,
    pub ignore_case: bool,
    pub engine: AggregationEngine,
    pub row_filter: RowFilter,

    /// How long the aggregation may take before its job is cancelled.
    pub timeout_secs: Option<NonZeroU64>,
}

impl AggregationRequest {
    /// Builds the query that the Spider tasks get.
    ///
    /// # Returns
    ///
    /// The query for `aggregates`, which are those of the request with resolved types, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`AggregationQuery::new`]'s errors.
    /// * [`AggregationQuery::with_engine`]'s errors.
    ///
    /// # Panics
    ///
    /// Panics if a query with one dataset has no datasets (should be unreachable).
    fn to_query(&self, aggregates: Vec<Aggregate>) -> Result<AggregationQuery, Error> {
        Ok(AggregationQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![self.dataset.clone()])
                    .expect("one dataset isn't empty"),
                query_string: self.query_string.clone(),
                time_range: self.time_range,
                ignore_case: self.ignore_case,
            },
            aggregates,
        )?
        .with_engine(self.engine, self.row_filter)?)
    }
}

/// An aggregation with or without groups.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    Values(AggregationRequest),
    Groups(GroupRequest),
}

/// The result of a [`Request`].
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// The final value of each aggregate, in the order of the request.
    Values(Vec<AggregateResult>),

    Groups(GroupTable),
}

/// How an aggregation went. The parts that it didn't reach are [`None`].
#[derive(Debug)]
pub struct AggregationReport {
    pub result: Result<Output, Error>,
    pub spider_job_id: Option<SpiderJobId>,
    pub num_archives: Option<usize>,
    pub times: StepTimes,
    pub start_unix_millisecs: u64,
}

/// An aggregate and its final value.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateResult {
    pub aggregate: Aggregate,
    pub value: AggregateValue,
}

/// How long the steps of an aggregation took. A step that wasn't completed is [`None`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StepTimes {
    /// Resolving the types of the columns.
    pub resolve: Option<Duration>,

    /// Selecting the archives.
    pub select: Option<Duration>,

    /// Building the job and registering it with Spider.
    pub submit: Option<Duration>,

    /// From the start of the job until its end was noticed.
    pub run: Option<Duration>,

    /// Reading the final values or the groups.
    pub read: Option<Duration>,

    /// The whole aggregation, whether it succeeded or not.
    pub total: Duration,
}

/// Runs aggregations. It holds the connections to the CLP database and to Spider.
pub struct AggregationRunner {
    clp_db: ClpDbClient,
    spider_client: SpiderClient,
    resource_group_id: ResourceGroupId,
    archive_selection_options: ArchiveSelectionOptions,
    job_options: JobOptions,
}

impl AggregationRunner {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// A runner that is connected to the CLP database and to Spider, and that polls the state of
    /// its jobs every `poll_interval`, on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::UnsupportedStorage`] if the archives aren't on a filesystem.
    /// * [`Error::MissingConfiguration`] if the query coordinator or Spider isn't configured.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ClpDbClient::connect`]'s errors, as [`Error::Coordinator`].
    /// * [`Endpoint::from_shared`]'s errors, as [`Error::Coordinator`].
    /// * [`spider_client::SpiderClientBuilder::connect`]'s errors, as [`Error::Coordinator`].
    /// * [`ExternalResourceGroupCredentials::from_env`]'s errors, as [`Error::Coordinator`].
    /// * [`SpiderClient::add_or_verify_resource_group`]'s errors, as [`Error::Coordinator`].
    pub async fn connect(
        config: &Config,
        database_credentials: &credentials::Database,
        poll_interval: Duration,
    ) -> Result<Self, Error> {
        const CANCELLATION_TIMEOUT: Duration = Duration::from_secs(10);

        if !matches!(
            config.archive_output.storage,
            ArchiveOutputStorage::Fs { .. }
        ) {
            return Err(Error::UnsupportedStorage);
        }
        let coordinator_config =
            config
                .query_coordinator
                .as_ref()
                .ok_or(Error::MissingConfiguration {
                    section: "query_coordinator",
                })?;
        let spider_config = config
            .spider
            .as_ref()
            .ok_or(Error::MissingConfiguration { section: "spider" })?;

        let clp_db = ClpDbClient::connect(&config.database, database_credentials, NonZeroU32::MIN)
            .await
            .map_err(crate::Error::from)?;
        let endpoint = Endpoint::from_shared(format!(
            "http://{}:{}",
            spider_config.host.as_str(),
            spider_config.port
        ))
        .map_err(|e| crate::Error::InvalidEndpoint(e.to_string()))?;
        let spider_client = SpiderClient::builder(endpoint)
            .connect()
            .await
            .map_err(crate::Error::from)?;
        let resource_group_id = spider_client
            .add_or_verify_resource_group(
                ExternalResourceGroupCredentials::from_env().map_err(crate::Error::from)?,
            )
            .await
            .map_err(crate::Error::from)?;

        Ok(Self {
            clp_db,
            spider_client,
            resource_group_id,
            archive_selection_options: ArchiveSelectionOptions::new(
                &config.archive_output,
                coordinator_config,
            ),
            job_options: JobOptions {
                cancellation_timeout: CANCELLATION_TIMEOUT,
                poll_interval,
                max_num_retry: coordinator_config.query_task_max_retry,
            },
        })
    }

    /// Runs an aggregation. If `interruption` is cancelled, or if the request's timeout passes, the
    /// aggregation fails once its Spider job, if any, has ended or couldn't be cancelled in time.
    ///
    /// # Returns
    ///
    /// How the aggregation went.
    pub async fn run(
        &self,
        request: &Request,
        interruption: &CancellationToken,
    ) -> AggregationReport {
        let start = RawInstant::now();
        let start_unix_millisecs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| -> u64 {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        let timeout_secs = match request {
            Request::Values(request) => request.timeout_secs,
            Request::Groups(request) => request.timeout_secs,
        };
        let stop = StopCondition::new(interruption, timeout_secs);
        let mut progress = Progress::default();
        let result = match request {
            Request::Values(request) => self
                .run_steps(request, start_unix_millisecs, &stop, &mut progress)
                .await
                .map(Output::Values),
            Request::Groups(request) => self
                .run_group_steps(request, start_unix_millisecs, &stop, &mut progress)
                .await
                .map(Output::Groups),
        };
        AggregationReport {
            result,
            spider_job_id: progress.spider_job_id,
            num_archives: progress.num_archives,
            times: StepTimes {
                total: start.elapsed(),
                ..progress.times
            },
            start_unix_millisecs,
        }
    }

    /// Runs the steps of [`Self::run`], and records in `progress` what they reach.
    ///
    /// # Returns
    ///
    /// The final value of each aggregate, in the order of the request, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`StopCondition::guard`]'s errors, which include those of [`Self::resolve`] and
    ///   [`Self::select`].
    /// * [`run_job`]'s errors.
    async fn run_steps(
        &self,
        request: &AggregationRequest,
        start_unix_millisecs: u64,
        stop: &StopCondition<'_>,
        progress: &mut Progress,
    ) -> Result<Vec<AggregateResult>, Error> {
        let step_start = RawInstant::now();
        let query = stop.guard(self.resolve(request)).await?;
        progress.times.resolve = Some(step_start.elapsed());

        let step_start = RawInstant::now();
        let archives = stop
            .guard(self.select(query.query(), start_unix_millisecs))
            .await?;
        progress.times.select = Some(step_start.elapsed());
        progress.num_archives = Some(archives.len());

        let values = if archives.is_empty() {
            query.values_without_archives()
        } else {
            run_job(
                &self.spider_client,
                self.resource_group_id,
                &self.job_options,
                &query,
                &archives,
                stop,
                progress,
            )
            .await?
        };
        Ok(query
            .aggregates()
            .iter()
            .cloned()
            .zip(values)
            .map(|(aggregate, value)| AggregateResult { aggregate, value })
            .collect())
    }

    /// Runs the steps of [`Self::run`] for groups, and records in `progress` what they reach.
    ///
    /// # Returns
    ///
    /// The groups on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`StopCondition::guard`]'s errors, which include those of [`Self::resolve_groups`],
    ///   [`Self::select`] and [`read_group_table`].
    /// * [`GroupQuery::build_graph`]'s errors.
    /// * [`run_graph`]'s errors.
    async fn run_group_steps(
        &self,
        request: &GroupRequest,
        start_unix_millisecs: u64,
        stop: &StopCondition<'_>,
        progress: &mut Progress,
    ) -> Result<GroupTable, Error> {
        let step_start = RawInstant::now();
        let query = stop.guard(self.resolve_groups(request)).await?;
        progress.times.resolve = Some(step_start.elapsed());

        let step_start = RawInstant::now();
        let archives = stop
            .guard(self.select(query.query(), start_unix_millisecs))
            .await?;
        progress.times.select = Some(step_start.elapsed());
        progress.num_archives = Some(archives.len());
        if archives.is_empty() {
            return read_group_table(&EmptyMaps, &query).await;
        }

        let step_start = RawInstant::now();
        let (plan, graph, input) =
            query.build_graph(request.merge, &archives, self.job_options.max_num_retry)?;
        let spider_job_id = run_graph(
            &self.spider_client,
            self.resource_group_id,
            &self.job_options,
            step_start,
            (&graph, &input),
            stop,
            progress,
        )
        .await?;

        let step_start = RawInstant::now();
        let table = match &plan.destination {
            MapDestination::Aggregators(aggregator_ids) => {
                let maps = AggregatorMaps {
                    spider: &self.spider_client,
                    spider_job_id,
                    aggregator_ids,
                };
                stop.guard(read_group_table(&maps, &query)).await?
            }
            MapDestination::Table => {
                let maps = TableMaps {
                    pool: self.clp_db.pool(),
                    spider_job_id,
                };
                stop.guard(read_group_table(&maps, &query)).await?
            }
        };
        progress.times.read = Some(step_start.elapsed());
        Ok(table)
    }

    /// Resolves the request to a query whose columns are known to exist.
    ///
    /// # Returns
    ///
    /// The query on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ClpDbClient::acquire`]'s errors, as [`Error::Coordinator`].
    /// * [`GroupRequest::resolve`]'s errors.
    async fn resolve_groups(&self, request: &GroupRequest) -> Result<GroupQuery, Error> {
        let mut connection = self.clp_db.acquire().await.map_err(crate::Error::from)?;
        request.resolve(&mut connection).await
    }

    /// Resolves the request to a query whose columns have types.
    ///
    /// # Returns
    ///
    /// The query on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`resolve_aggregates`]'s errors.
    /// * [`AggregationRequest::to_query`]'s errors.
    /// * [`ClpDbClient::acquire`]'s errors, as [`Error::Coordinator`].
    async fn resolve(&self, request: &AggregationRequest) -> Result<AggregationQuery, Error> {
        let mut connection = self.clp_db.acquire().await.map_err(crate::Error::from)?;
        let aggregates =
            resolve_aggregates(&mut connection, &request.dataset, &request.aggregates).await?;
        request.to_query(aggregates)
    }

    /// Selects the archives as a search of the same query does.
    ///
    /// # Returns
    ///
    /// The archives on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ArchiveSelector::select`]'s errors.
    /// * [`ClpDbClient::begin`]'s errors, as [`Error::Coordinator`].
    /// * [`clp_db::ClpDbTransaction::commit`]'s errors, as [`Error::Coordinator`].
    async fn select(
        &self,
        query: &SearchQuery,
        start_unix_millisecs: u64,
    ) -> Result<Vec<SelectedArchive>, Error> {
        let mut transaction = self.clp_db.begin().await.map_err(crate::Error::from)?;
        let archives = ArchiveSelector::new(&mut transaction, &self.archive_selection_options)
            .select(
                query,
                i64::try_from(start_unix_millisecs).unwrap_or(i64::MAX),
            )
            .await?;
        transaction.commit().await.map_err(crate::Error::from)?;
        Ok(archives)
    }
}

/// The types that a column can be aggregated as.
const AGGREGATE_COLUMN_TYPES: [AggregateColumnType; 3] = [
    AggregateColumnType::Bigint,
    AggregateColumnType::Double,
    AggregateColumnType::Timestamp,
];

/// The types in the CLP database of the values that a column of strings has.
pub(super) const STRING_COLUMN_TYPES: &[ColumnType] = &[
    ColumnType::ClpString,
    ColumnType::VarString,
    ColumnType::StructurizedText,
    ColumnType::UnstructurizedText,
];

/// The other types that a column can have, with the names that error messages give them.
const OTHER_COLUMN_TYPES: [(&str, &[ColumnType]); 5] = [
    ("string", STRING_COLUMN_TYPES),
    ("boolean", &[ColumnType::Boolean]),
    (
        "array",
        &[ColumnType::UnstructuredArray, ColumnType::StructurizedArray],
    ),
    ("null", &[ColumnType::NullValue]),
    ("deprecated timestamp", &[ColumnType::DeprecatedDateString]),
];

/// Reads the final values of a Spider job's aggregators.
#[async_trait]
trait AggregatorValueReader {
    /// # Parameters
    ///
    /// * `spider_job_id` - The succeeded job whose aggregators to read.
    ///
    /// # Returns
    ///
    /// The ID and the final value of each aggregator that the job defines, in ascending order of
    /// the IDs, on success.
    ///
    /// # Errors
    ///
    /// Implementations document their errors.
    async fn read_aggregator_values(
        &self,
        spider_job_id: SpiderJobId,
    ) -> Result<Vec<(AggregatorId, AggregatorValue)>, crate::Error>;
}

#[async_trait]
impl AggregatorValueReader for SpiderClient {
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`SpiderClient::get_job_aggregator_values`]'s errors.
    async fn read_aggregator_values(
        &self,
        spider_job_id: SpiderJobId,
    ) -> Result<Vec<(AggregatorId, AggregatorValue)>, crate::Error> {
        Ok(repeat_failed_read(|| self.get_job_aggregator_values(spider_job_id)).await?)
    }
}

/// Options for the Spider jobs of aggregations.
struct JobOptions {
    /// How long to wait until a cancelled job has ended.
    cancellation_timeout: Duration,

    poll_interval: Duration,
    max_num_retry: u32,
}

/// What an aggregation has reached.
#[derive(Debug, Default)]
struct Progress {
    spider_job_id: Option<SpiderJobId>,
    num_archives: Option<usize>,
    times: StepTimes,
}

/// When to give up on an aggregation.
///
/// # Type Parameters
///
/// * `'token` - The lifetime of the borrowed token.
struct StopCondition<'token> {
    interruption: &'token CancellationToken,
    timeout: Option<Timeout>,
}

impl<'token> StopCondition<'token> {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// A condition that holds once `interruption` is cancelled, or `timeout_secs` from now.
    fn new(interruption: &'token CancellationToken, timeout_secs: Option<NonZeroU64>) -> Self {
        Self {
            interruption,
            timeout: timeout_secs.and_then(|timeout_secs| -> Option<Timeout> {
                Some(Timeout {
                    timeout_secs,
                    deadline: tokio::time::Instant::now()
                        .checked_add(Duration::from_secs(timeout_secs.get()))?,
                })
            }),
        }
    }

    /// Waits until the condition holds.
    ///
    /// # Returns
    ///
    /// [`Error::Interrupted`] or [`Error::TimedOut`].
    async fn wait(&self) -> Error {
        let timed_out = async {
            match self.timeout {
                Some(Timeout {
                    timeout_secs,
                    deadline,
                }) => {
                    tokio::time::sleep_until(deadline).await;
                    Error::TimedOut { timeout_secs }
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = self.interruption.cancelled() => Error::Interrupted,
            error = timed_out => error,
        }
    }

    /// Runs a step of an aggregation, and drops it once the condition holds.
    ///
    /// # Type Parameters
    ///
    /// * `OutputType` - The type of the step's output.
    /// * `ErrorType` - The type of the step's error.
    /// * `StepType` - The type of the step.
    ///
    /// # Returns
    ///
    /// The step's output on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from values
    ///
    /// * The error that [`Self::wait`] returns, if the condition holds before the step ends.
    /// * `step`'s errors.
    async fn guard<
        OutputType,
        ErrorType: Into<Error>,
        StepType: Future<Output = Result<OutputType, ErrorType>>,
    >(
        &self,
        step: StepType,
    ) -> Result<OutputType, Error> {
        // yscope-linter: allow(errors-doc-opaque): `wait`'s error or `step`'s result.
        tokio::select! {
            biased;
            stop_reason = self.wait() => Err(stop_reason),
            result = step => result.map_err(Into::into),
        }
    }
}

/// A running timeout.
struct Timeout {
    timeout_secs: NonZeroU64,
    deadline: tokio::time::Instant,
}

/// The names of a dataset's columns that have one type.
struct TypedColumns {
    column_type: AggregateColumnType,
    names: HashSet<String>,
}

/// # Returns
///
/// The types in the CLP database of the values that a column of `column_type` has.
pub(super) const fn stored_types(column_type: AggregateColumnType) -> &'static [ColumnType] {
    match column_type {
        AggregateColumnType::Bigint => &[ColumnType::Integer, ColumnType::DeltaInteger],
        AggregateColumnType::Double => &[
            ColumnType::Float,
            ColumnType::FormattedFloat,
            ColumnType::DictionaryFloat,
        ],
        AggregateColumnType::Timestamp => &[ColumnType::Timestamp],
    }
}

/// Runs the Spider job of a query and records in `progress` what it reaches.
///
/// # Type Parameters
///
/// * `SpiderType` - The type of the connection to Spider.
///
/// # Returns
///
/// The final value of each aggregate, in the order of the query, on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`AggregationQuery::build_graph`]'s errors.
/// * [`run_graph`]'s errors.
/// * [`StopCondition::guard`]'s errors, which include those of
///   [`AggregatorValueReader::read_aggregator_values`].
/// * [`AggregationPlan::final_values`]'s errors.
///
/// [`AggregationPlan::final_values`]:
///     clp_rust_utils::task_io::query::aggregation::AggregationPlan::final_values
async fn run_job<SpiderType: SpiderJobSubmitter + AggregatorValueReader>(
    spider: &SpiderType,
    resource_group_id: ResourceGroupId,
    options: &JobOptions,
    query: &AggregationQuery,
    archives: &[SelectedArchive],
    stop: &StopCondition<'_>,
    progress: &mut Progress,
) -> Result<Vec<AggregateValue>, Error> {
    let step_start = RawInstant::now();
    let (plan, graph, input) = query.build_graph(archives, options.max_num_retry)?;
    let spider_job_id = run_graph(
        spider,
        resource_group_id,
        options,
        step_start,
        (&graph, &input),
        stop,
        progress,
    )
    .await?;

    let step_start = RawInstant::now();
    let values = stop
        .guard(spider.read_aggregator_values(spider_job_id))
        .await?;
    let values = plan.final_values(&values)?;
    progress.times.read = Some(step_start.elapsed());
    Ok(values)
}

/// Submits a task graph whose building began at `submit_start`, waits until its job has succeeded,
/// and records in `progress` what it reaches.
///
/// # Type Parameters
///
/// * `SpiderType` - The type of the connection to Spider.
///
/// # Returns
///
/// The ID of the job on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`Error::JobFailed`] if the job failed.
/// * [`Error::JobCancelled`] if the job was cancelled although `stop` doesn't hold.
///
/// ## Forwarded from calls
///
/// * [`StopCondition::guard`]'s errors, which include those of [`SpiderJobSubmitter::submit_job`].
/// * [`run_to_completion`]'s errors.
async fn run_graph<SpiderType: SpiderJobSubmitter>(
    spider: &SpiderType,
    resource_group_id: ResourceGroupId,
    options: &JobOptions,
    submit_start: RawInstant,
    (graph, input): (&TaskGraph, &TaskGraphInput),
    stop: &StopCondition<'_>,
    progress: &mut Progress,
) -> Result<SpiderJobId, Error> {
    let spider_job_id = stop
        .guard(spider.submit_job(resource_group_id, graph, input))
        .await?;
    progress.times.submit = Some(submit_start.elapsed());
    progress.spider_job_id = Some(spider_job_id);
    tracing::info!(
        spider_job_id = % spider_job_id,
        num_tasks = graph.get_num_tasks(),
        "Submitted the aggregation to Spider."
    );

    let step_start = RawInstant::now();
    let outcome = run_to_completion(spider, spider_job_id, options, stop).await?;
    progress.times.run = Some(step_start.elapsed());
    match outcome {
        JobOutcome::Succeeded => {}
        JobOutcome::Failed { error_message } => return Err(Error::JobFailed { error_message }),
        JobOutcome::Cancelled => return Err(Error::JobCancelled),
    }
    Ok(spider_job_id)
}

/// Starts a Spider job and waits until it has ended. Cancels it once `stop` holds, or if its state
/// can't be followed any more.
///
/// # Type Parameters
///
/// * `SpiderType` - The type of the connection to Spider.
///
/// # Returns
///
/// The job's outcome on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`Error::JobAbandoned`] if the job couldn't be cancelled, or didn't end in time after that.
///   Its reason is the error that would be returned otherwise.
///
/// ## Forwarded from values
///
/// * The error that [`StopCondition::wait`] returns, after the job was cancelled and has ended.
/// * The error of [`SpiderJobSubmitter::run_job_to_completion`], after the job was cancelled.
async fn run_to_completion<SpiderType: SpiderJobSubmitter>(
    spider: &SpiderType,
    spider_job_id: SpiderJobId,
    options: &JobOptions,
    stop: &StopCondition<'_>,
) -> Result<JobOutcome, Error> {
    const MAX_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(100);

    let (reason, can_follow_state) = tokio::select! {
        stop_reason = stop.wait() => (stop_reason, true),
        outcome = spider.run_job_to_completion(spider_job_id, options.poll_interval) => {
            match outcome {
                Ok(outcome) => return Ok(outcome),
                Err(error) => (Error::from(error), false),
            }
        }
    };
    tracing::info!(
        spider_job_id = % spider_job_id,
        reason = % reason,
        "Cancelling the aggregation."
    );

    let cancellation = async {
        spider.cancel_job(spider_job_id).await?;
        if can_follow_state {
            spider
                .run_job_to_completion(
                    spider_job_id,
                    options.poll_interval.min(MAX_CANCELLATION_POLL_INTERVAL),
                )
                .await?;
        }
        Ok::<_, crate::Error>(())
    };
    let failure = match tokio::time::timeout(options.cancellation_timeout, cancellation).await {
        Ok(Ok(())) => {
            tracing::info!(
                spider_job_id = % spider_job_id,
                "Cancelled the aggregation."
            );
            // yscope-linter: allow(errors-doc-opaque): `StopCondition::wait`'s or the run's error.
            return Err(reason);
        }
        Ok(Err(error)) => error.to_string(),
        Err(elapsed) => elapsed.to_string(),
    };
    tracing::warn!(
        spider_job_id = % spider_job_id,
        error = % failure,
        "Failed to cancel the aggregation. Its job may still run."
    );
    Err(Error::JobAbandoned {
        spider_job_id,
        reason: Box::new(reason),
    })
}

/// Gives each aggregate's column the type that it has in the dataset.
///
/// # Type Parameters
///
/// * `ClpDbType` - The type of the CLP database handle.
///
/// # Returns
///
/// The aggregates, in the order of `specs`, on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`Error::UnknownDataset`] if the dataset doesn't exist.
/// * [`Error::NoColumnType`] if a column has no type that its function can aggregate, or not the
///   requested one.
///
/// ## Forwarded from calls
///
/// * [`ColumnAggregateSpec::resolve`]'s errors.
/// * [`column_type_names`]'s errors.
/// * [`DatasetLookup::get_dataset_by_name`]'s errors, as [`Error::Coordinator`].
/// * [`MetadataStatistics::get_column_names_by_types`]'s errors, as [`Error::Coordinator`].
async fn resolve_aggregates<ClpDbType: DatasetLookup + MetadataStatistics + Send>(
    clp_db: &mut ClpDbType,
    dataset: &DatasetName,
    specs: &[AggregateSpec],
) -> Result<Vec<Aggregate>, Error> {
    let Some(stored_dataset) = clp_db
        .get_dataset_by_name(dataset)
        .await
        .map_err(crate::Error::from)?
    else {
        return Err(Error::UnknownDataset {
            dataset: dataset.clone(),
        });
    };

    let mut columns = Vec::new();
    for column_type in AGGREGATE_COLUMN_TYPES {
        let is_needed = specs.iter().any(|spec| match spec {
            AggregateSpec::CountAll => false,
            AggregateSpec::Column(spec) => spec.allows(column_type),
        });
        if is_needed {
            columns.push(TypedColumns {
                column_type,
                names: clp_db
                    .get_column_names_by_types(stored_dataset.id, stored_types(column_type))
                    .await
                    .map_err(crate::Error::from)?
                    .into_iter()
                    .collect(),
            });
        }
    }

    let mut aggregates = Vec::with_capacity(specs.len());
    for spec in specs {
        aggregates.push(match spec {
            AggregateSpec::CountAll => Aggregate::CountAll,
            AggregateSpec::Column(spec) => {
                let Some(aggregate) = spec.resolve(&columns)? else {
                    return Err(Error::NoColumnType {
                        function: spec.function,
                        path: spec.path.clone(),
                        requested_type: spec.column_type,
                        actual_types: column_type_names(
                            clp_db,
                            stored_dataset.id,
                            &spec.metadata_name,
                        )
                        .await?,
                    });
                };
                aggregate
            }
        });
    }
    Ok(aggregates)
}

/// # Type Parameters
///
/// * `ClpDbType` - The type of the CLP database handle.
///
/// # Returns
///
/// The names of all types that the column has in the dataset, for an error message, on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`MetadataStatistics::get_column_names_by_types`]'s errors, as [`Error::Coordinator`].
pub(super) async fn column_type_names<ClpDbType: MetadataStatistics + Send>(
    clp_db: &mut ClpDbType,
    dataset_id: DatasetId,
    metadata_name: &str,
) -> Result<Vec<&'static str>, Error> {
    let types = [
        ("bigint", stored_types(AggregateColumnType::Bigint)),
        ("double", stored_types(AggregateColumnType::Double)),
        ("timestamp", stored_types(AggregateColumnType::Timestamp)),
    ];
    let mut names = Vec::new();
    for (type_name, stored_types) in types.into_iter().chain(OTHER_COLUMN_TYPES) {
        if clp_db
            .get_column_names_by_types(dataset_id, stored_types)
            .await
            .map_err(crate::Error::from)?
            .iter()
            .any(|name| metadata_name == name)
        {
            names.push(type_name);
        }
    }
    Ok(names)
}

/// Converts a column's path from KQL's escaping to the one of the column metadata in the CLP
/// database, which `clp_s::indexer::IndexManager::escape_key_name` defines.
///
/// # Returns
///
/// The column's name in the CLP database on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`ParseAggregateSpecError::InvalidPath`] if:
///   * the path starts with the prefix of a namespace;
///   * a key is empty;
///   * a key has an unescaped wildcard; or
///   * KQL doesn't know an escape sequence.
pub(super) fn column_metadata_name(path: &str) -> Result<String, ParseAggregateSpecError> {
    let invalid_path = |reason| ParseAggregateSpecError::InvalidPath {
        path: path.to_owned(),
        reason,
    };

    if path.starts_with(['$', '@', '!', '#']) {
        return Err(invalid_path(
            "it starts with the prefix of a namespace, which a `\\` escapes",
        ));
    }
    let mut name = String::with_capacity(path.len());
    let mut is_key_empty = true;
    let mut characters = path.chars();
    while let Some(character) = characters.next() {
        let character = match character {
            '.' => {
                if is_key_empty {
                    return Err(invalid_path("it has an empty key"));
                }
                name.push('.');
                is_key_empty = true;
                continue;
            }
            '*' => return Err(invalid_path("it has a wildcard")),
            '\\' => unescape_kql_character(&mut characters)
                .ok_or_else(|| invalid_path("it has an unknown escape sequence"))?,
            character => character,
        };
        push_metadata_character(&mut name, character);
        is_key_empty = false;
    }
    if is_key_empty {
        return Err(invalid_path("it has an empty key"));
    }
    Ok(name)
}

/// Reads the rest of an escape sequence in a KQL key.
///
/// # Returns
///
/// The character that the sequence stands for, or [`None`] if KQL doesn't know the sequence.
fn unescape_kql_character(characters: &mut std::str::Chars<'_>) -> Option<char> {
    const NUM_HEX_DIGITS: usize = 4;

    match characters.next()? {
        'b' => Some('\u{8}'),
        'f' => Some('\u{c}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'u' => {
            let digits: String = characters.by_ref().take(NUM_HEX_DIGITS).collect();
            if NUM_HEX_DIGITS != digits.len() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            char::from_u32(u32::from_str_radix(&digits, 16).ok()?)
        }
        character @ ('.' | '\\' | '"' | '{' | '}' | '(' | ')' | '<' | '>' | '*' | '?' | '@'
        | '$' | '!' | '#') => Some(character),
        _ => None,
    }
}

/// Appends a character of a key to a column's name in the CLP database.
///
/// # Panics
///
/// Panics if writing to a string fails (should be unreachable).
fn push_metadata_character(name: &mut String, character: char) {
    match character {
        '"' | '\\' | '.' => name.extend(['\\', character]),
        '\n' => name.push_str("\\n"),
        '\t' => name.push_str("\\t"),
        '\r' => name.push_str("\\r"),
        '\u{8}' => name.push_str("\\b"),
        '\u{c}' => name.push_str("\\f"),
        ' '..='~' => name.push(character),
        character => {
            let mut buffer = [0; 4];
            for byte in character.encode_utf8(&mut buffer).bytes() {
                write!(name, "\\u00{byte:02x}").expect("a string accepts any text");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::mem::discriminant;
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use clp_db::ColumnType;
    use clp_db::Dataset;
    use clp_db::SpaceSavings;
    use clp_rust_utils::archive::ArchiveTimestampRange;
    use clp_rust_utils::archive::ArchiveUuid;
    use clp_rust_utils::clp_config::AwsAuthentication;
    use clp_rust_utils::clp_config::S3Config;
    use clp_rust_utils::clp_config::package::config::ArchiveOutput;
    use clp_rust_utils::clp_config::package::config::ArchiveOutputStorage;
    use clp_rust_utils::clp_config::package::config::Config;
    use clp_rust_utils::clp_config::package::credentials;
    use clp_rust_utils::dataset::DatasetConfig;
    use clp_rust_utils::dataset::DatasetId;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::SelectedArchive;
    use clp_rust_utils::task_io::query::aggregation::Aggregate;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
    use clp_rust_utils::task_io::query::aggregation::AggregateValue;
    use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
    use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
    use clp_rust_utils::task_io::query::aggregation::RowFilter;
    use clp_rust_utils::task_io::query::grouping::MapMerge;
    use clp_rust_utils::task_io::query::grouping::OrderBy;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::AggregatorId;
    use spider_core::task::AggregatorValue;
    use spider_core::task::TaskGraph;
    use spider_core::task::TimeoutPolicy;
    use spider_core::types::id::JobId;
    use spider_core::types::id::ResourceGroupId;
    use spider_core::types::io::TaskGraphInput;
    use tokio_util::sync::CancellationToken;

    use super::AggregateSpec;
    use super::AggregationRequest;
    use super::AggregationRunner;
    use super::AggregatorValueReader;
    use super::Error;
    use super::JobOptions;
    use super::ParseAggregateSpecError;
    use super::Progress;
    use super::StopCondition;
    use super::resolve_aggregates;
    use super::run_job;
    use crate::job_handle::grouping::GroupRequest;
    use crate::job_handle::grouping::RawGroups;
    use crate::spider_job_submitter::JobOutcome;
    use crate::spider_job_submitter::SpiderJobSubmitter;

    /// How long a job takes to end after it's cancelled.
    const CANCELLATION_DELAY: Duration = Duration::from_millis(10);

    const DATASET_ID: DatasetId = DatasetId::new(3);
    const POLL_INTERVAL: Duration = Duration::from_millis(1);
    const SPIDER_JOB_ID: JobId = JobId::from(11);

    type OutcomeFunction = fn() -> JobOutcome;

    /// A CLP database handle for one dataset, `default`, with the given columns.
    struct MockClpDb {
        columns: Vec<(ColumnType, &'static str)>,
        num_column_lookups: usize,
    }

    impl MockClpDb {
        /// Factory function.
        ///
        /// # Returns
        ///
        /// A handle for a dataset with columns of each type that `clp-s` stores.
        fn new() -> Self {
            Self {
                columns: vec![
                    (ColumnType::Integer, "a.integer"),
                    (ColumnType::DeltaInteger, "a.delta"),
                    (ColumnType::Float, "a.float"),
                    (ColumnType::FormattedFloat, "a.formatted"),
                    (ColumnType::DictionaryFloat, "a.dictionary"),
                    (ColumnType::Timestamp, "t.$date"),
                    (ColumnType::Integer, "mixed"),
                    (ColumnType::Float, "mixed"),
                    (ColumnType::VarString, "mixed"),
                    (ColumnType::Integer, "integer_or_time"),
                    (ColumnType::Timestamp, "integer_or_time"),
                    (ColumnType::ClpString, "text"),
                    (ColumnType::NullValue, "text"),
                    (ColumnType::Integer, r"with\.dot:and colon"),
                ],
                num_column_lookups: 0,
            }
        }

        /// Resolves the types of the given aggregates of the dataset `default`.
        ///
        /// # Returns
        ///
        /// The aggregates as strings on success.
        ///
        /// # Errors
        ///
        /// ## Forwarded from calls
        ///
        /// * [`resolve_aggregates`]'s errors.
        ///
        /// # Panics
        ///
        /// Panics if a specification is invalid.
        async fn resolve(&mut self, specs: &[&str]) -> Result<Vec<String>, Error> {
            let specs: Vec<AggregateSpec> = specs
                .iter()
                .map(|spec| spec.parse().expect("the specification is valid"))
                .collect();
            let aggregates = resolve_aggregates(self, &DatasetName::default(), &specs).await?;
            Ok(aggregates.iter().map(ToString::to_string).collect())
        }
    }

    #[async_trait]
    impl clp_db::DatasetLookup for MockClpDb {
        async fn get_datasets(&mut self) -> Result<Vec<Dataset>, clp_db::Error> {
            unimplemented!()
        }

        async fn get_dataset_by_name(
            &mut self,
            name: &DatasetName,
        ) -> Result<Option<Dataset>, clp_db::Error> {
            Ok(name.is_default().then(|| Dataset {
                id: DATASET_ID,
                name: name.clone(),
                config: DatasetConfig {
                    archive_storage_path: String::new(),
                    retention_period_minutes: None,
                },
            }))
        }

        async fn get_dataset_ids_by_names(
            &mut self,
            _names: &[DatasetName],
        ) -> Result<HashMap<DatasetName, DatasetId>, clp_db::Error> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl clp_db::MetadataStatistics for MockClpDb {
        async fn get_timestamp_bounds(
            &mut self,
            _dataset_ids: &[DatasetId],
        ) -> Result<Option<ArchiveTimestampRange>, clp_db::Error> {
            unimplemented!()
        }

        async fn get_space_savings(&mut self) -> Result<SpaceSavings, clp_db::Error> {
            unimplemented!()
        }

        async fn get_column_names_by_types(
            &mut self,
            dataset_id: DatasetId,
            types: &[ColumnType],
        ) -> Result<Vec<String>, clp_db::Error> {
            assert_eq!(dataset_id, DATASET_ID);
            self.num_column_lookups += 1;
            Ok(self
                .columns
                .iter()
                .filter(|(column_type, _)| {
                    types
                        .iter()
                        .any(|selected| discriminant(selected) == discriminant(column_type))
                })
                .map(|(_, name)| (*name).to_owned())
                .collect())
        }
    }

    /// A connection to Spider with canned responses that records its calls.
    #[derive(Clone)]
    struct MockSpider {
        /// The outcome of the job, or [`None`] if it runs until it's cancelled.
        outcome: Option<OutcomeFunction>,

        /// The calls that never return.
        hanging_calls: &'static [&'static str],

        /// The calls that return an error.
        failing_calls: &'static [&'static str],

        poll_interval: Duration,
        values: Vec<AggregatorValue>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        is_cancelled: CancellationToken,
    }

    impl MockSpider {
        /// Factory function.
        ///
        /// # Returns
        ///
        /// A connection to a cluster where each job has the given outcome and values.
        fn new(outcome: Option<OutcomeFunction>, values: &[AggregatorValue]) -> Self {
            Self {
                outcome,
                hanging_calls: &[],
                failing_calls: &[],
                poll_interval: POLL_INTERVAL,
                values: values.to_vec(),
                calls: Arc::default(),
                is_cancelled: CancellationToken::new(),
            }
        }

        /// Records a call.
        ///
        /// # Errors
        ///
        /// ## Returned directly
        ///
        /// * [`crate::Error::InvalidEndpoint`] if the call is one of [`Self::failing_calls`].
        async fn record(&self, call: &'static str) -> Result<(), crate::Error> {
            self.calls.lock().expect("no call panicked").push(call);
            if self.hanging_calls.contains(&call) {
                std::future::pending::<()>().await;
            }
            if self.failing_calls.contains(&call) {
                return Err(crate::Error::InvalidEndpoint(format!("`{call}` failed")));
            }
            Ok(())
        }

        /// # Returns
        ///
        /// The calls so far.
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().expect("no call panicked").clone()
        }

        /// Runs a job for `count(*)` and the sum of an integer column over one archive.
        ///
        /// # Returns
        ///
        /// A tuple containing:
        ///
        /// * The values of the aggregates, or the error.
        /// * What the job reached.
        ///
        /// # Panics
        ///
        /// Panics if the aggregation doesn't end.
        async fn run(
            &self,
            interruption: &CancellationToken,
            timeout_secs: Option<NonZeroU64>,
        ) -> (Result<Vec<AggregateValue>, Error>, Progress) {
            let query = AggregationQuery::new(
                SearchQuery {
                    datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                        .expect("there is a dataset"),
                    query_string: NonEmptyString::from_static_str("*"),
                    time_range: TimeRange::default(),
                    ignore_case: false,
                },
                vec![
                    Aggregate::CountAll,
                    Aggregate::Sum(AggregateColumn {
                        path: NonEmptyString::from_static_str("a"),
                        column_type: AggregateColumnType::Bigint,
                    }),
                ],
            )
            .expect("the number of aggregates is valid");
            let archives = [SelectedArchive {
                dataset: DatasetName::default(),
                uuid: ArchiveUuid::from_bytes([1; 16]),
                end_timestamp_millisecs: 0,
                timeout_policy: TimeoutPolicy::default(),
            }];
            let mut progress = Progress::default();
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                run_job(
                    self,
                    ResourceGroupId::from(7),
                    &JobOptions {
                        cancellation_timeout: Duration::from_millis(500),
                        poll_interval: self.poll_interval,
                        max_num_retry: 0,
                    },
                    &query,
                    &archives,
                    &StopCondition::new(interruption, timeout_secs),
                    &mut progress,
                ),
            )
            .await
            .expect("the aggregation ends");
            (result, progress)
        }
    }

    #[async_trait]
    impl SpiderJobSubmitter for MockSpider {
        async fn submit_job(
            &self,
            _resource_group_id: ResourceGroupId,
            graph: &TaskGraph,
            _input: &TaskGraphInput,
        ) -> Result<JobId, crate::Error> {
            assert_eq!(graph.get_num_tasks(), 1);
            self.record("submit").await?;
            Ok(SPIDER_JOB_ID)
        }

        async fn run_job_to_completion(
            &self,
            spider_job_id: JobId,
            poll_interval: Duration,
        ) -> Result<JobOutcome, crate::Error> {
            assert_eq!(spider_job_id, SPIDER_JOB_ID);
            assert!(poll_interval <= self.poll_interval);
            self.record("run").await?;
            if let Some(outcome) = self.outcome {
                return Ok(outcome());
            }
            while !self.is_cancelled.is_cancelled() {
                tokio::time::sleep(poll_interval).await;
            }
            self.record("ended").await?;
            Ok(JobOutcome::Cancelled)
        }

        async fn cancel_job(&self, spider_job_id: JobId) -> Result<(), crate::Error> {
            assert_eq!(spider_job_id, SPIDER_JOB_ID);
            self.record("cancel").await?;
            let is_cancelled = self.is_cancelled.clone();
            tokio::spawn(async move {
                tokio::time::sleep(CANCELLATION_DELAY).await;
                is_cancelled.cancel();
            });
            Ok(())
        }
    }

    #[async_trait]
    impl AggregatorValueReader for MockSpider {
        async fn read_aggregator_values(
            &self,
            spider_job_id: JobId,
        ) -> Result<Vec<(AggregatorId, AggregatorValue)>, crate::Error> {
            assert_eq!(spider_job_id, SPIDER_JOB_ID);
            self.record("read").await?;
            Ok((0..)
                .map(AggregatorId::new)
                .zip(self.values.iter().copied())
                .collect())
        }
    }

    #[test]
    fn column_paths_are_converted_to_the_names_in_the_database() {
        for (path, expected) in [
            ("t.$date", "t.$date"),
            (r"a\.b.c", r"a\.b.c"),
            ("a:b.c d", "a:b.c d"),
            (r"\$a.\*\?", "$a.*?"),
            (r#"a\"b\\c"d"#, r#"a\"b\\c\"d"#),
            (r"\t\u0041\u000a", r"\tA\n"),
            ("\u{e9}", r"\u00c3\u00a9"),
            (r"\u00e9", r"\u00c3\u00a9"),
        ] {
            let Ok(AggregateSpec::Column(spec)) = format!("sum({path})").parse() else {
                panic!("`{path}` is a valid column");
            };
            assert_eq!(spec.metadata_name, expected, "path: {path}");
            assert_eq!(spec.path.as_str(), path);
            assert_eq!(spec.column_type, None);
        }
    }

    #[test]
    fn only_the_name_of_a_type_ends_a_column_path() {
        for (argument, path, column_type) in [
            ("a:bigint", "a", Some(AggregateColumnType::Bigint)),
            ("a:double", "a", Some(AggregateColumnType::Double)),
            (
                "t.$date:timestamp",
                "t.$date",
                Some(AggregateColumnType::Timestamp),
            ),
            ("a:b", "a:b", None),
            (
                "a:bigint:double",
                "a:bigint",
                Some(AggregateColumnType::Double),
            ),
        ] {
            let Ok(AggregateSpec::Column(spec)) = format!("max({argument})").parse() else {
                panic!("`{argument}` is a valid column");
            };
            assert_eq!(spec.path.as_str(), path);
            assert_eq!(spec.column_type, column_type);
        }
    }

    #[test]
    fn malformed_aggregates_are_rejected() {
        assert_eq!("count(*)".parse(), Ok(AggregateSpec::CountAll));
        for spec in ["", "count", "count(*", "avg(a)", "(a)", "COUNT(*) "] {
            assert_eq!(
                spec.parse::<AggregateSpec>(),
                Err(ParseAggregateSpecError::InvalidFormat {
                    spec: spec.to_owned()
                })
            );
        }
        for spec in [
            "sum(*)",
            "sum()",
            "sum(:bigint)",
            "sum(a.)",
            "sum(.a)",
            "sum(a..b)",
            "sum(a.*)",
            "sum($a)",
            "sum(@a)",
            r"sum(a\)",
            r"sum(a\:b)",
            r"sum(\u12)",
            r"sum(\ud800)",
            r"sum(\u+123)",
        ] {
            let result = spec.parse::<AggregateSpec>();
            assert!(
                matches!(result, Err(ParseAggregateSpecError::InvalidPath { .. })),
                "{spec}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn columns_get_the_only_type_that_the_function_can_aggregate() -> anyhow::Result<()> {
        assert_eq!(
            MockClpDb::new()
                .resolve(&[
                    "count(*)",
                    "sum(a.integer)",
                    "min(a.delta)",
                    "max(a.float)",
                    "sum(a.formatted)",
                    "count(a.dictionary)",
                    "max(t.$date)",
                    "sum(integer_or_time)",
                    "sum(mixed:double)",
                    r"sum(with\.dot:and colon)",
                ])
                .await?,
            [
                "count(*)",
                "sum(a.integer:bigint)",
                "min(a.delta:bigint)",
                "max(a.float:double)",
                "sum(a.formatted:double)",
                "count(a.dictionary:double)",
                "max(t.$date:timestamp)",
                "sum(integer_or_time:bigint)",
                "sum(mixed:double)",
                r"sum(with\.dot:and colon:bigint)",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn columns_without_exactly_one_usable_type_are_errors() {
        for (spec, expected) in [
            (
                "sum(mixed)",
                "`mixed` has several types that `sum` can aggregate: bigint, double. Append one \
                 of them, as in `mixed:bigint`",
            ),
            (
                "max(integer_or_time)",
                "`integer_or_time` has several types that `max` can aggregate: bigint, timestamp. \
                 Append one of them, as in `integer_or_time:bigint`",
            ),
            (
                "sum(a.intger)",
                "`a.intger` has no type that `sum` can aggregate. Its types in the dataset: none, \
                 the column doesn't exist",
            ),
            (
                "count(text)",
                "`text` has no type that `count` can aggregate. Its types in the dataset: string, \
                 null",
            ),
            (
                "min(a.integer:double)",
                "`a.integer` has no type that `min` can aggregate as double. Its types in the \
                 dataset: bigint",
            ),
            (
                "sum(t.$date:timestamp)",
                "`t.$date` has no type that `sum` can aggregate as timestamp. Its types in the \
                 dataset: timestamp",
            ),
        ] {
            let error = MockClpDb::new()
                .resolve(&["count(*)", spec])
                .await
                .expect_err("the column has no usable type");
            assert_eq!(error.to_string(), expected);
        }
    }

    /// Parses a grouping of the dataset `default`, and resolves it.
    ///
    /// # Returns
    ///
    /// The grouping's parts and limit on success.
    async fn resolve_groups(
        group_by: &[&str],
        aggregates: &[&str],
        order_by: Option<&str>,
    ) -> anyhow::Result<(Vec<String>, Vec<String>, Option<OrderBy>)> {
        let to_strings =
            |values: &[&str]| -> Vec<String> { values.iter().map(ToString::to_string).collect() };
        let (group_by, aggregates) = (to_strings(group_by), to_strings(aggregates));
        let raw = RawGroups {
            group_by: &group_by,
            aggregates: &aggregates,
            order_by,
        };
        let query = GroupRequest {
            dataset: DatasetName::default(),
            groups: raw.parse()?,
            limit: None,
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
            engine: AggregationEngine::DataFusion,
            merge: MapMerge::default(),
            timeout_secs: None,
        }
        .resolve(&mut MockClpDb::new())
        .await?;
        assert!(raw.is_grouping());
        Ok((
            query.group_by().iter().map(ToString::to_string).collect(),
            query.aggregates().iter().map(ToString::to_string).collect(),
            query.order_by(),
        ))
    }

    #[tokio::test]
    async fn groups_have_strings_as_keys_and_integers_as_values() -> anyhow::Result<()> {
        let (group_by, aggregates, order_by) = resolve_groups(
            &["text", "mixed"],
            &[
                "count(*)",
                "sum(a.integer)",
                "count(mixed:bigint)",
                "count(distinct mixed)",
                r"sum(with\.dot:and colon)",
            ],
            Some("count(distinct mixed) desc"),
        )
        .await?;
        assert_eq!(group_by, ["text", "mixed"]);
        assert_eq!(
            aggregates,
            [
                "count(*)",
                "sum(a.integer)",
                "count(mixed)",
                "count(distinct mixed)",
                r"sum(with\.dot:and colon)",
            ]
        );
        assert_eq!(
            order_by,
            Some(OrderBy {
                aggregate: 3,
                descending: true,
            })
        );
        assert!(
            !RawGroups {
                group_by: &[],
                aggregates: &["count(*)".to_owned()],
                order_by: None,
            }
            .is_grouping()
        );
        Ok(())
    }

    #[tokio::test]
    async fn groups_that_cannot_be_computed_are_errors() {
        for (group_by, aggregate, order_by, expected) in [
            (
                "a.integer",
                "count(*)",
                None,
                "`a.integer` has no strings to group by. Its types in the dataset: bigint",
            ),
            (
                "text",
                "count(distinct other)",
                None,
                "`other` has no strings to group by. Its types in the dataset: none, the column \
                 doesn't exist",
            ),
            (
                "text",
                "sum(a.float)",
                None,
                "`a.float` has no type that `sum` can aggregate as bigint. Its types in the \
                 dataset: double",
            ),
            ("text", "max(a.integer)", None, "`max(a.integer)` isn't"),
            (
                "text",
                "sum(mixed:double)",
                None,
                "`sum(mixed:double)` isn't",
            ),
            ("a.*", "count(*)", None, "`a.*` isn't a valid column"),
            ("", "count(*)", None, "`` isn't a valid column"),
            ("text", "count(*)", Some("count(*)"), "`count(*)` isn't one"),
            (
                "text",
                "count(*)",
                Some("sum(x) desc"),
                "`sum(x) desc` isn't one",
            ),
            (
                "text",
                "count(*)",
                Some("count(*) down"),
                "`count(*) down` isn't one",
            ),
        ] {
            let error = resolve_groups(&[group_by], &[aggregate], order_by)
                .await
                .expect_err("the grouping is invalid")
                .to_string();
            assert!(error.starts_with(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn only_needed_types_are_looked_up() -> anyhow::Result<()> {
        for (specs, expected_num_lookups) in [
            (["count(*)", "count(*)"], 0),
            (["count(*)", "max(a.integer:bigint)"], 1),
            (["count(*)", "sum(a.integer)"], 2),
            (["min(a.integer)", "max(a.integer)"], 3),
        ] {
            let mut clp_db = MockClpDb::new();
            clp_db.resolve(&specs).await?;
            assert_eq!(clp_db.num_column_lookups, expected_num_lookups, "{specs:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_dataset_is_an_error() {
        let dataset = "other".parse().expect("the name is valid");
        let error = resolve_aggregates(&mut MockClpDb::new(), &dataset, &[AggregateSpec::CountAll])
            .await
            .expect_err("the dataset doesn't exist");
        assert_eq!(error.to_string(), "the dataset `other` doesn't exist");
    }

    #[test]
    fn query_has_everything_that_the_request_restricts() -> anyhow::Result<()> {
        let dataset: DatasetName = "other".parse()?;
        let request = AggregationRequest {
            dataset: dataset.clone(),
            aggregates: vec![AggregateSpec::CountAll],
            query_string: NonEmptyString::from_static_str("a: b"),
            time_range: TimeRange::new(Some(-5), Some(6))?,
            ignore_case: true,
            engine: AggregationEngine::Velox,
            row_filter: RowFilter::ClpS,
            timeout_secs: None,
        };
        let query = request.to_query(vec![Aggregate::CountAll])?;
        assert_eq!(
            query.query(),
            &SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![dataset])?,
                query_string: NonEmptyString::from_static_str("a: b"),
                time_range: TimeRange::new(Some(-5), Some(6))?,
                ignore_case: true,
            }
        );
        assert_eq!(query.aggregates(), &[Aggregate::CountAll]);
        assert_eq!(query.row_filter(), RowFilter::ClpS);
        assert_eq!(query.engine(), AggregationEngine::Velox);

        let request = AggregationRequest {
            engine: AggregationEngine::DataFusion,
            ..request
        };
        let error = request
            .to_query(vec![Aggregate::CountAll])
            .expect_err("only Velox works with this row filter");
        assert_eq!(
            error.to_string(),
            "the engine `datafusion` can't filter the rows with `clp-s`"
        );
        let request = AggregationRequest {
            row_filter: RowFilter::Velox,
            ..request
        };
        let query = request.to_query(vec![Aggregate::CountAll])?;
        assert_eq!(query.engine(), AggregationEngine::DataFusion);
        Ok(())
    }

    #[tokio::test]
    async fn archives_on_s3_are_refused() {
        let config = Config {
            archive_output: ArchiveOutput {
                storage: ArchiveOutputStorage::S3 {
                    staging_directory: "var/data/staged-archives".to_owned(),
                    s3_config: S3Config {
                        bucket: NonEmptyString::from_static_str("bucket"),
                        region_code: None,
                        key_prefix: NonEmptyString::from_static_str("archives/"),
                        endpoint_url: None,
                        aws_authentication: AwsAuthentication::Default,
                    },
                },
                ..ArchiveOutput::default()
            },
            query_coordinator: None,
            ..Config::default()
        };
        let database_credentials = credentials::Database {
            password: String::new().into(),
            user: String::new(),
        };
        let result =
            AggregationRunner::connect(&config, &database_credentials, POLL_INTERVAL).await;
        assert!(matches!(result, Err(Error::UnsupportedStorage)));
    }

    #[tokio::test]
    async fn succeeded_job_returns_the_values_of_its_aggregators() {
        let spider = MockSpider::new(
            Some(|| JobOutcome::Succeeded),
            &[AggregatorValue::Int64(4), AggregatorValue::Null],
        );
        let (result, progress) = spider.run(&CancellationToken::new(), None).await;
        assert_eq!(
            result.expect("the job succeeded"),
            [AggregateValue::Int64(4), AggregateValue::Null]
        );
        assert_eq!(spider.calls(), ["submit", "run", "read"]);
        assert_eq!(progress.spider_job_id, Some(SPIDER_JOB_ID));
        assert!(progress.times.submit.is_some());
        assert!(progress.times.run.is_some());
        assert!(progress.times.read.is_some());
    }

    #[tokio::test]
    async fn job_without_a_result_never_returns_values() {
        let values = [AggregatorValue::Int64(4), AggregatorValue::Int64(5)];
        let outcomes: [(OutcomeFunction, &str); 2] = [
            (
                || JobOutcome::Failed {
                    error_message: "archive x is damaged".to_owned(),
                },
                "the Spider job failed: archive x is damaged",
            ),
            (
                || JobOutcome::Cancelled,
                "the Spider job was cancelled by someone else",
            ),
        ];
        for (outcome, expected) in outcomes {
            let spider = MockSpider::new(Some(outcome), &values);
            let (result, progress) = spider.run(&CancellationToken::new(), None).await;
            let error = result.expect_err("the job has no result");
            assert_eq!(error.to_string(), expected);
            assert_eq!(spider.calls(), ["submit", "run"]);
            assert_eq!(progress.spider_job_id, Some(SPIDER_JOB_ID));
            assert_eq!(progress.times.read, None);
        }

        for values in [
            [AggregatorValue::Int64(4), AggregatorValue::Overflow],
            [AggregatorValue::Null, AggregatorValue::Int64(5)],
        ] {
            let spider = MockSpider::new(Some(|| JobOutcome::Succeeded), &values);
            let (result, _) = spider.run(&CancellationToken::new(), None).await;
            let error = result.expect_err("the values are invalid");
            assert!(matches!(error, Error::Aggregation(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn stopped_aggregation_cancels_its_job_and_waits_for_its_end() {
        let spider = MockSpider::new(None, &[]);
        let (result, _) = spider
            .run(&CancellationToken::new(), Some(NonZeroU64::MIN))
            .await;
        let error = result.expect_err("the job was cancelled");
        assert!(matches!(error, Error::TimedOut { .. }), "{error:?}");
        assert_eq!(spider.calls(), ["submit", "run", "cancel", "run", "ended"]);

        let spider = MockSpider::new(None, &[]);
        let interruption = CancellationToken::new();
        let interrupt = async {
            while !spider.calls().contains(&"run") {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            interruption.cancel();
        };
        let ((result, _), ()) = tokio::join!(spider.run(&interruption, None), interrupt);
        let error = result.expect_err("the job was cancelled");
        assert!(matches!(error, Error::Interrupted), "{error:?}");
        assert_eq!(spider.calls(), ["submit", "run", "cancel", "run", "ended"]);
    }

    #[tokio::test]
    async fn end_of_a_cancelled_job_is_noticed_despite_a_long_poll_interval() {
        let spider = MockSpider {
            poll_interval: Duration::from_secs(3600),
            ..MockSpider::new(None, &[])
        };
        let (result, _) = spider
            .run(&CancellationToken::new(), Some(NonZeroU64::MIN))
            .await;
        let error = result.expect_err("the job was cancelled");
        assert!(matches!(error, Error::TimedOut { .. }), "{error:?}");
        assert_eq!(spider.calls(), ["submit", "run", "cancel", "run", "ended"]);
    }

    #[tokio::test]
    async fn stopped_aggregation_does_not_wait_for_a_step_without_a_running_job() {
        let interruption = CancellationToken::new();
        interruption.cancel();
        let spider = MockSpider::new(Some(|| JobOutcome::Succeeded), &[]);
        let (result, progress) = spider.run(&interruption, None).await;
        let error = result.expect_err("the aggregation was interrupted");
        assert!(matches!(error, Error::Interrupted), "{error:?}");
        assert_eq!(spider.calls(), <[&str; 0]>::default());
        assert_eq!(progress.spider_job_id, None);

        for (hanging_calls, expected_calls) in [
            (&["submit"], &["submit"][..]),
            (&["read"], &["submit", "run", "read"][..]),
        ] {
            let spider = MockSpider {
                hanging_calls,
                ..MockSpider::new(Some(|| JobOutcome::Succeeded), &[])
            };
            let (result, _) = spider
                .run(&CancellationToken::new(), Some(NonZeroU64::MIN))
                .await;
            let error = result.expect_err("the aggregation timed out");
            assert!(matches!(error, Error::TimedOut { .. }), "{error:?}");
            assert_eq!(spider.calls(), expected_calls);
        }
    }

    #[tokio::test]
    async fn job_that_cannot_be_cancelled_is_abandoned_with_the_reason_to_stop() {
        for (hanging_calls, failing_calls) in [
            (&["ended"][..], &[][..]),
            (&["cancel"], &[]),
            (&[], &["cancel"]),
            (&[], &["ended"]),
        ] {
            let spider = MockSpider {
                hanging_calls,
                failing_calls,
                ..MockSpider::new(None, &[])
            };
            let (result, _) = spider
                .run(&CancellationToken::new(), Some(NonZeroU64::MIN))
                .await;
            assert_eq!(
                result.expect_err("the aggregation timed out").to_string(),
                "the aggregation didn't finish within 1 seconds; the Spider job 11 may still run, \
                 since its end wasn't confirmed"
            );
        }
    }

    #[tokio::test]
    async fn job_whose_state_is_unknown_is_cancelled() {
        for (failing_calls, expected_error) in [
            (&["run"][..], "invalid Spider endpoint: `run` failed"),
            (
                &["run", "cancel"],
                "invalid Spider endpoint: `run` failed; the Spider job 11 may still run, since \
                 its end wasn't confirmed",
            ),
        ] {
            let spider = MockSpider {
                failing_calls,
                ..MockSpider::new(None, &[])
            };
            let (result, _) = spider.run(&CancellationToken::new(), None).await;
            assert_eq!(
                result.expect_err("the state is unknown").to_string(),
                expected_error
            );
            assert_eq!(spider.calls(), ["submit", "run", "cancel"]);
        }
    }
}
