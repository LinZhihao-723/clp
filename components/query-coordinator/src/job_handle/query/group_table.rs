//! The rows of an aggregation with groups, and how they're read from the maps of its archives.

use std::cmp::Ordering;
use std::num::NonZeroU64;

use async_trait::async_trait;
use clp_rust_utils::task_io::query::grouping::AggregateMaps;
use clp_rust_utils::task_io::query::grouping::GROUP_MAPS_TABLE_NAME;
use clp_rust_utils::task_io::query::grouping::GroupQuery;
use clp_rust_utils::task_io::query::grouping::OrderBy;
use const_format::formatcp;
use serde::Serialize;
use serde::Serializer;
use spider_client::SpiderClient;
use spider_core::task::AggregatorId;
use spider_core::task::AggregatorMapPage;
use spider_core::task::AggregatorMapQuery;
use spider_core::task::PairOrder;
use spider_core::task::aggregator_map::MAX_KEY;
use spider_core::types::id::JobId as SpiderJobId;
use sqlx::MySqlPool;

use super::aggregation::Error;
use crate::spider_job_submitter::repeat_failed_read;

/// An error turning maps into rows.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum GroupTableError {
    #[error("the maps of the groups have different keys")]
    DifferentKeys,

    #[error("a map has an invalid key")]
    InvalidKey,

    #[error("a page of a map doesn't get further than the one before it")]
    InvalidPage,

    #[error("the text of a group isn't valid UTF-8")]
    InvalidUtf8,

    #[error(
        "the distinct values of a group can't be counted, since its keys together with one of \
         them take {MAX_KEY} bytes or more"
    )]
    KeyTooLong,

    #[error("the number of keys of a map is missing")]
    MissingNumKeys,

    #[error("a value of a group is outside the range of a 64-bit integer")]
    Overflow,
}

/// The result of an aggregation with groups.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GroupTable {
    /// The keys, and the aggregates after them.
    pub columns: Vec<GroupColumn>,

    pub rows: Vec<Vec<GroupValue>>,
}

/// A column of a [`GroupTable`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GroupColumn {
    pub name: String,
    pub r#type: GroupColumnType,
}

/// The type of a column of a [`GroupTable`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupColumnType {
    Varchar,
    Bigint,
}

/// A value of a [`GroupTable`]. Integers are serialized as text, so that no JSON reader rounds
/// them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum GroupValue {
    Null,
    Integer(#[serde(serialize_with = "serialize_as_text")] i64),
    Text(String),

    /// The keys of the group take [`MAX_KEY`] bytes or more, and this one isn't completely among
    /// those that are left.
    Shortened {
        /// The start of the text.
        shortened: String,

        /// The hash of all keys of the group.
        sha256: String,
    },
}

/// Reads the maps that the archives of a query contribute, added up.
#[async_trait]
pub(super) trait MapReader {
    /// # Returns
    ///
    /// The first `limit` pairs, or all, in ascending order of their keys, on success.
    ///
    /// # Errors
    ///
    /// Implementations document their errors.
    async fn read_pairs(
        &self,
        map_index: usize,
        limit: Option<NonZeroU64>,
    ) -> Result<Vec<Pair>, Error>;

    /// # Returns
    ///
    /// The `n` pairs with the largest numbers, and those with equal ones in ascending order of
    /// their keys, on success.
    ///
    /// # Errors
    ///
    /// Implementations document their errors.
    async fn read_top_pairs(&self, map_index: usize, n: NonZeroU64) -> Result<Vec<Pair>, Error>;

    /// # Returns
    ///
    /// The number of keys on success.
    ///
    /// # Errors
    ///
    /// Implementations document their errors.
    async fn count_keys(&self, map_index: usize) -> Result<u64, Error>;
}

/// The maps of a query that has no archives.
pub(super) struct EmptyMaps;

#[async_trait]
impl MapReader for EmptyMaps {
    async fn read_pairs(
        &self,
        _map_index: usize,
        _limit: Option<NonZeroU64>,
    ) -> Result<Vec<Pair>, Error> {
        Ok(Vec::new())
    }

    async fn read_top_pairs(&self, _map_index: usize, _n: NonZeroU64) -> Result<Vec<Pair>, Error> {
        Ok(Vec::new())
    }

    async fn count_keys(&self, _map_index: usize) -> Result<u64, Error> {
        Ok(0)
    }
}

