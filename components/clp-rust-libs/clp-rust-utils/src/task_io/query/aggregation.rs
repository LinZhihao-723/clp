//! Protocol types, the Spider task graph and the final values of aggregations over archives.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Display;
use std::fmt::Formatter;

use non_empty_string::NonEmptyString;
use serde::Deserialize;
use serde::Serialize;
use spider_core::task::AggregatorDescriptor;
use spider_core::task::AggregatorId;
use spider_core::task::AggregatorOperation;
use spider_core::task::AggregatorUpdateValue;
use spider_core::task::AggregatorValue;
use spider_core::task::AggregatorValueType;
use spider_core::task::DataTypeDescriptor;
use spider_core::task::TaskDescriptor;
use spider_core::task::TaskGraph;
use spider_core::task::TdlContext;
use spider_core::task::ValueTypeDescriptor;
use spider_core::types::io::TaskGraphInput;
use spider_core::types::io::TaskGraphInputBuilder;
use strum::EnumString;

use crate::job_config::SearchQuery;
use crate::task_io::query::SelectedArchive;

/// The maximum number of aggregates in an [`AggregationQuery`].
pub const MAX_NUM_AGGREGATES: usize = 8;

/// An error building an aggregation or its task graph, or interpreting its values.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("an aggregation needs 1 to {MAX_NUM_AGGREGATES} aggregates, got {num_aggregates}")]
    InvalidNumAggregates { num_aggregates: usize },

    #[error("the engine `{engine}` can't filter the rows with `{row_filter}`")]
    IncompatibleRowFilter {
        engine: AggregationEngine,
        row_filter: RowFilter,
    },

    #[error("the plan has no aggregator for `{aggregate}`")]
    MissingAggregator { aggregate: Aggregate },

    #[error("cannot build an aggregation graph without archives")]
    NoArchives,

    #[error("`{aggregate}` has no value, although every archive has a count")]
    NullCount { aggregate: Aggregate },

    #[error("`{aggregate}` is outside the range of a 64-bit integer")]
    Overflow { aggregate: Aggregate },

    #[error("cannot sum up the timestamps of `{path}`")]
    TimestampSum { path: NonEmptyString },

    #[error("expected the values of the aggregators {expected:?}, got {actual:?}")]
    UnexpectedAggregators {
        expected: Vec<AggregatorId>,
        actual: Vec<AggregatorId>,
    },

    #[error("`{aggregate}` has a value of the wrong type: {value:?}")]
    UnexpectedValueType {
        aggregate: Aggregate,
        value: AggregateValue,
    },

    #[error(transparent)]
    TaskGraph(#[from] spider_core::task::Error),

    #[error(transparent)]
    TaskGraphInput(#[from] spider_core::types::io::TaskGraphInputError),
}

/// Aggregates over the events that match a search query.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "UncheckedAggregationQuery")]
pub struct AggregationQuery {
    query: SearchQuery,
    aggregates: Vec<Aggregate>,
    row_filter: RowFilter,
    engine: AggregationEngine,
}

impl AggregationQuery {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// An aggregation of the events that match `query` on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::InvalidNumAggregates`] if there are no aggregates, or more than
    ///   [`MAX_NUM_AGGREGATES`].
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Aggregate::check_column_type`]'s errors.
    pub fn new(query: SearchQuery, aggregates: Vec<Aggregate>) -> Result<Self, Error> {
        if !(1..=MAX_NUM_AGGREGATES).contains(&aggregates.len()) {
            return Err(Error::InvalidNumAggregates {
                num_aggregates: aggregates.len(),
            });
        }
        aggregates
            .iter()
            .try_for_each(Aggregate::check_column_type)?;
        Ok(Self {
            query,
            aggregates,
            row_filter: RowFilter::default(),
            engine: AggregationEngine::default(),
        })
    }

    /// # Returns
    ///
    /// The query with another engine and row filter on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::IncompatibleRowFilter`] if only Velox can use the row filter, but `engine` isn't
    ///   Velox.
    pub fn with_engine(
        mut self,
        engine: AggregationEngine,
        row_filter: RowFilter,
    ) -> Result<Self, Error> {
        if AggregationEngine::Velox != engine && RowFilter::ClpS == row_filter {
            return Err(Error::IncompatibleRowFilter { engine, row_filter });
        }
        self.engine = engine;
        self.row_filter = row_filter;
        Ok(self)
    }

    #[must_use]
    pub const fn query(&self) -> &SearchQuery {
        &self.query
    }

    #[must_use]
    pub const fn aggregates(&self) -> &[Aggregate] {
        self.aggregates.as_slice()
    }

    #[must_use]
    pub const fn row_filter(&self) -> RowFilter {
        self.row_filter
    }

    #[must_use]
    pub const fn engine(&self) -> AggregationEngine {
        self.engine
    }

    /// Builds a job with one task per archive and one aggregator per distinct aggregate.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The plan, which every task gets as an input.
    /// * The task graph.
    /// * The task graph's positional input.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::NoArchives`] if `archives` is empty.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`TaskGraph::new`]'s errors.
    /// * [`TaskGraph::insert_aggregator`]'s errors.
    /// * [`insert_archive_tasks`]'s errors.
    pub fn build_graph(
        &self,
        archives: &[SelectedArchive],
        max_num_retry: u32,
    ) -> Result<(AggregationPlan, TaskGraph, TaskGraphInput), Error> {
        if archives.is_empty() {
            return Err(Error::NoArchives);
        }

        let mut graph = TaskGraph::new(None, None)?;
        let mut aggregator_ids = HashMap::with_capacity(self.aggregates.len());
        for aggregate in &self.aggregates {
            if !aggregator_ids.contains_key(aggregate) {
                let id = graph.insert_aggregator(AggregatorDescriptor {
                    operation: aggregate.function().aggregator_operation(),
                    value_type: aggregate.value_type(),
                })?;
                aggregator_ids.insert(aggregate.clone(), id);
            }
        }
        let plan = AggregationPlan {
            query: self.clone(),
            aggregator_ids,
        };

        let input = insert_archive_tasks(
            &mut graph,
            "query::clp_s_aggregate",
            "AggregationPlan",
            &plan,
            archives,
            max_num_retry,
        )?;
        Ok((plan, graph, input))
    }

    /// # Returns
    ///
    /// The value of each aggregate if no archive can have a matching event.
    #[must_use]
    pub fn values_without_archives(&self) -> Vec<AggregateValue> {
        self.aggregates
            .iter()
            .map(|aggregate| match aggregate.function() {
                AggregateFunction::Count => AggregateValue::Int64(0),
                AggregateFunction::Sum | AggregateFunction::Min | AggregateFunction::Max => {
                    AggregateValue::Null
                }
            })
            .collect()
    }
}

