//! Tests that compare the engines with a simple evaluation of tables in memory.

mod memory_reader;
mod oracle;
mod random;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;

use self::memory_reader::MemoryReader;
use self::memory_reader::Table;
use self::memory_reader::Values;
use self::oracle::is_same_value;
use self::random::Random;
use crate::BoundAggregate;
use crate::ColumnType;
use crate::Comparison;
use crate::Condition;
use crate::DataFusionEngine;
use crate::Engine;
use crate::EngineError;
use crate::EngineOutput;
use crate::GroupOutput;
use crate::LoopEngine;
use crate::ReadError;
use crate::ReadErrorKind;
use crate::SharedTableReader;

const COUNT: AggregateFunction = AggregateFunction::Count;
const SUM: AggregateFunction = AggregateFunction::Sum;
const MIN: AggregateFunction = AggregateFunction::Min;
const MAX: AggregateFunction = AggregateFunction::Max;

/// The keys and the values of groups.
type Groups = BTreeMap<Vec<Option<i64>>, Vec<Option<i64>>>;

/// Tables with a query.
#[derive(Clone, Debug, Default)]
struct Case {
    columns: Vec<ColumnType>,
    conditions: Vec<Option<Condition>>,
    tables: Vec<Table>,
    aggregates: Vec<BoundAggregate>,
}

impl Case {
    /// # Returns
    ///
    /// COUNT(*), COUNT, SUM, MIN and MAX of one column, whose values in each table are given.
    fn of_column(column_type: ColumnType, tables: Vec<Option<Values>>) -> Self {
        Self {
            columns: vec![column_type],
            conditions: vec![None],
            tables: tables
                .into_iter()
                .map(|values| Table {
                    num_rows: values.as_ref().map_or(3, Values::len),
                    condition: 0,
                    columns: vec![values],
                })
                .collect(),
            aggregates: vec![
                aggregate(COUNT, None),
                aggregate(COUNT, Some(0)),
                aggregate(SUM, Some(0)),
                aggregate(MIN, Some(0)),
                aggregate(MAX, Some(0)),
            ],
        }
    }

    /// # Returns
    ///
    /// The case with one condition for all tables.
    fn with_condition(mut self, condition: Condition) -> Self {
        self.conditions = vec![Some(condition)];
        self
    }

    /// Runs `engine`, and checks that no array of the reader is left.
    ///
    /// # Returns
    ///
    /// What the engine returned.
    fn run(&self, engine: &dyn Engine) -> Result<EngineOutput, EngineError> {
        self.run_with_reader(engine, MemoryReader::new(self.clone(), None))
    }

    /// Runs `engine` with a reader that fails instead of returning a batch of the given table.
    ///
    /// # Returns
    ///
    /// What the engine returned.
    fn run_with_failure(
        &self,
        engine: &dyn Engine,
        table: usize,
    ) -> Result<EngineOutput, EngineError> {
        self.run_with_reader(engine, MemoryReader::new(self.clone(), Some(table)))
    }

    fn run_with_reader(
        &self,
        engine: &dyn Engine,
        reader: MemoryReader,
    ) -> Result<EngineOutput, EngineError> {
        let reader = Arc::new(Mutex::new(reader));
        let shared: SharedTableReader = Arc::clone(&reader) as _;
        let result = engine.aggregate(&self.aggregates, &shared);
        let has_arrays = reader.lock().expect("the engine didn't panic").has_arrays();
        assert!(!has_arrays, "an array outlives the engine");
        result
    }

