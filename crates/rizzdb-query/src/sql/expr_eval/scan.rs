//! Computed scan, join, JSON pushdown, sort, distinct, and post-op execution (`ADR-0062`).

use super::super::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr};
use super::agg::exec_agg_with_exprs;
use super::*;
use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};
use std::cmp::Ordering;

/// Executes a `SELECT` statement that uses computed expression features (`SELECT` without `FROM`,
/// `SelectItem::Expr`, or computed `WHERE`/`HAVING` expressions).
pub(crate) fn exec_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let _clock = StatementClockGuard::enter();
    if select.from.is_none() {
        return exec_select_no_from(reader, select);
    }
    if select_is_aggregate(select) {
        exec_agg_with_exprs(reader, select)
    } else {
        exec_scan_with_exprs(reader, select)
    }
}

/// Attempts to stream a non-aggregate expression `SELECT` directly through the vectorized
/// batch evaluator without materializing the full result set. Returns `Ok(None)` when the query
/// requires aggregation, JSON subcolumn pushdown, or row-level fallback.
pub(crate) fn try_stream_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    sink: &mut impl FnMut(super::super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    if select.from.is_none() || !select.joins.is_empty() || select.distinct {
        return Ok(None);
    }
    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });
    if is_agg || !select.order_by.is_empty() {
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

    super::super::vec_expr::try_stream_scan_vectorized(reader, select, sink)
}

fn exec_select_no_from(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    if !select.joins.is_empty() || !select.group_by.is_empty() || select.having.is_some() {
        return Err(invalid("JOIN, GROUP BY, and HAVING require a FROM clause"));
    }
    fn needs_from(e: &SqlExpr) -> Result<()> {
        match e {
            SqlExpr::Column(c) => Err(invalid(format!(
                "column {:?} requires a FROM clause",
                c.column
            ))),
            SqlExpr::Agg { func, .. } => Err(invalid(format!(
                "aggregate {func:?} requires a FROM clause"
            ))),
            _ => {
                let mut res = Ok(());
                e.for_each_child(|c| {
                    if res.is_ok() {
                        res = needs_from(c);
                    }
                });
                res
            }
        }
    }
    for item in &select.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * requires a FROM clause"));
            }
            SelectItem::Column { col, .. } => needs_from(&SqlExpr::Column(col.clone()))?,
            SelectItem::Agg { func, .. } => {
                return Err(invalid(format!(
                    "aggregate {func:?} requires a FROM clause"
                )));
            }
            SelectItem::Expr { expr, .. } => needs_from(expr)?,
        }
    }
    if let Some(f) = &select.filter {
        needs_from(f)?;
    }
    let bound = rizzdb_sql::bind_and_coerce_select(
        &super::super::ReaderCatalog(reader),
        select,
        rizzdb_sql::BindMode::Strict,
        &mut [],
    )?;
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
    let sort_keys = if bound.order_by.is_empty() {
        None
    } else {
        let key = bound
            .order_by
            .iter()
            .map(|o| match &o.target {
                rizzdb_sql::BoundOrderTarget::OutputSlot(s) => Ok(row[s.0].clone()),
                rizzdb_sql::BoundOrderTarget::Expr(e) => super::eval_typed_expr(e, &[], &[]),
            })
            .collect::<Result<Vec<_>>>()?;
        Some(vec![key])
    };
    let mut rows = vec![row];
    apply_post_ops_with_keys(
        &mut rows,
        sort_keys,
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, rows)
}

fn exec_scan_with_exprs(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    if let Some(rs) = super::super::vec_expr::try_exec_scan_vectorized(reader, select)? {
        return Ok(rs);
    }
    super::super::subquery::bound_exec::exec_bound(reader, select)
}

