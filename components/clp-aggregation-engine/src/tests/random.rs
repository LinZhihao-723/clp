//! Random tables and queries.

use super::Case;
use super::aggregate;
use super::memory_reader::Table;
use super::memory_reader::Values;
use crate::BoundAggregate;
use crate::ColumnType;
use crate::Comparison;
use crate::Condition;

pub const COMPARISONS: [Comparison; 6] = [
    Comparison::Eq,
    Comparison::Ne,
    Comparison::Lt,
    Comparison::Le,
    Comparison::Gt,
    Comparison::Ge,
];

const EXTREME_INTEGERS: [i64; 9] = [
    i64::MIN,
    i64::MIN + 1,
    -(1 << 62),
    -1,
    0,
    1,
    1 << 62,
    i64::MAX - 1,
    i64::MAX,
];

const SPECIAL_FLOATS: [f64; 13] = [
    f64::NAN,
    f64::from_bits(f64::NAN.to_bits() | 1 << 63),
    f64::INFINITY,
    f64::NEG_INFINITY,
    0.0,
    -0.0,
    5e-324,
    -5e-324,
    1e16,
    -1e16,
    1.0,
    f64::MAX,
    f64::MIN,
];

/// A generator (`SplitMix64`) that always gives the same numbers for a seed.
pub struct Random {
    state: u64,
}

impl Random {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// # Returns
    ///
    /// A few small tables with up to eight aggregates.
    pub fn case(&mut self) -> Case {
        let max_num_rows = [3, 30, 300][self.below(3)];
        self.case_with_rows(9, max_num_rows)
    }

    /// # Returns
    ///
    /// A few tables, most of which have more rows than a batch.
    pub fn large_case(&mut self) -> Case {
        self.case_with_rows(5, 40_000)
    }

    /// # Returns
    ///
    /// A case whose aggregates are counts and sums of integers, and one to three columns to group
    /// by.
    pub fn groups(&mut self, is_large: bool) -> (Case, Vec<usize>) {
        loop {
            let mut case = if is_large {
                self.large_case()
            } else {
                self.case()
            };
            let integers: Vec<_> = (0..case.columns.len())
                .filter(|column| ColumnType::Int64 == case.columns[*column])
                .collect();
            if integers.is_empty() {
                continue;
            }
            case.aggregates = (0..self.below(5))
                .map(|_| {
                    let column = integers[self.below(integers.len())];
                    match self.below(3) {
                        0 => aggregate(super::COUNT, None),
                        1 => aggregate(super::COUNT, Some(column)),
                        _ => aggregate(super::SUM, Some(column)),
                    }
                })
                .collect();
            let keys = (0..=self.below(3))
                .map(|_| integers[self.below(integers.len())])
                .collect();
            return (case, keys);
        }
    }

    fn case_with_rows(&mut self, max_num_tables: usize, max_num_rows: usize) -> Case {
        let only_integers = self.is_true(4);
        let num_requested = self.below(4);
        let num_columns = num_requested + self.below(3);
        let columns: Vec<_> = (0..num_columns)
            .map(|index| match self.below(5) {
                0 if num_requested <= index && !only_integers => ColumnType::Boolean,
                1 | 2 if !only_integers => ColumnType::Float64,
                _ => ColumnType::Int64,
            })
            .collect();
        let is_extreme: Vec<_> = columns
            .iter()
            .map(|column_type| match column_type {
                ColumnType::Float64 => self.is_true(2),
                ColumnType::Int64 | ColumnType::Boolean => self.is_true(4),
            })
            .collect();

        let mut conditions: Vec<Option<Condition>> = Vec::new();
        let mut tables = Vec::new();
        for _ in 0..self.below(max_num_tables) {
            let num_rows = 1 + self.below(max_num_rows);
            let columns: Vec<_> = columns
                .iter()
                .zip(&is_extreme)
                .map(|(column_type, is_extreme)| {
                    (!self.is_true(4)).then(|| self.values(*column_type, *is_extreme, num_rows))
                })
                .collect();

            // Tables often share a condition if they have the columns that it needs.
            let condition = if conditions.is_empty() || self.is_true(2) {
                let depth = self.below(4);
                (!self.is_true(4))
                    .then(|| self.condition(&columns, depth, only_integers))
                    .flatten()
            } else {
                let condition = conditions[self.below(conditions.len())].clone();
                condition.filter(|condition| has_columns(condition, &columns))
            };
            let condition = conditions
                .iter()
                .position(|known| *known == condition)
                .unwrap_or_else(|| {
                    conditions.push(condition);
                    conditions.len() - 1
                });
            tables.push(Table {
                num_rows,
                condition,
                columns,
            });
        }
        let aggregates = (0..=self.below(8))
            .map(|_| self.aggregate(num_requested))
            .collect();
        Case {
            columns,
            conditions,
            tables,
            aggregates,
        }
    }