    /// Checks both engines with several batch sizes against the simple evaluation. The loop may
    /// refuse what it doesn't support.
    ///
    /// # Returns
    ///
    /// Whether the loop supports the case.
    fn check(&self) -> bool {
        let expected = oracle::aggregate(self);
        let is_supported_by_loop = oracle::is_supported_by_loop(self);
        for batch_rows in [1, 2, 7, 100, 8192, 65_536] {
            let batch_rows = NonZeroUsize::new(batch_rows).expect("it isn't 0");
            let loop_engine = LoopEngine::new(batch_rows);
            let datafusion_engine = DataFusionEngine::new(Some(batch_rows));
            self.check_result(expected.as_ref(), &self.run(&datafusion_engine), batch_rows);
            let result = self.run(&loop_engine);
            if is_supported_by_loop {
                self.check_result(expected.as_ref(), &result, batch_rows);
            } else {
                assert!(
                    matches!(result, Err(EngineError::Unsupported(_))),
                    "{result:?}\n{self:#?}"
                );
            }
        }
        self.check_result(
            expected.as_ref(),
            &self.run(&DataFusionEngine::default()),
            NonZeroUsize::MAX,
        );
        is_supported_by_loop
    }

    fn group_with_reader(
        &self,
        engine: &dyn Engine,
        keys: &[usize],
        failing_table: Option<usize>,
    ) -> Result<GroupOutput, EngineError> {
        let reader = Arc::new(Mutex::new(MemoryReader::new(self.clone(), failing_table)));
        let shared: SharedTableReader = Arc::clone(&reader) as _;
        let result = engine.group(keys, &self.aggregates, &shared);
        let has_arrays = reader.lock().expect("the engine didn't panic").has_arrays();
        assert!(!has_arrays, "an array outlives the engine");
        result
    }

    /// Checks the groups of both engines with several batch sizes against the simple evaluation.
    /// The loop may refuse what it doesn't support.
    ///
    /// # Returns
    ///
    /// The number of groups, or [`None`] if a sum overflows.
    fn check_groups(&self, keys: &[usize]) -> Option<usize> {
        let expected = oracle::group(self, keys);
        let is_supported_by_loop = oracle::is_supported_by_loop(self);
        for batch_rows in [1, 7, 100, 8192, 65_536] {
            let batch_rows = NonZeroUsize::new(batch_rows).expect("it isn't 0");
            for (engine, is_supported) in [
                (
                    Box::new(DataFusionEngine::new(Some(batch_rows))) as Box<dyn Engine>,
                    true,
                ),
                (Box::new(LoopEngine::new(batch_rows)), is_supported_by_loop),
            ] {
                let actual = match self.group_with_reader(&*engine, keys, None) {
                    Err(EngineError::Unsupported(_)) if !is_supported => continue,
                    Err(EngineError::Overflow) => None,
                    result => {
                        let output = result.expect("it's supported");
                        let num_rows_matched = output.stats.num_rows_matched;
                        Some((to_groups(&output), num_rows_matched))
                    }
                };
                assert_eq!(
                    actual, expected,
                    "batches of {batch_rows} rows, grouped by {keys:?}: {:?} {:?}",
                    self.aggregates, self.conditions
                );
            }
        }
        expected.map(|(groups, _)| groups.len())
    }

    fn check_result(
        &self,
        expected: Option<&(Vec<AggregateValue>, u64)>,
        actual: &Result<EngineOutput, EngineError>,
        batch_rows: NonZeroUsize,
    ) {
        let is_correct = match (expected, actual) {
            (Some((values, num_rows_matched)), Ok(output)) => {
                *num_rows_matched == output.stats.num_rows_matched
                    && values.len() == output.values.len()
                    && values
                        .iter()
                        .zip(&output.values)
                        .all(|(expected, actual)| is_same_value(*expected, *actual))
            }
            (None, Err(EngineError::Overflow)) => true,
            _ => false,
        };
        assert!(
            is_correct,
            "batches of {batch_rows} rows: expected {expected:?}, got \
             {actual:?}\n{:#?}\n{:#?}\n{:#?}",
            self.aggregates, self.conditions, self.columns
        );
    }
}

