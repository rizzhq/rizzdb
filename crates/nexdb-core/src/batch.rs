//! Column batches (ADR 0009) and single-column filters (Phase 4 spec).

use std::ops::Bound;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, RowId};
use crate::schema::DataType;
use crate::value::{F64, Json, Value};

/// Typed column values. NULL slots hold a type default; [`Column::validity`] says which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnVec {
    /// `Int64` values.
    Int64(Vec<i64>),
    /// `Float64` values.
    Float64(Vec<F64>),
    /// `Bool` values.
    Bool(Vec<bool>),
    /// `Text` values.
    Text(Vec<Arc<str>>),
    /// `Json` values.
    Json(Vec<Json>),
}

/// One column of a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// Values.
    pub data: ColumnVec,
    /// `validity[i]` is false for NULL.
    pub validity: Vec<bool>,
}

impl Column {
    /// An empty column of a type.
    pub fn empty(data_type: DataType) -> Self {
        let data = match data_type {
            DataType::Int64 => ColumnVec::Int64(Vec::new()),
            DataType::Float64 => ColumnVec::Float64(Vec::new()),
            DataType::Bool => ColumnVec::Bool(Vec::new()),
            DataType::Text => ColumnVec::Text(Vec::new()),
            DataType::Json => ColumnVec::Json(Vec::new()),
        };
        Self {
            data,
            validity: Vec::new(),
        }
    }

    /// Number of values.
    pub fn len(&self) -> usize {
        self.validity.len()
    }

    /// Whether the column is empty.
    pub fn is_empty(&self) -> bool {
        self.validity.is_empty()
    }

    /// Appends a value of the column's type, or NULL.
    ///
    /// # Panics
    ///
    /// Panics if the value has a different type.
    pub fn push(&mut self, value: &Value) {
        self.validity.push(*value != Value::Null);
        match (&mut self.data, value) {
            (ColumnVec::Int64(v), Value::Int64(x)) => v.push(*x),
            (ColumnVec::Int64(v), Value::Null) => v.push(0),
            (ColumnVec::Float64(v), Value::Float64(x)) => v.push(*x),
            (ColumnVec::Float64(v), Value::Null) => v.push(F64::new(0.0)),
            (ColumnVec::Bool(v), Value::Bool(x)) => v.push(*x),
            (ColumnVec::Bool(v), Value::Null) => v.push(false),
            (ColumnVec::Text(v), Value::Text(x)) => v.push(x.clone()),
            (ColumnVec::Text(v), Value::Null) => v.push(Arc::from("")),
            (ColumnVec::Json(v), Value::Json(x)) => v.push(x.clone()),
            (ColumnVec::Json(v), Value::Null) => v.push(Json::parse("null").expect("valid JSON")),
            (data, value) => panic!("{value:?} does not fit column {data:?}"),
        }
    }

    /// The value at `i`.
    pub fn get(&self, i: usize) -> Value {
        if !self.validity[i] {
            return Value::Null;
        }
        match &self.data {
            ColumnVec::Int64(v) => Value::Int64(v[i]),
            ColumnVec::Float64(v) => Value::Float64(v[i]),
            ColumnVec::Bool(v) => Value::Bool(v[i]),
            ColumnVec::Text(v) => Value::Text(v[i].clone()),
            ColumnVec::Json(v) => Value::Json(v[i].clone()),
        }
    }
}

/// Rows in `RowId` order, stored by column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// Row identities, one per row.
    pub row_ids: Vec<RowId>,
    /// Columns, each with one value per row.
    pub columns: Vec<Column>,
}

impl Batch {
    /// Builds a batch from rows (values in column order).
    pub fn from_rows(types: &[DataType], rows: Vec<(RowId, Vec<Value>)>) -> Self {
        let mut columns: Vec<Column> = types.iter().map(|t| Column::empty(*t)).collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, values) in rows {
            row_ids.push(id);
            for (c, v) in columns.iter_mut().zip(&values) {
                c.push(v);
            }
        }
        Self { row_ids, columns }
    }

    /// The rows (values in column order).
    pub fn rows(&self) -> Vec<(RowId, Vec<Value>)> {
        (0..self.row_ids.len())
            .map(|i| {
                (
                    self.row_ids[i],
                    self.columns.iter().map(|c| c.get(i)).collect(),
                )
            })
            .collect()
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.row_ids.len()
    }

    /// Whether the batch has no rows.
    pub fn is_empty(&self) -> bool {
        self.row_ids.is_empty()
    }
}

/// A filter on one column: non-NULL values of the column's type inside the bounds (SQL
/// three-valued logic: NULL never matches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueRange {
    /// Filtered column (of the table).
    pub column: ColumnId,
    /// Lower bound.
    pub lower: Bound<Value>,
    /// Upper bound.
    pub upper: Bound<Value>,
}

impl ValueRange {
    /// Checks that each bounded side has the column's type.
    pub fn validate(&self, data_type: DataType) -> Result<()> {
        for bound in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound
                && v.data_type() != Some(data_type)
            {
                return Err(Error::TypeMismatch {
                    column: self.column,
                });
            }
        }
        Ok(())
    }

    /// Whether a value matches.
    pub fn matches(&self, value: &Value) -> bool {
        if *value == Value::Null {
            return false;
        }
        let above = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => value >= l,
            Bound::Excluded(l) => value > l,
        };
        let below = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => value <= u,
            Bound::Excluded(u) => value < u,
        };
        above && below
    }

    /// Whether some non-NULL value in `[min, max]` could match (zone-map test; false positives
    /// allowed, false negatives never).
    pub fn may_match(&self, min: &Value, max: &Value) -> bool {
        let above = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => min <= u,
            Bound::Excluded(u) => min < u,
        };
        let below = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => max >= l,
            Bound::Excluded(l) => max > l,
        };
        above && below
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PartitionId;

    #[test]
    fn batch_round_trips_rows_with_nulls() {
        let rows = vec![
            (
                RowId::new(PartitionId::ZERO, 1),
                vec![Value::text("a"), Value::float(1.5)],
            ),
            (
                RowId::new(PartitionId::ZERO, 4),
                vec![Value::Null, Value::Null],
            ),
        ];
        let b = Batch::from_rows(&[DataType::Text, DataType::Float64], rows.clone());
        assert_eq!(b.len(), 2);
        assert_eq!(b.rows(), rows);
    }

    #[test]
    fn value_range_semantics() {
        let r = ValueRange {
            column: ColumnId::new(2),
            lower: Bound::Excluded(Value::float(1.0)),
            upper: Bound::Unbounded,
        };
        assert!(!r.matches(&Value::Null));
        assert!(!r.matches(&Value::float(1.0)));
        assert!(r.matches(&Value::float(f64::NAN)), "NaN sorts above +inf");
        assert!(r.may_match(&Value::float(0.0), &Value::float(2.0)));
        assert!(!r.may_match(&Value::float(-5.0), &Value::float(1.0)));
        assert_eq!(
            r.validate(DataType::Int64),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
    }
}