impl TryFrom<UncheckedAggregationQuery> for AggregationQuery {
    type Error = Error;

    fn try_from(value: UncheckedAggregationQuery) -> Result<Self, Self::Error> {
        Self::new(value.query, value.aggregates)?.with_engine(value.engine, value.row_filter)
    }
}

/// An [`AggregationQuery`] with the aggregators that combine the archives' values.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AggregationPlan {
    pub query: AggregationQuery,

    /// The aggregator of each of the query's aggregates. Equal aggregates share one.
    pub aggregator_ids: HashMap<Aggregate, AggregatorId>,
}

impl AggregationPlan {
    /// # Returns
    ///
    /// The aggregator of `aggregate` on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::MissingAggregator`] if the plan has no aggregator for `aggregate`.
    pub fn aggregator_id(&self, aggregate: &Aggregate) -> Result<AggregatorId, Error> {
        self.aggregator_ids
            .get(aggregate)
            .copied()
            .ok_or_else(|| Error::MissingAggregator {
                aggregate: aggregate.clone(),
            })
    }

    /// Interprets the final values of the aggregators of a job that
    /// [`AggregationQuery::build_graph`] built.
    ///
    /// # Returns
    ///
    /// The value of each aggregate, in the order of [`AggregationQuery::aggregates`], on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::UnexpectedAggregators`] if `values` aren't those of the plan's aggregators, in
    ///   ascending order of the IDs.
    /// * [`Error::Overflow`] if the sum of the archives' values is outside the range of [`i64`].
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::aggregator_id`]'s errors.
    /// * [`Aggregate::check_value`]'s errors.
    pub fn final_values(
        &self,
        values: &[(AggregatorId, AggregatorValue)],
    ) -> Result<Vec<AggregateValue>, Error> {
        let mut expected: Vec<_> = self.aggregator_ids.values().copied().collect();
        expected.sort_unstable();
        let actual: Vec<_> = values.iter().map(|(id, _)| *id).collect();
        if expected != actual {
            return Err(Error::UnexpectedAggregators { expected, actual });
        }
        let values: HashMap<_, _> = values.iter().copied().collect();
        self.query
            .aggregates()
            .iter()
            .map(|aggregate| {
                aggregate.check_value(match values[&self.aggregator_id(aggregate)?] {
                    AggregatorValue::Null => AggregateValue::Null,
                    AggregatorValue::Int64(value) => AggregateValue::Int64(value),
                    AggregatorValue::Float64(value) => AggregateValue::Float64(value),
                    AggregatorValue::Overflow => {
                        return Err(Error::Overflow {
                            aggregate: aggregate.clone(),
                        });
                    }
                })
            })
            .collect()
    }
}

/// What filters and aggregates the rows of each archive.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, EnumString, Eq, PartialEq, Serialize, strum::Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum AggregationEngine {
    #[default]
    Velox,

    DataFusion,

    /// A plain loop over the values. It only supports a few forms of queries.
    Loop,
}

/// What evaluates the query's conditions for each row.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, EnumString, Eq, PartialEq, Serialize, strum::Display,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum RowFilter {
    /// The engine. Only supports conditions on numbers, booleans and timestamps.
    #[default]
    Velox,

    /// `clp-s`, only if the engine is [`AggregationEngine::Velox`].
    ClpS,
}

/// An aggregate over the matching events, or over the values that a column has in them.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum Aggregate {
    /// The number of events.
    CountAll,

    /// The number of events in which the column has a value.
    Count(AggregateColumn),

    /// The column must not have the type [`AggregateColumnType::Timestamp`].
    Sum(AggregateColumn),

    Min(AggregateColumn),
    Max(AggregateColumn),
}

impl Aggregate {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The aggregate of `column` on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Self::check_column_type`]'s errors.
    pub fn of_column(function: AggregateFunction, column: AggregateColumn) -> Result<Self, Error> {
        let aggregate = match function {
            AggregateFunction::Count => Self::Count(column),
            AggregateFunction::Sum => Self::Sum(column),
            AggregateFunction::Min => Self::Min(column),
            AggregateFunction::Max => Self::Max(column),
        };
        aggregate.check_column_type()?;
        Ok(aggregate)
    }

    #[must_use]
    pub const fn function(&self) -> AggregateFunction {
        match self {
            Self::CountAll | Self::Count(_) => AggregateFunction::Count,
            Self::Sum(_) => AggregateFunction::Sum,
            Self::Min(_) => AggregateFunction::Min,
            Self::Max(_) => AggregateFunction::Max,
        }
    }

    /// # Returns
    ///
    /// The aggregated column, or [`None`] for [`Self::CountAll`].
    #[must_use]
    pub const fn column(&self) -> Option<&AggregateColumn> {
        match self {
            Self::CountAll => None,
            Self::Count(column) | Self::Sum(column) | Self::Min(column) | Self::Max(column) => {
                Some(column)
            }
        }
    }

    /// Checks a value of this aggregate, either of one archive or of all of them.
    ///
    /// # Returns
    ///
    /// `value` on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::NullCount`] if a count is [`AggregateValue::Null`].
    /// * [`Error::UnexpectedValueType`] if the value doesn't have the aggregate's type.
    pub fn check_value(&self, value: AggregateValue) -> Result<AggregateValue, Error> {
        match (self.value_type(), value) {
            (_, AggregateValue::Null) if AggregateFunction::Count == self.function() => {
                Err(Error::NullCount {
                    aggregate: self.clone(),
                })
            }
            (_, AggregateValue::Null)
            | (AggregatorValueType::Int64, AggregateValue::Int64(_))
            | (AggregatorValueType::Float64, AggregateValue::Float64(_)) => Ok(value),
            (AggregatorValueType::Int64, AggregateValue::Float64(_))
            | (AggregatorValueType::Float64, AggregateValue::Int64(_)) => {
                Err(Error::UnexpectedValueType {
                    aggregate: self.clone(),
                    value,
                })
            }
        }
    }

    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::TimestampSum`] if the function can't aggregate the column's type.
    fn check_column_type(&self) -> Result<(), Error> {
        match self.column() {
            Some(column) if !self.function().accepts(column.column_type) => {
                Err(Error::TimestampSum {
                    path: column.path.clone(),
                })
            }
            _ => Ok(()),
        }
    }

    /// # Returns
    ///
    /// The type of the aggregate's value.
    fn value_type(&self) -> AggregatorValueType {
        match self {
            Self::Sum(column) | Self::Min(column) | Self::Max(column)
                if AggregateColumnType::Double == column.column_type =>
            {
                AggregatorValueType::Float64
            }
            Self::CountAll | Self::Count(_) | Self::Sum(_) | Self::Min(_) | Self::Max(_) => {
                AggregatorValueType::Int64
            }
        }
    }
}

impl Display for Aggregate {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let function = self.function();
        match self.column() {
            None => write!(formatter, "{function}(*)"),
            Some(AggregateColumn { path, column_type }) => {
                write!(formatter, "{function}({path}:{column_type})")
            }
        }
    }
}

/// What an [`Aggregate`] computes.
#[derive(Clone, Copy, Debug, EnumString, Eq, PartialEq, Serialize, strum::Display)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum AggregateFunction {
    Count,
    Sum,
    Min,
    Max,
}

impl AggregateFunction {
    /// # Returns
    ///
    /// Whether the function can aggregate columns of `column_type`.
    #[must_use]
    pub const fn accepts(self, column_type: AggregateColumnType) -> bool {
        !matches!(
            (self, column_type),
            (Self::Sum, AggregateColumnType::Timestamp)
        )
    }

    /// # Returns
    ///
    /// The operation that combines the archives' values.
    const fn aggregator_operation(self) -> AggregatorOperation {
        match self {
            Self::Count | Self::Sum => AggregatorOperation::Sum,
            Self::Min => AggregatorOperation::Min,
            Self::Max => AggregatorOperation::Max,
        }
    }
}

/// A column, as one type of values at a path. Values of other types at the path are ignored.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateColumn {
    /// The keys on the way to the value, joined by `.` and escaped as in KQL.
    pub path: NonEmptyString,

    pub column_type: AggregateColumnType,
}

/// The type of the values that an [`AggregateColumn`] has.
#[derive(
    Clone, Copy, Debug, Deserialize, EnumString, Eq, Hash, PartialEq, Serialize, strum::Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum AggregateColumnType {
    /// Integers, but not floats without a fraction such as `5.0`.
    Bigint,

    /// Floats, but not integers.
    Double,

    /// Timestamps, aggregated in Unix epoch nanoseconds.
    Timestamp,
}

/// The value of an [`Aggregate`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AggregateValue {
    /// No matching event has a value in the aggregated column.
    Null,

    Int64(i64),
    Float64(f64),
}

impl From<AggregateValue> for AggregatorUpdateValue {
    fn from(value: AggregateValue) -> Self {
        match value {
            AggregateValue::Null => Self::Null,
            AggregateValue::Int64(value) => Self::Int64(value),
            AggregateValue::Float64(value) => Self::Float64(value),
        }
    }
}

/// The serialized form of an [`AggregationQuery`], before its number of aggregates is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedAggregationQuery {
    query: SearchQuery,
    aggregates: Vec<Aggregate>,

    #[serde(default)]
    row_filter: RowFilter,

    #[serde(default)]
    engine: AggregationEngine,
}

/// Inserts one task per archive, which gets the plan, the dataset and the archive's UUID.
///
/// # Type Parameters
///
/// * `PlanType` - The type of the plan.
///
/// # Returns
///
/// The task graph's positional input on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskGraphInputBuilder::create_shared_input_payload`]'s errors.
/// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
/// * [`TaskGraph::insert_task`]'s errors.
/// * [`TaskGraphInputBuilder::append_shared_task_input`]'s errors.
/// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
pub(super) fn insert_archive_tasks<PlanType: Serialize>(
    graph: &mut TaskGraph,
    task_func: &str,
    plan_type_name: &str,
    plan: &PlanType,
    archives: &[SelectedArchive],
    max_num_retry: u32,
) -> Result<TaskGraphInput, Error> {
    // Keep task names and positional input order in sync with the TDL package.
    let mut inputs = TaskGraphInputBuilder::new();
    let plan_input = inputs.create_shared_input_payload(plan)?;
    let mut dataset_inputs = HashMap::new();
    for archive in archives {
        graph.insert_task(TaskDescriptor {
            tdl_context: TdlContext {
                package: "clp".to_owned(),
                task_func: task_func.to_owned(),
            },
            execution_policy: Some(archive.execution_policy(max_num_retry)),
            inputs: vec![
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name(plan_type_name)?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("DatasetName")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("NonEmptyString")?),
            ],
            outputs: vec![],
            input_sources: None,
            wait_for: vec![],
        })?;
        let dataset_input = match dataset_inputs.entry(&archive.dataset) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                *entry.insert(inputs.create_shared_input_payload(&archive.dataset)?)
            }
        };
        inputs.append_shared_task_input(plan_input)?;
        inputs.append_shared_task_input(dataset_input)?;
        inputs.append_task_input(&archive.uuid)?;
    }
    Ok(inputs.build())
}

