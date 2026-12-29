//! An engine that runs a plan of `DataFusion`.

mod aggregates;
mod scan;
mod table_filter;

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::PoisonError;
use std::time::Instant;

use arrow_array::Array;
use arrow_array::Float64Array;
use arrow_array::Int64Array;
use arrow_array::RecordBatch;
use arrow_schema::DataType;
use arrow_schema::SchemaRef;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;
use datafusion_common::DataFusionError;
use datafusion_common::ScalarValue;
use datafusion_execution::TaskContext;
use datafusion_execution::config::SessionConfig;
use datafusion_expr::AggregateUDF;
use datafusion_expr::Operator;
use datafusion_functions_aggregate::count::count_udaf;
use datafusion_functions_aggregate::min_max::max_udaf;
use datafusion_functions_aggregate::min_max::min_udaf;
use datafusion_physical_expr::PhysicalExpr;
use datafusion_physical_expr::aggregate::AggregateExprBuilder;
use datafusion_physical_expr::expressions::BinaryExpr;
use datafusion_physical_expr::expressions::Column;
use datafusion_physical_expr::expressions::Literal;
use datafusion_physical_expr::expressions::NotExpr;
use datafusion_physical_plan::ChildrenPropertiesMode;
use datafusion_physical_plan::ExecutionPlan;
use datafusion_physical_plan::ReplaceChildrenOptions;
use datafusion_physical_plan::aggregates::AggregateExec;
use datafusion_physical_plan::aggregates::AggregateMode;
use datafusion_physical_plan::aggregates::PhysicalGroupBy;
use datafusion_physical_plan::filter::FilterExecBuilder;
use datafusion_physical_plan::streaming::PartitionStream;
use datafusion_physical_plan::streaming::StreamingTableExec;
use futures::FutureExt;
use futures::StreamExt;

use self::aggregates::PrestoAggregate;
use self::scan::Scan;
use self::table_filter::TableFilter;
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
use crate::ReadError;
use crate::SharedTableReader;
use crate::accumulate::SumOverflow;
use crate::engine::check_groups;

/// Filters and aggregates with `DataFusion`'s operators, on the calling thread.
#[derive(Clone, Copy, Debug)]
pub struct DataFusionEngine {
    max_batch_rows: Option<NonZeroUsize>,
}

impl DataFusionEngine {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// An engine that reads at most `max_batch_rows` rows at once, or with a default.
    #[must_use]
    pub const fn new(max_batch_rows: Option<NonZeroUsize>) -> Self {
        Self { max_batch_rows }
    }

