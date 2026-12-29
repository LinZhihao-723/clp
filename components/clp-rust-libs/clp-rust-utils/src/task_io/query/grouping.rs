//! Protocol types of aggregations with groups, and the maps that each archive contributes to them.

use std::fmt::Display;
use std::fmt::Formatter;
use std::num::NonZeroU64;

use non_empty_string::NonEmptyString;
use serde::Deserialize;
use serde::Serialize;
use spider_core::task::AggregatorId;

use crate::job_config::SearchQuery;
use crate::task_io::query::aggregation::AggregationEngine;
use crate::task_io::query::aggregation::MAX_NUM_AGGREGATES;

/// The maximum number of keys in a [`GroupQuery`].
pub const MAX_NUM_KEYS: usize = 8;

/// An error building a grouping.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("a grouping needs 1 to {MAX_NUM_AGGREGATES} aggregates, got {num_aggregates}")]
    InvalidNumAggregates { num_aggregates: usize },

    #[error("a grouping can have at most {MAX_NUM_KEYS} keys, got {num_keys}")]
    InvalidNumKeys { num_keys: usize },

    #[error("a grouping needs a key or a `count(distinct ...)`")]
    NotGrouped,

    #[error("the engine `{engine}` can't group rows")]
    UnsupportedEngine { engine: AggregationEngine },

    #[error("there is no aggregate {index} to order by")]
    UnknownOrder { index: usize },

    #[error("the plan has {actual} aggregators for {expected} maps")]
    InvalidNumAggregators { expected: usize, actual: usize },
}

/// Aggregates over the groups of the events that match a search query.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "UncheckedGroupQuery")]
pub struct GroupQuery {
    query: SearchQuery,
    group_by: Vec<NonEmptyString>,
    aggregates: Vec<GroupAggregate>,
    order_by: Option<OrderBy>,
    limit: Option<NonZeroU64>,
    engine: AggregationEngine,
}

impl GroupQuery {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The grouping of the events that match `query` by the strings at the paths `group_by` on
    /// success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`Error::InvalidNumAggregates`] if there are no aggregates, or more than
    ///   [`MAX_NUM_AGGREGATES`].
    /// * [`Error::InvalidNumKeys`] if there are more than [`MAX_NUM_KEYS`] keys.
    /// * [`Error::NotGrouped`] if there are neither keys nor distinct values.
    /// * [`Error::UnknownOrder`] if `order_by` refers to an aggregate that doesn't exist.
    /// * [`Error::UnsupportedEngine`] if `engine` is [`AggregationEngine::Velox`].
    pub fn new(
        query: SearchQuery,
        group_by: Vec<NonEmptyString>,
        aggregates: Vec<GroupAggregate>,
        order_by: Option<OrderBy>,
        limit: Option<NonZeroU64>,
        engine: AggregationEngine,
    ) -> Result<Self, Error> {
        if !(1..=MAX_NUM_AGGREGATES).contains(&aggregates.len()) {
            return Err(Error::InvalidNumAggregates {
                num_aggregates: aggregates.len(),
            });
        }
        if MAX_NUM_KEYS < group_by.len() {
            return Err(Error::InvalidNumKeys {
                num_keys: group_by.len(),
            });
        }
        let has_distinct = aggregates
            .iter()
            .any(|aggregate| matches!(aggregate, GroupAggregate::CountDistinct(_)));
        if group_by.is_empty() && !has_distinct {
            return Err(Error::NotGrouped);
        }
        if let Some(OrderBy {
            aggregate: index, ..
        }) = order_by
            && aggregates.len() <= index
        {
            return Err(Error::UnknownOrder { index });
        }
        if AggregationEngine::Velox == engine {
            return Err(Error::UnsupportedEngine { engine });
        }
        Ok(Self {
            query,
            group_by,
            aggregates,
            order_by,
            limit,
            engine,
        })
    }

    #[must_use]
    pub const fn query(&self) -> &SearchQuery {
        &self.query
    }

    #[must_use]
    pub const fn group_by(&self) -> &[NonEmptyString] {
        self.group_by.as_slice()
    }

    #[must_use]
    pub const fn aggregates(&self) -> &[GroupAggregate] {
        self.aggregates.as_slice()
    }

    #[must_use]
    pub const fn order_by(&self) -> Option<OrderBy> {
        self.order_by
    }

    #[must_use]
    pub const fn limit(&self) -> Option<NonZeroU64> {
        self.limit
    }

    #[must_use]
    pub const fn engine(&self) -> AggregationEngine {
        self.engine
    }