#[cfg(test)]
mod tests {
    use std::convert::identity;

    use non_empty_string::NonEmptyString;
    use spider_core::task::AggregatorId;
    use spider_core::task::AggregatorOperation;
    use spider_core::task::AggregatorUpdateValue;
    use spider_core::task::AggregatorUpdates;
    use spider_core::task::AggregatorValue;
    use spider_core::task::AggregatorValueType;
    use spider_core::task::TimeoutPolicy;
    use spider_core::types::io::TaskGraphInputEntry;

    use super::Aggregate;
    use super::AggregateColumn;
    use super::AggregateColumnType;
    use super::AggregateFunction;
    use super::AggregateValue;
    use super::AggregationEngine;
    use super::AggregationPlan;
    use super::AggregationQuery;
    use super::Error;
    use super::MAX_NUM_AGGREGATES;
    use super::RowFilter;
    use crate::archive::ArchiveUuid;
    use crate::dataset::DatasetName;
    use crate::dataset::NonEmptyDatasetNames;
    use crate::job_config::SearchQuery;
    use crate::job_config::TimeRange;
    use crate::task_io::query::SelectedArchive;
    use crate::types::non_empty_string::ExpectedNonEmpty;

    #[test]
    fn graph_has_a_task_per_archive_and_an_aggregator_per_distinct_aggregate() -> anyhow::Result<()>
    {
        const MAX_NUM_RETRY: u32 = 3;

        let all_aggregates = [
            Aggregate::CountAll,
            Aggregate::Count(column(AggregateColumnType::Double)),
            Aggregate::Sum(column(AggregateColumnType::Bigint)),
            Aggregate::Sum(column(AggregateColumnType::Double)),
            Aggregate::Min(column(AggregateColumnType::Timestamp)),
            Aggregate::Max(column(AggregateColumnType::Double)),
            Aggregate::Max(column(AggregateColumnType::Bigint)),
            Aggregate::Sum(column(AggregateColumnType::Bigint)),
        ];
        let expected_ids = [0, 1, 2, 3, 4, 5, 6, 2].map(AggregatorId::new);
        let expected_aggregators = [
            (AggregatorOperation::Sum, AggregatorValueType::Int64),
            (AggregatorOperation::Sum, AggregatorValueType::Int64),
            (AggregatorOperation::Sum, AggregatorValueType::Int64),
            (AggregatorOperation::Sum, AggregatorValueType::Float64),
            (AggregatorOperation::Min, AggregatorValueType::Int64),
            (AggregatorOperation::Max, AggregatorValueType::Float64),
            (AggregatorOperation::Max, AggregatorValueType::Int64),
        ];
        assert_eq!(all_aggregates.len(), MAX_NUM_AGGREGATES);

        let archives = [
            archive("default", 1),
            archive("other", 2),
            archive("default", 3),
        ];
        for num_aggregates in 1..=MAX_NUM_AGGREGATES {
            let query =
                AggregationQuery::new(search_query(), all_aggregates[..num_aggregates].to_vec())?;
            let (plan, graph, input) = query.build_graph(&archives, MAX_NUM_RETRY)?;

            assert_eq!(
                graph
                    .get_aggregators()
                    .iter()
                    .map(|aggregator| (aggregator.operation, aggregator.value_type))
                    .collect::<Vec<_>>(),
                expected_aggregators[..num_aggregates.min(expected_aggregators.len())]
            );
            assert_eq!(plan.query, query);
            assert_eq!(
                plan.aggregator_ids,
                all_aggregates[..num_aggregates]
                    .iter()
                    .cloned()
                    .zip(expected_ids)
                    .collect()
            );
            assert_eq!(graph.get_num_tasks(), archives.len());
            for (index, archive) in archives.iter().enumerate() {
                let task = graph.get_task(index).expect("the task exists");
                assert_eq!(task.get_tdl_context().task_func, "query::clp_s_aggregate");
                assert_eq!(task.get_aggregator_connections().get_inputs(), &[]);
                assert_eq!(task.get_aggregator_connections().get_outputs(), &[]);
                assert_eq!(task.get_output_dep_indices(), &[] as &[usize]);
                assert_eq!(
                    *task.get_execution_policy(),
                    archive.execution_policy(MAX_NUM_RETRY)
                );
            }

            let entries = input.get_positional_inputs();
            assert_eq!(entries.len(), 3 * archives.len());
            for shared_position in [0, 1] {
                assert!(matches!(
                    entries[shared_position],
                    TaskGraphInputEntry::SharedPayload(_)
                ));
                assert_eq!(entries[shared_position], entries[shared_position + 6]);
            }
            assert_ne!(entries[1], entries[4]);
            for (values, archive) in input
                .into_positional_inputs(identity)
                .chunks(3)
                .zip(&archives)
            {
                assert_eq!(rmp_serde::from_slice::<AggregationPlan>(&values[0])?, plan);
                assert_eq!(
                    rmp_serde::from_slice::<DatasetName>(&values[1])?,
                    archive.dataset
                );
                assert_eq!(
                    rmp_serde::from_slice::<ArchiveUuid>(&values[2])?,
                    archive.uuid
                );
            }
        }
        Ok(())
    }

