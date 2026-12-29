//! The interface of an engine.

use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;

use crate::ColumnType;
use crate::ReadError;
use crate::SharedTableReader;

/// Filters and aggregates the rows of an archive.
pub trait Engine {
    /// Aggregates the rows that match the conditions of their tables. All arrays of the reader have
    /// been dropped when this returns.
    ///
    /// The values follow the rules of Presto:
    ///
    /// * A count without rows is 0, and any other aggregate without values is NULL.
    /// * Integers are added up in the order of the rows, and a sum that leaves the range of [`i64`]
    ///   on the way is an error.
    /// * NaN is larger than any other number, and all NaNs are equal. `-0.0` equals `0.0`, and the
    ///   first of equal values is the minimum and the maximum.
    ///
    /// # Returns
    ///
    /// The value of each aggregate on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Read`] if the reader fails.
    /// * [`EngineError::Overflow`] if a sum of integers is outside the range of [`i64`].
    /// * [`EngineError::Unsupported`] if the engine doesn't support an aggregate or a condition.
    /// * [`EngineError::Internal`] if the engine fails otherwise.
    fn aggregate(
        &self,
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<EngineOutput, EngineError>;

    /// Groups the rows that match the conditions of their tables by the values of `keys`, which are
    /// indices into [`TableReader::columns`], and aggregates each group. NULL is a key like any
    /// other. All arrays of the reader have been dropped when this returns.
    ///
    /// The values follow the same rules as those of [`Self::aggregate`].
    ///
    /// # Returns
    ///
    /// The groups in any order on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * The same as those of [`Self::aggregate`].
    ///
    /// [`TableReader::columns`]: crate::TableReader::columns
    fn group(
        &self,
        _keys: &[usize],
        _aggregates: &[BoundAggregate],
        _reader: &SharedTableReader,
    ) -> Result<GroupOutput, EngineError> {
        Err(EngineError::Unsupported(
            "the engine can't group rows".to_owned(),
        ))
    }
}

/// An aggregate over a column of a [`TableReader`].
///
/// [`TableReader`]: crate::TableReader
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoundAggregate {
    pub function: AggregateFunction,

    /// The index into [`TableReader::columns`], or [`None`] for the number of rows.
    ///
    /// [`TableReader::columns`]: crate::TableReader::columns
    pub column: Option<usize>,
}

/// What an engine computed for an archive.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineOutput {
    /// The value of each aggregate, in the order of the aggregates.
    pub values: Vec<AggregateValue>,

    pub stats: EngineStats,
}

/// The groups that an engine computed for an archive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupOutput {
    /// For each key, its value in each group.
    pub keys: Vec<Vec<Option<i64>>>,

    /// For each aggregate, its value in each group. [`None`] is NULL.
    pub values: Vec<Vec<Option<i64>>>,

    pub stats: EngineStats,
}

/// What the engine's part of aggregating an archive took, by `CLOCK_MONOTONIC_RAW`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineStats {
    pub num_rows_matched: u64,

    /// Evaluating the conditions and copying the matching rows. 0 if the engine doesn't do this in
    /// a step of its own.
    pub filter_nanos: u64,

    pub aggregation_nanos: u64,
}

/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Unsupported`] if there are no keys, or if [`Engine::group`] can't use a key or
///   an aggregate, whatever the engine.
pub fn check_groups(
    keys: &[usize],
    aggregates: &[BoundAggregate],
    columns: &[ColumnType],
) -> Result<(), EngineError> {
    let is_integer = |column: usize| Some(&ColumnType::Int64) == columns.get(column);
    let is_supported = !keys.is_empty()
        && keys.iter().copied().all(is_integer)
        && aggregates
            .iter()
            .all(|BoundAggregate { function, column }| match function {
                AggregateFunction::Count => column.is_none_or(is_integer),
                AggregateFunction::Sum => column.is_some_and(is_integer),
                AggregateFunction::Min | AggregateFunction::Max => false,
            });
    if is_supported {
        Ok(())
    } else {
        Err(EngineError::Unsupported(format!(
            "can't compute {aggregates:?} for groups by {keys:?} of the columns {columns:?}"
        )))
    }
}

/// An error aggregating an archive.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Read(#[from] ReadError),

    #[error("NUMERIC_OVERFLOW: a sum is outside the range of a 64-bit integer")]
    Overflow,

    #[error("UNSUPPORTED: {0}")]
    Unsupported(String),

    #[error("INTERNAL: {0}")]
    Internal(String),
}
