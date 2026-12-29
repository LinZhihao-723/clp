//! Requests for aggregations with groups.

use std::num::NonZeroU64;

use clp_db::DatasetLookup;
use clp_db::MetadataStatistics;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::dataset::NonEmptyDatasetNames;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::job_config::TimeRange;
use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::grouping::GroupAggregate;
use clp_rust_utils::task_io::query::grouping::GroupQuery;
use clp_rust_utils::task_io::query::grouping::MapMerge;
use clp_rust_utils::task_io::query::grouping::OrderBy;
use non_empty_string::NonEmptyString;

use super::aggregation::AggregateSpec;
use super::aggregation::Error;
use super::aggregation::ParseAggregateSpecError;
use super::aggregation::STRING_COLUMN_TYPES;
use super::aggregation::column_metadata_name;
use super::aggregation::column_type_names;
use super::aggregation::stored_types;

/// An error parsing the parts of a [`GroupRequest`].
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum ParseGroupRequestError {
    #[error(transparent)]
    Aggregate(#[from] ParseAggregateSpecError),

    #[error(
        "`{spec}` isn't `count(*)`, `count(distinct ...)`, or `count` or `sum` of integers, which \
         groups can have"
    )]
    UnsupportedAggregate { spec: String },

    #[error(
        "`{order_by}` isn't one of the aggregates, written in the same way, with ` asc` or ` desc`"
    )]
    InvalidOrder { order_by: String },
}

/// The parts of a [`GroupRequest`] as a user writes them.
#[derive(Clone, Copy, Debug)]
pub struct RawGroups<'request> {
    pub group_by: &'request [String],
    pub aggregates: &'request [String],
    pub order_by: Option<&'request str>,
}

impl RawGroups<'_> {
    /// # Returns
    ///
    /// Whether the request needs groups, since it has keys or counts distinct values.
    #[must_use]
    pub fn is_grouping(&self) -> bool {
        !self.group_by.is_empty()
            || self
                .aggregates
                .iter()
                .any(|aggregate| distinct_path(aggregate).is_some())
    }

    /// # Returns
    ///
    /// The keys, the aggregates and the order on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ParseGroupRequestError::UnsupportedAggregate`] if groups can't have an aggregate.
    /// * [`ParseGroupRequestError::InvalidOrder`] if the order isn't by one of the aggregates.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`parse_path`]'s errors.
    /// * [`AggregateSpec::from_str`]'s errors.
    ///
    /// [`AggregateSpec::from_str`]: std::str::FromStr::from_str
    pub fn parse(&self) -> Result<Groups, ParseGroupRequestError> {
        let group_by = self
            .group_by
            .iter()
            .map(|path| parse_path(path))
            .collect::<Result<_, _>>()?;
        let aggregates = self
            .aggregates
            .iter()
            .map(|spec| {
                if let Some(path) = distinct_path(spec) {
                    return Ok(GroupAggregate::CountDistinct(parse_path(path)?));
                }
                let AggregateSpec::Column(column) = spec.parse()? else {
                    return Ok(GroupAggregate::CountAll);
                };
                let has_integers = column
                    .column_type()
                    .is_none_or(|column_type| AggregateColumnType::Bigint == column_type);
                match column.function() {
                    AggregateFunction::Count if has_integers => {
                        Ok(GroupAggregate::Count(column.path().clone()))
                    }
                    AggregateFunction::Sum if has_integers => {
                        Ok(GroupAggregate::Sum(column.path().clone()))
                    }
                    _ => Err(ParseGroupRequestError::UnsupportedAggregate { spec: spec.clone() }),
                }
            })
            .collect::<Result<_, _>>()?;
        let order_by = self
            .order_by
            .map(|order_by| {
                let (aggregate, direction) = order_by.rsplit_once(' ')?;
                let descending = match direction {
                    "asc" => false,
                    "desc" => true,
                    _ => return None,
                };
                let aggregate = self
                    .aggregates
                    .iter()
                    .position(|known| aggregate == known)?;
                Some(OrderBy {
                    aggregate,
                    descending,
                })
            })
            .map(|order| {
                order.ok_or_else(|| ParseGroupRequestError::InvalidOrder {
                    order_by: self.order_by.unwrap_or_default().to_owned(),
                })
            })
            .transpose()?;
        Ok(Groups {
            group_by,
            aggregates,
            order_by,
        })
    }
}

/// The groups of a request and what to compute for each of them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Groups {
    /// Paths of strings, escaped as in KQL.
    pub group_by: Vec<NonEmptyString>,

    pub aggregates: Vec<GroupAggregate>,
    pub order_by: Option<OrderBy>,
}