    #[test]
    fn graph_without_archives_is_rejected() -> anyhow::Result<()> {
        let result = AggregationQuery::new(search_query(), vec![Aggregate::CountAll])?
            .build_graph(&[], 0)
            .expect_err("the job would have no task");
        assert!(matches!(result, Error::NoArchives), "{result:?}");
        Ok(())
    }

    #[test]
    fn aggregates_are_checked_on_every_way_to_a_query() -> anyhow::Result<()> {
        for (aggregates, expected_error) in [
            (vec![], "an aggregation needs 1 to 8 aggregates, got 0"),
            (
                vec![Aggregate::CountAll; MAX_NUM_AGGREGATES + 1],
                "an aggregation needs 1 to 8 aggregates, got 9",
            ),
            (
                vec![
                    Aggregate::CountAll,
                    Aggregate::Sum(column(AggregateColumnType::Timestamp)),
                ],
                "cannot sum up the timestamps of `a.b`",
            ),
        ] {
            let error = AggregationQuery::new(search_query(), aggregates.clone())
                .expect_err("the aggregates are invalid");
            assert_eq!(error.to_string(), expected_error);
            let error = rmp_serde::from_slice::<AggregationQuery>(&rmp_serde::to_vec_named(
                &AggregationQuery {
                    query: search_query(),
                    aggregates,
                    row_filter: RowFilter::default(),
                    engine: AggregationEngine::default(),
                },
            )?)
            .expect_err("the aggregates are invalid");
            assert_eq!(error.to_string(), expected_error);
        }
        Ok(())
    }