    /// # Returns
    ///
    /// The maps that each archive contributes, each of them once, and those that each aggregate
    /// needs. The same query always has the same maps.
    #[must_use]
    pub fn maps(&self) -> GroupMaps {
        let mut keys: Vec<NonEmptyString> = Vec::new();
        let mut find_key = |path: &NonEmptyString| {
            keys.iter()
                .position(|known| known == path)
                .unwrap_or_else(|| {
                    keys.push(path.clone());
                    keys.len() - 1
                })
        };
        let group_by: Vec<_> = self.group_by.iter().map(&mut find_key).collect();
        let mut maps: Vec<GroupMap> = Vec::new();
        let mut find_map = |map: GroupMap| {
            maps.iter()
                .position(|known| *known == map)
                .unwrap_or_else(|| {
                    maps.push(map);
                    maps.len() - 1
                })
        };
        let aggregates = self
            .aggregates
            .iter()
            .map(|aggregate| {
                let mut grouped = |value| {
                    find_map(GroupMap {
                        keys: group_by.clone(),
                        value,
                        not_null: None,
                    })
                };
                match aggregate {
                    GroupAggregate::CountAll => AggregateMaps::Value(grouped(MapValue::CountAll)),
                    GroupAggregate::Count(path) => {
                        AggregateMaps::Value(grouped(MapValue::Count(path.clone())))
                    }
                    GroupAggregate::Sum(path) => AggregateMaps::Sum {
                        sum: grouped(MapValue::Sum(path.clone())),
                        count: grouped(MapValue::Count(path.clone())),
                    },
                    GroupAggregate::CountDistinct(path) => {
                        let key = find_key(path);
                        AggregateMaps::Distinct(find_map(GroupMap {
                            keys: group_by.iter().copied().chain([key]).collect(),
                            value: MapValue::CountAll,
                            not_null: group_by.is_empty().then_some(key),
                        }))
                    }
                }
            })
            .collect();
        GroupMaps {
            keys,
            maps,
            aggregates,
        }
    }
}

impl TryFrom<UncheckedGroupQuery> for GroupQuery {
    type Error = Error;

    fn try_from(value: UncheckedGroupQuery) -> Result<Self, Self::Error> {
        Self::new(
            value.query,
            value.group_by,
            value.aggregates,
            value.order_by,
            value.limit,
            value.engine,
        )
    }
}

/// An aggregate over the events of a group.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum GroupAggregate {
    /// The number of events.
    CountAll,

    /// The number of events that have an integer at the path.
    Count(NonEmptyString),

    /// The sum of the integers at the path.
    Sum(NonEmptyString),

    /// The number of distinct strings at the path.
    CountDistinct(NonEmptyString),
}

impl Display for GroupAggregate {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CountAll => formatter.write_str("count(*)"),
            Self::Count(path) => write!(formatter, "count({path})"),
            Self::Sum(path) => write!(formatter, "sum({path})"),
            Self::CountDistinct(path) => write!(formatter, "count(distinct {path})"),
        }
    }
}

/// The order of the groups. Those with equal values are in the order of their keys.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrderBy {
    /// The index into [`GroupQuery::aggregates`].
    pub aggregate: usize,

    pub descending: bool,
}

/// The maps of a [`GroupQuery`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupMaps {
    /// The paths of the strings that occur in keys, each of them once.
    pub keys: Vec<NonEmptyString>,

    pub maps: Vec<GroupMap>,

    /// What each of [`GroupQuery::aggregates`] needs.
    pub aggregates: Vec<AggregateMaps>,
}

/// A map from keys to numbers, which are added up over the archives.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupMap {
    /// The indices into [`GroupMaps::keys`] of the strings that make up a key.
    pub keys: Vec<usize>,

    pub value: MapValue,

    /// The index into [`GroupMaps::keys`] of the string without which an event isn't in the map.
    pub not_null: Option<usize>,
}

/// The number of a key in a [`GroupMap`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MapValue {
    /// The number of events.
    CountAll,

    /// The number of events that have an integer at the path.
    Count(NonEmptyString),

    /// The sum of the integers at the path, or 0 without any.
    Sum(NonEmptyString),
}

/// The indices into [`GroupMaps::maps`] of what an aggregate needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AggregateMaps {
    /// The value is that of the group's key.
    Value(usize),

    /// The value is that of the group's key in `sum`, or NULL if the one in `count` is 0.
    Sum { sum: usize, count: usize },

    /// The value is the number of keys that start with those of the group and don't end with NULL.
    Distinct(usize),
}

/// A [`GroupQuery`] with the aggregators that combine the archives' maps.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPlan {
    pub query: GroupQuery,

    /// The aggregator of each of [`GroupMaps::maps`].
    pub aggregator_ids: Vec<AggregatorId>,
}