/// Returns `true` if `expr` contains a cross-numeric comparison (`Int64` vs `Float64` / `Decimal`,
/// `Decimal` vs `Float64`, etc.) that cannot be losslessly coerced to a single column type for
/// index/zone-map pushdown (e.g. `int_col > 1.5`, `int_col = float_col`, `float_col = 2^53 + 1`).
fn infer_plain_operand_dt(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> Option<DataType> {
    match expr {
        SqlExpr::Column(c) => resolve_col_in_schema(c, schema).map(|idx| schema[idx].2),
        SqlExpr::Literal(v) => DataType::of_literal(v),
        SqlExpr::Agg { func, arg } => match func {
            AggFunc::Count | AggFunc::CountDistinct => {
                Some(rizzdb_sql::agg_output_type(*func, None))
            }
            _ => arg
                .as_deref()
                .and_then(|a| infer_plain_operand_dt(a, schema))
                .map(|dt| rizzdb_sql::agg_output_type(*func, Some(dt))),
        },
        _ => None,
    }
}

pub(crate) fn expr_has_non_coercible_mixed_cmp(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> bool {
    match expr {
        SqlExpr::Cmp(_, a, b) => {
            let mixed = match (a.as_ref(), b.as_ref()) {
                (other, SqlExpr::Literal(v)) | (SqlExpr::Literal(v), other) => {
                    if *v == Value::Null {
                        false
                    } else if let (Some(other_dt), Some(lit_dt)) = (
                        infer_plain_operand_dt(other, schema),
                        DataType::of_literal(v),
                    ) {
                        DataType::is_mixed_comparable(other_dt, lit_dt)
                            && v.try_coerce_cmp_literal(other_dt).is_none()
                    } else {
                        false
                    }
                }
                _ => match (
                    infer_plain_operand_dt(a, schema),
                    infer_plain_operand_dt(b, schema),
                ) {
                    (Some(t1), Some(t2)) => {
                        DataType::is_mixed_comparable(t1, t2) && !DataType::comparable(t1, t2)
                    }
                    _ => false,
                },
            };
            mixed
                || expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
        }
        SqlExpr::InSet { expr, values, .. } => {
            if let Some(lhs_dt) = infer_plain_operand_dt(expr, schema)
                && let Some(set_dt) = values.data_type()
                && DataType::is_mixed_comparable(lhs_dt, set_dt)
                && !DataType::comparable(lhs_dt, set_dt)
            {
                return true;
            }
            expr_has_non_coercible_mixed_cmp(expr, schema)
        }
        _ => false,
    }
}

/// Returns `true` if `select`'s `WHERE` or `HAVING` predicate contains a
/// cross-numeric comparison that must run via `expr_eval`'s `sql_cmp_mixed` instead of the
/// strict same-type `BoundExpr` planner.
pub(crate) fn select_has_non_coercible_mixed_cmp(
    reader: &impl Reader,
    select: &SelectStmt,
) -> bool {
    if select.filter.is_none() && select.having.is_none() {
        return false;
    }
    let Ok(schema) = build_scan_schema(reader, select) else {
        return false;
    };
    select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_non_coercible_mixed_cmp(f, &schema))
        || select
            .having
            .as_ref()
            .is_some_and(|h| expr_has_non_coercible_mixed_cmp(h, &schema))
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

/// Returns `(qualifier, column_name, data_type)` for every live column exposed by `FROM` and
/// `INNER`/`LEFT` `JOIN`s in `SELECT *` order.
pub(crate) fn build_scan_schema(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Vec<(String, String, DataType)>> {
    let Some(from) = &select.from else {
        return Ok(Vec::new());
    };
    let table_cols = |name: &str| -> Result<Vec<(String, DataType)>> {
        let def = reader.table_def(reader.table_id(name)?)?;
        Ok(def
            .live_columns()
            .map(|(_, col)| (col.name.clone(), col.data_type))
            .collect())
    };
    // The columns of `*` over the FROM clause's namespace.
    let mut scope = rizzdb_sql::BindScope::new(rizzdb_sql::ScopeId(0));
    scope.push_item(Some(from.qualifier()), table_cols(&from.name)?)?;
    for jc in &select.joins {
        let cols = table_cols(&jc.table.name)?;
        let joined = scope.push_join(Some(jc.table.qualifier()), cols, jc.natural)?;
        scope.close_join(jc.kind, &joined);
    }
    Ok(scope
        .star()
        .map(|e| {
            (
                e.qualifier.clone().unwrap_or_default(),
                e.name.clone(),
                e.binding.data_type,
            )
        })
        .collect())
}

fn resolve_col_in_schema(c: &ColRef, schema: &[(String, String, DataType)]) -> Option<usize> {
    rizzdb_sql::resolve_named(
        c,
        schema
            .iter()
            .map(|(qual, name, _)| (name.as_str(), Some(qual.as_str()))),
    )
    .ok()
    .flatten()
}

pub(crate) fn resolve_col_in_meta(
    c: &ColRef,
    cols: &[(String, DataType)],
    quals: &[String],
) -> Result<usize> {
    rizzdb_sql::resolve_flat(c, cols, quals)?.ok_or_else(|| Error::UnknownColumnName {
        name: c.column.clone(),
    })
}

pub(crate) fn col_ref_matches(a: &ColRef, b: &ColRef) -> bool {
    if a.column != b.column {
        return false;
    }
    match (&a.table, &b.table) {
        (Some(ta), Some(tb)) => ta == tb,
        _ => true,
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

/// PostgreSQL rule (`SQLSTATE 42P10`): under `SELECT DISTINCT`, every `ORDER BY` expression must
/// appear in the `SELECT` list.
pub(crate) fn validate_distinct_order_by(
    select: &SelectStmt,
    meta: &[(String, DataType)],
) -> Result<()> {
    if !select.distinct || select.order_by.is_empty() {
        return Ok(());
    }
    let col_in_select = |c: &ColRef| -> bool {
        select.items.iter().any(|it| match it {
            SelectItem::Wildcard => true,
            SelectItem::QualifiedWildcard(q) => {
                c.table.as_deref() == Some(q.as_str())
                    || (c.table.is_none() && meta.iter().any(|(n, _)| *n == c.column))
            }
            SelectItem::Column { col, alias } => {
                (c.table.is_none() && alias.as_deref().unwrap_or(&col.column) == c.column)
                    || col_ref_matches(c, col)
            }
            SelectItem::Agg { alias: Some(a), .. } => c.table.is_none() && *a == c.column,
            SelectItem::Expr { expr, alias } => {
                (c.table.is_none() && alias.as_deref() == Some(c.column.as_str()))
                    || matches!(expr, SqlExpr::Column(ec) if col_ref_matches(c, ec))
            }
            _ => false,
        })
    };
    for item in &select.order_by {
        let ok = match &item.target {
            OrderTarget::Ordinal(n) => *n >= 1 && *n <= meta.len(),
            OrderTarget::Col(c) => col_in_select(c),
            OrderTarget::Agg { func, col } => select.items.iter().any(|it| match it {
                SelectItem::Agg {
                    func: f, col: c, ..
                } => f == func && c == col,
                SelectItem::Expr {
                    expr: SqlExpr::Agg { func: f, arg },
                    ..
                } => {
                    f == func
                        && match (arg.as_deref(), col) {
                            (None, None) => true,
                            (Some(SqlExpr::Column(a)), Some(b)) => col_ref_matches(a, b),
                            _ => false,
                        }
                }
                _ => false,
            }),
            OrderTarget::Expr(e) => match e {
                SqlExpr::Literal(_) => true,
                SqlExpr::Column(c) => col_in_select(c),
                _ => select.items.iter().any(|it| match it {
                    SelectItem::Expr { expr, .. } => group_expr_matches(e, expr),
                    _ => false,
                }),
            },
        };
        if !ok {
            return Err(invalid(
                "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
            ));
        }
    }
    Ok(())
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

pub(crate) fn apply_post_ops_with_keys(
    rows: &mut Vec<Vec<Value>>,
    mut sort_keys: Option<Vec<Vec<Value>>>,
    meta: &mut [(String, DataType)],
    order_by: &[OrderItem],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    reconcile_result_columns(meta, rows)?;
    if !order_by.is_empty() {
        if let Some(ref mut keys) = sort_keys {
            reconcile_sort_keys(keys, order_by.len())?;
            let mut idx: Vec<usize> = (0..rows.len()).collect();
            idx.sort_by(|&ai, &bi| {
                for (ki, item) in order_by.iter().enumerate() {
                    let ord = cmp_order_val(&keys[ai][ki], &keys[bi][ki], item.order);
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
        } else {
            let mut keys: Vec<(usize, Order)> = Vec::with_capacity(order_by.len());
            for item in order_by {
                let pos = match &item.target {
                    OrderTarget::Col(col) => {
                        let matches: Vec<usize> = meta
                            .iter()
                            .enumerate()
                            .filter(|(_, (name, _))| *name == col.column)
                            .map(|(i, _)| i)
                            .collect();
                        match matches.as_slice() {
                            [one] => *one,
                            [] => {
                                return Err(Error::UnknownColumnName {
                                    name: col.column.clone(),
                                });
                            }
                            _ => {
                                return Err(invalid(format!(
                                    "ambiguous ORDER BY column {:?}",
                                    col.column
                                )));
                            }
                        }
                    }
                    OrderTarget::Ordinal(n) => {
                        if *n == 0 || *n > meta.len() {
                            return Err(invalid(format!(
                                "ORDER BY position {n} is not in select list"
                            )));
                        }
                        *n - 1
                    }
                    OrderTarget::Agg { .. } | OrderTarget::Expr(_) => {
                        unreachable!("pre-evaluated in sort_keys")
                    }
                };
                if !meta[pos].1.is_orderable() {
                    return Err(invalid("ORDER BY on Json"));
                }
                keys.push((pos, item.order));
            }
            rows.sort_by(|a, b| {
                for &(pos, order) in &keys {
                    let ord = cmp_order_val(&a[pos], &b[pos], order);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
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