#[test]
fn random_cases_equal_the_simple_evaluation() {
    const NUM_CASES: u64 = 3000;

    let mut num_supported_by_loop = 0;
    let mut num_overflows = 0;
    let mut num_partly_matched = 0;
    let mut num_with_several_conditions = 0;
    let mut num_with_nan = 0;
    for seed in 0..NUM_CASES {
        let case = Random::new(seed).case();
        num_supported_by_loop += u64::from(case.check());
        num_with_several_conditions += u64::from(1 < case.conditions.len());
        match oracle::aggregate(&case) {
            None => num_overflows += 1,
            Some((values, num_rows_matched)) => {
                let num_rows: usize = case.tables.iter().map(|table| table.num_rows).sum();
                num_partly_matched +=
                    u64::from(0 < num_rows_matched && num_rows_matched < num_rows as u64);
                num_with_nan += u64::from(
                    values
                        .iter()
                        .any(|value| matches!(value, AggregateValue::Float64(v) if v.is_nan())),
                );
            }
        }
    }
    println!(
        "{num_supported_by_loop} supported by the loop, {num_overflows} overflows, \
         {num_partly_matched} partly matched, {num_with_several_conditions} with several \
         conditions, {num_with_nan} with NaN"
    );
    for count in [
        num_supported_by_loop,
        num_overflows,
        num_partly_matched,
        num_with_several_conditions,
        num_with_nan,
    ] {
        assert!(NUM_CASES / 30 < count, "the cases are too uniform: {count}");
    }
}

#[test]
fn random_groups_equal_the_simple_evaluation() {
    let mut num_overflows = 0;
    let mut num_with_null = 0;
    let mut num_with_null_sum = 0;
    let mut max_num_groups = 0;
    for seed in 0..3040 {
        let (case, keys) = Random::new(3_000_000 + seed).groups(3000 <= seed);
        match case.check_groups(&keys) {
            None => num_overflows += 1,
            Some(num_groups) => max_num_groups = max_num_groups.max(num_groups),
        }
        if let Some((groups, _)) = oracle::group(&case, &keys) {
            num_with_null += u64::from(groups.keys().any(|key| key.contains(&None)));
            num_with_null_sum += u64::from(groups.values().any(|values| values.contains(&None)));
        }
    }
    println!(
        "{num_overflows} overflows, {num_with_null} with NULL keys, {num_with_null_sum} with NULL \
         sums, at most {max_num_groups} groups"
    );
    assert!(100 < num_overflows);
    assert!(100 < num_with_null);
    assert!(100 < num_with_null_sum);
    assert!(8192 < max_num_groups);
}

#[test]
fn groups_and_aggregates_after_each_other_do_not_affect_each_other() {
    let mut case = Case::of_column(
        ColumnType::Int64,
        vec![None, Some(Values::Int64(vec![5, 5, 7]))],
    );
    case.columns.push(ColumnType::Int64);
    for table in &mut case.tables {
        table
            .columns
            .push(Some(Values::Int64(vec![1; table.num_rows])));
    }
    case.aggregates = vec![aggregate(COUNT, None), aggregate(SUM, Some(1))];
    for keys in [vec![0], vec![1], vec![0, 1], vec![1, 0], vec![0]] {
        assert!(case.check_groups(&keys).is_some());
        case.check();
    }
}

#[test]
fn failed_read_is_never_a_group() {
    for seed in 0..300 {
        let (case, keys) = Random::new(4_000_000 + seed).groups(false);
        for table in 0..=case.tables.len() {
            let mut tables_before = case.clone();
            tables_before.tables.truncate(table);
            let has_overflow = oracle::group(&tables_before, &keys).is_none();
            for engine in engines() {
                match case.group_with_reader(&*engine, &keys, Some(table)) {
                    Err(EngineError::Read(_)) => assert!(!has_overflow),
                    Err(EngineError::Overflow) => assert!(has_overflow),
                    Err(EngineError::Unsupported(_)) => {
                        assert!(!oracle::is_supported_by_loop(&case));
                    }
                    result => panic!("{result:?}"),
                }
            }
        }
    }
}