/// Reads pages of the maps that a Spider job leaves behind.
#[async_trait]
pub(super) trait MapPageReader {
    /// # Returns
    ///
    /// The page that answers `query` on success.
    ///
    /// # Errors
    ///
    /// Implementations document their errors.
    async fn read_map_page(
        &self,
        spider_job_id: SpiderJobId,
        aggregator_id: AggregatorId,
        query: AggregatorMapQuery,
    ) -> Result<AggregatorMapPage, crate::Error>;
}

#[async_trait]
impl MapPageReader for SpiderClient {
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`SpiderClient::get_job_aggregator_map_page`]'s errors.
    async fn read_map_page(
        &self,
        spider_job_id: SpiderJobId,
        aggregator_id: AggregatorId,
        query: AggregatorMapQuery,
    ) -> Result<AggregatorMapPage, crate::Error> {
        Ok(repeat_failed_read(|| {
            self.get_job_aggregator_map_page(spider_job_id, aggregator_id, query.clone())
        })
        .await?)
    }
}

/// The maps in the aggregators of a succeeded Spider job.
///
/// # Type Parameters
///
/// * `SpiderType` - The type of the connection to Spider.
pub(super) struct AggregatorMaps<'plan, SpiderType> {
    pub spider: &'plan SpiderType,
    pub spider_job_id: SpiderJobId,
    pub aggregator_ids: &'plan [AggregatorId],
}

#[async_trait]
impl<SpiderType: MapPageReader + Sync> MapReader for AggregatorMaps<'_, SpiderType> {
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`GroupTableError::InvalidPage`] if a page doesn't get further than the one before it.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`MapPageReader::read_map_page`]'s errors.
    async fn read_pairs(
        &self,
        map_index: usize,
        limit: Option<NonZeroU64>,
    ) -> Result<Vec<Pair>, Error> {
        let mut remaining = limit.map(NonZeroU64::get);
        let mut pairs = Vec::new();
        let mut after_key = None;
        loop {
            let mut page = self
                .read_page(
                    map_index,
                    AggregatorMapQuery {
                        order: PairOrder::KeyAscending,
                        limit: remaining,
                        after_key: after_key.clone(),
                        with_num_keys: false,
                    },
                )
                .await?;
            if let Some(remaining) = &mut remaining {
                *remaining = remaining.saturating_sub(page.pairs.len() as u64);
            }
            pairs.append(&mut page.pairs);
            if page.next_after_key.is_none() || Some(0) == remaining {
                return Ok(pairs);
            }
            if page.next_after_key <= after_key {
                return Err(GroupTableError::InvalidPage.into());
            }
            after_key = page.next_after_key;
        }
    }

    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`MapPageReader::read_map_page`]'s errors.
    async fn read_top_pairs(&self, map_index: usize, n: NonZeroU64) -> Result<Vec<Pair>, Error> {
        let query = AggregatorMapQuery {
            order: PairOrder::ValueDescending,
            limit: Some(n.get()),
            after_key: None,
            with_num_keys: false,
        };
        Ok(self.read_page(map_index, query).await?.pairs)
    }

    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`GroupTableError::MissingNumKeys`] if Spider doesn't answer with the number.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`MapPageReader::read_map_page`]'s errors.
    async fn count_keys(&self, map_index: usize) -> Result<u64, Error> {
        let query = AggregatorMapQuery {
            order: PairOrder::KeyAscending,
            limit: Some(0),
            after_key: None,
            with_num_keys: true,
        };
        let page = self.read_page(map_index, query).await?;
        Ok(page.num_keys.ok_or(GroupTableError::MissingNumKeys)?)
    }
}

impl<SpiderType: MapPageReader + Sync> AggregatorMaps<'_, SpiderType> {
    async fn read_page(
        &self,
        map_index: usize,
        query: AggregatorMapQuery,
    ) -> Result<AggregatorMapPage, crate::Error> {
        self.spider
            .read_map_page(self.spider_job_id, self.aggregator_ids[map_index], query)
            .await
    }
}

/// The maps of a succeeded Spider job in [`GROUP_MAPS_TABLE_NAME`].
pub(super) struct TableMaps<'pool> {
    pub pool: &'pool MySqlPool,
    pub spider_job_id: SpiderJobId,
}