/// An aggregation with groups to run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupRequest {
    pub dataset: DatasetName,
    pub groups: Groups,
    pub limit: Option<NonZeroU64>,

    /// The KQL query that selects the events.
    pub query_string: NonEmptyString,

    pub time_range: TimeRange,
    pub ignore_case: bool,
    pub engine: AggregationEngine,
    pub merge: MapMerge,

    /// How long the aggregation may take before its job is cancelled.
    pub timeout_secs: Option<NonZeroU64>,
}

impl GroupRequest {
    /// Checks that the dataset has the columns with the types that the request needs, and builds
    /// the query that the Spider tasks get.
    ///
    /// # Type Parameters
    ///
    /// * `ClpDbType` - The type of the CLP database handle.
    ///
    /// # Returns
    ///
    /// The query on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::UnknownDataset`] if the dataset doesn't exist.
    /// * [`Error::NoStrings`] if a key or a column with distinct values has no strings.
    /// * [`Error::NoColumnType`] if another column has no integers.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`GroupQuery::new`]'s errors.
    /// * [`column_metadata_name`]'s errors.
    /// * [`column_type_names`]'s errors.
    /// * [`DatasetLookup::get_dataset_by_name`]'s errors, as [`Error::Coordinator`].
    /// * [`MetadataStatistics::get_column_names_by_types`]'s errors, as [`Error::Coordinator`].
    ///
    /// # Panics
    ///
    /// Panics if a query with one dataset has no datasets (should be unreachable).
    pub async fn resolve<ClpDbType: DatasetLookup + MetadataStatistics + Send>(
        &self,
        clp_db: &mut ClpDbType,
    ) -> Result<GroupQuery, Error> {
        let Some(stored_dataset) = clp_db
            .get_dataset_by_name(&self.dataset)
            .await
            .map_err(crate::Error::from)?
        else {
            return Err(Error::UnknownDataset {
                dataset: self.dataset.clone(),
            });
        };

        let mut strings: Vec<_> = self.groups.group_by.iter().collect();
        let mut integers = Vec::new();
        for aggregate in &self.groups.aggregates {
            match aggregate {
                GroupAggregate::CountAll => {}
                GroupAggregate::CountDistinct(path) => strings.push(path),
                GroupAggregate::Count(path) => integers.push((AggregateFunction::Count, path)),
                GroupAggregate::Sum(path) => integers.push((AggregateFunction::Sum, path)),
            }
        }
        let columns = strings.into_iter().map(|path| (None, path)).chain(
            integers
                .into_iter()
                .map(|(function, path)| (Some(function), path)),
        );
        let mut string_names = None;
        let mut integer_names = None;
        for (function, path) in columns {
            let (names, types) = if function.is_none() {
                (&mut string_names, STRING_COLUMN_TYPES)
            } else {
                (
                    &mut integer_names,
                    stored_types(AggregateColumnType::Bigint),
                )
            };
            if names.is_none() {
                *names = Some(
                    clp_db
                        .get_column_names_by_types(stored_dataset.id, types)
                        .await
                        .map_err(crate::Error::from)?,
                );
            }
            let name = column_metadata_name(path.as_str())?;
            if names.iter().flatten().any(|known| name == *known) {
                continue;
            }
            let actual_types = column_type_names(clp_db, stored_dataset.id, &name).await?;
            return Err(match function {
                None => Error::NoStrings {
                    path: path.clone(),
                    actual_types,
                },
                Some(function) => Error::NoColumnType {
                    function,
                    path: path.clone(),
                    requested_type: Some(AggregateColumnType::Bigint),
                    actual_types,
                },
            });
        }

        Ok(GroupQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![self.dataset.clone()])
                    .expect("one dataset isn't empty"),
                query_string: self.query_string.clone(),
                time_range: self.time_range,
                ignore_case: self.ignore_case,
            },
            self.groups.group_by.clone(),
            self.groups.aggregates.clone(),
            self.groups.order_by,
            self.limit,
            self.engine,
        )?)
    }
}

/// # Returns
///
/// The path whose distinct values `aggregate` counts, or [`None`] if it's another aggregate.
fn distinct_path(aggregate: &str) -> Option<&str> {
    aggregate.strip_prefix("count(distinct ")?.strip_suffix(')')
}

/// # Returns
///
/// The path on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`column_metadata_name`]'s errors.
fn parse_path(path: &str) -> Result<NonEmptyString, ParseGroupRequestError> {
    column_metadata_name(path)?;
    NonEmptyString::new(path.to_owned()).map_err(|_| {
        ParseAggregateSpecError::InvalidPath {
            path: String::new(),
            reason: "it has an empty key",
        }
        .into()
    })
}
