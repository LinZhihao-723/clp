//! A simple evaluation of a query, one row after the other.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;

use super::Case;
use super::memory_reader::Table;
use super::memory_reader::Values;
use crate::ColumnType;
use crate::Comparison;
use crate::Condition;

/// # Returns
///
/// The aggregates and the number of matching rows, or [`None`] if a sum overflows.
pub fn aggregate(case: &Case) -> Option<(Vec<AggregateValue>, u64)> {
    let mut matches = Vec::new();
    for table in &case.tables {
        for row in 0..table.num_rows {
            let is_match = case.conditions[table.condition]
                .as_ref()
                .is_none_or(|condition| is_true(condition, table, row));
            if is_match {
                matches.push((table, row));
            }
        }
    }
    let values = case
        .aggregates
        .iter()
        .map(|aggregate| {
            let Some(column) = aggregate.column else {
                return Some(AggregateValue::Int64(i64::try_from(matches.len()).ok()?));
            };
            let values: Vec<_> = matches
                .iter()
                .filter_map(|(table, row)| value(table, column, *row))
                .collect();
            Some(match aggregate.function {
                AggregateFunction::Count => {
                    AggregateValue::Int64(i64::try_from(values.len()).ok()?)
                }
                AggregateFunction::Sum => sum(&values)?,
                AggregateFunction::Min => values
                    .into_iter()
                    .reduce(|min, value| match compare(value, min) {
                        Ordering::Less => value,
                        Ordering::Equal | Ordering::Greater => min,
                    })
                    .unwrap_or(AggregateValue::Null),
                AggregateFunction::Max => values
                    .into_iter()
                    .reduce(|max, value| match compare(value, max) {
                        Ordering::Greater => value,
                        Ordering::Equal | Ordering::Less => max,
                    })
                    .unwrap_or(AggregateValue::Null),
            })
        })
        .collect::<Option<_>>()?;
    Some((values, matches.len() as u64))
}

/// # Returns
///
/// The counts and sums of each group of `keys` and the number of matching rows, or [`None`] if a
/// sum overflows.
pub fn group(case: &Case, keys: &[usize]) -> Option<(super::Groups, u64)> {
    let integer = |table: &Table, column: usize, row| match value(table, column, row) {
        None => None,
        Some(AggregateValue::Int64(value)) => Some(value),
        Some(value) => panic!("{value:?} isn't an integer"),
    };
    let mut groups = BTreeMap::new();
    let mut num_matches = 0;
    for table in &case.tables {
        for row in 0..table.num_rows {
            let is_match = case.conditions[table.condition]
                .as_ref()
                .is_none_or(|condition| is_true(condition, table, row));
            if !is_match {
                continue;
            }
            num_matches += 1;
            let key: Vec<_> = keys
                .iter()
                .map(|column| integer(table, *column, row))
                .collect();
            let values = groups.entry(key).or_insert_with(|| {
                case.aggregates
                    .iter()
                    .map(|aggregate| {
                        (AggregateFunction::Count == aggregate.function).then_some(0_i64)
                    })
                    .collect::<Vec<_>>()
            });
            for (sum, aggregate) in values.iter_mut().zip(&case.aggregates) {
                let value = aggregate
                    .column
                    .map_or(Some(1), |column| integer(table, column, row));
                let Some(value) = value else {
                    continue;
                };
                let value = match aggregate.function {
                    AggregateFunction::Count => 1,
                    _ => value,
                };
                *sum = Some(sum.unwrap_or(0).checked_add(value)?);
            }
        }
    }
    Some((groups, num_matches))
}

/// # Returns
///
/// Whether the loop has to support the case.
pub fn is_supported_by_loop(case: &Case) -> bool {
    fn is_supported(condition: &Condition, columns: &[ColumnType]) -> bool {
        match condition {
            Condition::And(operands) | Condition::Or(operands) => operands
                .iter()
                .all(|operand| is_supported(operand, columns)),
            Condition::CompareInteger { column, .. } => ColumnType::Int64 == columns[*column],
            Condition::Not(_) | Condition::Float64Range { .. } => false,
        }
    }

    case.aggregates
        .iter()
        .filter_map(|aggregate| aggregate.column)
        .all(|column| ColumnType::Int64 == case.columns[column])
        && case
            .conditions
            .iter()
            .flatten()
            .all(|condition| is_supported(condition, &case.columns))
}

/// # Returns
///
/// Whether both values are the same, with the same sign of zeros. All NaNs are the same.
pub fn is_same_value(left: AggregateValue, right: AggregateValue) -> bool {
    match (left, right) {
        (AggregateValue::Float64(left), AggregateValue::Float64(right)) => {
            left.to_bits() == right.to_bits() || (left.is_nan() && right.is_nan())
        }
        _ => left == right,
    }
}

fn value(table: &Table, column: usize, row: usize) -> Option<AggregateValue> {
    table.columns[column].as_ref().map(|values| match values {
        Values::Int64(values) => AggregateValue::Int64(values[row]),
        Values::Float64(values) => AggregateValue::Float64(values[row]),
        Values::Boolean(values) => AggregateValue::Int64(i64::from(values[row])),
    })
}

fn is_true(condition: &Condition, table: &Table, row: usize) -> bool {
    match condition {
        Condition::And(operands) => operands.iter().all(|operand| is_true(operand, table, row)),
        Condition::Or(operands) => operands.iter().any(|operand| is_true(operand, table, row)),
        Condition::Not(operand) => !is_true(operand, table, row),
        Condition::CompareInteger {
            column,
            comparison,
            value: operand,
        } => {
            let Some(AggregateValue::Int64(value)) = value(table, *column, row) else {
                panic!("the table must have the integer");
            };
            match comparison {
                Comparison::Eq => value == *operand,
                Comparison::Ne => value != *operand,
                Comparison::Lt => value < *operand,
                Comparison::Le => value <= *operand,
                Comparison::Gt => value > *operand,
                Comparison::Ge => value >= *operand,
            }
        }
        Condition::Float64Range { column, low, high } => {
            let Some(AggregateValue::Float64(value)) = value(table, *column, row) else {
                panic!("the table must have the number");
            };
            *low <= value && value <= *high
        }
    }
}

fn sum(values: &[AggregateValue]) -> Option<AggregateValue> {
    let mut sum = AggregateValue::Null;
    for value in values {
        sum = match (sum, *value) {
            (AggregateValue::Null, AggregateValue::Float64(value)) => {
                AggregateValue::Float64(0.0 + value)
            }
            (AggregateValue::Null, value) => value,
            (AggregateValue::Int64(sum), AggregateValue::Int64(value)) => {
                AggregateValue::Int64(i64::try_from(i128::from(sum) + i128::from(value)).ok()?)
            }
            (AggregateValue::Float64(sum), AggregateValue::Float64(value)) => {
                AggregateValue::Float64(sum + value)
            }
            _ => panic!("a column has one type"),
        };
    }
    Some(sum)
}

fn compare(left: AggregateValue, right: AggregateValue) -> Ordering {
    match (left, right) {
        (AggregateValue::Int64(left), AggregateValue::Int64(right)) => left.cmp(&right),
        (AggregateValue::Float64(left), AggregateValue::Float64(right)) => left
            .partial_cmp(&right)
            .unwrap_or_else(|| left.is_nan().cmp(&right.is_nan())),
        _ => panic!("a column has one type"),
    }
}