    /// Runs the plan that groups the rows of `reader` by `keys`, unless there are none, and
    /// aggregates them.
    ///
    /// # Returns
    ///
    /// The rows of the result, which have the keys and then the aggregates, on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Read`] if the reader fails.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Plan::new`]'s errors.
    /// * [`Plan::with_scan`]'s errors.
    /// * [`Plan::run`]'s errors.
    fn run(
        &self,
        keys: &[usize],
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<(Vec<RecordBatch>, EngineStats), EngineError> {
        const MAX_BATCH_ROWS: NonZeroUsize = NonZeroUsize::new(65_536).expect("it isn't 0");

        let start = RawInstant::now();
        let adjusted_start = Instant::now();
        let (columns, conditions) = {
            let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            (reader.columns().to_vec(), reader.conditions().to_vec())
        };
        let max_batch_rows = self.max_batch_rows.unwrap_or(MAX_BATCH_ROWS);
        let last_plan = LAST_PLAN.take().filter(|plan| {
            keys == plan.keys
                && aggregates == plan.aggregates
                && columns == plan.columns
                && conditions == plan.conditions
        });
        let plan = if let Some(plan) = last_plan {
            let scan = plan.scan.with_reader(Arc::clone(reader), max_batch_rows);
            plan.with_scan(scan)?
        } else {
            let scan = Scan::new(Arc::clone(reader), &columns, &conditions, max_batch_rows);
            Plan::new(
                keys.to_vec(),
                aggregates.to_vec(),
                columns,
                conditions,
                scan,
            )?
        };
        let scan = &plan.scan;
        let rows = plan.run()?;
        if let Some(error) = scan.take_error() {
            return Err(error.into());
        }

        let num_rows_read = scan.num_rows();
        let read_nanos = scan.read_nanos();
        let total_nanos = start.elapsed_nanos();
        let adjusted_total_nanos = adjusted_start.elapsed().as_nanos();
        let (num_rows_matched, filter_nanos) =
            plan.filter.as_ref().map_or((num_rows_read, 0), |filter| {
                let metrics = filter.metrics().unwrap_or_default();
                // DataFusion measures with `Instant`.
                let filter_nanos = metrics.elapsed_compute().unwrap_or_default() as u128
                    * u128::from(total_nanos)
                    / adjusted_total_nanos.max(1);
                (
                    metrics.output_rows().unwrap_or_default() as u64,
                    u64::try_from(filter_nanos).unwrap_or(u64::MAX),
                )
            });
        LAST_PLAN.set(Some(plan));
        Ok((
            rows,
            EngineStats {
                num_rows_matched,
                filter_nanos,
                aggregation_nanos: total_nanos
                    .saturating_sub(read_nanos)
                    .saturating_sub(filter_nanos),
            },
        ))
    }
}

impl Default for DataFusionEngine {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Engine for DataFusionEngine {
    fn aggregate(
        &self,
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<EngineOutput, EngineError> {
        let (rows, stats) = self.run(&[], aggregates, reader)?;
        let [row] = rows.as_slice() else {
            return Err(not_one_row());
        };
        if 1 != row.num_rows() {
            return Err(not_one_row());
        }
        Ok(EngineOutput {
            values: row
                .columns()
                .iter()
                .map(|column| read_value(column.as_ref()))
                .collect::<Result<_, _>>()?,
            stats,
        })
    }

    fn group(
        &self,
        keys: &[usize],
        aggregates: &[BoundAggregate],
        reader: &SharedTableReader,
    ) -> Result<GroupOutput, EngineError> {
        check_groups(
            keys,
            aggregates,
            reader
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .columns(),
        )?;
        let (rows, stats) = self.run(keys, aggregates, reader)?;
        let mut columns = (0..keys.len() + aggregates.len())
            .map(|index| read_integers(&rows, index))
            .collect::<Result<Vec<_>, _>>()?;
        let values = columns.split_off(keys.len());
        Ok(GroupOutput {
            keys: columns,
            values,
            stats,
        })
    }
}

type Expr = Arc<dyn PhysicalExpr>;

thread_local! {
    /// The plan that the thread ran last, since the archives of a query often have the same plan.
    static LAST_PLAN: Cell<Option<Plan>> = const { Cell::new(None) };
}

/// A scan, a filter unless every row matches, and an aggregation.
struct Plan {
    keys: Vec<usize>,
    aggregates: Vec<BoundAggregate>,
    columns: Vec<ColumnType>,
    conditions: Vec<Option<Condition>>,
    scan: Arc<Scan>,
    filter: Option<Arc<dyn ExecutionPlan>>,
    aggregation: Arc<dyn ExecutionPlan>,
}

impl Plan {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The plan that computes `aggregates` over the matching rows of `scan` on success, for each
    /// group of `keys` unless there are none.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`aggregate_function`]'s errors.
    /// * [`create_filter`]'s errors.
    /// * Errors of `DataFusion`, as [`EngineError`].
    fn new(
        keys: Vec<usize>,
        aggregates: Vec<BoundAggregate>,
        columns: Vec<ColumnType>,
        conditions: Vec<Option<Condition>>,
        scan: Scan,
    ) -> Result<Self, EngineError> {
        let scan = Arc::new(scan);
        let functions = aggregates
            .iter()
            .map(|aggregate| aggregate_function(*aggregate, &columns))
            .collect::<Result<Vec<_>, _>>()?;
        let schema = scan.schema();
        let mut source = create_source(&scan)?;

        // The position of each column in the input of the aggregation.
        let mut positions: Vec<usize> = (0..columns.len()).collect();
        let mut filter = None;
        if let Some(predicate) = create_filter(&columns, &conditions, schema)? {
            let mut aggregated_columns: Vec<_> = aggregates
                .iter()
                .filter_map(|aggregate| aggregate.column)
                .chain(keys.iter().copied())
                .collect();
            aggregated_columns.sort_unstable();
            aggregated_columns.dedup();
            for (position, column) in aggregated_columns.iter().enumerate() {
                positions[*column] = position;
            }
            let filter_exec: Arc<dyn ExecutionPlan> = Arc::new(
                FilterExecBuilder::new(predicate, source)
                    .with_batch_size(1)
                    .apply_projection(Some(aggregated_columns))?
                    .build()?,
            );
            filter = Some(Arc::clone(&filter_exec));
            source = filter_exec;
        }

        let schema = source.schema();
        let expressions = aggregates
            .iter()
            .zip(functions)
            .enumerate()
            .map(|(index, (aggregate, function))| {
                let input: Expr = aggregate.column.map_or_else(
                    || literal(ScalarValue::Boolean(Some(true))),
                    |column| column_at(positions[column], &schema),
                );
                Ok(Arc::new(
                    AggregateExprBuilder::new(function, vec![input])
                        .schema(Arc::clone(&schema))
                        .alias(format!("aggregate_{index}"))
                        .build()?,
                ))
            })
            .collect::<Result<Vec<_>, DataFusionError>>()?;
        let no_filters = vec![None; expressions.len()];
        let group_by = if keys.is_empty() {
            PhysicalGroupBy::default()
        } else {
            PhysicalGroupBy::new_single(
                keys.iter()
                    .enumerate()
                    .map(|(index, column)| {
                        (
                            column_at(positions[*column], &schema),
                            format!("key_{index}"),
                        )
                    })
                    .collect(),
            )
        };
        let aggregation = AggregateExec::try_new(
            AggregateMode::Single,
            group_by,
            expressions,
            no_filters,
            source,
            schema,
        )?;
        Ok(Self {
            keys,
            aggregates,
            columns,
            conditions,
            scan,
            filter,
            aggregation: Arc::new(aggregation),
        })
    }