#[async_trait]
impl MapReader for TableMaps<'_> {
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`sqlx::query::QueryAs::fetch_all`]'s errors.
    /// * [`parse_numbers`]'s errors.
    async fn read_pairs(
        &self,
        map_index: usize,
        limit: Option<NonZeroU64>,
    ) -> Result<Vec<Pair>, Error> {
        const QUERY: &str = formatcp!("{SELECT_PAIRS} ORDER BY `key` LIMIT ?");

        let rows = sqlx::query_as(QUERY)
            .bind(self.spider_job_id.get())
            .bind(map_index as u64)
            .bind(limit.map_or(u64::MAX, NonZeroU64::get))
            .fetch_all(self.pool)
            .await
            .map_err(crate::Error::from)?;
        Ok(parse_numbers(rows)?)
    }

    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`sqlx::query::QueryAs::fetch_all`]'s errors.
    /// * [`parse_numbers`]'s errors.
    async fn read_top_pairs(&self, map_index: usize, n: NonZeroU64) -> Result<Vec<Pair>, Error> {
        const QUERY: &str = formatcp!("{SELECT_PAIRS} ORDER BY SUM(`number`) DESC, `key` LIMIT ?");

        let rows = sqlx::query_as(QUERY)
            .bind(self.spider_job_id.get())
            .bind(map_index as u64)
            .bind(n.get())
            .fetch_all(self.pool)
            .await
            .map_err(crate::Error::from)?;
        Ok(parse_numbers(rows)?)
    }

    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`sqlx::query::QueryScalar::fetch_one`]'s errors.
    async fn count_keys(&self, map_index: usize) -> Result<u64, Error> {
        const QUERY: &str = formatcp!(
            "SELECT CAST(COUNT(DISTINCT `key`) AS UNSIGNED) FROM `{GROUP_MAPS_TABLE_NAME}` WHERE \
             `spider_id` = ? AND `map_index` = ?"
        );

        Ok(sqlx::query_scalar(QUERY)
            .bind(self.spider_job_id.get())
            .bind(map_index as u64)
            .fetch_one(self.pool)
            .await
            .map_err(crate::Error::from)?)
    }
}

/// A key and its number.
pub(super) type Pair = (Vec<u8>, i64);

/// Reads the rows of a query, and no more pairs than they need.
///
/// # Type Parameters
///
/// * `ReaderType` - The type of the maps' reader.
///
/// # Returns
///
/// The rows, in the query's order and up to its limit, on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::Overflow`] if there are more distinct values than [`i64::MAX`].
///
/// ## Forwarded from calls
///
/// * [`MapReader`]'s errors.
/// * [`count_by_group`]'s errors.
/// * [`join`]'s errors.
/// * [`split_key`]'s errors.
pub(super) async fn read_group_table<ReaderType: MapReader + Sync>(
    reader: &ReaderType,
    query: &GroupQuery,
) -> Result<GroupTable, Error> {
    let maps = query.maps();
    let num_keys = query.group_by().len();
    let columns = query
        .group_by()
        .iter()
        .map(|path| GroupColumn {
            name: path.to_string(),
            r#type: GroupColumnType::Varchar,
        })
        .chain(query.aggregates().iter().map(|aggregate| GroupColumn {
            name: aggregate.to_string(),
            r#type: GroupColumnType::Bigint,
        }))
        .collect();

    if let Some(n) = query.num_top_pairs() {
        let pairs = reader.read_top_pairs(0, n).await?;
        return Ok(GroupTable {
            columns,
            rows: create_rows(&[pairs], &maps.aggregates, None, None, num_keys)?,
        });
    }

    let mut is_distinct = vec![false; maps.maps.len()];
    for aggregate in &maps.aggregates {
        if let AggregateMaps::Distinct(index) = aggregate {
            is_distinct[*index] = true;
        }
    }
    let limit = query
        .limit()
        .filter(|_| query.order_by().is_none() && !is_distinct.contains(&true));
    let mut groups = Vec::with_capacity(is_distinct.len());
    for (map_index, is_distinct) in is_distinct.into_iter().enumerate() {
        groups.push(if 0 == num_keys && is_distinct {
            let count = reader.count_keys(map_index).await?;
            vec![(
                Vec::new(),
                i64::try_from(count).map_err(|_| GroupTableError::Overflow)?,
            )]
        } else {
            let mut pairs = reader.read_pairs(map_index, limit).await?;
            if 0 == num_keys && pairs.is_empty() {
                pairs.push((Vec::new(), 0));
            }
            if is_distinct {
                count_by_group(pairs, num_keys)?
            } else {
                pairs
            }
        });
    }
    Ok(GroupTable {
        columns,
        rows: create_rows(
            &groups,
            &maps.aggregates,
            query.order_by(),
            query.limit(),
            num_keys,
        )?,
    })
}