#[test]
fn unsupported_groups_are_errors() {
    let mut case = Case::of_column(ColumnType::Int64, vec![Some(Values::Int64(vec![1]))]);
    case.columns.push(ColumnType::Float64);
    case.tables[0]
        .columns
        .push(Some(Values::Float64(vec![1.0])));
    for (keys, function, column) in [
        (vec![], COUNT, None),
        (vec![1], COUNT, None),
        (vec![2], COUNT, None),
        (vec![0], SUM, None),
        (vec![0], SUM, Some(1)),
        (vec![0], MIN, Some(0)),
        (vec![0], MAX, Some(0)),
    ] {
        case.aggregates = vec![aggregate(function, column)];
        for engine in engines() {
            let result = case.group_with_reader(&*engine, &keys, None);
            assert!(
                matches!(result, Err(EngineError::Unsupported(_))),
                "{result:?}"
            );
        }
    }
}

#[test]
fn large_tables_equal_the_simple_evaluation() {
    for seed in 0..60 {
        Random::new(1_000_000 + seed).large_case().check();
    }
}

#[test]
fn archives_without_rows_have_counts_but_no_other_values() {
    let expected = [
        AggregateValue::Int64(0),
        AggregateValue::Int64(0),
        AggregateValue::Null,
        AggregateValue::Null,
        AggregateValue::Null,
    ];
    let mut no_tables = Case::of_column(ColumnType::Int64, vec![]);
    let no_matches = Case::of_column(ColumnType::Int64, vec![Some(Values::Int64(vec![1, 2]))])
        .with_condition(compare(0, Comparison::Gt, 2));
    for case in [no_tables.clone(), no_matches] {
        case.check();
        for engine in engines() {
            assert_eq!(case.run(&*engine).expect("it's supported").values, expected);
        }
    }
    no_tables.conditions.clear();
    no_tables.check();
}

#[test]
fn missing_column_is_null_and_its_rows_count() {
    for engine in engines() {
        let case = Case::of_column(
            ColumnType::Int64,
            vec![None, Some(Values::Int64(vec![5, -7])), None],
        );
        case.check();
        assert_eq!(
            case.run(&*engine).expect("it's supported").values,
            [8, 2, -2, -7, 5].map(AggregateValue::Int64)
        );

        let case = Case::of_column(ColumnType::Int64, vec![None]);
        case.check();
        assert_eq!(
            case.run(&*engine).expect("it's supported").values,
            [
                AggregateValue::Int64(3),
                AggregateValue::Int64(0),
                AggregateValue::Null,
                AggregateValue::Null,
                AggregateValue::Null,
            ]
        );
    }
}

#[test]
fn many_rows_without_the_columns_are_counted() {
    let missing = |num_rows, condition| Table {
        num_rows,
        condition,
        columns: vec![None],
    };
    let present = |values: Vec<i64>, condition| Table {
        num_rows: values.len(),
        condition,
        columns: vec![Some(Values::Int64(values))],
    };
    let mut case = Case::of_column(ColumnType::Int64, vec![]);
    case.conditions = vec![Some(compare(0, Comparison::Gt, 3)), None];
    case.tables = vec![
        missing(200_000, 1),
        missing(1, 1),
        present(vec![5, 1, 9], 0),
        missing(400_000, 1),
        present(vec![2, 4], 1),
        missing(70_000, 1),
    ];
    case.check();
    for engine in engines() {
        let output = case.run(&*engine).expect("it's supported");
        assert_eq!(output.stats.num_rows_matched, 670_005);
        assert_eq!(
            output.values,
            [670_005, 4, 20, 2, 9].map(AggregateValue::Int64)
        );
        for table in 0..=case.tables.len() {
            let result = case.run_with_failure(&*engine, table);
            assert!(matches!(result, Err(EngineError::Read(_))), "{result:?}");
        }
    }

    case.tables[2] = present(vec![i64::MAX, 4], 0);
    case.check();
    for engine in engines() {
        let result = case.run_with_failure(&*engine, 4);
        assert!(matches!(result, Err(EngineError::Overflow)), "{result:?}");
    }

    case.columns.clear();
    case.conditions = vec![None];
    case.aggregates.truncate(1);
    for table in &mut case.tables {
        table.condition = 0;
        table.columns.clear();
    }
    case.check();
}

