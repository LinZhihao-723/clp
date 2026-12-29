//! The interface of an engine.

use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;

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

/// What the engine's part of aggregating an archive took, by `CLOCK_MONOTONIC_RAW`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineStats {
    pub num_rows_matched: u64,

    /// Evaluating the conditions and copying the matching rows. 0 if the engine doesn't do this in
    /// a step of its own.
    pub filter_nanos: u64,

    pub aggregation_nanos: u64,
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
