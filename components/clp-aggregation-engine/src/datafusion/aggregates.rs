//! Aggregates for which `DataFusion` has other rules than Presto.

use std::sync::Arc;
use std::sync::LazyLock;

use arrow_array::Array;
use arrow_array::ArrayRef;
use arrow_array::BooleanArray;
use arrow_array::Int64Array;
use arrow_array::PrimitiveArray;
use arrow_array::cast::AsArray;
use arrow_array::types::ArrowPrimitiveType;
use arrow_array::types::Float64Type;
use arrow_array::types::Int64Type;
use arrow_schema::DataType;
use datafusion_common::DataFusionError;
use datafusion_common::ScalarValue;
use datafusion_expr::Accumulator;
use datafusion_expr::AggregateUDF;
use datafusion_expr::AggregateUDFImpl;
use datafusion_expr::EmitTo;
use datafusion_expr::GroupsAccumulator;
use datafusion_expr::Signature;
use datafusion_expr::Volatility;
use datafusion_expr::function::AccumulatorArgs;

use crate::accumulate::SumOverflow;
use crate::accumulate::add_floats;
use crate::accumulate::add_integers;
use crate::accumulate::max_float;
use crate::accumulate::min_float;

/// An aggregate with the rules of Presto.
#[derive(Debug, Eq, Hash, PartialEq)]
pub struct PrestoAggregate {
    function: Function,
    signature: Signature,
}

impl PrestoAggregate {
    /// # Returns
    ///
    /// The sum of [`i64`]s, which fails with [`crate::accumulate::SumOverflow`] if it leaves their
    /// range.
    pub fn integer_sum() -> Arc<AggregateUDF> {
        static FUNCTION: LazyLock<Arc<AggregateUDF>> =
            LazyLock::new(|| PrestoAggregate::create(Function::IntegerSum));
        Arc::clone(&FUNCTION)
    }

    /// # Returns
    ///
    /// The sum of [`f64`]s, added in the order of the rows.
    pub fn float_sum() -> Arc<AggregateUDF> {
        static FUNCTION: LazyLock<Arc<AggregateUDF>> =
            LazyLock::new(|| PrestoAggregate::create(Function::FloatSum));
        Arc::clone(&FUNCTION)
    }

    /// # Returns
    ///
    /// The minimum of [`f64`]s, where NaN is the largest number.
    pub fn float_min() -> Arc<AggregateUDF> {
        static FUNCTION: LazyLock<Arc<AggregateUDF>> =
            LazyLock::new(|| PrestoAggregate::create(Function::FloatMin));
        Arc::clone(&FUNCTION)
    }

    /// # Returns
    ///
    /// The maximum of [`f64`]s, where NaN is the largest number.
    pub fn float_max() -> Arc<AggregateUDF> {
        static FUNCTION: LazyLock<Arc<AggregateUDF>> =
            LazyLock::new(|| PrestoAggregate::create(Function::FloatMax));
        Arc::clone(&FUNCTION)
    }

    /// # Returns
    ///
    /// The function as one of `DataFusion`'s.
    fn create(function: Function) -> Arc<AggregateUDF> {
        let data_type = match function {
            Function::IntegerSum => DataType::Int64,
            Function::FloatSum | Function::FloatMin | Function::FloatMax => DataType::Float64,
        };
        Arc::new(AggregateUDF::new_from_impl(Self {
            function,
            signature: Signature::exact(vec![data_type], Volatility::Immutable),
        }))
    }
}