/// The serialized form of a [`GroupQuery`], before it's checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedGroupQuery {
    query: SearchQuery,
    group_by: Vec<NonEmptyString>,
    aggregates: Vec<GroupAggregate>,
    order_by: Option<OrderBy>,
    limit: Option<NonZeroU64>,
    engine: AggregationEngine,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::DatasetName;
    use crate::dataset::NonEmptyDatasetNames;
    use crate::job_config::TimeRange;
    use crate::types::non_empty_string::ExpectedNonEmpty;

    fn path(path: &str) -> NonEmptyString {
        NonEmptyString::from_string(path.to_owned())
    }

    fn query(group_by: &[&str], aggregates: Vec<GroupAggregate>) -> Result<GroupQuery, Error> {
        GroupQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                    .expect("there is a dataset"),
                query_string: path("*"),
                time_range: TimeRange::new(None, None).expect("the range is valid"),
                ignore_case: false,
            },
            group_by.iter().copied().map(path).collect(),
            aggregates,
            None,
            None,
            AggregationEngine::DataFusion,
        )
    }

    fn map(keys: &[usize], value: MapValue) -> GroupMap {
        GroupMap {
            keys: keys.to_vec(),
            value,
            not_null: None,
        }
    }

    #[test]
    fn each_map_is_needed_once() -> anyhow::Result<()> {
        let maps = query(
            &["g", "h"],
            vec![
                GroupAggregate::Sum(path("x")),
                GroupAggregate::CountAll,
                GroupAggregate::Count(path("x")),
                GroupAggregate::CountDistinct(path("d")),
                GroupAggregate::Sum(path("x")),
                GroupAggregate::Sum(path("y")),
                GroupAggregate::CountDistinct(path("h")),
                GroupAggregate::CountDistinct(path("d")),
            ],
        )?
        .maps();
        assert_eq!(maps.keys, ["g", "h", "d"].map(path));
        assert_eq!(
            maps.maps,
            [
                map(&[0, 1], MapValue::Sum(path("x"))),
                map(&[0, 1], MapValue::Count(path("x"))),
                map(&[0, 1], MapValue::CountAll),
                map(&[0, 1, 2], MapValue::CountAll),
                map(&[0, 1], MapValue::Sum(path("y"))),
                map(&[0, 1], MapValue::Count(path("y"))),
                map(&[0, 1, 1], MapValue::CountAll),
            ]
        );
        assert_eq!(
            maps.aggregates,
            [
                AggregateMaps::Sum { sum: 0, count: 1 },
                AggregateMaps::Value(2),
                AggregateMaps::Value(1),
                AggregateMaps::Distinct(3),
                AggregateMaps::Sum { sum: 0, count: 1 },
                AggregateMaps::Sum { sum: 4, count: 5 },
                AggregateMaps::Distinct(6),
                AggregateMaps::Distinct(3),
            ]
        );
        Ok(())
    }

    #[test]
    fn distinct_values_without_groups_exclude_null() -> anyhow::Result<()> {
        let maps = query(&[], vec![GroupAggregate::CountDistinct(path("d"))])?.maps();
        assert_eq!(
            maps.maps,
            [GroupMap {
                keys: vec![0],
                value: MapValue::CountAll,
                not_null: Some(0),
            }]
        );
        Ok(())
    }

    #[test]
    fn invalid_queries_are_refused() -> anyhow::Result<()> {
        assert!(matches!(
            query(&["g"], vec![]),
            Err(Error::InvalidNumAggregates { num_aggregates: 0 })
        ));
        assert!(matches!(
            query(&["g"], vec![GroupAggregate::CountAll; 9]),
            Err(Error::InvalidNumAggregates { num_aggregates: 9 })
        ));
        assert!(matches!(
            query(&["g"; 9], vec![GroupAggregate::CountAll]),
            Err(Error::InvalidNumKeys { num_keys: 9 })
        ));
        assert!(matches!(
            query(&[], vec![GroupAggregate::CountAll]),
            Err(Error::NotGrouped)
        ));

        let valid = query(&["g"], vec![GroupAggregate::CountAll])?;
        let json = serde_json::to_value(&valid)?;
        assert_eq!(serde_json::from_value::<GroupQuery>(json.clone())?, valid);
        for (field, value) in [
            ("engine", serde_json::json!("velox")),
            (
                "order_by",
                serde_json::json!({"aggregate": 1, "descending": true}),
            ),
            ("limit", serde_json::json!(0)),
            ("other", serde_json::json!(1)),
        ] {
            let mut json = json.clone();
            json[field] = value;
            assert!(
                serde_json::from_value::<GroupQuery>(json).is_err(),
                "{field}"
            );
        }
        Ok(())
    }
}