    #[test]
    fn row_filter_reaches_the_task_and_is_velox_by_default() -> anyhow::Result<()> {
        let query = AggregationQuery::new(search_query(), vec![Aggregate::CountAll])?;
        assert_eq!(query.row_filter(), RowFilter::Velox);
        for (row_filter, name) in [(RowFilter::Velox, "velox"), (RowFilter::ClpS, "clp-s")] {
            let query = query
                .clone()
                .with_engine(AggregationEngine::Velox, row_filter)?;
            assert_eq!(
                rmp_serde::from_slice::<AggregationQuery>(&rmp_serde::to_vec(&query)?)?,
                query
            );
            assert_eq!(serde_json::to_value(&query)?["row_filter"], name);
            assert_eq!(row_filter.to_string(), name);
            assert_eq!(name.parse::<RowFilter>()?, row_filter);
        }

        let mut value = serde_json::to_value(&query)?;
        value
            .as_object_mut()
            .expect("a query is an object")
            .remove("row_filter");
        assert_eq!(serde_json::from_value::<AggregationQuery>(value)?, query);
        Ok(())
    }

    #[test]
    fn engine_reaches_the_task_and_is_velox_by_default() -> anyhow::Result<()> {
        let query = AggregationQuery::new(search_query(), vec![Aggregate::CountAll])?;
        assert_eq!(query.engine(), AggregationEngine::Velox);
        for (engine, name) in [
            (AggregationEngine::Velox, "velox"),
            (AggregationEngine::DataFusion, "datafusion"),
            (AggregationEngine::Loop, "loop"),
        ] {
            let query = query.clone().with_engine(engine, RowFilter::Velox)?;
            assert_eq!(query.engine(), engine);
            assert_eq!(
                rmp_serde::from_slice::<AggregationQuery>(&rmp_serde::to_vec(&query)?)?,
                query
            );
            assert_eq!(serde_json::to_value(&query)?["engine"], name);
            assert_eq!(engine.to_string(), name);
            assert_eq!(name.parse::<AggregationEngine>()?, engine);

            let result = query.clone().with_engine(engine, RowFilter::ClpS);
            let mut value = serde_json::to_value(&query)?;
            value["row_filter"] = "clp-s".into();
            let deserialized = serde_json::from_value::<AggregationQuery>(value);
            if AggregationEngine::Velox == engine {
                assert_eq!(deserialized?, result?);
            } else {
                let message = format!("the engine `{engine}` can't filter the rows with `clp-s`");
                assert_eq!(
                    result.expect_err("only Velox can do it").to_string(),
                    message
                );
                assert_eq!(
                    deserialized.expect_err("only Velox can do it").to_string(),
                    message
                );
            }
        }

        let mut value = serde_json::to_value(&query)?;
        value
            .as_object_mut()
            .expect("a query is an object")
            .remove("engine");
        assert_eq!(serde_json::from_value::<AggregationQuery>(value)?, query);
        Ok(())
    }

