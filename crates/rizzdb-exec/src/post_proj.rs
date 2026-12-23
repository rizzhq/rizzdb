//! Shared post-scan projection planning and batch packing helpers used by both [`crate::window`]
//! and [`crate::project_set`] so aggregate-under-window and aggregate-under-SRF share one
//! canonical base-plan construction path.

use rizzdb_core::ast::Order;
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};
use rizzdb_sql::{
    BoundOrderTarget, BoundProjection, BoundSelect, ColumnBinding, ExprType, SlotId, TypedExpr,
};

use crate::aggregate;
use crate::select::{self, SelectPlan, Source, covered};

/// Builds the base [`SelectPlan`] (either an [`aggregate::plan`] or a row scan projecting every
/// input column), its column types, and the mutable list of output expressions (projections plus
/// expression `ORDER BY` targets) from which `window` or `project_set` extracts its calls.
pub(crate) fn plan_base_and_outputs(
    s: &BoundSelect,
) -> Option<(SelectPlan, Vec<DataType>, Vec<TypedExpr>)> {
    if aggregate::aggregates(s) {
        let (agg, outputs, having) = aggregate::plan(s)?;
        let base_types = agg.types().to_vec();
        let base_cols: Vec<(String, DataType)> = base_types
            .iter()
            .enumerate()
            .map(|(i, t)| (format!("#b{i}"), *t))
            .collect();
        let identity: Vec<TypedExpr> = base_types
            .iter()
            .enumerate()
            .map(|(i, t)| {
                TypedExpr::Column(ColumnBinding {
                    scope: s.input_scope.scope_id,
                    slot: SlotId(i),
                    depth: 0,
                    data_type: *t,
                })
            })
            .collect();
        let mut shape = s.clone();
        shape.distinct = false;
        shape.order_by.clear();
        (
            shape.limit,
            shape.offset,
            shape.limit_expr,
            shape.offset_expr,
        ) = (None, None, None, None);
        if let Some(h) = &having
            && !covered(h)
        {
            return None;
        }
        let base_plan = select::finish(
            Source::Aggregate(Box::new(agg)),
            &shape,
            &base_cols,
            having,
            identity,
            Vec::new(),
            None,
        )?;
        Some((base_plan, base_types, outputs))
    } else {
        let mut inner = s.clone();
        inner.order_by.clear();
        inner.distinct = false;
        inner.wildcard = false;
        (
            inner.limit,
            inner.offset,
            inner.limit_expr,
            inner.offset_expr,
        ) = (None, None, None, None);
        let base_types: Vec<DataType> = if inner.input_scope.entries.is_empty() {
            inner.projections = vec![BoundProjection {
                name: "#dummy".to_owned(),
                expr: TypedExpr::Literal(Value::Int64(0), ExprType::Known(DataType::Int64)),
                data_type: DataType::Int64,
            }];
            vec![DataType::Int64]
        } else {
            inner.projections = inner
                .input_scope
                .entries
                .iter()
                .map(|e| BoundProjection {
                    name: e.name.clone(),
                    expr: TypedExpr::Column(e.binding),
                    data_type: e.binding.data_type,
                })
                .collect();
            inner
                .input_scope
                .entries
                .iter()
                .map(|e| e.binding.data_type)
                .collect()
        };
        let base_cols: Vec<(String, DataType)> = inner
            .projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        let base_plan = select::plan_rows(&inner, &base_cols)?;
        let mut outputs: Vec<TypedExpr> = s.projections.iter().map(|p| p.expr.clone()).collect();
        for o in &s.order_by {
            if let BoundOrderTarget::Expr(e) = &o.target {
                outputs.push(e.clone());
            }
        }
        Some((base_plan, base_types, outputs))
    }
}

/// Maps `s.order_by` onto output-column slot positions (`0..visible` for `OutputSlot`, `visible..`
/// for appended `ORDER BY` expressions).
pub(crate) fn build_order_sort(s: &BoundSelect, visible: usize) -> Vec<(usize, Order)> {
    let mut sort = Vec::with_capacity(s.order_by.len());
    let mut extra = visible;
    for o in &s.order_by {
        match &o.target {
            BoundOrderTarget::OutputSlot(slot) => sort.push((slot.0, o.order)),
            BoundOrderTarget::Expr(_) => {
                sort.push((extra, o.order));
                extra += 1;
            }
        }
    }
    sort
}

/// Allocates typed output columns for `capacity` rows.
pub(crate) fn empty_columns(types: &[DataType], capacity: usize) -> Vec<Column> {
    types
        .iter()
        .map(|t| Column::with_capacity(*t, capacity))
        .collect()
}

/// Appends one extended row (base columns followed by computed columns) into `cols`.
pub(crate) fn push_extended_row(
    cols: &mut [Column],
    base: &[Value],
    computed: &[Value],
) -> Result<()> {
    let base_len = base.len();
    for (c, v) in cols[..base_len].iter_mut().zip(base) {
        c.try_push(v)
            .map_err(|message| Error::InvalidQuery { message })?;
    }
    for (c, v) in cols[base_len..].iter_mut().zip(computed) {
        c.try_push(v)
            .map_err(|message| Error::InvalidQuery { message })?;
    }
    Ok(())
}

/// Packs `rows` (where each row already has `types.len()` values) into a [`ResultBatch`] using
/// checked [`Column::try_push`].
#[allow(dead_code)]
pub(crate) fn pack_rows(rows: &[Vec<Value>], types: &[DataType]) -> Result<ResultBatch> {
    let mut cols = empty_columns(types, rows.len());
    for row in rows {
        for (c, v) in cols.iter_mut().zip(row) {
            c.try_push(v)
                .map_err(|message| Error::InvalidQuery { message })?;
        }
    }
    Ok(ResultBatch::new(cols))
}
