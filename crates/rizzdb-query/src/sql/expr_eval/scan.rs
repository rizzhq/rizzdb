//! Computed scan, join, JSON pushdown, sort, distinct, and post-op execution (`ADR-0062`).

use super::super::parser::{ColRef, SelectItem, SelectStmt, SqlExpr};
use super::agg::exec_agg_with_exprs;
use super::*;
use crate::reader::Reader;
use crate::{Order, ResultSet};
use rizzdb_core::{Column, DataType, Result, ResultBatch, Value};
use std::cmp::Ordering;

/// Executes a `SELECT` statement that uses computed expression features (`SELECT` without `FROM`,
/// `SelectItem::Expr`, or computed `WHERE`/`HAVING` expressions).
pub(crate) fn exec_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    let _clock = StatementClockGuard::enter();
    if select.from.is_none() {
        return exec_select_no_from(bound);
    }
    if bound.is_aggregate() {
        exec_agg_with_exprs(reader, select, bound)
    } else {
        exec_scan_with_exprs(reader, select, bound)
    }
}

/// Attempts to stream a non-aggregate expression `SELECT` directly through the vectorized
/// batch evaluator without materializing the full result set. Returns `Ok(None)` when the query
/// requires aggregation, JSON subcolumn pushdown, or row-level fallback.
pub(crate) fn try_stream_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    bound: &rizzdb_sql::BoundSelect,
    sink: &mut impl FnMut(super::super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    if select.from.is_none() || !select.joins.is_empty() || select.distinct {
        return Ok(None);
    }
    if bound.is_aggregate() || !bound.order_by.is_empty() {
        return Ok(None);
    }
    if super::super::fts_pushdown::select_has_fts_expr(select) {
        return Ok(None);
    }
    if matches!(
        crate::plan::optimizer::optimize_sql_physical(
            reader,
            select,
            crate::plan::optimizer::OptimizeTarget::JsonScan,
            false,
        )?,
        crate::plan::optimizer::SqlPhysicalPlan::JsonBitmapScan { .. }
    ) {
        return Ok(None);
    }

    super::super::vec_expr::try_stream_scan_vectorized(reader, bound, sink)
}

fn exec_select_no_from(bound: &rizzdb_sql::BoundSelect) -> Result<ResultSet> {
    let mut meta: Vec<(String, DataType)> = bound
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    if let Some(f) = &bound.filter
        && !expect_bool_condition(super::eval_typed_expr(f, &[], &[])?, "WHERE")?
    {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let mut row_guard = crate::budget::BudgetGuard::new();
    let mut row = Vec::with_capacity(bound.projections.len());
    for p in &bound.projections {
        let val = super::eval_typed_expr(&p.expr, &[], &[])?;
        if crate::budget::metered() {
            row_guard.reserve(crate::budget::value_bytes(&val))?;
        }
        row.push(val);
    }
    let key = bound
        .order_by
        .iter()
        .map(|o| match &o.target {
            rizzdb_sql::BoundOrderTarget::OutputSlot(s) => Ok(row[s.0].clone()),
            rizzdb_sql::BoundOrderTarget::Expr(e) => super::eval_typed_expr(e, &[], &[]),
        })
        .collect::<Result<Vec<_>>>()?;
    let mut rows = vec![row];
    apply_post_ops_with_keys(
        &mut rows,
        vec![key],
        &mut meta,
        &orders(&bound.order_by),
        bound.distinct,
        bound.offset.unwrap_or(0),
        bound.limit,
    )?;
    rows_to_result_set(meta, rows)
}

fn exec_scan_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    if let Some(rs) = super::super::vec_expr::try_exec_scan_vectorized(reader, bound)? {
        return Ok(rs);
    }
    super::super::subquery::bound_exec::exec_bound_with(reader, select, bound)
}

pub(crate) fn collect_expr_cols(expr: &SqlExpr, out: &mut Vec<ColRef>) {
    match expr {
        SqlExpr::Column(c) => out.push(c.clone()),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_expr_cols(a, out);
            collect_expr_cols(b, out);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::InSet { expr: a, .. } => {
            collect_expr_cols(a, out)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_expr_cols(expr, out);
            collect_expr_cols(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_expr_cols(op, out);
            }
            for (w, t) in branches {
                collect_expr_cols(w, out);
                collect_expr_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_expr_cols(el, out);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_expr_cols(a, out);
            }
        }
        SqlExpr::Cast { expr, .. } => collect_expr_cols(expr, out),
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_expr_cols(a, out);
            }
        }
    }
}

pub(crate) fn select_item_name(item: &SelectItem, idx: usize) -> String {
    match item {
        SelectItem::Wildcard => "*".to_owned(),
        SelectItem::QualifiedWildcard(q) => format!("{q}.*"),
        SelectItem::Column { col, alias } => alias.clone().unwrap_or_else(|| col.column.clone()),
        SelectItem::Agg { func, col, alias } => alias
            .clone()
            .unwrap_or_else(|| func.output_name(col.as_ref().map(|c| c.column.as_str()))),
        SelectItem::Expr { alias, .. } => alias.clone().unwrap_or_else(|| format!("expr_{idx}")),
    }
}

pub(crate) fn cmp_order_val(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (x, y) if x.kind().is_some() && x.kind() == y.kind() => {
            let ord = x.sql_cmp(y).unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
        _ => Ordering::Equal,
    }
}

