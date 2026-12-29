//! Filtering each table with its own condition.

use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_schema::DataType;
use arrow_schema::Schema;
use datafusion_common::DataFusionError;
use datafusion_common::ScalarValue;
use datafusion_expr::ColumnarValue;
use datafusion_physical_expr::PhysicalExpr;

/// The condition of the table that the rows of a batch belong to.
#[derive(Debug, Eq, Hash, PartialEq)]
pub struct TableFilter {
    /// [`None`] matches every row.
    conditions: Vec<Option<Arc<dyn PhysicalExpr>>>,

    /// The column that has the index of the condition, or [`None`] if there is only one.
    condition_column: Option<usize>,
}

impl TableFilter {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The expression that evaluates the one of `conditions` whose index is in `condition_column`,
    /// where all rows of a batch have the same index.
    pub const fn new(
        conditions: Vec<Option<Arc<dyn PhysicalExpr>>>,
        condition_column: Option<usize>,
    ) -> Self {
        Self {
            conditions,
            condition_column,
        }
    }
}

impl Display for TableFilter {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "one of {} conditions", self.conditions.len())
    }
}

impl PhysicalExpr for TableFilter {
    fn data_type(&self, _input_schema: &Schema) -> Result<DataType, DataFusionError> {
        Ok(DataType::Boolean)
    }

    fn nullable(&self, _input_schema: &Schema) -> Result<bool, DataFusionError> {
        Ok(false)
    }

    fn evaluate(&self, batch: &RecordBatch) -> Result<ColumnarValue, DataFusionError> {
        let index = self.condition_column.map_or(0, |column| {
            batch
                .column(column)
                .as_run::<Int64Type>()
                .values()
                .as_primitive::<Int64Type>()
                .value(0)
        });
        let condition = usize::try_from(index)
            .ok()
            .and_then(|index| self.conditions.get(index))
            .ok_or_else(|| {
                DataFusionError::Internal(format!("there is no condition with the index {index}"))
            })?;
        condition.as_ref().map_or(
            Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))),
            |condition| condition.evaluate(batch),
        )
    }

    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        self.conditions.iter().flatten().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn PhysicalExpr>>,
    ) -> Result<Arc<dyn PhysicalExpr>, DataFusionError> {
        let mut children = children.into_iter();
        Ok(Arc::new(Self {
            conditions: self
                .conditions
                .iter()
                .map(|condition| condition.as_ref().and_then(|_| children.next()))
                .collect(),
            condition_column: self.condition_column,
        }))
    }

    fn fmt_sql(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self}")
    }
}
