//! An engine that is a plain loop over the values.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::PoisonError;

use arrow_array::Array;
use arrow_array::Int64Array;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;

use crate::BoundAggregate;
use crate::ColumnType;
use crate::Comparison;
use crate::Condition;
use crate::Engine;
use crate::EngineError;
use crate::EngineOutput;
use crate::EngineStats;
use crate::GroupOutput;
use crate::RawInstant;
use crate::SharedTableReader;
use crate::TableBatch;
use crate::accumulate::SumOverflow;
use crate::accumulate::add_integers;
use crate::engine::check_groups;

/// A plain loop over the values. It only supports 64-bit integers, including timestamps, and
/// conditions without [`Condition::Not`].
#[derive(Clone, Copy, Debug)]
pub struct LoopEngine {
    max_batch_rows: NonZeroUsize,
}

impl LoopEngine {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// An engine that reads at most `max_batch_rows` rows at once.
    #[must_use]
    pub const fn new(max_batch_rows: NonZeroUsize) -> Self {
        Self { max_batch_rows }
    }
}

impl Default for LoopEngine {
    fn default() -> Self {
        const MAX_BATCH_ROWS: NonZeroUsize = NonZeroUsize::new(1 << 20).expect("it isn't 0");
        Self::new(MAX_BATCH_ROWS)
    }
}