    /// # Returns
    ///
    /// The same plan over the rows of `scan`, which must be from [`Scan::with_reader`] of this
    /// plan's scan, without earlier metrics, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * Errors of `DataFusion`, as [`EngineError`].
    fn with_scan(self, scan: Scan) -> Result<Self, EngineError> {
        let replace = |plan: Arc<dyn ExecutionPlan>, child| {
            plan.replace_children(
                vec![child],
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Keep),
            )
        };
        let scan = Arc::new(scan);
        let mut source = create_source(&scan)?;
        let filter = self
            .filter
            .map(|last_filter| replace(last_filter, Arc::clone(&source)))
            .transpose()?;
        if let Some(filter) = &filter {
            source = Arc::clone(filter);
        }
        Ok(Self {
            scan,
            filter,
            aggregation: replace(self.aggregation, source)?,
            ..self
        })
    }

    /// Runs the plan. All batches of the scan have been dropped when this returns. If the scan
    /// failed, the result only covers the rows before the failure; see [`Scan::take_error`].
    ///
    /// # Returns
    ///
    /// The rows of the result on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`EngineError::Internal`] if the plan would have to wait.
    ///
    /// ## Forwarded from calls
    ///
    /// * Errors of `DataFusion`, as [`EngineError`].
    fn run(&self) -> Result<Vec<RecordBatch>, EngineError> {
        static CONTEXT: LazyLock<Arc<TaskContext>> = LazyLock::new(|| {
            let mut config = SessionConfig::new();
            config
                .options_mut()
                .optimizer
                .enable_aggregate_dynamic_filter_pushdown = false;
            Arc::new(TaskContext::default().with_session_config(config))
        });

        let mut stream = self.aggregation.execute(0, Arc::clone(&CONTEXT))?;
        // The plan never waits, except when tokio's budget for the calling task runs out.
        tokio::task::coop::unconstrained(async {
            let mut rows = Vec::new();
            while let Some(batch) = stream.next().await {
                rows.push(batch?);
            }
            Ok(rows)
        })
        .now_or_never()
        .unwrap_or_else(|| Err(EngineError::Internal("the plan waited".to_owned())))
    }
}

impl From<DataFusionError> for EngineError {
    fn from(error: DataFusionError) -> Self {
        if let DataFusionError::External(cause) = error.find_root() {
            if let Some(error) = cause.downcast_ref::<ReadError>() {
                return Self::Read(error.clone());
            }
            if cause.is::<SumOverflow>() {
                return Self::Overflow;
            }
        }
        Self::Internal(error.strip_backtrace())
    }
}

/// # Returns
///
/// The leaf of a plan that reads `scan` on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`StreamingTableExec::try_new`]'s errors.
fn create_source(scan: &Arc<Scan>) -> Result<Arc<dyn ExecutionPlan>, EngineError> {
    Ok(Arc::new(StreamingTableExec::try_new(
        Arc::clone(scan.schema()),
        vec![Arc::clone(scan) as _],
        None,
        [],
        false,
        None,
    )?))
}

/// # Returns
///
/// The function of `DataFusion` that computes `aggregate` on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Unsupported`] if the function can't aggregate the column.
fn aggregate_function(
    aggregate: BoundAggregate,
    columns: &[ColumnType],
) -> Result<Arc<AggregateUDF>, EngineError> {
    let BoundAggregate { function, column } = aggregate;
    let column_type = column
        .map(|index| {
            columns
                .get(index)
                .ok_or_else(|| EngineError::Internal(format!("there is no column {index}")))
        })
        .transpose()?;
    Ok(match (function, column_type) {
        (AggregateFunction::Count, _) => count_udaf(),
        (AggregateFunction::Sum, Some(ColumnType::Int64)) => PrestoAggregate::integer_sum(),
        (AggregateFunction::Min, Some(ColumnType::Int64)) => min_udaf(),
        (AggregateFunction::Max, Some(ColumnType::Int64)) => max_udaf(),
        (AggregateFunction::Sum, Some(ColumnType::Float64)) => PrestoAggregate::float_sum(),
        (AggregateFunction::Min, Some(ColumnType::Float64)) => PrestoAggregate::float_min(),
        (AggregateFunction::Max, Some(ColumnType::Float64)) => PrestoAggregate::float_max(),
        (function, column_type) => {
            return Err(EngineError::Unsupported(format!(
                "DataFusion can't compute the {function} of {column_type:?}"
            )));
        }
    })
}

/// # Returns
///
/// The expression that is true for the rows that match the conditions of their tables on success,
/// or [`None`] if every row matches.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`create_condition`]'s errors.
fn create_filter(
    columns: &[ColumnType],
    conditions: &[Option<Condition>],
    schema: &SchemaRef,
) -> Result<Option<Expr>, EngineError> {
    if let [] | [None] = conditions {
        return Ok(None);
    }
    let condition_column = (1 < conditions.len()).then_some(columns.len());
    let conditions = conditions
        .iter()
        .map(|condition| {
            condition
                .as_ref()
                .map(|condition| create_condition(condition, columns, schema))
                .transpose()
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(Arc::new(TableFilter::new(
        conditions,
        condition_column,
    ))))
}

/// # Returns
///
/// The expression for `condition` on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if the condition doesn't fit the columns.
///
/// ## Forwarded from calls
///
/// * [`combine`]'s errors.
fn create_condition(
    condition: &Condition,
    columns: &[ColumnType],
    schema: &SchemaRef,
) -> Result<Expr, EngineError> {
    let create_all = |operands: &[Condition]| {
        operands
            .iter()
            .map(|operand| create_condition(operand, columns, schema))
            .collect::<Result<Vec<_>, _>>()
    };
    let invalid = || EngineError::Internal(format!("invalid condition: {condition:?}"));
    Ok(match condition {
        Condition::And(operands) => combine(Operator::And, &create_all(operands)?)?,
        Condition::Or(operands) => combine(Operator::Or, &create_all(operands)?)?,
        Condition::Not(operand) => {
            Arc::new(NotExpr::new(create_condition(operand, columns, schema)?))
        }
        Condition::CompareInteger {
            column,
            comparison,
            value,
        } => {
            let operand = match columns.get(*column) {
                Some(ColumnType::Int64) => ScalarValue::Int64(Some(*value)),
                Some(ColumnType::Boolean) => {
                    ScalarValue::UInt8(Some(u8::try_from(*value).map_err(|_| invalid())?))
                }
                Some(ColumnType::Float64) | None => return Err(invalid()),
            };
            let operator = match comparison {
                Comparison::Eq => Operator::Eq,
                Comparison::Ne => Operator::NotEq,
                Comparison::Lt => Operator::Lt,
                Comparison::Le => Operator::LtEq,
                Comparison::Gt => Operator::Gt,
                Comparison::Ge => Operator::GtEq,
            };
            compare(&column_at(*column, schema), operator, operand)
        }
        Condition::Float64Range { column, low, high } => {
            if Some(&ColumnType::Float64) != columns.get(*column) || low.is_nan() || high.is_nan() {
                return Err(invalid());
            }
            // The operators order NaN after or before all other numbers, depending on its sign.
            // Both bounds are needed to exclude it, also if they are infinite.
            let column = column_at(*column, schema);
            binary(
                compare(&column, Operator::GtEq, ScalarValue::Float64(Some(*low))),
                Operator::And,
                compare(&column, Operator::LtEq, ScalarValue::Float64(Some(*high))),
            )
        }
    })
}

/// # Returns
///
/// A tree of `operator` over `operands`, in their order and with a small depth, on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if there are no operands.
fn combine(operator: Operator, operands: &[Expr]) -> Result<Expr, EngineError> {
    match operands {
        [] => Err(EngineError::Internal(format!(
            "{operator} without operands"
        ))),
        [operand] => Ok(Arc::clone(operand)),
        operands => {
            let (left, right) = operands.split_at(operands.len() / 2);
            Ok(binary(
                combine(operator, left)?,
                operator,
                combine(operator, right)?,
            ))
        }
    }
}

/// # Returns
///
/// The comparison of `column` with `operand`.
fn compare(column: &Expr, operator: Operator, operand: ScalarValue) -> Expr {
    binary(Arc::clone(column), operator, literal(operand))
}

/// # Returns
///
/// `operator` with two operands.
fn binary(left: Expr, operator: Operator, right: Expr) -> Expr {
    Arc::new(BinaryExpr::new(left, operator, right))
}

/// # Returns
///
/// The column at a position of `schema`.
fn column_at(position: usize, schema: &SchemaRef) -> Expr {
    Arc::new(Column::new(schema.field(position).name(), position))
}

/// # Returns
///
/// A constant.
fn literal(value: ScalarValue) -> Expr {
    Arc::new(Literal::new(value))
}

/// # Returns
///
/// The value in the only row of a result's column on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if the column has another type than aggregates have.
fn read_value(column: &dyn Array) -> Result<AggregateValue, EngineError> {
    if column.is_null(0) {
        return Ok(AggregateValue::Null);
    }
    let any = column.as_any();
    any.downcast_ref::<Int64Array>()
        .map(|column| AggregateValue::Int64(column.value(0)))
        .or_else(|| {
            any.downcast_ref::<Float64Array>()
                .map(|column| AggregateValue::Float64(column.value(0)))
        })
        .ok_or_else(|| {
            EngineError::Internal(format!("an aggregate has the type {}", column.data_type()))
        })
}

/// # Returns
///
/// The values of a column of `rows` on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`EngineError::Internal`] if the column doesn't have integers.
fn read_integers(rows: &[RecordBatch], index: usize) -> Result<Vec<Option<i64>>, EngineError> {
    let mut values = Vec::with_capacity(rows.iter().map(RecordBatch::num_rows).sum());
    for batch in rows {
        let column = batch
            .columns()
            .get(index)
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .ok_or_else(|| {
                EngineError::Internal(format!("the column {index} of the groups isn't an integer"))
            })?;
        values.extend(column);
    }
    Ok(values)
}

/// # Returns
///
/// The error for an aggregation without groups that didn't return one row.
fn not_one_row() -> EngineError {
    EngineError::Internal("the aggregation didn't return exactly one row".to_owned())
}

/// # Returns
///
/// The type of the arrays of a column.
const fn data_type(column_type: ColumnType) -> DataType {
    match column_type {
        ColumnType::Int64 => DataType::Int64,
        ColumnType::Float64 => DataType::Float64,
        ColumnType::Boolean => DataType::UInt8,
    }
}
