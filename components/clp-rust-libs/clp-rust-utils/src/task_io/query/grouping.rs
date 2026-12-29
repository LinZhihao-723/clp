//! Protocol types of aggregations with groups, and the maps that each archive contributes to them.

use std::fmt::Display;
use std::fmt::Formatter;
use std::num::NonZeroU64;

use non_empty_string::NonEmptyString;
use serde::Deserialize;
use serde::Serialize;
use spider_core::job::submission::MAX_TOP_PAIRS;
use spider_core::task::AggregatorDescriptor;
use spider_core::task::AggregatorId;
use spider_core::task::MapResult;
use spider_core::task::PairOrder;
use spider_core::task::TaskGraph;
use spider_core::types::io::TaskGraphInput;

use crate::job_config::SearchQuery;
use crate::task_io::query::SelectedArchive;
use crate::task_io::query::aggregation::AggregationEngine;
use crate::task_io::query::aggregation::MAX_NUM_AGGREGATES;
use crate::task_io::query::aggregation::insert_archive_tasks;

/// The maximum number of keys in a [`GroupQuery`].
pub const MAX_NUM_KEYS: usize = 8;

/// The table in the CLP database with the pairs of [`MapDestination::Table`].
pub const GROUP_MAPS_TABLE_NAME: &str = "group_maps";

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

    #[error("cannot build a grouping graph without archives")]
    NoArchives,

    #[error(transparent)]
    TaskGraph(#[from] spider_core::task::Error),

    #[error(transparent)]
    ArchiveTasks(#[from] crate::task_io::query::aggregation::Error),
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

    /// # Returns
    ///
    /// The number of groups to read if they are the first pairs of the query's only map in the
    /// order of [`PairOrder::ValueDescending`], and can be read like that.
    #[must_use]
    pub fn num_top_pairs(&self) -> Option<NonZeroU64> {
        let is_descending = self.order_by.is_some_and(|order_by| order_by.descending);
        let maps = self.maps();
        let has_one_value = 1 == maps.maps.len()
            && maps
                .aggregates
                .iter()
                .all(|aggregate| matches!(aggregate, AggregateMaps::Value(_)));
        self.limit
            .filter(|limit| is_descending && has_one_value && MAX_TOP_PAIRS >= limit.get())
    }

    /// # Returns
    ///
    /// The least that a job of the query has to leave behind of each map.
    #[must_use]
    pub fn map_result(&self) -> MapResult {
        if self.group_by.is_empty() && 1 == self.maps().maps.len() {
            return MapResult::KeyCount;
        }
        self.num_top_pairs()
            .map_or(MapResult::AllPairs, |n| MapResult::Top {
                n,
                by: PairOrder::ValueDescending,
            })
    }

    /// Builds a job with one task per archive.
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
        merge: MapMerge,
        archives: &[SelectedArchive],
        max_num_retry: u32,
    ) -> Result<(GroupPlan, TaskGraph, TaskGraphInput), Error> {
        if archives.is_empty() {
            return Err(Error::NoArchives);
        }

        let mut graph = TaskGraph::new(None, None)?;
        let mut insert_aggregators = |result| {
            (0..self.maps().maps.len())
                .map(|_| graph.insert_aggregator(AggregatorDescriptor::map_sum(result)))
                .collect::<Result<_, _>>()
        };
        let plan = GroupPlan {
            query: self.clone(),
            destination: match merge {
                MapMerge::Aggregators => {
                    MapDestination::Aggregators(insert_aggregators(self.map_result())?)
                }
                MapMerge::AggregatorsOfAllPairs => {
                    MapDestination::Aggregators(insert_aggregators(MapResult::AllPairs)?)
                }
                MapMerge::Table => MapDestination::Table,
            },
        };
        let input = insert_archive_tasks(
            &mut graph,
            "query::clp_s_group",
            "GroupPlan",
            &plan,
            archives,
            max_num_retry,
        )?;
        Ok((plan, graph, input))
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

/// What combines the maps of the archives.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MapMerge {
    /// Aggregators that leave behind [`GroupQuery::map_result`].
    #[default]
    Aggregators,

    /// Aggregators that leave behind all pairs.
    AggregatorsOfAllPairs,

    /// Whoever reads them from [`GROUP_MAPS_TABLE_NAME`].
    Table,
}

/// A [`GroupQuery`] with the destination of the archives' maps.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPlan {
    pub query: GroupQuery,
    pub destination: MapDestination,
}