    #[test]
    fn final_values_follow_the_order_of_the_aggregates() -> anyhow::Result<()> {
        let aggregates = vec![
            Aggregate::CountAll,
            Aggregate::Sum(column(AggregateColumnType::Bigint)),
            Aggregate::Max(column(AggregateColumnType::Double)),
            Aggregate::Min(column(AggregateColumnType::Timestamp)),
        ];
        let plan = plan(aggregates.clone())?;
        assert_eq!(
            plan.final_values(&with_ids(&[
                AggregatorValue::Int64(3),
                AggregatorValue::Int64(i64::MIN),
                AggregatorValue::Float64(0.5),
                AggregatorValue::Null,
            ]))?,
            [
                AggregateValue::Int64(3),
                AggregateValue::Int64(i64::MIN),
                AggregateValue::Float64(0.5),
                AggregateValue::Null,
            ]
        );
        assert_eq!(
            plan.query.values_without_archives(),
            [
                AggregateValue::Int64(0),
                AggregateValue::Null,
                AggregateValue::Null,
                AggregateValue::Null,
            ]
        );

        let plan = AggregationPlan {
            query: plan.query,
            aggregator_ids: aggregates
                .into_iter()
                .zip([9, 7, 5, 6].map(AggregatorId::new))
                .collect(),
        };
        assert_eq!(
            plan.final_values(&[
                (AggregatorId::new(5), AggregatorValue::Float64(0.5)),
                (AggregatorId::new(6), AggregatorValue::Null),
                (AggregatorId::new(7), AggregatorValue::Int64(i64::MIN)),
                (AggregatorId::new(9), AggregatorValue::Int64(3)),
            ])?,
            [
                AggregateValue::Int64(3),
                AggregateValue::Int64(i64::MIN),
                AggregateValue::Float64(0.5),
                AggregateValue::Null,
            ]
        );
        Ok(())
    }

