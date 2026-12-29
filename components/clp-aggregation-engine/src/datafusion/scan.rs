//! The rows of an archive as a source of `DataFusion`.

use std::fmt::Debug;
use std::fmt::Formatter;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use arrow_array::ArrayRef;
use arrow_array::Int64Array;
use arrow_array::RecordBatch;
use arrow_array::RecordBatchOptions;
use arrow_array::RunArray;
use arrow_array::new_null_array;
use arrow_array::types::Int64Type;
use arrow_schema::DataType;
use arrow_schema::Field;
use arrow_schema::Schema;
use arrow_schema::SchemaRef;
use datafusion_common::DataFusionError;
use datafusion_execution::SendableRecordBatchStream;
use datafusion_execution::TaskContext;
use datafusion_physical_plan::stream::RecordBatchStreamAdapter;
use datafusion_physical_plan::streaming::PartitionStream;

use super::data_type;
use crate::ColumnType;
use crate::Condition;
use crate::RawInstant;
use crate::ReadError;
use crate::ReadErrorKind;
use crate::SharedTableReader;
use crate::TableBatch;

/// The rows that a [`crate::TableReader`] reads. If there is more than one condition, the last
/// column has the index of each row's condition.
///
/// A failure ends the rows, so that `DataFusion` still aggregates those that it has collected, and
/// is kept for [`Self::take_error`].
pub struct Scan {
    schema: SchemaRef,

    /// [`None`] once the rows are being read.
    reader: Mutex<Option<SharedTableReader>>,
    max_batch_rows: NonZeroUsize,
    num_columns: usize,

    /// The columns that each condition needs.
    condition_columns: Arc<[Vec<usize>]>,

    counters: Arc<Counters>,
    error: Arc<Mutex<Option<DataFusionError>>>,
}

impl Scan {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The rows of `reader`, which has the given columns and conditions, in batches of at most
    /// `max_batch_rows`.
    pub fn new(
        reader: SharedTableReader,
        columns: &[ColumnType],
        conditions: &[Option<Condition>],
        max_batch_rows: NonZeroUsize,
    ) -> Self {
        let condition_type = (1 < conditions.len()).then(|| {
            DataType::RunEndEncoded(
                Arc::new(Field::new("run_ends", DataType::Int64, false)),
                Arc::new(Field::new("values", DataType::Int64, true)),
            )
        });
        let fields: Vec<_> = columns
            .iter()
            .copied()
            .map(data_type)
            .chain(condition_type)
            .enumerate()
            .map(|(index, data_type)| Field::new(format!("column_{index}"), data_type, true))
            .collect();
        let condition_columns = conditions
            .iter()
            .map(|condition| {
                let mut columns = Vec::new();
                if let Some(condition) = condition {
                    collect_columns(condition, &mut columns);
                }
                columns
            })
            .collect();
        Self {
            schema: Arc::new(Schema::new(fields)),
            reader: Mutex::new(Some(reader)),
            max_batch_rows,
            num_columns: columns.len(),
            condition_columns,
            counters: Arc::default(),
            error: Arc::default(),
        }
    }

    /// # Returns
    ///
    /// The rows of `reader`, which must have the same columns and conditions as the reader of
    /// `self`, in batches of at most `max_batch_rows`.
    pub fn with_reader(&self, reader: SharedTableReader, max_batch_rows: NonZeroUsize) -> Self {
        Self {
            schema: Arc::clone(&self.schema),
            reader: Mutex::new(Some(reader)),
            max_batch_rows,
            num_columns: self.num_columns,
            condition_columns: Arc::clone(&self.condition_columns),
            counters: Arc::default(),
            error: Arc::default(),
        }
    }

    /// # Returns
    ///
    /// The error that ended the rows early, or [`None`] if all rows were read. Later calls return
    /// [`None`].
    pub fn take_error(&self) -> Option<DataFusionError> {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// # Returns
    ///
    /// The number of rows that were read.
    pub fn num_rows(&self) -> u64 {
        self.counters.num_rows.load(Ordering::Relaxed)
    }

    /// # Returns
    ///
    /// The time that the reader took, by `CLOCK_MONOTONIC_RAW`.
    pub fn read_nanos(&self) -> u64 {
        self.counters.read_nanos.load(Ordering::Relaxed)
    }
}

impl Debug for Scan {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Scan")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl PartitionStream for Scan {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn execute(&self, _context: Arc<TaskContext>) -> SendableRecordBatchStream {
        let reader = self
            .reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let batches = reader.map(|reader| Batches {
            schema: Arc::clone(&self.schema),
            reader,
            max_batch_rows: self.max_batch_rows,
            num_columns: self.num_columns,
            condition_columns: Arc::clone(&self.condition_columns),
            counters: Arc::clone(&self.counters),
            error: Arc::clone(&self.error),
            num_counted_rows: 0,
            counted_condition: 0,
            is_finished: false,
        });
        Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.schema),
            futures::stream::iter(batches.into_iter().flatten().fuse()),
        ))
    }
}

#[derive(Default)]
struct Counters {
    num_rows: AtomicU64,
    read_nanos: AtomicU64,
}

/// An iterator over the batches of a [`Scan`].
struct Batches {
    schema: SchemaRef,
    reader: SharedTableReader,
    max_batch_rows: NonZeroUsize,
    num_columns: usize,
    condition_columns: Arc<[Vec<usize>]>,
    counters: Arc<Counters>,
    error: Arc<Mutex<Option<DataFusionError>>>,

    /// Rows that match without having any of the columns, and that haven't been returned yet.
    num_counted_rows: usize,
    counted_condition: usize,