const HASH_LENGTH: usize = 32;

const SELECT_PAIRS: &str = formatcp!(
    "SELECT `key`, CAST(SUM(`number`) AS CHAR) FROM `{GROUP_MAPS_TABLE_NAME}` WHERE `spider_id` = \
     ? AND `map_index` = ? GROUP BY `key`"
);

fn serialize_as_text<SerializerType: Serializer>(
    value: &i64,
    serializer: SerializerType,
) -> Result<SerializerType::Ok, SerializerType::Error> {
    serializer.collect_str(value)
}

/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::Overflow`] if a number is outside the range of [`i64`].
fn parse_numbers(rows: Vec<(Vec<u8>, String)>) -> Result<Vec<Pair>, GroupTableError> {
    rows.into_iter()
        .map(|(key, number)| Ok((key, number.parse().map_err(|_| GroupTableError::Overflow)?)))
        .collect()
}

/// Joins the groups of all maps.
///
/// # Returns
///
/// The rows, in the order of `order_by` and up to `limit`, on success. NULL comes last in both
/// directions. Rows with equal values keep the order of `groups`.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::DifferentKeys`] if the maps don't have the same groups.
///
/// ## Forwarded from calls
///
/// * [`split_key`]'s errors.
fn create_rows(
    groups: &[Vec<Pair>],
    aggregates: &[AggregateMaps],
    order_by: Option<OrderBy>,
    limit: Option<NonZeroU64>,
    num_keys: usize,
) -> Result<Vec<Vec<GroupValue>>, GroupTableError> {
    let (first, others) = groups.split_first().ok_or(GroupTableError::DifferentKeys)?;
    for other in others {
        if first.len() != other.len() || first.iter().zip(other).any(|(a, b)| a.0 != b.0) {
            return Err(GroupTableError::DifferentKeys);
        }
    }

    let get_value = |aggregate: AggregateMaps, row: usize| match aggregate {
        AggregateMaps::Value(index) | AggregateMaps::Distinct(index) => Some(groups[index][row].1),
        AggregateMaps::Sum { sum, count } => {
            (0 != groups[count][row].1).then(|| groups[sum][row].1)
        }
    };
    let mut rows: Vec<_> = (0..first.len()).collect();
    if let Some(OrderBy {
        aggregate,
        descending,
    }) = order_by
    {
        let aggregate = aggregates[aggregate];
        rows.sort_by(|left, right| {
            match (get_value(aggregate, *left), get_value(aggregate, *right)) {
                (Some(left), Some(right)) if descending => right.cmp(&left),
                (Some(left), Some(right)) => left.cmp(&right),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        });
    }
    if let Some(limit) = limit.and_then(|limit| usize::try_from(limit.get()).ok()) {
        rows.truncate(limit);
    }
    rows.into_iter()
        .map(|row| {
            let mut values = split_key(&first[row].0, num_keys)?;
            values.extend(aggregates.iter().map(|aggregate| {
                get_value(*aggregate, row).map_or(GroupValue::Null, GroupValue::Integer)
            }));
            Ok(values)
        })
        .collect()
}

/// # Returns
///
/// The key of each group with the number of its distinct values that aren't NULL on success.
/// `pairs` must be in ascending order of the keys, which end with the values.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::KeyTooLong`] if a key isn't long enough for the ones of its group.
///
/// ## Forwarded from calls
///
/// * [`find_part_end`]'s errors.
fn count_by_group(pairs: Vec<Pair>, num_keys: usize) -> Result<Vec<Pair>, GroupTableError> {
    let mut groups: Vec<Pair> = Vec::new();
    for (mut key, _) in pairs {
        let mut end = 0;
        for _ in 0..num_keys {
            end += find_part_end(&kept_part(&key)[end..])?.ok_or(GroupTableError::KeyTooLong)?;
        }
        let count = i64::from(NULL_PART != &key[end..]);
        match groups.last_mut() {
            Some((group, total)) if group.as_slice() == &key[..end] => *total += count,
            _ => {
                key.truncate(end);
                groups.push((key, count));
            }
        }
    }
    Ok(groups)
}

const NULL_PART: &[u8] = &[0, 0, 0, 1];

/// # Returns
///
/// `key` without the hash that a shortened one ends with.
fn kept_part(key: &[u8]) -> &[u8] {
    if MAX_KEY == key.len() {
        &key[..MAX_KEY - HASH_LENGTH]
    } else {
        key
    }
}

/// # Returns
///
/// The end of the first value's part of a key, or [`None`] if the key was cut within it, on
/// success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::InvalidKey`] if the part is invalid.
fn find_part_end(key: &[u8]) -> Result<Option<usize>, GroupTableError> {
    if key.starts_with(NULL_PART) {
        return Ok(Some(NULL_PART.len()));
    }
    if NULL_PART.starts_with(key) {
        return Ok(None);
    }
    let mut begin = 0;
    while let Some(length) = key[begin..].iter().position(|byte| 0 == *byte) {
        let zero = begin + length;
        begin = zero + 2;
        match key.get(zero + 1) {
            Some(1) => return Ok(Some(begin)),
            Some(0xff) => {}
            Some(_) => return Err(GroupTableError::InvalidKey),
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// # Returns
///
/// The `num_values` values that make up `key` on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::InvalidKey`] if the key has another number of values.
///
/// ## Forwarded from calls
///
/// * [`find_part_end`]'s errors.
/// * [`to_text`]'s errors.
fn split_key(key: &[u8], num_values: usize) -> Result<Vec<GroupValue>, GroupTableError> {
    let mut rest = kept_part(key);
    let is_shortened = rest.len() < key.len();
    let mut values = Vec::with_capacity(num_values);
    while values.len() < num_values {
        let Some(end) = find_part_end(rest)? else {
            if !is_shortened {
                return Err(GroupTableError::InvalidKey);
            }
            let sha256: String = key[MAX_KEY - HASH_LENGTH..]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let mut shortened = to_text(rest.strip_suffix(&[0]).unwrap_or(rest), true)?;
            while values.len() < num_values {
                values.push(GroupValue::Shortened {
                    shortened: std::mem::take(&mut shortened),
                    sha256: sha256.clone(),
                });
            }
            return Ok(values);
        };
        values.push(if NULL_PART == &rest[..end] {
            GroupValue::Null
        } else {
            GroupValue::Text(to_text(&rest[..end - 2], false)?)
        });
        rest = &rest[end..];
    }
    if is_shortened || !rest.is_empty() {
        return Err(GroupTableError::InvalidKey);
    }
    Ok(values)
}

/// # Returns
///
/// The text of a value's part of a key, without a character that isn't complete if the part was
/// cut, on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`GroupTableError::InvalidUtf8`] if it isn't valid UTF-8.
fn to_text(part: &[u8], is_cut: bool) -> Result<String, GroupTableError> {
    let mut bytes = Vec::with_capacity(part.len());
    let mut is_escape = false;
    for byte in part {
        if !is_escape {
            bytes.push(*byte);
        }
        is_escape = !is_escape && 0 == *byte;
    }
    String::from_utf8(bytes).or_else(|error| {
        let utf8_error = error.utf8_error();
        if !is_cut || utf8_error.error_len().is_some() {
            return Err(GroupTableError::InvalidUtf8);
        }
        let mut bytes = error.into_bytes();
        bytes.truncate(utf8_error.valid_up_to());
        String::from_utf8(bytes).map_err(|_| GroupTableError::InvalidUtf8)
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
    use clp_rust_utils::task_io::query::grouping::GroupAggregate;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::aggregator_map::columns;
    use spider_core::task::aggregator_map::shorten;

    use super::*;

    const SPIDER_JOB_ID: SpiderJobId = SpiderJobId::from(11);

    /// The maps of a job, whose aggregators have the IDs from 5 on.
    #[derive(Default)]
    struct MockSpider {
        maps: Vec<Vec<Pair>>,
        max_num_pairs: Option<u64>,
        queries: Mutex<Vec<AggregatorMapQuery>>,
    }

    impl MockSpider {
        fn new(maps: &[&[(&[Option<&str>], i64)]]) -> Self {
            Self {
                maps: maps
                    .iter()
                    .map(|map| {
                        let mut pairs: Vec<_> = map
                            .iter()
                            .map(|(values, number)| (create_key(values), *number))
                            .collect();
                        pairs.sort_unstable();
                        pairs
                    })
                    .collect(),
                ..Self::default()
            }
        }

        async fn read(&self, query: &GroupQuery) -> Result<Vec<String>, Error> {
            assert_eq!(query.maps().maps.len(), self.maps.len());
            let maps = AggregatorMaps {
                spider: self,
                spider_job_id: SPIDER_JOB_ID,
                aggregator_ids: &(5..).map(AggregatorId::new).take(9).collect::<Vec<_>>(),
            };
            Ok(read_group_table(&maps, query)
                .await?
                .rows
                .iter()
                .map(|row| serde_json::to_string(row).expect("a row is valid JSON"))
                .collect())
        }

        fn queries(&self) -> Vec<(PairOrder, Option<u64>, bool)> {
            self.queries
                .lock()
                .expect("no call panicked")
                .drain(..)
                .map(|query| (query.order, query.limit, query.with_num_keys))
                .collect()
        }
    }

    #[async_trait]
    impl MapPageReader for MockSpider {
        async fn read_map_page(
            &self,
            spider_job_id: SpiderJobId,
            aggregator_id: AggregatorId,
            query: AggregatorMapQuery,
        ) -> Result<AggregatorMapPage, crate::Error> {
            assert_eq!(spider_job_id, SPIDER_JOB_ID);
            query.validate().expect("the query is valid");
            let mut pairs = self.maps[aggregator_id.get() as usize - 5].clone();
            let num_keys = query.with_num_keys.then_some(pairs.len() as u64);
            if PairOrder::ValueDescending == query.order {
                pairs.sort_by_key(|(_, number)| std::cmp::Reverse(*number));
            }
            pairs.retain(|(key, _)| {
                query
                    .after_key
                    .as_ref()
                    .is_none_or(|after_key| key > after_key)
            });
            self.queries
                .lock()
                .expect("no call panicked")
                .push(query.clone());
            let limit = query.limit.into_iter().chain(self.max_num_pairs).min();
            Ok(AggregatorMapPage::collect(
                &AggregatorMapQuery { limit, ..query },
                pairs,
                num_keys,
            ))
        }
    }

    fn create_key(values: &[Option<&str>]) -> Vec<u8> {
        let values: Vec<_> = values
            .iter()
            .map(|value| value.map(str::as_bytes))
            .collect();
        shorten(&columns(&values))
    }

    fn create_query(
        group_by: &[&str],
        aggregates: &[&str],
        order_by: Option<(usize, bool)>,
        limit: u64,
    ) -> GroupQuery {
        let path = |path: &str| NonEmptyString::from_string(path.to_owned());
        GroupQuery::new(
            SearchQuery {
                datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                    .expect("there is a dataset"),
                query_string: path("*"),
                time_range: TimeRange::default(),
                ignore_case: false,
            },
            group_by.iter().copied().map(path).collect(),
            aggregates
                .iter()
                .map(|aggregate| match *aggregate {
                    "*" => GroupAggregate::CountAll,
                    "sum" => GroupAggregate::Sum(path("x")),
                    distinct => GroupAggregate::CountDistinct(path(distinct)),
                })
                .collect(),
            order_by.map(|(aggregate, descending)| OrderBy {
                aggregate,
                descending,
            }),
            NonZeroU64::new(limit),
            AggregationEngine::DataFusion,
        )
        .expect("the query is valid")
    }

    #[tokio::test]
    async fn one_map_is_ordered_and_limited_by_spider() -> anyhow::Result<()> {
        let count: &[(&[Option<&str>], i64)] = &[
            (&[Some("b")], 5),
            (&[Some("a")], 5),
            (&[None], 5),
            (&[Some("")], 7),
            (&[Some("z")], 0),
        ];
        let spider = MockSpider::new(&[count]);
        let ascending = PairOrder::KeyAscending;
        let descending = PairOrder::ValueDescending;
        for (order_by, limit, expected_rows, expected_queries) in [
            (
                Some((0, true)),
                3,
                &[r#"["","7"]"#, r#"[null,"5"]"#, r#"["a","5"]"#][..],
                vec![(descending, Some(3), false)],
            ),
            (
                Some((0, false)),
                2,
                &[r#"["z","0"]"#, r#"[null,"5"]"#],
                vec![(ascending, None, false)],
            ),
            (
                None,
                2,
                &[r#"[null,"5"]"#, r#"["","7"]"#],
                vec![(ascending, Some(2), false)],
            ),
            (
                None,
                0,
                &[
                    r#"[null,"5"]"#,
                    r#"["","7"]"#,
                    r#"["a","5"]"#,
                    r#"["b","5"]"#,
                    r#"["z","0"]"#,
                ],
                vec![(ascending, None, false)],
            ),
            (
                Some((0, true)),
                1025,
                &[
                    r#"["","7"]"#,
                    r#"[null,"5"]"#,
                    r#"["a","5"]"#,
                    r#"["b","5"]"#,
                    r#"["z","0"]"#,
                ],
                vec![(ascending, None, false)],
            ),
        ] {
            let query = create_query(&["g"], &["*"], order_by, limit);
            assert_eq!(spider.read(&query).await?, expected_rows);
            assert_eq!(spider.queries(), expected_queries);
        }

        let spider = MockSpider {
            max_num_pairs: Some(2),
            ..MockSpider::new(&[count])
        };
        for (limit, expected_limits) in [
            (0, vec![None; 3]),
            (4, vec![Some(4), Some(2)]),
            (3, vec![Some(3), Some(1)]),
            (9, vec![Some(9), Some(7), Some(5)]),
        ] {
            let query = create_query(&["g"], &["*"], None, limit);
            let num_rows = if 0 == limit { 5 } else { limit.min(5) };
            assert_eq!(spider.read(&query).await?.len() as u64, num_rows);
            let limits: Vec<_> = spider
                .queries()
                .into_iter()
                .map(|(_, limit, _)| limit)
                .collect();
            assert_eq!(limits, expected_limits);
        }
        Ok(())
    }

    #[tokio::test]
    async fn several_maps_are_joined() -> anyhow::Result<()> {
        let sum: &[(&[Option<&str>], i64)] = &[(&[None], -3), (&[Some("a")], 0), (&[Some("b")], 0)];
        let count: &[(&[Option<&str>], i64)] =
            &[(&[None], 2), (&[Some("a")], 0), (&[Some("b")], 1)];
        let distinct: &[(&[Option<&str>], i64)] = &[
            (&[None, None], 9),
            (&[None, Some("")], 9),
            (&[None, Some("x")], 9),
            (&[Some("a"), None], 9),
            (&[Some("b"), Some("x")], 0),
        ];
        let spider = MockSpider::new(&[sum, count, distinct]);
        for (order_by, limit, expected) in [
            (
                None,
                0,
                &[
                    r#"[null,"-3","2"]"#,
                    r#"["a",null,"0"]"#,
                    r#"["b","0","1"]"#,
                ][..],
            ),
            (None, 1, &[r#"[null,"-3","2"]"#]),
            (
                Some((0, true)),
                0,
                &[
                    r#"["b","0","1"]"#,
                    r#"[null,"-3","2"]"#,
                    r#"["a",null,"0"]"#,
                ],
            ),
            (
                Some((0, false)),
                0,
                &[
                    r#"[null,"-3","2"]"#,
                    r#"["b","0","1"]"#,
                    r#"["a",null,"0"]"#,
                ],
            ),
            (
                Some((1, true)),
                2,
                &[r#"[null,"-3","2"]"#, r#"["b","0","1"]"#],
            ),
        ] {
            let query = create_query(&["g"], &["sum", "d"], order_by, limit);
            assert_eq!(spider.read(&query).await?, expected);
        }

        let query = create_query(&["g"], &["sum"], None, 0);
        for other in [&count[..2], &[count[0], count[1], (&[Some("c")], 1)]] {
            let error = MockSpider::new(&[sum, other])
                .read(&query)
                .await
                .expect_err("the keys differ");
            assert!(
                matches!(error, Error::GroupTable(GroupTableError::DifferentKeys)),
                "{error:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn query_without_keys_has_one_row() -> anyhow::Result<()> {
        let keys: &[(&[Option<&str>], i64)] = &[(&[Some("")], 1), (&[Some("a")], 4)];
        let spider = MockSpider::new(&[keys]);
        let query = create_query(&[], &["d"], None, 0);
        assert_eq!(spider.read(&query).await?, [r#"["2"]"#]);
        assert_eq!(spider.queries(), [(PairOrder::KeyAscending, Some(0), true)]);

        let query = create_query(&[], &["d", "*", "sum", "e"], Some((0, true)), 3);
        let spider = MockSpider::new(&[keys, &[(&[], 6)], &[(&[], 0)], &[(&[], 1)], &[]]);
        assert_eq!(spider.read(&query).await?, [r#"["2","6","0","0"]"#]);
        let spider = MockSpider::new(&[&[] as &[_]; 5]);
        assert_eq!(spider.read(&query).await?, [r#"["0","0",null,"0"]"#]);

        let table = read_group_table(&EmptyMaps, &query).await?;
        assert_eq!(
            table.rows,
            [[
                GroupValue::Integer(0),
                GroupValue::Integer(0),
                GroupValue::Null,
                GroupValue::Integer(0),
            ]]
        );
        let names: Vec<_> = table.columns.iter().map(|column| &column.name).collect();
        assert_eq!(
            names,
            [
                "count(distinct d)",
                "count(*)",
                "sum(x)",
                "count(distinct e)"
            ]
        );
        let query = create_query(&["g"], &["*", "d"], None, 0);
        assert_eq!(
            read_group_table(&EmptyMaps, &query).await?.rows,
            <[Vec<_>; 0]>::default()
        );
        Ok(())
    }

    #[test]
    fn keys_are_split_into_their_values() -> anyhow::Result<()> {
        let values = [
            None,
            Some(""),
            Some("\0"),
            Some("a\0b\0"),
            Some("\u{1}"),
            Some("ä"),
        ];
        for first in values {
            for second in values {
                let expected = [first, second].map(|value| {
                    value.map_or(GroupValue::Null, |text| GroupValue::Text(text.to_owned()))
                });
                assert_eq!(split_key(&create_key(&[first, second]), 2)?, expected);
            }
        }
        for (key, num_values) in [
            (&b"a"[..], 1),
            (b"a\0", 1),
            (b"\0\0", 1),
            (b"\0\0\0", 1),
            (b"a\0\x02", 1),
            (b"a\0\x01", 2),
            (b"a\0\x01", 0),
            (b"a\0\x01b", 1),
            (b"", 1),
        ] {
            assert_eq!(
                split_key(key, num_values),
                Err(GroupTableError::InvalidKey),
                "{key:?}"
            );
        }
        assert_eq!(
            split_key(b"\xff\0\x01", 1),
            Err(GroupTableError::InvalidUtf8)
        );
        Ok(())
    }

    #[test]
    fn shortened_values_are_marked() -> anyhow::Result<()> {
        let hash = |key: &[u8]| -> String {
            key[MAX_KEY - HASH_LENGTH..]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        for (first, second, expected_first, expected_second) in [
            ("a".repeat(1500), "b", "a".repeat(968), Some("")),
            ("a".repeat(967), &"b".repeat(100), "a".repeat(967), Some("")),
            (
                "a".repeat(966) + "ä€",
                &"b".repeat(100),
                "a".repeat(966) + "ä",
                Some(""),
            ),
            (
                "a".repeat(960),
                &"\0".repeat(100),
                "a".repeat(960),
                Some("\0\0\0"),
            ),
            ("ab".to_owned(), &"ä".repeat(500), "ab".to_owned(), None),
        ] {
            let key = create_key(&[Some(&first), Some(second)]);
            assert_eq!(key.len(), MAX_KEY);
            let values = split_key(&key, 2)?;
            let is_first_whole = first == expected_first && first.len() < 966;
            assert_eq!(
                values[0],
                if is_first_whole {
                    GroupValue::Text(expected_first)
                } else {
                    GroupValue::Shortened {
                        shortened: expected_first,
                        sha256: hash(&key),
                    }
                }
            );
            let expected_second =
                expected_second.map_or_else(|| "ä".repeat(482), ToOwned::to_owned);
            assert_eq!(
                values[1],
                GroupValue::Shortened {
                    shortened: expected_second,
                    sha256: hash(&key),
                }
            );
        }
        Ok(())
    }

    #[test]
    fn distinct_values_are_counted_only_if_their_group_is_known() -> anyhow::Result<()> {
        let group = "g".repeat(960);
        let long = "x".repeat(2000);
        let mut pairs: Vec<Pair> = [
            [Some(group.as_str()), None],
            [Some(&group), Some("d")],
            [Some(&group), Some(&long)],
            [Some(&group), Some(&long[1..])],
            [Some("h"), Some(&long)],
            [Some("i"), None],
        ]
        .map(|key| (create_key(&key), 1))
        .into();
        pairs.sort_unstable();
        assert_eq!(
            count_by_group(pairs, 1)?,
            [
                (create_key(&[Some(&group)]), 3),
                (create_key(&[Some("h")]), 1),
                (create_key(&[Some("i")]), 0),
            ]
        );

        let key = create_key(&[Some(&long), Some("d")]);
        assert_eq!(
            count_by_group(vec![(key, 1)], 1),
            Err(GroupTableError::KeyTooLong)
        );
        Ok(())
    }
}
