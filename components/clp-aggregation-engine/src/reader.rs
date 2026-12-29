//! The interface for reading the tables of an archive.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use arrow_array::ArrayRef;

use crate::Condition;

/// A [`TableReader`] whose caller can still get the statistics after an engine has used it.
pub type SharedTableReader = Arc<Mutex<dyn TableReader>>;

/// Reads the tables of an archive that can contain matches, one after the other.
pub trait TableReader: Send {
    /// # Returns
    ///
    /// The types of the requested columns, followed by those that only conditions need.
    fn columns(&self) -> &[ColumnType];

    /// # Returns
    ///
    /// The distinct conditions of all tables. [`None`] matches every row.
    fn conditions(&self) -> &[Option<Condition>];

    /// Reads the next rows, at most `max_num_rows`. All of them belong to the same table.
    ///
    /// The arrays of all earlier batches must have been dropped, since their memory may be reused
    /// for the next table.
    ///
    /// # Returns
    ///
    /// The rows on success, or [`None`] at the end of the archive.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if the rows can't be read, or if arrays of earlier batches are in the way.
    fn next_batch(&mut self, max_num_rows: NonZeroUsize) -> Result<Option<TableBatch>, ReadError>;

    fn stats(&self) -> ReaderStats;
}

/// Consecutive rows of one table, which the table's condition hasn't filtered yet.
#[derive(Clone, Debug)]
pub struct TableBatch {
    /// At least 1.
    pub num_rows: usize,

    /// The index into [`TableReader::conditions`].
    pub condition: usize,

    /// The values of each of [`TableReader::columns`], without NULLs, or [`None`] if the table
    /// doesn't have the column.
    pub columns: Vec<Option<ArrayRef>>,
}

/// The type of a column's values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnType {
    /// [`arrow_array::Int64Array`]. Timestamps are in Unix epoch nanoseconds.
    Int64,

    /// [`arrow_array::Float64Array`].
    Float64,

    /// [`arrow_array::UInt8Array`] with 0 or 1. Only conditions use this type.
    Boolean,
}

/// An error reading an archive.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{kind}: {message}")]
pub struct ReadError {
    pub kind: ReadErrorKind,
    pub message: String,
}

/// Why an archive can't be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ReadErrorKind {
    #[error("INVALID_ARGUMENT")]
    InvalidArgument,

    #[error("INVALID_QUERY")]
    InvalidQuery,

    #[error("UNSUPPORTED")]
    Unsupported,

    #[error("ARCHIVE_READ")]
    ArchiveRead,

    #[error("OUT_OF_MEMORY")]
    OutOfMemory,

    #[error("INTERNAL")]
    Internal,

    /// Arrays of an earlier batch haven't been dropped.
    #[error("IN_USE")]
    InUse,
}

/// What reading an archive took.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReaderStats {
    pub num_schemas_matched: u64,

    /// Tables that were read.
    pub num_schemas_scanned: u64,

    /// Tables of which only the number of rows was needed.
    pub num_schemas_counted: u64,

    /// Rows of the scanned and counted tables.
    pub num_rows_scanned: u64,

    pub num_batches: u64,

    /// Opening the archive, reading its metadata and matching its schemas.
    pub open_nanos: u64,

    /// Reading and decompressing tables.
    pub table_nanos: u64,

    /// Creating the arrays.
    pub column_nanos: u64,

    /// Values that stayed where they were decompressed.
    pub num_values_viewed: u64,

    pub num_values_copied: u64,
    pub num_table_bytes_decompressed: u64,

    /// Compressed bytes.
    pub num_table_bytes_read: u64,
}