    #[test]
    fn equal_aggregates_have_the_same_final_value() -> anyhow::Result<()> {
        let sum = Aggregate::Sum(column(AggregateColumnType::Bigint));
        let plan = plan(vec![sum.clone(), Aggregate::CountAll, sum])?;
        assert_eq!(
            plan.final_values(&with_ids(&[
                AggregatorValue::Int64(-7),
                AggregatorValue::Int64(3),
            ]))?,
            [
                AggregateValue::Int64(-7),
                AggregateValue::Int64(3),
                AggregateValue::Int64(-7),
            ]
        );
        Ok(())
    }

    #[test]
    fn final_values_of_other_aggregators_are_rejected() -> anyhow::Result<()> {
        let count = Aggregate::Count(column(AggregateColumnType::Double));
        let mut plan = plan(vec![Aggregate::CountAll, count.clone()])?;
        let one = AggregatorValue::Int64(1);
        for values in [
            vec![],
            with_ids(&[one]),
            with_ids(&[one; 3]),
            vec![(AggregatorId::new(1), one), (AggregatorId::new(0), one)],
            vec![(AggregatorId::new(0), one), (AggregatorId::new(2), one)],
        ] {
            let error = plan
                .final_values(&values)
                .expect_err("the aggregators don't match the aggregates");
            assert!(
                matches!(error, Error::UnexpectedAggregators { .. }),
                "{error:?}"
            );
        }

        plan.aggregator_ids
            .insert(count.clone(), AggregatorId::new(0));
        let error = plan
            .final_values(&with_ids(&[one]))
            .expect_err("different aggregates can't share an aggregator");
        assert!(
            matches!(error, Error::UnexpectedAggregators { .. }),
            "{error:?}"
        );

        plan.aggregator_ids.remove(&count);
        let error = plan
            .final_values(&with_ids(&[one]))
            .expect_err("an aggregate has no aggregator");
        assert_eq!(
            error.to_string(),
            "the plan has no aggregator for `count(a.b:double)`"
        );
        Ok(())
    }

