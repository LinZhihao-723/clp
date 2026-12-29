//! The conditions that select the rows of a table.

/// A condition on the columns of a table. It only refers to columns that the table has, so it is
/// never NULL.
///
/// Columns are indices into [`TableReader::columns`], so equal conditions of different tables are
/// equal values.
///
/// [`TableReader::columns`]: crate::TableReader::columns
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    /// Has at least two operands.
    And(Vec<Self>),

    /// Has at least two operands.
    Or(Vec<Self>),

    Not(Box<Self>),

    /// The column has the type [`ColumnType::Int64`], or [`ColumnType::Boolean`] with 0 or 1 as the
    /// value.
    ///
    /// [`ColumnType::Boolean`]: crate::ColumnType::Boolean
    /// [`ColumnType::Int64`]: crate::ColumnType::Int64
    CompareInteger {
        column: usize,
        comparison: Comparison,
        value: i64,
    },

    /// `low <= column && column <= high` as Rust compares [`f64`]s: NaN is in no range, and `-0.0`
    /// equals `0.0`. Neither bound is NaN. The column has the type [`ColumnType::Float64`].
    ///
    /// [`ColumnType::Float64`]: crate::ColumnType::Float64
    Float64Range {
        column: usize,
        low: f64,
        high: f64,
    },
}

/// An operator that compares a column with a value on its right.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