/// Reconciles per-column value types across all output rows (`ADR-0026`):
/// - Mixed-scale `Decimal` values in the same column are losslessly widened via
///   [`DataType::common_type`] + [`Value::coerce_to_type`] (or rejected if rescaling overflows 18
///   digits).
/// - Incompatible types in the same column return `InvalidQuery` instead of panicking or silently
///   reinterpreting physical storage in `Column::push`.
pub(crate) fn reconcile_result_columns(
    meta: &mut [(String, DataType)],
    rows: &mut [Vec<Value>],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    for (ci, (col_name, col_dt)) in meta.iter_mut().enumerate() {
        let mut common: Option<DataType> = None;
        for row in rows.iter() {
            if let Some(dt) = value_data_type(&row[ci]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in column {col_name:?}"
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        // Preserve a table column's exact declared `DataType` (e.g. `Decimal(10, 2)`) when it
        // already admits every non-NULL value in the column; otherwise adopt the reconciled type.
        let keep_declared = rows
            .iter()
            .all(|r| r[ci] == Value::Null || col_dt.admits(&r[ci]));
        if !keep_declared {
            let can_coerce_to_declared = col_dt.decimal_scale_ge(target)
                && rows
                    .iter()
                    .all(|r| r[ci] == Value::Null || r[ci].clone().coerce_to_type(*col_dt).is_ok());
            if can_coerce_to_declared {
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !col_dt.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(*col_dt)?;
                    }
                }
            } else {
                let target = col_dt.common_type(target).unwrap_or(target);
                *col_dt = target;
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !target.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(target)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Reconciles pre-evaluated `ORDER BY` sort keys so mixed-scale `Decimal`s compare at a common
/// scale and incompatible types fail with `InvalidQuery` instead of panicking in `sql_cmp`.
pub(crate) fn reconcile_sort_keys(keys: &mut [Vec<Value>], key_count: usize) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    for ki in 0..key_count {
        let mut common: Option<DataType> = None;
        for row_keys in keys.iter() {
            if let Some(dt) = value_data_type(&row_keys[ki]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in ORDER BY key {}",
                            ki + 1
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        for row_keys in keys.iter_mut() {
            if row_keys[ki] != Value::Null && !target.admits(&row_keys[ki]) {
                let val = std::mem::replace(&mut row_keys[ki], Value::Null);
                row_keys[ki] = val.coerce_to_type(target)?;
            }
        }
    }
    Ok(())
}

/// The directions of bound sort keys, in order.
pub(crate) fn orders(order_by: &[rizzdb_sql::BoundOrderItem]) -> Vec<Order> {
    order_by.iter().map(|o| o.order).collect()
}

/// Sorts `rows` by `sort_keys` (one key row per row, compared in `orders`' directions), then
/// applies `DISTINCT`, `OFFSET` and `LIMIT`. The bound statement resolved every key.
pub(crate) fn apply_post_ops_with_keys(
    rows: &mut Vec<Vec<Value>>,
    mut sort_keys: Vec<Vec<Value>>,
    meta: &mut [(String, DataType)],
    orders: &[Order],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    reconcile_result_columns(meta, rows)?;
    if !orders.is_empty() {
        reconcile_sort_keys(&mut sort_keys, orders.len())?;
        let mut idx: Vec<usize> = (0..rows.len()).collect();
        idx.sort_by(|&ai, &bi| {
            for (ki, order) in orders.iter().enumerate() {
                let ord = cmp_order_val(&sort_keys[ai][ki], &sort_keys[bi][ki], *order);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        let old = std::mem::take(rows);
        let mut slots: Vec<Option<Vec<Value>>> = old.into_iter().map(Some).collect();
        rows.reserve(idx.len());
        for i in idx {
            rows.push(slots[i].take().expect("unique index"));
        }
    }
    if distinct {
        let mut seen: HashSet<
            Vec<SqlSetValue>,
            std::hash::BuildHasherDefault<crate::kernels::FxHasher>,
        > = HashSet::with_capacity_and_hasher(rows.len(), Default::default());
        let mut unique: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        let mut guard = crate::budget::BudgetGuard::new();
        let metered = crate::budget::metered();
        let mut pending_bytes = 0usize;
        for (i, row) in rows.drain(..).enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let key: Vec<SqlSetValue> = row.iter().cloned().map(SqlSetValue).collect();
            if seen.insert(key) {
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + row.iter().map(crate::budget::value_bytes).sum::<usize>();
                    if pending_bytes >= 64 * 1024 {
                        guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                unique.push(row);
            }
        }
        if metered && pending_bytes > 0 {
            guard.reserve(pending_bytes)?;
        }
        *rows = unique;
    }
    if offset >= rows.len() {
        rows.clear();
        return Ok(());
    }
    if offset > 0 {
        rows.drain(..offset);
    }
    if let Some(lim) = limit
        && rows.len() > lim
    {
        rows.truncate(lim);
    }
    Ok(())
}

pub(crate) fn rows_to_result_set(
    mut meta: Vec<(String, DataType)>,
    mut rows: Vec<Vec<Value>>,
) -> Result<ResultSet> {
    if rows.is_empty() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    reconcile_result_columns(&mut meta, &mut rows)?;
    let mut cols: Vec<Column> = meta.iter().map(|(_, dt)| Column::empty(*dt)).collect();
    for row in &rows {
        for (col, val) in cols.iter_mut().zip(row.iter()) {
            col.push(val);
        }
    }
    Ok(ResultSet::new(meta, vec![ResultBatch::new(cols)]))
}
