//! Batch kernels (Phase 6 spec, "Operators"): three-valued filter evaluation with typed
//! comparison kernels, and typed `COUNT`/`SUM` accumulation.

use std::cmp::Ordering;

use nexdb_core::query::{BoundExpr, CmpOp};
use nexdb_core::{Batch, Column, ColumnId, ColumnVec, Value};

/// Three-valued truth: `None` is SQL NULL.
pub(crate) type Tri = Option<bool>;

/// Maps a table column to its batch position.
pub(crate) struct Layout<'a>(pub &'a [ColumnId]);

impl Layout<'_> {
    pub fn column<'b>(&self, batch: &'b Batch, c: ColumnId) -> &'b Column {
        let i = self.0.iter().position(|x| *x == c).expect("needed column");
        &batch.columns[i]
    }
}

/// Typed `column op literal` (no per-row `Value`); `None` for unsupported type pairs.
fn cmp_typed(col: &Column, op: CmpOp, lit: &Value) -> Option<Vec<Tri>> {
    fn map<T>(v: &[T], valid: &[bool], f: impl Fn(&T) -> Ordering, op: CmpOp) -> Vec<Tri> {
        v.iter()
            .zip(valid)
            .map(|(x, ok)| ok.then(|| op.holds(f(x))))
            .collect()
    }
    Some(match (&col.data, lit) {
        (_, Value::Null) => vec![None; col.len()],
        (ColumnVec::Int64(v), Value::Int64(x)) => map(v, &col.validity, |a| a.cmp(x), op),
        (ColumnVec::Float64(v), Value::Float64(x)) => map(v, &col.validity, |a| a.cmp(x), op),
        (ColumnVec::Text(v), Value::Text(x)) => {
            map(v, &col.validity, |a| a.as_ref().cmp(x.as_ref()), op)
        }
        _ => return None,
    })
}

/// Per-row values of a value expression (column or literal).
fn values(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Value> {
    match e {
        BoundExpr::Column(c, _) => {
            let col = layout.column(batch, *c);
            (0..batch.len()).map(|i| col.get(i)).collect()
        }
        BoundExpr::Literal(v) => vec![v.clone(); batch.len()],
        other => eval(other, batch, layout)
            .into_iter()
            .map(|t| t.map_or(Value::Null, Value::Bool))
            .collect(),
    }
}

/// Evaluates a boolean expression over every row of the batch.
pub(crate) fn eval(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Tri> {
    let n = batch.len();
    match e {
        BoundExpr::Literal(Value::Bool(b)) => vec![Some(*b); n],
        BoundExpr::Literal(_) => vec![None; n],
        BoundExpr::Column(..) => values(e, batch, layout)
            .into_iter()
            .map(|v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .collect(),
        BoundExpr::Cmp(op, a, b) => {
            if let Some((c, op, lit)) = column_literal(*op, a, b)
                && let Some(out) = cmp_typed(layout.column(batch, c), op, lit)
            {
                return out;
            }
            values(a, batch, layout)
                .iter()
                .zip(values(b, batch, layout))
                .map(|(x, y)| x.sql_cmp(&y).map(|o| op.holds(o)))
                .collect()
        }
        BoundExpr::And(a, b) => eval(a, batch, layout)
            .into_iter()
            .zip(eval(b, batch, layout))
            .map(|(x, y)| match (x, y) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            })
            .collect(),
        BoundExpr::Or(a, b) => eval(a, batch, layout)
            .into_iter()
            .zip(eval(b, batch, layout))
            .map(|(x, y)| match (x, y) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            })
            .collect(),
        BoundExpr::Not(a) => eval(a, batch, layout)
            .into_iter()
            .map(|x| x.map(|b| !b))
            .collect(),
        BoundExpr::IsNull(a) => match a.as_ref() {
            BoundExpr::Column(c, _) => layout
                .column(batch, *c)
                .validity
                .iter()
                .map(|ok| Some(!ok))
                .collect(),
            BoundExpr::Literal(v) => vec![Some(*v == Value::Null); n],
            other => eval(other, batch, layout)
                .into_iter()
                .map(|t| Some(t.is_none()))
                .collect(),
        },
    }
}

/// `column op literal` with either operand order (any operator, NULL literals included).
fn column_literal<'a>(
    op: CmpOp,
    a: &'a BoundExpr,
    b: &'a BoundExpr,
) -> Option<(ColumnId, CmpOp, &'a Value)> {
    match (a, b) {
        (BoundExpr::Column(c, _), BoundExpr::Literal(v)) => Some((*c, op, v)),
        (BoundExpr::Literal(v), BoundExpr::Column(c, _)) => Some((*c, op.flipped(), v)),
        _ => None,
    }
}

/// The rows where the filter is `TRUE`, ascending.
pub(crate) fn select(filter: Option<&BoundExpr>, batch: &Batch, layout: &Layout<'_>) -> Vec<usize> {
    match filter {
        None => (0..batch.len()).collect(),
        Some(f) => eval(f, batch, layout)
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| (t == Some(true)).then_some(i))
            .collect(),
    }
}

/// Per-group typed accumulation of `COUNT`/`SUM` inputs over the selected rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct Sums {
    pub non_null: i64,
    pub int: i128,
    pub float: f64,
}

/// Accumulates `col` into `sums[group[k]]` for every selected row `rows[k]`, in row order.
pub(crate) fn accumulate(col: &Column, rows: &[usize], group: &[usize], sums: &mut [Sums]) {
    match &col.data {
        ColumnVec::Int64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g].non_null += 1;
                    sums[g].int += i128::from(v[r]);
                }
            }
        }
        ColumnVec::Float64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g].non_null += 1;
                    sums[g].float += v[r].get();
                }
            }
        }
        _ => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g].non_null += 1;
                }
            }
        }
    }
}