    /// Whether the reader has no more rows.
    is_finished: bool,
}

impl Batches {
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if `batch` doesn't have what the reader promises.
    fn check(&self, batch: &TableBatch) -> Result<(), DataFusionError> {
        let TableBatch {
            num_rows,
            condition,
            columns,
        } = batch;
        let has_columns = self
            .condition_columns
            .get(*condition)
            .is_some_and(|needed| {
                needed
                    .iter()
                    .all(|column| matches!(columns.get(*column), Some(Some(_))))
            });
        if !has_columns || !(1..=self.max_batch_rows.get()).contains(num_rows) {
            return Err(DataFusionError::External(Box::new(ReadError {
                kind: ReadErrorKind::Internal,
                message: format!(
                    "the reader returned an invalid batch of {num_rows} rows with the condition \
                     {condition}"
                ),
            })));
        }
        Ok(())
    }

    /// # Returns
    ///
    /// The rows of `batch` for `DataFusion` on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`RecordBatch::try_new_with_options`]'s errors.
    fn convert(&self, batch: TableBatch) -> Result<RecordBatch, DataFusionError> {
        let TableBatch {
            num_rows,
            condition,
            columns,
        } = batch;
        let mut arrays: Vec<ArrayRef> = columns
            .into_iter()
            .zip(self.schema.fields())
            .map(|(column, field)| {
                column.unwrap_or_else(|| null_array(field.data_type(), num_rows))
            })
            .collect();
        if 1 < self.condition_columns.len() {
            let to_int64 = |value| i64::try_from(value).unwrap_or(i64::MAX);
            arrays.push(Arc::new(RunArray::<Int64Type>::try_new(
                &Int64Array::from_value(to_int64(num_rows), 1),
                &Int64Array::from_value(to_int64(condition), 1),
            )?));
        }
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            arrays,
            &RecordBatchOptions::new().with_row_count(Some(num_rows)),
        )?)
    }

    /// Keeps `error` for [`Scan::take_error`].
    ///
    /// # Type Parameters
    ///
    /// * `Batch` - The type of a batch.
    ///
    /// # Returns
    ///
    /// The end of the rows.
    fn fail<Batch>(&self, error: DataFusionError) -> Option<Batch> {
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        None
    }

    /// Reads rows until there is something to return.
    ///
    /// # Returns
    ///
    /// The next rows on success, or [`None`] at the end.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`crate::TableReader::next_batch`]'s errors.
    /// * [`Self::check`]'s errors.
    fn read(&mut self) -> Result<Option<TableBatch>, DataFusionError> {
        while self.num_counted_rows < MAX_COUNTED_ROWS {
            let start = RawInstant::now();
            let batch = self
                .reader
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .next_batch(self.max_batch_rows);
            self.counters
                .read_nanos
                .fetch_add(start.elapsed_nanos(), Ordering::Relaxed);
            let Some(batch) = batch.map_err(|error| DataFusionError::External(Box::new(error)))?
            else {
                return Ok(None);
            };
            self.check(&batch)?;
            self.counters
                .num_rows
                .fetch_add(batch.num_rows as u64, Ordering::Relaxed);
            if batch.columns.iter().any(Option::is_some) {
                return Ok(Some(batch));
            }
            self.num_counted_rows += batch.num_rows;
            self.counted_condition = batch.condition;
        }
        Ok(self.take_counted_rows())
    }

    /// # Returns
    ///
    /// At most [`MAX_COUNTED_ROWS`] of the counted rows, or [`None`] if there are none.
    fn take_counted_rows(&mut self) -> Option<TableBatch> {
        let num_rows = self.num_counted_rows.min(MAX_COUNTED_ROWS);
        self.num_counted_rows -= num_rows;
        (0 < num_rows).then(|| TableBatch {
            num_rows,
            condition: self.counted_condition,
            columns: vec![None; self.num_columns],
        })
    }
}

impl Iterator for Batches {
    type Item = Result<RecordBatch, DataFusionError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut batch = None;
        if !self.is_finished {
            batch = self.read().unwrap_or_else(|error| self.fail(error));
            self.is_finished = batch.is_none();
        }
        let batch = batch.or_else(|| self.take_counted_rows())?;
        self.convert(batch)
            .map_or_else(|error| self.fail(error), |batch| Some(Ok(batch)))
    }
}

/// The number of rows without columns that make up a batch.
const MAX_COUNTED_ROWS: usize = 1 << 18;

/// # Returns
///
/// An array of `num_rows` NULLs, which shares its memory with others if it isn't too long.
fn null_array(data_type: &DataType, num_rows: usize) -> ArrayRef {
    static ARRAYS: LazyLock<[ArrayRef; 3]> = LazyLock::new(|| {
        [DataType::Int64, DataType::Float64, DataType::UInt8]
            .map(|data_type| new_null_array(&data_type, MAX_COUNTED_ROWS))
    });

    ARRAYS
        .iter()
        .find(|array| data_type == array.data_type() && num_rows <= array.len())
        .map_or_else(
            || new_null_array(data_type, num_rows),
            |array| array.slice(0, num_rows),
        )
}

/// Adds the columns that `condition` needs to `columns`.
fn collect_columns(condition: &Condition, columns: &mut Vec<usize>) {
    match condition {
        Condition::And(operands) | Condition::Or(operands) => {
            for operand in operands {
                collect_columns(operand, columns);
            }
        }
        Condition::Not(operand) => collect_columns(operand, columns),
        Condition::CompareInteger { column, .. } | Condition::Float64Range { column, .. } => {
            if !columns.contains(column) {
                columns.push(*column);
            }
        }
    }
}