#[test]
fn archives_after_each_other_do_not_affect_each_other() {
    let engine = DataFusionEngine::default();
    let first = Case::of_column(
        ColumnType::Int64,
        vec![Some(Values::Int64(vec![1, 2, 3, 4]))],
    )
    .with_condition(compare(0, Comparison::Gt, 1));
    let mut other_values = first.clone();
    other_values.tables[0].columns[0] = Some(Values::Int64(vec![9, -9, 1, 7]));
    let mut other_condition = first.clone();
    other_condition.conditions = vec![Some(compare(0, Comparison::Gt, 2))];
    let mut other_aggregates = first.clone();
    other_aggregates.aggregates.reverse();
    let mut no_condition = first.clone();
    no_condition.conditions = vec![None];
    let mut overflow = first.clone();
    overflow.tables[0].columns[0] = Some(Values::Int64(vec![i64::MAX, 2, 3, 4]));
    let mut other_type = Case::of_column(
        ColumnType::Float64,
        vec![Some(Values::Float64(vec![1.0, 2.5]))],
    );
    other_type.conditions = vec![None];
    let cases = [
        first,
        other_values,
        other_condition,
        other_aggregates,
        no_condition,
        overflow,
        other_type,
    ];
    for before in &cases {
        for after in &cases {
            for has_failure in [false, true] {
                drop(before.run(&engine));
                if has_failure {
                    let result = before.run_with_failure(&engine, 0);
                    assert!(matches!(result, Err(EngineError::Read(_))), "{result:?}");
                }
                for _ in 0..3 {
                    after.check_result(
                        oracle::aggregate(after).as_ref(),
                        &after.run(&engine),
                        NonZeroUsize::MAX,
                    );
                }
            }
        }
    }
}

#[test]
fn sum_that_leaves_the_range_on_the_way_is_an_error() {
    const FILLER: [i64; 100] = [0; 100];

    for (values, expected) in [
        (vec![i64::MAX, 1, -5], None),
        (vec![i64::MAX, -5, 1], Some(i64::MAX - 4)),
        (vec![i64::MAX, 0], Some(i64::MAX)),
        (vec![i64::MIN, 0], Some(i64::MIN)),
        (vec![i64::MIN, -1, 1], None),
        (vec![i64::MIN, i64::MAX], Some(-1)),
        (vec![i64::MIN, i64::MIN], None),
        (vec![1 << 62, 1 << 62], None),
        (vec![1 << 62, (1 << 62) - 1], Some(i64::MAX)),
        (vec![-(1 << 62), -(1 << 62)], Some(i64::MIN)),
        ([&FILLER[..], &[i64::MAX, 1, -5]].concat(), None),
    ] {
        // In one table, and with each value in a table of its own.
        for tables in [
            vec![values.clone()],
            values.iter().map(|value| vec![*value]).collect(),
        ] {
            let mut case = Case::of_column(
                ColumnType::Int64,
                tables
                    .into_iter()
                    .map(|values| Some(Values::Int64(values)))
                    .collect(),
            );
            for _ in 0..2 {
                case.check();
                for engine in engines() {
                    let result = case.run(&*engine);
                    match expected {
                        Some(sum) => assert_eq!(
                            result.expect("the sum is in the range").values[2],
                            AggregateValue::Int64(sum)
                        ),
                        None => {
                            assert!(matches!(result, Err(EngineError::Overflow)), "{result:?}");
                        }
                    }
                }
                case = case.with_condition(compare(0, Comparison::Ne, 77));
            }
        }
    }

    let mut case = Case::of_column(
        ColumnType::Int64,
        vec![Some(Values::Int64(vec![i64::MAX, 1, -5]))],
    )
    .with_condition(compare(0, Comparison::Ne, 1));
    case.check();
    case.conditions = vec![None];
    case.aggregates.remove(2);
    case.check();
}