impl AggregateUDFImpl for PrestoAggregate {
    fn name(&self) -> &str {
        match self.function {
            Function::IntegerSum => "presto_integer_sum",
            Function::FloatSum => "presto_float_sum",
            Function::FloatMin => "presto_float_min",
            Function::FloatMax => "presto_float_max",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType, DataFusionError> {
        Ok(arg_types[0].clone())
    }

    fn accumulator(&self, _args: AccumulatorArgs) -> Result<Box<dyn Accumulator>, DataFusionError> {
        Ok(match self.function {
            Function::IntegerSum => Box::new(IntegerSum::default()),
            Function::FloatSum => Box::new(FloatAccumulator {
                value: 0.0,
                has_values: false,
                add: add_floats,
            }),
            Function::FloatMin => Box::new(FloatAccumulator {
                value: f64::NAN,
                has_values: false,
                add: min_float,
            }),
            Function::FloatMax => Box::new(FloatAccumulator {
                value: f64::NEG_INFINITY,
                has_values: false,
                add: max_float,
            }),
        })
    }

    fn groups_accumulator_supported(&self, _args: AccumulatorArgs) -> bool {
        Function::IntegerSum == self.function
    }

    fn create_groups_accumulator(
        &self,
        _args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>, DataFusionError> {
        Ok(Box::new(IntegerSums::default()))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Function {
    IntegerSum,
    FloatSum,
    FloatMin,
    FloatMax,
}

#[derive(Debug, Default)]
struct IntegerSum {
    sum: Option<i64>,
}

impl Accumulator for IntegerSum {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<(), DataFusionError> {
        for_each_run(values[0].as_primitive::<Int64Type>(), |values| {
            let sum = add_integers(
                self.sum.unwrap_or_default(),
                values.iter().copied(),
                values.len(),
            )
            .map_err(|error| DataFusionError::External(Box::new(error)))?;
            self.sum = Some(sum);
            Ok(())
        })
    }

    fn evaluate(&mut self) -> Result<ScalarValue, DataFusionError> {
        Ok(ScalarValue::Int64(self.sum))
    }

    fn size(&self) -> usize {
        size_of_val(self)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>, DataFusionError> {
        Ok(vec![self.evaluate()?])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<(), DataFusionError> {
        self.update_batch(states)
    }
}

/// The sum of each group.
#[derive(Debug, Default)]
struct IntegerSums {
    sums: Vec<Option<i64>>,
}

impl GroupsAccumulator for IntegerSums {
    fn update_batch(
        &mut self,
        values: &[ArrayRef],
        group_indices: &[usize],
        opt_filter: Option<&BooleanArray>,
        total_num_groups: usize,
    ) -> Result<(), DataFusionError> {
        self.sums.resize(total_num_groups, None);
        let values = values[0].as_primitive::<Int64Type>();
        if values.null_count() == values.len() {
            return Ok(());
        }
        for (row, (value, group)) in values.iter().zip(group_indices).enumerate() {
            let is_selected =
                opt_filter.is_none_or(|filter| filter.is_valid(row) && filter.value(row));
            if let Some(value) = value.filter(|_| is_selected) {
                let sum = &mut self.sums[*group];
                *sum = Some(
                    sum.unwrap_or_default()
                        .checked_add(value)
                        .ok_or_else(|| DataFusionError::External(Box::new(SumOverflow)))?,
                );
            }
        }
        Ok(())
    }

    fn evaluate(&mut self, emit_to: EmitTo) -> Result<ArrayRef, DataFusionError> {
        Ok(Arc::new(Int64Array::from(
            emit_to.take_needed(&mut self.sums),
        )))
    }

    fn state(&mut self, emit_to: EmitTo) -> Result<Vec<ArrayRef>, DataFusionError> {
        Ok(vec![self.evaluate(emit_to)?])
    }

    fn merge_batch(
        &mut self,
        values: &[ArrayRef],
        group_indices: &[usize],
        total_num_groups: usize,
    ) -> Result<(), DataFusionError> {
        self.update_batch(values, group_indices, None, total_num_groups)
    }

    fn convert_to_state(
        &self,
        values: &[ArrayRef],
        opt_filter: Option<&BooleanArray>,
    ) -> Result<Vec<ArrayRef>, DataFusionError> {
        if opt_filter.is_some() {
            return Err(DataFusionError::NotImplemented(
                "a sum with a filter".to_owned(),
            ));
        }
        Ok(vec![Arc::clone(&values[0])])
    }

    fn size(&self) -> usize {
        self.sums.capacity() * size_of::<Option<i64>>()
    }
}

#[derive(Debug)]
struct FloatAccumulator {
    value: f64,
    has_values: bool,
    add: fn(f64, &[f64]) -> f64,
}

impl Accumulator for FloatAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<(), DataFusionError> {
        for_each_run(values[0].as_primitive::<Float64Type>(), |values| {
            self.value = (self.add)(self.value, values);
            self.has_values = true;
            Ok(())
        })
    }

    fn evaluate(&mut self) -> Result<ScalarValue, DataFusionError> {
        Ok(ScalarValue::Float64(self.has_values.then_some(self.value)))
    }

    fn size(&self) -> usize {
        size_of_val(self)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>, DataFusionError> {
        Ok(vec![self.evaluate()?])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<(), DataFusionError> {
        self.update_batch(states)
    }
}

/// Calls `function` for each longest run of values without NULLs, in their order.
///
/// # Type Parameters
///
/// * `ValueType` - The type of the values.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * `function`'s errors.
fn for_each_run<ValueType: ArrowPrimitiveType>(
    array: &PrimitiveArray<ValueType>,
    mut function: impl FnMut(&[ValueType::Native]) -> Result<(), DataFusionError>,
) -> Result<(), DataFusionError> {
    match array.nulls().filter(|nulls| 0 != nulls.null_count()) {
        None if array.is_empty() => Ok(()),
        None => function(array.values()),
        Some(nulls) => nulls
            .valid_slices()
            .try_for_each(|(begin, end)| function(&array.values()[begin..end])),
    }
}