/// Where the tasks of a [`GroupPlan`] put the maps of their archives.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MapDestination {
    /// The aggregator of each of [`GroupMaps::maps`].
    Aggregators(Vec<AggregatorId>),

    /// [`GROUP_MAPS_TABLE_NAME`].
    Table,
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
    use spider_core::task::TimeoutPolicy;

    use super::*;
    use crate::archive::ArchiveUuid;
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
    fn job_leaves_behind_only_what_the_query_needs() -> anyhow::Result<()> {
        let count = GroupAggregate::CountAll;
        let distinct = |name| GroupAggregate::CountDistinct(path(name));
        let sum = GroupAggregate::Sum(path("x"));
        let top = |n: u64| -> anyhow::Result<MapResult> {
            Ok(MapResult::Top {
                n: n.try_into()?,
                by: PairOrder::ValueDescending,
            })
        };
        let all_pairs = MapResult::AllPairs;
        let archives = [1, 2].map(|byte| SelectedArchive {
            dataset: DatasetName::default(),
            uuid: ArchiveUuid::from_bytes([byte; 16]),
            end_timestamp_millisecs: 0,
            timeout_policy: TimeoutPolicy::default(),
        });
        for (group_by, aggregates, descending, limit, expected) in [
            (&["g"][..], vec![count.clone()], Some(true), 10, top(10)?),
            (
                &["g", "h"],
                vec![count.clone()],
                Some(true),
                1024,
                top(1024)?,
            ),
            (&["g"], vec![count.clone(); 2], Some(true), 3, top(3)?),
            (&["g"], vec![count.clone()], Some(true), 1025, all_pairs),
            (&["g"], vec![count.clone()], Some(true), 0, all_pairs),
            (&["g"], vec![count.clone()], Some(false), 10, all_pairs),
            (&["g"], vec![count.clone()], None, 10, all_pairs),
            (&["g"], vec![sum.clone()], Some(true), 10, all_pairs),
            (&["g"], vec![count.clone(), sum], Some(true), 10, all_pairs),
            (&["g"], vec![distinct("d")], Some(true), 10, all_pairs),
            (&[], vec![distinct("d")], None, 0, MapResult::KeyCount),
            (
                &[],
                vec![distinct("d")],
                Some(true),
                10,
                MapResult::KeyCount,
            ),
            (&[], vec![distinct("d"), distinct("e")], None, 0, all_pairs),
            (&[], vec![distinct("d"), count], None, 0, all_pairs),
        ] {
            let query = GroupQuery {
                order_by: descending.map(|descending| OrderBy {
                    aggregate: 0,
                    descending,
                }),
                limit: NonZeroU64::new(limit),
                ..query(group_by, aggregates)?
            };
            assert_eq!(query.map_result(), expected, "{query:?}");

            let num_maps = query.maps().maps.len();
            for (merge, results) in [
                (MapMerge::Aggregators, vec![expected; num_maps]),
                (MapMerge::AggregatorsOfAllPairs, vec![all_pairs; num_maps]),
                (MapMerge::Table, vec![]),
            ] {
                let (plan, graph, _) = query.build_graph(merge, &archives, 3)?;
                assert_eq!(graph.get_num_tasks(), 2);
                assert_eq!(
                    graph.get_aggregators(),
                    results
                        .iter()
                        .copied()
                        .map(AggregatorDescriptor::map_sum)
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    plan.destination,
                    if MapMerge::Table == merge {
                        MapDestination::Table
                    } else {
                        MapDestination::Aggregators(
                            (0..).map(AggregatorId::new).take(num_maps).collect(),
                        )
                    }
                );
                let json = serde_json::to_string(&plan)?;
                assert_eq!(serde_json::from_str::<GroupPlan>(&json)?, plan);
                assert!(matches!(
                    query.build_graph(merge, &[], 3),
                    Err(Error::NoArchives)
                ));
            }
        }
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