#[test]
fn nan_is_the_largest_number_and_the_first_of_equal_values_wins() {
    const NEGATIVE_NAN: f64 = f64::from_bits(f64::NAN.to_bits() | 1 << 63);

    let engine = DataFusionEngine::default();
    for (values, min, max) in [
        (vec![1.5, f64::NAN, -0.0], -0.0, f64::NAN),
        (vec![NEGATIVE_NAN, 1.0], 1.0, f64::NAN),
        (vec![1.0, NEGATIVE_NAN, 2.0], 1.0, f64::NAN),
        (vec![f64::NAN, NEGATIVE_NAN], f64::NAN, f64::NAN),
        (vec![f64::INFINITY, f64::NAN], f64::INFINITY, f64::NAN),
        (vec![0.0, -0.0], 0.0, 0.0),
        (vec![-0.0, 0.0], -0.0, -0.0),
        (
            vec![f64::NEG_INFINITY],
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        (vec![5e-324, -5e-324], -5e-324, 5e-324),
    ] {
        for tables in [
            vec![values.clone()],
            values.iter().map(|value| vec![*value]).collect(),
        ] {
            let case = Case::of_column(
                ColumnType::Float64,
                tables
                    .into_iter()
                    .map(|values| Some(Values::Float64(values)))
                    .collect(),
            );
            case.check();
            let actual = case.run(&engine).expect("it's supported").values;
            assert!(
                is_same_value(AggregateValue::Float64(min), actual[3])
                    && is_same_value(AggregateValue::Float64(max), actual[4]),
                "{values:?}: {actual:?}"
            );
        }
    }
}

#[test]
fn floats_are_added_in_the_order_of_the_rows() {
    let engine = DataFusionEngine::default();
    for (values, expected) in [
        (vec![1e16, 1.0, -1e16], 0.0),
        (vec![1e16, -1e16, 1.0], 1.0),
        (vec![1e308, 1e308, -1e308], f64::INFINITY),
        (vec![f64::INFINITY, f64::NEG_INFINITY], f64::NAN),
        (vec![-0.0], 0.0),
    ] {
        let case = Case::of_column(ColumnType::Float64, vec![Some(Values::Float64(values))]);
        case.check();
        let sum = case.run(&engine).expect("it's supported").values[2];
        assert!(
            is_same_value(AggregateValue::Float64(expected), sum),
            "{sum:?}"
        );
    }
}

#[test]
fn float_range_compares_like_rust() {
    const VALUES: [f64; 12] = [
        f64::NAN,
        f64::from_bits(f64::NAN.to_bits() | 1 << 63),
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        5e-324,
        -5e-324,
        1.0,
        -1.0,
        f64::MAX,
        f64::MIN,
    ];

    for low in VALUES.into_iter().filter(|value| !value.is_nan()) {
        for high in VALUES.into_iter().filter(|value| !value.is_nan()) {
            let range = Condition::Float64Range {
                column: 0,
                low,
                high,
            };
            let case = Case::of_column(
                ColumnType::Float64,
                vec![Some(Values::Float64(VALUES.to_vec()))],
            );
            case.clone().with_condition(range.clone()).check();
            case.with_condition(Condition::Not(Box::new(range))).check();
        }
    }
}

#[test]
fn integers_and_booleans_are_compared_exactly() {
    const VALUES: [i64; 9] = [
        i64::MIN,
        i64::MIN + 1,
        -1,
        0,
        1,
        (1 << 53) + 1,
        1 << 53,
        i64::MAX - 1,
        i64::MAX,
    ];

    let mut case = Case::of_column(
        ColumnType::Int64,
        vec![Some(Values::Int64(VALUES.to_vec()))],
    );
    // The sum of all values is another matter.
    case.aggregates.remove(2);
    case.columns.push(ColumnType::Boolean);
    case.tables[0].columns.push(Some(Values::Boolean(
        VALUES
            .iter()
            .map(|value| u8::from(0 == value % 2))
            .collect(),
    )));
    for comparison in random::COMPARISONS {
        for value in VALUES {
            let condition = compare(0, comparison, value);
            case.clone().with_condition(condition.clone()).check();
            case.clone()
                .with_condition(Condition::Not(Box::new(condition)))
                .check();
        }
        for value in [0, 1] {
            case.clone()
                .with_condition(compare(1, comparison, value))
                .check();
        }
    }
}

#[test]
fn failed_read_is_never_a_value() {
    let mut num_failures = 0;
    let mut num_overflows = 0;
    for seed in 0..300 {
        let case = Random::new(2_000_000 + seed).case();
        for table in 0..=case.tables.len() {
            let mut tables_before = case.clone();
            tables_before.tables.truncate(table);
            let has_overflow = oracle::aggregate(&tables_before).is_none();
            for engine in [
                Box::new(DataFusionEngine::default()) as Box<dyn Engine>,
                Box::new(DataFusionEngine::new(NonZeroUsize::new(3))),
                Box::new(LoopEngine::default()),
            ] {
                match case.run_with_failure(&*engine, table) {
                    Err(EngineError::Read(ReadError { kind, message })) => {
                        assert_eq!(kind, ReadErrorKind::ArchiveRead);
                        assert_eq!(message, memory_reader::FAILURE);
                        assert!(!has_overflow, "table {table}\n{case:#?}");
                        num_failures += 1;
                    }
                    Err(EngineError::Overflow) => {
                        assert!(has_overflow);
                        num_overflows += 1;
                    }
                    Err(EngineError::Unsupported(_)) => {
                        assert!(!oracle::is_supported_by_loop(&case));
                    }
                    result => panic!("{result:?}"),
                }
            }
        }
    }
    assert!(1000 < num_failures, "{num_failures}");
    assert!(30 < num_overflows, "{num_overflows}");
}

#[test]
fn overflow_before_a_failed_read_is_reported() {
    let case = Case::of_column(
        ColumnType::Int64,
        vec![
            Some(Values::Int64(vec![i64::MAX, 1, -5])),
            Some(Values::Int64(vec![2])),
        ],
    )
    .with_condition(compare(0, Comparison::Ne, 7));
    for engine in engines() {
        for (table, has_overflow) in [(0, false), (1, true), (2, true)] {
            let result = case.run_with_failure(&*engine, table);
            assert!(
                match &result {
                    Err(EngineError::Overflow) => has_overflow,
                    Err(EngineError::Read(_)) => !has_overflow,
                    _ => false,
                },
                "{table}: {result:?}"
            );
        }
    }
}

#[test]
fn engines_run_inside_of_other_executors() {
    let mut case = Case::of_column(ColumnType::Int64, vec![Some(Values::Int64(vec![1; 1000]))]);
    for _ in 0..2 {
        let run = {
            let case = case.clone();
            move || {
                let engine = DataFusionEngine::new(NonZeroUsize::new(1));
                case.run(&engine).expect("it's supported").values[2]
            }
        };
        let in_tokio = {
            let run = run.clone();
            move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .expect("a runtime can be created")
                    .block_on(async { run() })
            }
        };
        let in_futures = move || futures::executor::block_on(async { run() });
        for run in [
            Box::new(in_tokio) as Box<dyn FnOnce() -> _ + Send>,
            Box::new(in_futures),
        ] {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || sender.send(run()));
            let sum = receiver
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("the engine finishes");
            assert_eq!(sum, AggregateValue::Int64(1000));
        }
        case = case.with_condition(compare(0, Comparison::Ne, 7));
    }
}