    fn aggregate(&mut self, num_columns: usize) -> BoundAggregate {
        if 0 == num_columns || self.is_true(5) {
            return aggregate(super::COUNT, None);
        }
        let function = [super::COUNT, super::SUM, super::MIN, super::MAX][self.below(4)];
        aggregate(function, Some(self.below(num_columns)))
    }

    fn values(&mut self, column_type: ColumnType, is_extreme: bool, num_rows: usize) -> Values {
        match column_type {
            ColumnType::Int64 => {
                Values::Int64((0..num_rows).map(|_| self.integer(is_extreme)).collect())
            }
            ColumnType::Float64 => {
                Values::Float64((0..num_rows).map(|_| self.float(is_extreme)).collect())
            }
            ColumnType::Boolean => {
                Values::Boolean((0..num_rows).map(|_| u8::from(self.is_true(2))).collect())
            }
        }
    }

    fn integer(&mut self, is_extreme: bool) -> i64 {
        if is_extreme && self.is_true(3) {
            return EXTREME_INTEGERS[self.below(EXTREME_INTEGERS.len())];
        }
        i64::try_from(self.below(21)).expect("it's small") - 10
    }

    fn float(&mut self, is_extreme: bool) -> f64 {
        if is_extreme && self.is_true(3) {
            return SPECIAL_FLOATS[self.below(SPECIAL_FLOATS.len())];
        }
        let numerator = i32::try_from(self.below(41)).expect("it's small") - 20;
        f64::from(numerator) / 3.0
    }

    /// # Returns
    ///
    /// A condition on the columns that a table has, or [`None`] if it has none.
    fn condition(
        &mut self,
        columns: &[Option<Values>],
        depth: usize,
        only_supported_by_loop: bool,
    ) -> Option<Condition> {
        if 0 < depth && !self.is_true(4) {
            let kind = self.below(if only_supported_by_loop { 4 } else { 5 });
            if 4 == kind {
                let operand = self.condition(columns, depth - 1, only_supported_by_loop)?;
                return Some(Condition::Not(Box::new(operand)));
            }
            let operands = (0..2 + self.below(3))
                .map(|_| self.condition(columns, depth - 1, only_supported_by_loop))
                .collect::<Option<_>>()?;
            return Some(if kind < 2 {
                Condition::And(operands)
            } else {
                Condition::Or(operands)
            });
        }

        let present: Vec<_> = (0..columns.len())
            .filter(|column| columns[*column].is_some())
            .collect();
        if present.is_empty() {
            return None;
        }
        let column = present[self.below(present.len())];
        let is_extreme = self.is_true(4);
        let comparison = COMPARISONS[self.below(COMPARISONS.len())];
        Some(match columns[column].as_ref()? {
            Values::Int64(_) => super::compare(column, comparison, self.integer(is_extreme)),
            Values::Boolean(_) => super::compare(column, comparison, i64::from(self.is_true(2))),
            Values::Float64(_) => {
                let mut bound = || {
                    let value = self.float(true);
                    if value.is_nan() { 0.0 } else { value }
                };
                let (left, right) = (bound(), bound());
                // Some ranges are empty.
                let (low, high) = if self.is_true(8) {
                    (left, right)
                } else {
                    (left.min(right), left.max(right))
                };
                Condition::Float64Range { column, low, high }
            }
        })
    }

    /// # Returns
    ///
    /// A number from 0 to `end - 1`.
    fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.next() % end as u64).expect("it's below a usize")
    }

    /// # Returns
    ///
    /// Whether an event with the probability `1 / n` happens.
    fn is_true(&mut self, n: usize) -> bool {
        0 == self.below(n)
    }

    const fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

fn has_columns(condition: &Condition, columns: &[Option<Values>]) -> bool {
    match condition {
        Condition::And(operands) | Condition::Or(operands) => {
            operands.iter().all(|operand| has_columns(operand, columns))
        }
        Condition::Not(operand) => has_columns(operand, columns),
        Condition::CompareInteger { column, .. } | Condition::Float64Range { column, .. } => {
            columns[*column].is_some()
        }
    }
}