    #[test]
    fn values_that_no_archive_can_have_are_errors_instead_of_numbers() {
        let final_value = |aggregate: &Aggregate, value| {
            plan(vec![aggregate.clone()])?.final_values(&with_ids(&[value]))
        };
        for count in [
            Aggregate::CountAll,
            Aggregate::Count(column(AggregateColumnType::Double)),
        ] {
            let error = final_value(&count, AggregatorValue::Null)
                .expect_err("every archive reports a count");
            assert!(matches!(error, Error::NullCount { .. }), "{error:?}");
        }

        let integer_sum = Aggregate::Sum(column(AggregateColumnType::Bigint));
        let error = final_value(&integer_sum, AggregatorValue::Overflow)
            .expect_err("an overflow has no value");
        assert_eq!(
            error.to_string(),
            "`sum(a.b:bigint)` is outside the range of a 64-bit integer"
        );

        for (aggregate, value) in [
            (Aggregate::CountAll, AggregatorValue::Float64(1.0)),
            (integer_sum, AggregatorValue::Float64(1.0)),
            (
                Aggregate::Sum(column(AggregateColumnType::Double)),
                AggregatorValue::Int64(1),
            ),
        ] {
            let error = final_value(&aggregate, value).expect_err("the type is wrong");
            assert!(
                matches!(error, Error::UnexpectedValueType { .. }),
                "{error:?}"
            );
        }
    }

    #[test]
    fn only_sums_reject_timestamps() {
        for function in [
            AggregateFunction::Count,
            AggregateFunction::Min,
            AggregateFunction::Max,
        ] {
            let aggregate = Aggregate::of_column(function, column(AggregateColumnType::Timestamp))
                .expect("timestamps can be counted and compared");
            assert_eq!(aggregate.function(), function);
        }
        assert!(matches!(
            Aggregate::of_column(
                AggregateFunction::Sum,
                column(AggregateColumnType::Timestamp)
            ),
            Err(Error::TimestampSum { .. })
        ));
    }

    #[test]
    fn values_reach_the_aggregators_unchanged() -> anyhow::Result<()> {
        let round_trip = |value: AggregateValue| -> anyhow::Result<AggregatorUpdateValue> {
            let mut updates = AggregatorUpdates::default();
            updates.set(AggregatorId::new(0), value.into());
            Ok(AggregatorUpdates::from_bytes(&updates.to_bytes())?.as_slice()[0].1)
        };
        for (value, expected) in [
            (AggregateValue::Null, AggregatorUpdateValue::Null),
            (
                AggregateValue::Int64(i64::MIN),
                AggregatorUpdateValue::Int64(i64::MIN),
            ),
            (AggregateValue::Int64(5), AggregatorUpdateValue::Int64(5)),
            (
                AggregateValue::Int64(i64::MAX),
                AggregatorUpdateValue::Int64(i64::MAX),
            ),
        ] {
            assert_eq!(round_trip(value)?, expected);
        }
        for value in [
            -0.0,
            5.0,
            5e-324,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let update = round_trip(AggregateValue::Float64(value))?;
            assert!(
                matches!(
                    update,
                    AggregatorUpdateValue::Float64(actual) if actual.to_bits() == value.to_bits()
                ),
                "{update:?}"
            );
        }
        Ok(())
    }

    /// # Returns
    ///
    /// The column `a.b` of the given type.
    fn column(column_type: AggregateColumnType) -> AggregateColumn {
        AggregateColumn {
            path: NonEmptyString::from_static_str("a.b"),
            column_type,
        }
    }

    /// # Returns
    ///
    /// The plan of a job that aggregates one archive on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`AggregationQuery::new`]'s errors.
    /// * [`AggregationQuery::build_graph`]'s errors.
    fn plan(aggregates: Vec<Aggregate>) -> Result<AggregationPlan, Error> {
        let (plan, ..) = AggregationQuery::new(search_query(), aggregates)?
            .build_graph(&[archive("default", 1)], 0)?;
        Ok(plan)
    }

    /// # Returns
    ///
    /// A query that matches every event of a dataset.
    fn search_query() -> SearchQuery {
        SearchQuery {
            datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                .expect("there is a dataset"),
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        }
    }

    /// # Returns
    ///
    /// An archive whose UUID and timeout policy depend on `number`.
    fn archive(dataset: &str, number: u8) -> SelectedArchive {
        SelectedArchive {
            dataset: dataset.parse().expect("the dataset name is valid"),
            uuid: ArchiveUuid::from_bytes([number; 16]),
            end_timestamp_millisecs: 0,
            timeout_policy: TimeoutPolicy {
                soft_timeout_ms: 1000 + u64::from(number),
                hard_timeout_ms: 10_000,
            },
        }
    }

    /// # Returns
    ///
    /// The values, paired with the IDs that a job's own aggregators have.
    fn with_ids(values: &[AggregatorValue]) -> Vec<(AggregatorId, AggregatorValue)> {
        (0..)
            .map(AggregatorId::new)
            .zip(values.iter().copied())
            .collect()
    }
}