#[test]
fn batches_that_break_the_interface_are_errors() {
    let valid = Case {
        columns: vec![ColumnType::Int64],
        conditions: vec![Some(compare(0, Comparison::Gt, 0)), None],
        tables: vec![Table {
            num_rows: 2,
            condition: 0,
            columns: vec![Some(Values::Int64(vec![1, 2]))],
        }],
        aggregates: vec![aggregate(COUNT, None)],
    };
    valid.check();

    let mut unknown_condition = valid.clone();
    unknown_condition.tables[0].condition = 2;
    let mut missing_column = valid.clone();
    missing_column.tables[0].columns[0] = None;
    let mut too_few_values = valid;
    too_few_values.tables[0].columns[0] = Some(Values::Int64(vec![1]));
    for case in [unknown_condition, missing_column, too_few_values] {
        for engine in engines() {
            let result = case.run(&*engine);
            assert!(
                matches!(
                    result,
                    Err(EngineError::Internal(_)
                        | EngineError::Read(ReadError {
                            kind: ReadErrorKind::Internal,
                            ..
                        }))
                ),
                "{result:?}\n{case:?}"
            );
        }
    }
}

#[test]
fn aggregates_that_do_not_exist_are_refused() {
    let case = Case::of_column(ColumnType::Boolean, vec![]);
    for function in [SUM, MIN, MAX] {
        for column in [None, Some(0)] {
            let mut case = case.clone();
            case.aggregates = vec![aggregate(function, column)];
            for engine in engines() {
                let result = case.run(&*engine);
                assert!(
                    matches!(result, Err(EngineError::Unsupported(_))),
                    "{result:?}"
                );
            }
        }
    }
}

