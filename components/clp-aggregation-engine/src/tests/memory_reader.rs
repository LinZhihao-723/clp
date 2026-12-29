//! A reader of tables in memory.

use std::num::NonZeroUsize;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::ArrayRef;
use arrow_array::Float64Array;
use arrow_array::Int64Array;
use arrow_array::UInt8Array;
use arrow_buffer::Buffer;
use arrow_buffer::ScalarBuffer;

use super::Case;
use crate::ColumnType;
use crate::Condition;
use crate::ReadError;
use crate::ReadErrorKind;
use crate::ReaderStats;
use crate::TableBatch;
use crate::TableReader;

/// The message of a planted failure.
pub const FAILURE: &str = "a table is cut off";

/// The values of a column in a table.
#[derive(Clone, Debug)]
pub enum Values {
    Int64(Vec<i64>),
    Float64(Vec<f64>),
    Boolean(Vec<u8>),
}

impl Values {
    pub fn len(&self) -> usize {
        match self {
            Self::Int64(values) => values.len(),
            Self::Float64(values) => values.len(),
            Self::Boolean(values) => values.len(),
        }
    }
}

/// A table, whose columns are those of its [`Case`].
#[derive(Clone, Debug)]
pub struct Table {
    pub num_rows: usize,
    pub condition: usize,
    pub columns: Vec<Option<Values>>,
}

/// Reads the tables of a [`Case`]. As in the real reader, the arrays are views of the values.
pub struct MemoryReader {
    pub delay: Duration,
    columns: Vec<ColumnType>,
    conditions: Vec<Option<Condition>>,
    tables: Vec<Arc<Table>>,
    next_table: usize,
    next_row: usize,
    failing_table: Option<usize>,
}

impl MemoryReader {
    pub fn new(case: Case, failing_table: Option<usize>) -> Self {
        Self {
            delay: Duration::ZERO,
            columns: case.columns,
            conditions: case.conditions,
            tables: case.tables.into_iter().map(Arc::new).collect(),
            next_table: 0,
            next_row: 0,
            failing_table,
        }
    }

    /// # Returns
    ///
    /// Whether arrays of a table exist.
    pub fn has_arrays(&self) -> bool {
        self.tables.iter().any(|table| 1 < Arc::strong_count(table))
    }
}

impl TableReader for MemoryReader {
    fn columns(&self) -> &[ColumnType] {
        &self.columns
    }

    fn conditions(&self) -> &[Option<Condition>] {
        &self.conditions
    }

    fn next_batch(&mut self, max_num_rows: NonZeroUsize) -> Result<Option<TableBatch>, ReadError> {
        std::thread::sleep(self.delay);
        if 0 == self.next_row && self.has_arrays() {
            return Err(ReadError {
                kind: ReadErrorKind::InUse,
                message: "an array outlives its table".to_owned(),
            });
        }
        if Some(self.next_table) == self.failing_table {
            return Err(ReadError {
                kind: ReadErrorKind::ArchiveRead,
                message: FAILURE.to_owned(),
            });
        }
        let Some(table) = self.tables.get(self.next_table) else {
            return Ok(None);
        };
        let begin = self.next_row;
        let num_rows = max_num_rows.get().min(table.num_rows - begin);
        self.next_row += num_rows;
        if table.num_rows == self.next_row {
            self.next_row = 0;
            self.next_table += 1;
        }
        Ok(Some(TableBatch {
            num_rows,
            condition: table.condition,
            columns: table
                .columns
                .iter()
                .map(|values| {
                    values
                        .as_ref()
                        .map(|values| view(table, values, begin, num_rows))
                })
                .collect(),
        }))
    }

    fn stats(&self) -> ReaderStats {
        ReaderStats::default()
    }
}

/// # Returns
///
/// An array that keeps `table` alive and has some of `values`, which belong to it.
fn view(table: &Arc<Table>, values: &Values, begin: usize, num_rows: usize) -> ArrayRef {
    fn buffer<T>(table: &Arc<Table>, values: &[T]) -> Buffer {
        let address = NonNull::from(values).cast::<u8>();
        // SAFETY: the table owns the values, and nothing changes them.
        unsafe {
            Buffer::from_custom_allocation(address, size_of_val(values), Arc::clone(table) as _)
        }
    }

    // A table with too few values is an error that engines must find.
    let num_rows = num_rows.min(values.len() - begin);
    match values {
        Values::Int64(values) => Arc::new(Int64Array::new(
            ScalarBuffer::new(buffer(table, values), begin, num_rows),
            None,
        )),
        Values::Float64(values) => Arc::new(Float64Array::new(
            ScalarBuffer::new(buffer(table, values), begin, num_rows),
            None,
        )),
        Values::Boolean(values) => Arc::new(UInt8Array::new(
            ScalarBuffer::new(buffer(table, values), begin, num_rows),
            None,
        )),
    }
}