impl Engine for LoopEngine {
    fn aggregate(
        &self,
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<EngineOutput, EngineError> {
        let start = RawInstant::now();
        let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
        let conditions = reader.conditions().to_vec();
        for condition in conditions.iter().flatten() {
            check_condition(condition, reader.columns())?;
        }
        let mut accumulators = aggregates
            .iter()
            .map(|aggregate| Accumulator::new(*aggregate, reader.columns()))
            .collect::<Result<Vec<_>, _>>()?;

        let mut num_rows_matched = 0;
        let mut read_nanos = 0;
        loop {
            let read_start = RawInstant::now();
            let batch = reader.next_batch(self.max_batch_rows);
            read_nanos += read_start.elapsed_nanos();
            let Some(batch) = batch? else {
                break;
            };
            let condition = conditions.get(batch.condition).ok_or_else(|| {
                EngineError::Internal(format!("there is no condition {}", batch.condition))
            })?;
            num_rows_matched += aggregate_batch(&batch, condition.as_ref(), &mut accumulators)?;
        }
        drop(reader);

        Ok(EngineOutput {
            values: accumulators
                .iter()
                .map(Accumulator::value)
                .collect::<Result<_, _>>()?,
            stats: EngineStats {
                num_rows_matched,
                filter_nanos: 0,
                aggregation_nanos: start.elapsed_nanos().saturating_sub(read_nanos),
            },
        })
    }

    fn group(
        &self,
        keys: &[usize],
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<GroupOutput, EngineError> {
        let start = RawInstant::now();
        let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
        check_groups(keys, aggregates, reader.columns())?;
        let conditions = reader.conditions().to_vec();
        for condition in conditions.iter().flatten() {
            check_condition(condition, reader.columns())?;
        }

        let mut groups = Groups {
            indices: HashMap::new(),
            keys: vec![Vec::new(); keys.len()],
            values: vec![Vec::new(); aggregates.len()],
        };
        let mut num_rows_matched = 0;
        let mut read_nanos = 0;
        loop {
            let read_start = RawInstant::now();
            let batch = reader.next_batch(self.max_batch_rows);
            read_nanos += read_start.elapsed_nanos();
            let Some(batch) = batch? else {
                break;
            };
            let condition = conditions.get(batch.condition).ok_or_else(|| {
                EngineError::Internal(format!("there is no condition {}", batch.condition))
            })?;
            num_rows_matched += groups.add(keys, aggregates, &batch, condition.as_ref())?;
        }
        drop(reader);

        Ok(GroupOutput {
            keys: groups.keys,
            values: groups.values,
            stats: EngineStats {
                num_rows_matched,
                filter_nanos: 0,
                aggregation_nanos: start.elapsed_nanos().saturating_sub(read_nanos),
            },
        })
    }
}

/// The groups of the rows so far.
struct Groups {
    indices: HashMap<Vec<Option<i64>>, usize>,

    /// For each key, its value in each group.
    keys: Vec<Vec<Option<i64>>>,

    /// For each aggregate, its value in each group.
    values: Vec<Vec<Option<i64>>>,
}

impl Groups {
    /// Adds the matching rows of `batch`.
    ///
    /// # Returns
    ///
    /// The number of matching rows on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Overflow`] if a value leaves the range of [`i64`].
    ///
    /// ## Forwarded from calls
    ///
    /// * [`integers`]'s errors.
    /// * [`select_rows`]'s errors.
    fn add(
        &mut self,
        keys: &[usize],
        aggregates: &[BoundAggregate],
        batch: &TableBatch,
        condition: Option<&Condition>,
    ) -> Result<u64, EngineError> {
        let columns = batch
            .columns
            .iter()
            .map(|column| {
                column
                    .as_ref()
                    .map(|column| integers(column.as_ref(), batch.num_rows))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut num_rows_matched = 0;
        let mut is_selected = [true; CHUNK_ROWS];
        let mut key = vec![None; keys.len()];
        for begin in (0..batch.num_rows).step_by(CHUNK_ROWS) {
            let end = batch.num_rows.min(begin + CHUNK_ROWS);
            let is_selected = &mut is_selected[..end - begin];
            if let Some(condition) = condition {
                select_rows(condition, &columns, begin, is_selected)?;
            }
            for row in (begin..end).filter(|row| is_selected[row - begin]) {
                num_rows_matched += 1;
                for (value, column) in key.iter_mut().zip(keys) {
                    *value = columns[*column].map(|values| values[row]);
                }
                let group = if let Some(group) = self.indices.get(&key) {
                    *group
                } else {
                    let group = self.indices.len();
                    self.indices.insert(key.clone(), group);
                    for (values, value) in self.keys.iter_mut().zip(&key) {
                        values.push(*value);
                    }
                    for (values, aggregate) in self.values.iter_mut().zip(aggregates) {
                        values.push((AggregateFunction::Count == aggregate.function).then_some(0));
                    }
                    group
                };
                for (values, BoundAggregate { function, column }) in
                    self.values.iter_mut().zip(aggregates)
                {
                    let value = match column {
                        None => Some(1),
                        Some(column) => columns[*column].map(|values| {
                            if AggregateFunction::Count == *function {
                                1
                            } else {
                                values[row]
                            }
                        }),
                    };
                    if let Some(value) = value {
                        let sum = values[group].unwrap_or_default().checked_add(value);
                        values[group] = Some(sum.ok_or(EngineError::Overflow)?);
                    }
                }
            }
        }
        Ok(num_rows_matched)
    }
}

/// The number of rows for which a condition is evaluated at once.
const CHUNK_ROWS: usize = 2048;

/// The state of an aggregate.
struct Accumulator {
    function: AggregateFunction,
    column: Option<usize>,
    num_values: usize,

    /// The sum, minimum or maximum of the values. Unused if there are none.
    value: i64,
}

impl Accumulator {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The state without rows on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Unsupported`] if the aggregate isn't a count of all rows or an aggregate of
    ///   integers.
    fn new(aggregate: BoundAggregate, columns: &[ColumnType]) -> Result<Self, EngineError> {
        let BoundAggregate { function, column } = aggregate;
        let is_supported = column.map_or(AggregateFunction::Count == function, |column| {
            Some(&ColumnType::Int64) == columns.get(column)
        });
        if !is_supported {
            return Err(EngineError::Unsupported(format!(
                "the loop can't compute the {function} of {:?}",
                column.map(|column| columns.get(column))
            )));
        }
        Ok(Self {
            function,
            column,
            num_values: 0,
            value: match function {
                AggregateFunction::Count | AggregateFunction::Sum => 0,
                AggregateFunction::Min => i64::MAX,
                AggregateFunction::Max => i64::MIN,
            },
        })
    }

    /// Adds the selected ones of `values`.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`add_integers`]'s errors.
    fn add_selected(
        &mut self,
        values: &[i64],
        is_selected: &[bool],
        num_selected: usize,
    ) -> Result<(), SumOverflow> {
        let select = |other: i64| {
            values
                .iter()
                .zip(is_selected)
                .map(move |(value, is_selected)| if *is_selected { *value } else { other })
        };
        self.num_values += num_selected;
        match self.function {
            AggregateFunction::Count => {}
            AggregateFunction::Sum => {
                self.value = add_integers(self.value, select(0), values.len())?;
            }
            AggregateFunction::Min => self.value = select(i64::MAX).fold(self.value, i64::min),
            AggregateFunction::Max => self.value = select(i64::MIN).fold(self.value, i64::max),
        }
        Ok(())
    }

    /// Adds all `values`.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`add_integers`]'s errors.
    fn add_all(&mut self, values: &[i64]) -> Result<(), SumOverflow> {
        let all = values.iter().copied();
        self.num_values += values.len();
        match self.function {
            AggregateFunction::Count => {}
            AggregateFunction::Sum => self.value = add_integers(self.value, all, values.len())?,
            AggregateFunction::Min => self.value = all.fold(self.value, i64::min),
            AggregateFunction::Max => self.value = all.fold(self.value, i64::max),
        }
        Ok(())
    }

    /// # Returns
    ///
    /// The value of the aggregate on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Overflow`] if a count is too large.
    fn value(&self) -> Result<AggregateValue, EngineError> {
        Ok(match self.function {
            AggregateFunction::Count => AggregateValue::Int64(
                i64::try_from(self.num_values).map_err(|_| EngineError::Overflow)?,
            ),
            _ if 0 == self.num_values => AggregateValue::Null,
            _ => AggregateValue::Int64(self.value),
        })
    }
}

/// Adds the matching rows of `batch` to `accumulators`.
///
/// # Returns
///
/// The number of matching rows on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Overflow`] if a sum leaves the range of [`i64`].
///
/// ## Forwarded from calls
///
/// * [`integers`]'s errors.
/// * [`select_rows`]'s errors.
fn aggregate_batch(
    batch: &TableBatch,
    condition: Option<&Condition>,
    accumulators: &mut [Accumulator],
) -> Result<u64, EngineError> {
    let columns = batch
        .columns
        .iter()
        .map(|column| {
            column
                .as_ref()
                .map(|column| integers(column.as_ref(), batch.num_rows))
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut num_rows_matched = 0;

    let Some(condition) = condition else {
        for accumulator in accumulators {
            match accumulator.column {
                None => accumulator.num_values += batch.num_rows,
                Some(column) => {
                    if let Some(values) = columns[column] {
                        accumulator
                            .add_all(values)
                            .map_err(|SumOverflow| EngineError::Overflow)?;
                    }
                }
            }
        }
        return Ok(batch.num_rows as u64);
    };

    let mut is_selected = [false; CHUNK_ROWS];
    for begin in (0..batch.num_rows).step_by(CHUNK_ROWS) {
        let end = batch.num_rows.min(begin + CHUNK_ROWS);
        let is_selected = &mut is_selected[..end - begin];
        select_rows(condition, &columns, begin, is_selected)?;
        let num_selected = is_selected
            .iter()
            .map(|is_selected| usize::from(*is_selected))
            .sum();
        if 0 == num_selected {
            continue;
        }
        num_rows_matched += num_selected as u64;
        for accumulator in &mut *accumulators {
            match accumulator.column {
                None => accumulator.num_values += num_selected,
                Some(column) => {
                    if let Some(values) = columns[column] {
                        accumulator
                            .add_selected(&values[begin..end], is_selected, num_selected)
                            .map_err(|SumOverflow| EngineError::Overflow)?;
                    }
                }
            }
        }
    }
    Ok(num_rows_matched)
}

/// # Returns
///
/// The values of `column` on success. Columns of other types, which nothing uses, are empty.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if there aren't `num_rows` integers.
fn integers(column: &dyn Array, num_rows: usize) -> Result<&[i64], EngineError> {
    let Some(column) = column.as_any().downcast_ref::<Int64Array>() else {
        return Ok(&[]);
    };
    if num_rows != column.len() || 0 != column.null_count() {
        return Err(EngineError::Internal(format!(
            "a column has {} values, {} of them NULL, for {num_rows} rows",
            column.len(),
            column.null_count()
        )));
    }
    Ok(column.values())
}

/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Unsupported`] if [`select_rows`] can't evaluate `condition`.
fn check_condition(condition: &Condition, columns: &[ColumnType]) -> Result<(), EngineError> {
    match condition {
        Condition::And(operands) | Condition::Or(operands) => operands
            .iter()
            .try_for_each(|operand| check_condition(operand, columns)),
        Condition::CompareInteger { column, .. }
            if Some(&ColumnType::Int64) == columns.get(*column) =>
        {
            Ok(())
        }
        Condition::Not(_) | Condition::CompareInteger { .. } | Condition::Float64Range { .. } => {
            Err(EngineError::Unsupported(format!(
                "the loop can't evaluate the condition {condition:?}"
            )))
        }
    }
}

/// Evaluates `condition` for the rows from `begin` on, and sets `is_selected` for each of them.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if the table doesn't have a column of the condition.
/// * [`EngineError::Unsupported`] if [`check_condition`] doesn't accept the condition.
fn select_rows(
    condition: &Condition,
    columns: &[Option<&[i64]>],
    begin: usize,
    is_selected: &mut [bool],
) -> Result<(), EngineError> {
    let (operands, is_and) = match condition {
        Condition::And(operands) => (operands, true),
        Condition::Or(operands) => (operands, false),
        Condition::CompareInteger {
            column,
            comparison,
            value,
        } => {
            let values = columns.get(*column).copied().flatten().ok_or_else(|| {
                EngineError::Internal("a table lacks a column of its condition".to_owned())
            })?;
            compare(
                &values[begin..begin + is_selected.len()],
                *comparison,
                *value,
                is_selected,
            );
            return Ok(());
        }
        Condition::Not(_) | Condition::Float64Range { .. } => {
            return Err(EngineError::Unsupported(format!("{condition:?}")));
        }
    };

    is_selected.fill(is_and);
    let mut operand_result = [false; CHUNK_ROWS];
    let operand_result = &mut operand_result[..is_selected.len()];
    for operand in operands {
        select_rows(operand, columns, begin, operand_result)?;
        for (is_selected, result) in is_selected.iter_mut().zip(&*operand_result) {
            if is_and {
                *is_selected &= *result;
            } else {
                *is_selected |= *result;
            }
        }
    }
    Ok(())
}

/// Compares each of `values` with `operand`.
fn compare(values: &[i64], comparison: Comparison, operand: i64, results: &mut [bool]) {
    fn set(values: &[i64], results: &mut [bool], predicate: impl Fn(i64) -> bool) {
        for (value, result) in values.iter().zip(results) {
            *result = predicate(*value);
        }
    }

    match comparison {
        Comparison::Eq => set(values, results, |value| value == operand),
        Comparison::Ne => set(values, results, |value| value != operand),
        Comparison::Lt => set(values, results, |value| value < operand),
        Comparison::Le => set(values, results, |value| value <= operand),
        Comparison::Gt => set(values, results, |value| value > operand),
        Comparison::Ge => set(values, results, |value| value >= operand),
    }
}