#[test]
fn time_of_the_reader_is_not_time_of_the_engine() {
    let mut case = Case::of_column(ColumnType::Int64, vec![Some(Values::Int64(vec![1; 10])); 5]);
    case.conditions = vec![Some(compare(0, Comparison::Eq, 1))];
    for engine in engines() {
        let mut reader = MemoryReader::new(case.clone(), None);
        reader.delay = std::time::Duration::from_millis(20);
        let start = crate::RawInstant::now();
        let stats = case
            .run_with_reader(&*engine, reader)
            .expect("it's supported")
            .stats;
        assert!(100_000_000 <= start.elapsed_nanos());
        assert!(0 < stats.aggregation_nanos);
        assert!(
            50_000_000 > stats.filter_nanos + stats.aggregation_nanos,
            "{stats:?}"
        );
    }
}

/// # Returns
///
/// Both engines with their defaults.
fn engines() -> [Box<dyn Engine>; 2] {
    [
        Box::new(DataFusionEngine::default()),
        Box::new(LoopEngine::default()),
    ]
}

/// # Returns
///
/// An aggregate.
const fn aggregate(function: AggregateFunction, column: Option<usize>) -> BoundAggregate {
    BoundAggregate { function, column }
}

/// # Returns
///
/// A comparison of integers.
const fn compare(column: usize, comparison: Comparison, value: i64) -> Condition {
    Condition::CompareInteger {
        column,
        comparison,
        value,
    }
}

/// # Returns
///
/// The groups of `output`, each of which must be there once.
fn to_groups(output: &GroupOutput) -> Groups {
    let num_groups = output.keys[0].len();
    assert!(
        output
            .keys
            .iter()
            .chain(&output.values)
            .all(|column| num_groups == column.len())
    );
    let row = |columns: &[Vec<Option<i64>>], group: usize| -> Vec<_> {
        columns.iter().map(|column| column[group]).collect()
    };
    let groups: Groups = (0..num_groups)
        .map(|group| (row(&output.keys, group), row(&output.values, group)))
        .collect();
    assert_eq!(num_groups, groups.len(), "a group is there twice");
    groups
}
