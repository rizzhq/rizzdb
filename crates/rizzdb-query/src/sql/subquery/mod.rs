//! CTE (`WITH ... AS (...)`) and subquery materialization (`FROM (SELECT ...)`,
//! `JOIN (SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
//! subqueries `(SELECT ...)`).

use rizzdb_core::{Error, Result, Value};

use rizzdb_sql::{BoundFrom, BoundOrderTarget, BoundSelect, InValueSet, TypedExpr};

use crate::ResultSet;
use crate::reader::Reader;

use super::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Returns `true` if `select` contains any CTE, derived table, or expression subquery.
pub(crate) fn select_has_subqueries(select: &SelectStmt) -> bool {
    !select.ctes.is_empty()
        || !select.unions.is_empty()
        || select
            .from
            .as_ref()
            .is_some_and(|t| t.subquery.is_some() || t.table_func.is_some())
        || select.joins.iter().any(|j| {
            j.table.subquery.is_some()
                || j.table.table_func.is_some()
                || j.on.as_ref().is_some_and(expr_has_subquery)
        })
        || select.filter.as_ref().is_some_and(expr_has_subquery)
        || select.group_by.iter().any(expr_has_subquery)
        || select.having.as_ref().is_some_and(expr_has_subquery)
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_has_subquery(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_subquery(e),
            _ => false,
        })
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
}

pub(crate) fn expr_has_subquery(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => true,
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_subquery),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_subquery(a) || expr_has_subquery(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_subquery(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_expr.as_deref().is_some_and(expr_has_subquery)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_subquery),
    }
}

pub(super) mod bound_exec;
mod decorrelate;
pub(super) mod virtual_reader;

use virtual_reader::VirtualReader;

/// Materializes all CTEs, derived tables, and expression subqueries in `select` against `reader`
/// and executes the resulting query.
pub(crate) fn exec_select_with_subqueries(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let mut vreader = VirtualReader::new(reader);
    exec_in_virtual(&mut vreader, select)
}

/// Executes `select` with an additional virtual table `vtable_name` registered alongside `reader`'s
/// real tables (used by keyless DML filter evaluation to carry `RowId`s through full SQL filtering).
pub(super) fn exec_select_with_virtual_table(
    reader: &impl Reader,
    vtable_name: &str,
    vtable_rows: ResultSet,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let mut vreader = VirtualReader::new(reader);
    vreader.register(vtable_name, None, vtable_rows)?;
    exec_in_virtual(&mut vreader, select)
}

fn exec_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let lowered = super::lower_limit_offset(select)?;
    let select = lowered.as_ref().unwrap_or(select);
    if !select_has_subqueries(select) {
        return super::exec_select_core(vreader, select);
    }
    if select.unions.is_empty() {
        if let Some(through) = pass_through(select) {
            let rs = exec_in_virtual(vreader, &through.query)?;
            return Ok(match &through.columns {
                None => rs,
                Some(columns) => projected(rs, columns),
            });
        }
        if let Some(flattened) = flatten_derived_select(select) {
            return exec_in_virtual(vreader, &flattened);
        }
    }
    let bound = super::bind_select(vreader, select)?;
    exec_bound_in_virtual(vreader, &bound)
}

/// Runs the bound statement `b` over `vreader` (ADR-0074): its `WITH` items, derived tables,
/// table functions and uncorrelated subqueries run first, each from its own bound statement,
/// and their results take their place in `b` (a registered table for a `FROM` item, a value or
/// a value set for an expression). What still reads an outer row runs on the row executor.
pub(super) fn exec_bound_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    b: &BoundSelect,
) -> Result<ResultSet> {
    let saved_names = vreader.by_name.clone();
    let saved_next_id = vreader.next_id;
    let res = exec_bound_registered(vreader, b);
    vreader.by_name = saved_names;
    vreader.prune_since(saved_next_id);
    res
}

fn exec_bound_registered<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    b: &BoundSelect,
) -> Result<ResultSet> {
    crate::budget::check_cancel()?;
    for (name, cte) in &b.ctes {
        let rs = exec_bound_in_virtual(vreader, cte)?;
        vreader.register(name, None, rs)?;
    }
    if !b.unions.is_empty() {
        return exec_union_bound(vreader, b);
    }
    let mut b = statement_copy(b, false);
    if let Some(f) = b.from.as_mut() {
        resolve_relation(vreader, f)?;
    }
    for j in &mut b.joins {
        resolve_relation(vreader, &mut j.right)?;
    }
    let mut res = Ok(());
    for_each_clause_mut(&mut b, &mut |e| {
        if res.is_ok() {
            res = resolve_subqueries(vreader, e);
        }
    });
    res?;
    fold_limit_offset(&mut b)?;
    if bound_exec::needs_row_executor(&b) {
        bound_exec::check_outer_aggregates(&b)?;
        if let Some(rs) = decorrelate::try_exec_decorrelated(vreader, &b)? {
            return Ok(rs);
        }
        return bound_exec::exec_correlated(vreader, &b);
    }
    super::exec_bound_select(vreader, &b)
}

/// `b` without its `WITH` items (and without its `UNION` arms unless `unions`), dropping its
/// parsed statement.
pub(super) fn statement_copy(b: &BoundSelect, unions: bool) -> BoundSelect {
    BoundSelect {
        input_scope: b.input_scope.clone(),
        ctes: Vec::new(),
        distinct: b.distinct,
        from: b.from.clone(),
        joins: b.joins.clone(),
        filter: b.filter.clone(),
        group_by: b.group_by.clone(),
        having: b.having.clone(),
        projections: b.projections.clone(),
        order_by: b.order_by.clone(),
        limit: b.limit,
        offset: b.offset,
        limit_expr: b.limit_expr.clone(),
        offset_expr: b.offset_expr.clone(),
        unions: if unions { b.unions.clone() } else { Vec::new() },
        output_schema: b.output_schema.clone(),
        outer_refs: b.outer_refs.clone(),
        wildcard: b.wildcard,
        original: None,
    }
}

/// Applies `f` to each clause expression of `b` (not its `FROM` items' statements).
fn for_each_clause_mut(b: &mut BoundSelect, f: &mut dyn FnMut(&mut TypedExpr)) {
    for j in &mut b.joins {
        if let Some(on) = &mut j.on {
            f(on);
        }
    }
    if let Some(e) = &mut b.filter {
        f(e);
    }
    for e in &mut b.group_by {
        f(e);
    }
    if let Some(e) = &mut b.having {
        f(e);
    }
    for p in &mut b.projections {
        f(&mut p.expr);
    }
    for o in &mut b.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            f(e);
        }
    }
    if let Some(e) = &mut b.limit_expr {
        f(e);
    }
    if let Some(e) = &mut b.offset_expr {
        f(e);
    }
}

/// `LIMIT` / `OFFSET` expressions with no column or subquery left, as counts.
fn fold_limit_offset(b: &mut BoundSelect) -> Result<()> {
    if let Some(e) = &b.limit_expr
        && let Some(n) = constant_count(e, "LIMIT")?
    {
        b.limit = n;
        b.limit_expr = None;
    }
    if let Some(e) = &b.offset_expr
        && let Some(n) = constant_count(e, "OFFSET")?
    {
        b.offset = n;
        b.offset_expr = None;
    }
    Ok(())
}

/// The count `e` evaluates to (`Some(None)` for `NULL`), when it reads no column, parameter or
/// subquery.
fn constant_count(e: &TypedExpr, clause: &str) -> Result<Option<Option<usize>>> {
    fn constant(e: &TypedExpr) -> bool {
        if matches!(
            e,
            TypedExpr::Column(_)
                | TypedExpr::UnresolvedColumn(_)
                | TypedExpr::Param { .. }
                | TypedExpr::Agg { .. }
                | TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
        ) {
            return false;
        }
        let mut ok = true;
        e.for_each_child(|c| ok = ok && constant(c));
        ok
    }
    if !constant(e) {
        return Ok(None);
    }
    match super::expr_eval::eval_typed_expr(e, &[], &[])? {
        Value::Null => Ok(Some(None)),
        Value::Int64(n) => usize::try_from(n)
            .map(|n| Some(Some(n)))
            .map_err(|_| invalid(format!("{clause} must not be negative (got {n})"))),
        other => Err(invalid(format!(
            "{clause} expression must evaluate to Int64, got {other:?}"
        ))),
    }
}

/// Replaces a `FROM` item that reads no outer row by a table of `vreader`: a `WITH` item's
/// registered table, or a derived table or table function run and registered here.
fn resolve_relation<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    item: &mut BoundFrom,
) -> Result<()> {
    let (qualifier, table) = match item {
        BoundFrom::Table { .. } | BoundFrom::Virtual { .. } => return Ok(()),
        BoundFrom::CteRef {
            cte_name,
            qualifier,
            columns,
        } => (qualifier.clone(), cte_table(vreader, cte_name, columns)?),
        BoundFrom::Subquery {
            query,
            qualifier,
            columns,
        } => {
            if !query.outer_refs.is_empty() {
                return Ok(());
            }
            let rs = exec_bound_in_virtual(vreader, query)?;
            (
                qualifier.clone(),
                derived_table(vreader, qualifier, columns, rs)?,
            )
        }
        BoundFrom::TableFunc {
            name,
            args,
            qualifier,
            columns,
            with_ordinality,
        } => {
            let mut values = Vec::with_capacity(args.len());
            for a in args.iter() {
                let mut a = a.clone();
                resolve_subqueries(vreader, &mut a)?;
                if bound_exec::reads_column_outer(&a) {
                    return Ok(());
                }
                values.push(super::expr_eval::eval_typed_expr(&a, &[], &[])?);
            }
            let rs = eval_table_func(name, &values, columns, *with_ordinality)?;
            (
                qualifier.clone(),
                derived_table(vreader, qualifier, columns, rs)?,
            )
        }
    };
    *item = BoundFrom::Table {
        table_id: table.0,
        def: table.1,
        qualifier,
    };
    Ok(())
}

/// The registered `WITH` item `name` as a table whose columns are named as `columns`.
pub(super) fn cte_table<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    name: &str,
    columns: &[(String, rizzdb_core::DataType)],
) -> Result<(rizzdb_core::TableId, std::sync::Arc<rizzdb_core::TableDef>)> {
    let id = vreader.table_id(name)?;
    let def = vreader.table_def(id)?;
    if def
        .live_columns()
        .map(|(_, c)| c.name.as_str())
        .eq(columns.iter().map(|(n, _)| n.as_str()))
    {
        return Ok((id, def));
    }
    let names: Vec<String> = columns.iter().map(|(n, _)| n.clone()).collect();
    let id = vreader.renamed(id, &names)?;
    Ok((id, vreader.table_def(id)?))
}

/// `rs` registered as the derived table `display` whose columns are named as `columns`.
pub(super) fn derived_table<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    display: &str,
    columns: &[(String, rizzdb_core::DataType)],
    rs: ResultSet,
) -> Result<(rizzdb_core::TableId, std::sync::Arc<rizzdb_core::TableDef>)> {
    let names: Vec<String> = columns.iter().map(|(n, _)| n.clone()).collect();
    let synth = vreader.register_derived(display, Some(&names), rs)?;
    let id = vreader.table_id(&synth)?;
    Ok((id, vreader.table_def(id)?))
}

/// Replaces each subquery in `e` that reads no outer row by its result: a value, a truth value
/// or a value set.
fn resolve_subqueries<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    e: &mut TypedExpr,
) -> Result<()> {
    let resolved = match e {
        TypedExpr::ScalarSubquery { subquery, ty } if subquery.outer_refs.is_empty() => {
            let rs = exec_bound_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "scalar subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let mut rows = rs.to_rows();
            if rows.len() > 1 {
                return Err(Error::CardinalityViolation {
                    message: "more than one row returned by a subquery used as an expression"
                        .to_owned(),
                });
            }
            let v = rows
                .pop()
                .and_then(|r| r.into_iter().next())
                .unwrap_or(Value::Null);
            let ty = match ty {
                rizzdb_sql::ExprType::Known(dt) => rizzdb_sql::ExprType::Known(*dt),
                _ => rizzdb_sql::ExprType::of_value(&v),
            };
            TypedExpr::Literal(v, ty)
        }
        TypedExpr::Exists { subquery, negated } if subquery.outer_refs.is_empty() => {
            let mut sub = statement_copy(subquery, true);
            sub.ctes.clone_from(&subquery.ctes);
            if sub.limit.is_none()
                && sub.offset.is_none()
                && sub.limit_expr.is_none()
                && sub.offset_expr.is_none()
            {
                sub.limit = Some(1);
            }
            let exists = exec_bound_in_virtual(vreader, &sub)?.row_count() > 0;
            TypedExpr::Literal(
                Value::Bool(exists ^ *negated),
                rizzdb_sql::ExprType::Known(rizzdb_core::DataType::Bool),
            )
        }
        TypedExpr::InSubquery {
            expr,
            subquery,
            negated,
        } if subquery.outer_refs.is_empty() => {
            resolve_subqueries(vreader, expr)?;
            let rs = exec_bound_in_virtual(vreader, subquery)?;
            TypedExpr::InSet {
                expr: expr.clone(),
                values: std::sync::Arc::new(in_value_set(&rs)?),
                negated: *negated,
            }
        }
        TypedExpr::ArraySubquery { subquery } if subquery.outer_refs.is_empty() => {
            let rs = exec_bound_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "subquery must return only one column, got {}",
                    rs.columns().len()
                )));
            }
            let mut vals = Vec::with_capacity(rs.row_count());
            for rb in rs.batches() {
                crate::budget::check_cancel()?;
                let col = &rb.columns()[0];
                for i in 0..rb.len() {
                    vals.push(col.get(i));
                }
            }
            let ty = e.expr_type();
            TypedExpr::Literal(super::expr_eval::format_pg_array_values(&vals)?, ty)
        }
        _ => {
            let mut res = Ok(());
            e.for_each_child_mut(|c| {
                if res.is_ok() {
                    res = resolve_subqueries(vreader, c);
                }
            });
            return res;
        }
    };
    *e = resolved;
    Ok(())
}

/// The values of the one column of `rs`, as the set an `IN (SELECT ...)` tests.
fn in_value_set(rs: &ResultSet) -> Result<InValueSet> {
    if rs.columns().len() != 1 {
        return Err(invalid(format!(
            "IN subquery must return 1 column, got {}",
            rs.columns().len()
        )));
    }
    let col_dt = rs.columns()[0].1;
    let mut set = InValueSet::new((rs.row_count() > 0).then_some(col_dt));
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;
    for rb in rs.batches() {
        crate::budget::check_cancel()?;
        let col = &rb.columns()[0];
        for i in 0..rb.len() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let val = col.get(i);
            let approx = if metered {
                crate::budget::value_bytes(&val) * 2 + 16
            } else {
                0
            };
            if set.insert(val) && metered {
                pending_bytes += approx;
                if pending_bytes >= 64 * 1024 {
                    crate::budget::charge_checked(pending_bytes)?;
                    pending_bytes = 0;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }
    Ok(set)
}

/// A `UNION [ALL]` statement: each arm runs from its bound statement; the rows take the
/// statement's column types, then its `ORDER BY`, `OFFSET` and `LIMIT`.
fn exec_union_bound<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    b: &BoundSelect,
) -> Result<ResultSet> {
    let mut first = statement_copy(b, false);
    first.order_by = Vec::new();
    first.limit = None;
    first.offset = None;
    first.limit_expr = None;
    first.offset_expr = None;
    let metered = crate::budget::metered();
    let mut union_guard = crate::budget::BudgetGuard::new();
    let schema = b.output_schema.clone();
    let width = schema.len();
    let mut branches: Vec<(bool, Vec<Vec<Value>>)> = Vec::with_capacity(1 + b.unions.len());
    for (all, arm) in
        std::iter::once((true, &first)).chain(b.unions.iter().map(|u| (u.all, &u.select)))
    {
        crate::budget::check_cancel()?;
        let rs = exec_bound_in_virtual(vreader, arm)?;
        if rs.columns().len() != width {
            return Err(invalid(format!(
                "each UNION query must have the same number of columns ({width} vs {})",
                rs.columns().len()
            )));
        }
        if metered {
            union_guard.reserve(crate::budget::result_rows_bytes(&rs))?;
        }
        branches.push((all, rs.to_rows()));
    }

    // Values in every arm take the unified column types before deduplication, so
    // `SELECT 1 UNION SELECT 1.0` and `DATE UNION TIMESTAMP` collapse equal values.
    for (_, br_rows) in &mut branches {
        for (row_idx, row) in br_rows.iter_mut().enumerate() {
            if (row_idx & 1023) == 0 {
                crate::budget::check_cancel()?;
            }
            for (val, (_, ty)) in row.iter_mut().zip(&schema) {
                if !matches!(val, Value::Null) && !ty.admits(val) {
                    let coerced = val.clone().coerce_to_type(*ty)?;
                    if !ty.admits(&coerced) {
                        return Err(invalid(format!("UNION value cannot be coerced to {ty:?}")));
                    }
                    *val = coerced;
                }
            }
        }
    }

    // Every row up to the last `UNION` (not `ALL`) arm is deduplicated once; the `UNION ALL`
    // arms after it append (SQL's left-associative `UNION` / `UNION ALL`).
    let last_distinct_idx = branches.iter().rposition(|(all, _)| !*all);
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut table = crate::kernels::GroupTable::default();
    for (b_idx, (_, br_rows)) in branches.into_iter().enumerate() {
        let dedup_this = last_distinct_idx.is_some_and(|last| b_idx <= last);
        if dedup_this {
            for (r_idx, row) in br_rows.into_iter().enumerate() {
                if (r_idx & 1023) == 0 {
                    crate::budget::check_cancel()?;
                }
                let h = super::sql_row_hash(&row);
                if table
                    .find(h, |i| super::sql_row_eq(&rows[i], &row))
                    .is_none()
                {
                    let idx = table.insert(h) as usize;
                    debug_assert_eq!(idx, rows.len());
                    rows.push(row);
                }
            }
        } else {
            rows.extend(br_rows);
        }
    }

    if !b.order_by.is_empty() {
        let mut keys: Vec<(usize, crate::Order)> = Vec::with_capacity(b.order_by.len());
        for o in &b.order_by {
            let BoundOrderTarget::OutputSlot(slot) = &o.target else {
                return Err(invalid(
                    "UNION ORDER BY supports column names and ordinal positions",
                ));
            };
            keys.push((slot.0, o.order));
        }
        rows.sort_by(|a, b| {
            for &(idx, order) in &keys {
                let ord = order.cmp_values(&a[idx], &b[idx]);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }

    let mut count = |e: &Option<TypedExpr>, fixed: Option<usize>, clause: &str| match e {
        None => Ok(fixed),
        Some(e) => {
            let mut e = e.clone();
            resolve_subqueries(vreader, &mut e)?;
            constant_count(&e, clause)?
                .ok_or_else(|| invalid(format!("{clause} of a UNION must be a constant")))
        }
    };
    let limit = count(&b.limit_expr, b.limit, "LIMIT")?;
    let offset = count(&b.offset_expr, b.offset, "OFFSET")?.unwrap_or(0);
    if offset > 0 {
        if offset >= rows.len() {
            rows.clear();
        } else {
            rows.drain(..offset);
        }
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    Ok(ResultSet::from_rows(schema, rows))
}

/// A select that only passes the rows of its one CTE or derived table through (its columns
/// by name, an order, a limit and an offset) as one query: the inner one with the outer's
/// order, limit and offset, and the output columns to take of its result.
struct PassThrough {
    query: SelectStmt,
    /// `(position in the query's result, output name)`; `None`: the result as it is.
    columns: Option<Vec<(usize, String)>>,
}

/// Returns `true` if `expr` contains any aggregate call (`COUNT`, `SUM`, `MIN`, `MAX`, `AVG`).
fn expr_has_agg(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Agg { .. } => true,
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_agg(a) || expr_has_agg(b),
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => expr_has_agg(a),
        SqlExpr::Like { expr, pattern, .. } => expr_has_agg(expr) || expr_has_agg(pattern),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_agg(w) || expr_has_agg(t))
                || else_expr.as_deref().is_some_and(expr_has_agg)
        }
        SqlExpr::Func { name, args } => {
            name == "STRING_AGG" || name == "STRING_AGG_DISTINCT" || args.iter().any(expr_has_agg)
        }
        SqlExpr::Cast { expr, .. } | SqlExpr::InSet { expr, .. } => expr_has_agg(expr),
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

fn item_has_agg(item: &SelectItem) -> bool {
    match item {
        SelectItem::Agg { .. } => true,
        SelectItem::Expr { expr, .. } => expr_has_agg(expr),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Column { .. } => {
            false
        }
    }
}

/// Rewrites every [`SqlExpr::Column`] inside `expr` via `resolve`, returning `None` if any
/// column cannot be resolved or if `expr` contains subqueries or aggregates.
fn rewrite_filter_expr(
    expr: &SqlExpr,
    resolve: &impl Fn(&ColRef) -> Option<SqlExpr>,
) -> Option<SqlExpr> {
    Some(match expr {
        SqlExpr::Column(c) => resolve(c)?,
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            pattern: Box::new(rewrite_filter_expr(pattern, resolve)?),
            negated: *negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: match operand {
                Some(e) => Some(Box::new(rewrite_filter_expr(e, resolve)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(w, t)| {
                    Some((
                        rewrite_filter_expr(w, resolve)?,
                        rewrite_filter_expr(t, resolve)?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(rewrite_filter_expr(e, resolve)?)),
                None => None,
            },
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_filter_expr(a, resolve))
                .collect::<Option<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            target: target.clone(),
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::Agg { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => return None,
    })
}

/// `select` as a [`PassThrough`], when it is one: the inner query filters, orders and limits
/// its own rows (a grouped aggregate pushes an outer `WHERE` into its `HAVING` and keeps the
/// first rows of its groups; an ungrouped inner select pushes an outer `WHERE` over plain
/// columns into its `WHERE`) and no materialized table is built. `None` leaves the statement
/// to columnar materialization.
fn pass_through(select: &SelectStmt) -> Option<PassThrough> {
    let from = select.from.as_ref()?;
    if !select.joins.is_empty()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select.distinct
        || from.table_func.is_some()
        || from.with_ordinality
        || !from.column_aliases.is_empty()
    {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name == from.name => (&cte.query, cte.columns.as_deref()),
        _ => return None,
    };
    if !inner.order_by.is_empty()
        || !inner.unions.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.limit_expr.is_some()
        || inner.offset_expr.is_some()
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
        || super::fts_pushdown::select_has_fts_expr(inner)
        || super::fts_pushdown::select_has_fts_expr(select)
    {
        return None;
    }
    if select.filter.is_some() && (inner.distinct || inner.from.is_none()) {
        return None;
    }
    // A reference of the outer select to the table: unqualified, or by its effective alias/name.
    let of_table = |col: &ColRef| {
        let qual = from.alias.as_deref().unwrap_or(&from.name);
        col.table.as_deref().is_none_or(|t| t == qual)
    };
    if !select.order_by.iter().all(|o| match &o.target {
        OrderTarget::Col(c) => of_table(c),
        _ => false,
    }) {
        return None;
    }
    let mut query = inner.clone();
    query.limit = select.limit;
    query.offset = select.offset;
    if select.filter.is_none()
        && matches!(select.items.as_slice(), [SelectItem::Wildcard])
        && renames.is_none()
        && (select.order_by.is_empty() || matches!(inner.items.as_slice(), [SelectItem::Wildcard]))
    {
        // Every column under its own name: the order's names are the inner output's.
        query.order_by = select
            .order_by
            .iter()
            .map(|o| {
                let OrderTarget::Col(ref col) = o.target else {
                    unreachable!("checked Col above");
                };
                OrderItem {
                    target: OrderTarget::Col(ColRef {
                        table: None,
                        column: col.column.clone(),
                    }),
                    order: o.order,
                }
            })
            .collect();
        return Some(PassThrough {
            query,
            columns: None,
        });
    }
    // Per inner item its own output name, where the item states one.
    let own: Vec<Option<&str>> = inner
        .items
        .iter()
        .map(|item| match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
        })
        .collect();
    if inner.items.iter().any(|item| {
        matches!(
            item,
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
        )
    }) || renames.is_some_and(|r| r.len() != own.len())
    {
        return None;
    }
    // The table's column names: the rename list's, else the items' own.
    let named: Vec<Option<&str>> = match renames {
        Some(r) => r.iter().map(|n| Some(n.as_str())).collect(),
        None => own.clone(),
    };
    let one = |names: &[Option<&str>], name: &str| -> Option<usize> {
        let mut at = names
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_some_and(|s| s == name));
        let (i, _) = at.next()?;
        at.next().is_none().then_some(i)
    };
    if let Some(outer_filter) = &select.filter {
        let inner_grouped = !inner.group_by.is_empty()
            || inner.having.is_some()
            || inner.items.iter().any(item_has_agg);
        let rewritten = rewrite_filter_expr(outer_filter, &|col| {
            if !of_table(col) {
                return None;
            }
            let i = one(&named, &col.column)?;
            match &inner.items[i] {
                SelectItem::Column { col: inner_col, .. } => {
                    Some(SqlExpr::Column(inner_col.clone()))
                }
                SelectItem::Agg { func, col: arg, .. } if inner_grouped => Some(SqlExpr::Agg {
                    func: *func,
                    arg: arg.clone().map(|c| Box::new(SqlExpr::Column(c))),
                }),
                SelectItem::Expr { expr, .. } if inner_grouped && !expr_has_subquery(expr) => {
                    Some(expr.clone())
                }
                _ => None,
            }
        })?;
        let target = if inner_grouped {
            &mut query.having
        } else {
            &mut query.filter
        };
        *target = Some(match target.take() {
            None => rewritten,
            Some(prev) => SqlExpr::And(Box::new(prev), Box::new(rewritten)),
        });
    }
    if matches!(select.items.as_slice(), [SelectItem::Wildcard]) && renames.is_none() {
        query.order_by = select
            .order_by
            .iter()
            .map(|o| {
                let OrderTarget::Col(ref col) = o.target else {
                    unreachable!("checked Col above");
                };
                // Only push ORDER BY when the column is actually exposed by the inner SELECT list.
                let i = one(&named, &col.column)?;
                Some(OrderItem {
                    target: OrderTarget::Ordinal(i + 1),
                    order: o.order,
                })
            })
            .collect::<Option<_>>()?;
        return Some(PassThrough {
            query,
            columns: None,
        });
    }
    let columns: Vec<(usize, String)> = match select.items.as_slice() {
        [SelectItem::Wildcard] => named
            .iter()
            .enumerate()
            .map(|(i, n)| Some((i, (*n)?.to_owned())))
            .collect::<Option<_>>()?,
        items => items
            .iter()
            .map(|item| {
                let SelectItem::Column { col, alias } = item else {
                    return None;
                };
                if !of_table(col) {
                    return None;
                }
                let i = one(&named, &col.column)?;
                Some((i, alias.clone().unwrap_or_else(|| col.column.clone())))
            })
            .collect::<Option<_>>()?,
    };
    // An order key names one output column of the outer select (or an inner column): rewrite to
    // the inner item's own name. Reject ambiguous duplicate output names so materialization
    // reports the ambiguity error instead of silently falling back to an inner column.
    let outputs: Vec<Option<&str>> = columns.iter().map(|(_, n)| Some(n.as_str())).collect();
    query.order_by = select
        .order_by
        .iter()
        .map(|o| {
            let OrderTarget::Col(ref col) = o.target else {
                unreachable!("checked Col above");
            };
            let i = if col.table.is_none() {
                let output_matches = outputs
                    .iter()
                    .filter(|n| n.is_some_and(|s| s.eq_ignore_ascii_case(&col.column)))
                    .count();
                if output_matches > 1 {
                    return None;
                }
                match one(&outputs, &col.column) {
                    Some(out_i) => columns[out_i].0,
                    None => one(&named, &col.column)?,
                }
            } else {
                one(&named, &col.column)?
            };
            let name = own[i]?;
            one(&own, name)?;
            Some(OrderItem {
                target: OrderTarget::Col(ColRef {
                    table: None,
                    column: name.to_owned(),
                }),
                order: o.order,
            })
        })
        .collect::<Option<_>>()?;
    Some(PassThrough {
        query,
        columns: Some(columns),
    })
}

/// Rewrites every [`SqlExpr::Column`] inside `expr` via `resolve`, including inside aggregate
/// arguments, returning `None` if any column cannot be resolved or if `expr` contains subqueries.
fn rewrite_outer_expr(
    expr: &SqlExpr,
    resolve: &impl Fn(&ColRef) -> Option<SqlExpr>,
    allow_aggs: bool,
) -> Option<SqlExpr> {
    Some(match expr {
        SqlExpr::Column(c) => resolve(c)?,
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => {
            if !allow_aggs {
                return None;
            }
            SqlExpr::Agg {
                func: *func,
                arg: match arg {
                    Some(a) => Some(Box::new(rewrite_outer_expr(a, resolve, false)?)),
                    None => None,
                },
            }
        }
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?)),
        SqlExpr::IsNull(a) => {
            SqlExpr::IsNull(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?))
        }
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            pattern: Box::new(rewrite_outer_expr(pattern, resolve, allow_aggs)?),
            negated: *negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: match operand {
                Some(e) => Some(Box::new(rewrite_outer_expr(e, resolve, allow_aggs)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(w, t)| {
                    Some((
                        rewrite_outer_expr(w, resolve, allow_aggs)?,
                        rewrite_outer_expr(t, resolve, allow_aggs)?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(rewrite_outer_expr(e, resolve, allow_aggs)?)),
                None => None,
            },
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_outer_expr(a, resolve, allow_aggs))
                .collect::<Option<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            target: target.clone(),
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return None;
        }
    })
}

/// Flattens a simple ungrouped, non-distinct, unlimited derived table (or single-use CTE) into its
/// outer `SELECT` — including when the outer query performs `GROUP BY`, aggregation, `HAVING`,
/// `ORDER BY`, `LIMIT`, or `DISTINCT` — eliminating temporary virtual-table materialization.
fn flatten_derived_select(select: &SelectStmt) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    if !select.joins.is_empty()
        || from.table_func.is_some()
        || from.with_ordinality
        || !from.column_aliases.is_empty()
    {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name == from.name => (&cte.query, cte.columns.as_deref()),
        _ => return None,
    };
    if inner.from.is_none()
        || !inner.ctes.is_empty()
        || !inner.group_by.is_empty()
        || inner.having.is_some()
        || inner.distinct
        || !inner.order_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.limit_expr.is_some()
        || inner.offset_expr.is_some()
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
        || !inner.unions.is_empty()
        || inner.items.iter().any(item_has_agg)
        || select_has_subqueries(inner)
        || super::fts_pushdown::select_has_fts_expr(inner)
        || super::fts_pushdown::select_has_fts_expr(select)
    {
        return None;
    }
    if renames.is_some_and(|r| r.len() != inner.items.len()) {
        return None;
    }

    // Build unambiguous map: inner output column name -> inner expression.
    let mut inner_cols: Vec<(&str, SqlExpr)> = Vec::with_capacity(inner.items.len());
    for (i, item) in inner.items.iter().enumerate() {
        let expr = match item {
            SelectItem::Column { col, .. } => SqlExpr::Column(col.clone()),
            SelectItem::Expr { expr, .. } => expr.clone(),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Agg { .. } => {
                return None;
            }
        };
        let name: &str = match renames {
            Some(r) => r[i].as_str(),
            None => match item {
                SelectItem::Column { col, alias } => alias.as_deref().unwrap_or(&col.column),
                SelectItem::Expr { alias: Some(a), .. } => a.as_str(),
                _ => return None,
            },
        };
        if inner_cols.iter().any(|(prev, _)| *prev == name) {
            return None;
        }
        inner_cols.push((name, expr));
    }

    let of_table = |col: &ColRef| {
        let qual = from.alias.as_deref().unwrap_or(&from.name);
        col.table.as_deref().is_none_or(|t| t == qual)
    };
    let resolve_inner = |col: &ColRef| -> Option<SqlExpr> {
        if !of_table(col) {
            return None;
        }
        inner_cols
            .iter()
            .find(|(n, _)| *n == col.column)
            .map(|(_, e)| e.clone())
    };

    // Collect outer output names for alias resolution in GROUP BY / HAVING / ORDER BY.
    let outer_aliases: Vec<Option<&str>> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
        })
        .collect();
    let count_outer_alias = |name: &str| {
        outer_aliases
            .iter()
            .filter(|a| a.is_some_and(|s| s == name))
            .count()
    };
    let inner_single_qual = if inner.joins.is_empty() {
        inner
            .from
            .as_ref()
            .map(|f| f.alias.clone().unwrap_or_else(|| f.name.clone()))
    } else {
        None
    };

    // Rewrite outer SELECT items while preserving output names.
    let mut items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => return None,
            SelectItem::Column { col, alias } => {
                let resolved = resolve_inner(col)?;
                let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                match resolved.into_column() {
                    Ok(inner_col) => {
                        let keep_alias = if alias.is_some() || inner_col.column != out_name {
                            Some(out_name)
                        } else {
                            None
                        };
                        items.push(SelectItem::Column {
                            col: inner_col,
                            alias: keep_alias,
                        });
                    }
                    Err(other) => items.push(SelectItem::Expr {
                        expr: other,
                        alias: Some(out_name),
                    }),
                }
            }
            SelectItem::Agg { func, col, alias } => match col {
                None => items.push(SelectItem::Agg {
                    func: *func,
                    col: None,
                    alias: alias.clone(),
                }),
                Some(c) => {
                    let resolved = resolve_inner(c)?;
                    let default_alias = alias
                        .clone()
                        .or_else(|| Some(func.output_name(Some(&c.column))));
                    match resolved.into_column() {
                        Ok(inner_col) => items.push(SelectItem::Agg {
                            func: *func,
                            col: Some(inner_col),
                            alias: default_alias,
                        }),
                        Err(other) => items.push(SelectItem::Expr {
                            expr: SqlExpr::Agg {
                                func: *func,
                                arg: Some(Box::new(other)),
                            },
                            alias: default_alias,
                        }),
                    }
                }
            },
            SelectItem::Expr { expr, alias } => {
                let rewritten = rewrite_outer_expr(expr, &resolve_inner, true)?;
                items.push(SelectItem::Expr {
                    expr: rewritten,
                    alias: alias.clone(),
                });
            }
        }
    }

    // Rewrite outer WHERE and combine with inner WHERE.
    let outer_filter = match &select.filter {
        Some(f) => Some(rewrite_outer_expr(f, &resolve_inner, false)?),
        None => None,
    };
    let filter = match (inner.filter.clone(), outer_filter) {
        (Some(a), Some(b)) => Some(SqlExpr::And(Box::new(a), Box::new(b))),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    // Rewrite GROUP BY: only flatten when every identifier resolves to an exposed inner column.
    // Leaving an outer SELECT alias unexpanded would expose hidden/unprojected base-table columns
    // of the inner FROM/JOIN tables, which take precedence over output aliases in GROUP BY.
    let group_by = select
        .group_by
        .iter()
        .map(|g| rewrite_outer_expr(g, &resolve_inner, false))
        .collect::<Option<Vec<_>>>()?;

    // Rewrite HAVING: likewise bail out to materialization if HAVING references an outer SELECT
    // alias (or collides with one), because renamed base columns in GROUP BY take precedence over
    // output aliases in HAVING.
    let having = match &select.having {
        Some(h) => {
            let resolve_having = |col: &ColRef| -> Option<SqlExpr> {
                if col.table.is_none() && count_outer_alias(&col.column) > 0 {
                    return None;
                }
                resolve_inner(col)
            };
            Some(rewrite_outer_expr(h, &resolve_having, true)?)
        }
        None => None,
    };

    let mut order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let target = match &o.target {
            OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
            OrderTarget::Col(c) => {
                if c.table.is_none() {
                    let alias_hits = count_outer_alias(&c.column);
                    if alias_hits > 1 {
                        return None;
                    }
                    if alias_hits == 1 {
                        OrderTarget::Col(c.clone())
                    } else {
                        match resolve_inner(c)?.into_column() {
                            Ok(mut inner_col) => {
                                if inner_col.table.is_none()
                                    && count_outer_alias(&inner_col.column) > 0
                                {
                                    inner_col.table = Some(inner_single_qual.clone()?);
                                }
                                OrderTarget::Col(inner_col)
                            }
                            Err(other) => OrderTarget::Expr(other),
                        }
                    }
                } else {
                    match resolve_inner(c)?.into_column() {
                        Ok(mut inner_col) => {
                            if inner_col.table.is_none() && count_outer_alias(&inner_col.column) > 0
                            {
                                inner_col.table = Some(inner_single_qual.clone()?);
                            }
                            OrderTarget::Col(inner_col)
                        }
                        Err(other) => OrderTarget::Expr(other),
                    }
                }
            }
            OrderTarget::Agg { func, col } => match col {
                None => OrderTarget::Agg {
                    func: *func,
                    col: None,
                },
                Some(c) => match resolve_inner(c)?.into_column() {
                    Ok(inner_col) => OrderTarget::Agg {
                        func: *func,
                        col: Some(inner_col),
                    },
                    Err(other) => OrderTarget::Expr(SqlExpr::Agg {
                        func: *func,
                        arg: Some(Box::new(other)),
                    }),
                },
            },
            OrderTarget::Expr(e) => OrderTarget::Expr(rewrite_outer_expr(e, &resolve_inner, true)?),
        };
        order_by.push(OrderItem {
            target,
            order: o.order,
        });
    }

    Some(SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items,
        from: inner.from.clone(),
        joins: inner.joins.clone(),
        filter,
        group_by,
        having,
        order_by,
        limit: select.limit,
        offset: select.offset,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    })
}

/// The `columns` (`(position, name)`) of `rs`.
fn projected(rs: ResultSet, columns: &[(usize, String)]) -> ResultSet {
    let schema = columns
        .iter()
        .map(|(i, name)| (name.clone(), rs.columns()[*i].1))
        .collect();
    let batches = rs
        .batches()
        .iter()
        .map(|b| {
            rizzdb_core::ResultBatch::new(
                columns
                    .iter()
                    .map(|(i, _)| b.columns()[*i].clone())
                    .collect(),
            )
        })
        .collect();
    ResultSet::new(schema, batches)
}

/// The rows of table function `func_name` over the argument values `args`, as `columns`.
fn eval_table_func(
    func_name: &str,
    args: &[Value],
    columns: &[(String, rizzdb_core::DataType)],
    with_ordinality: bool,
) -> Result<ResultSet> {
    let schema = columns.to_vec();
    match func_name {
        "GENERATE_SERIES" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("generate_series requires 2 or 3 arguments"));
            }
            let step = args.get(2).cloned().unwrap_or(Value::Int64(1));
            let (Value::Int64(start), Value::Int64(stop), Value::Int64(step)) =
                (args[0].clone(), args[1].clone(), step)
            else {
                return Ok(ResultSet::from_rows(schema, Vec::new()));
            };
            if step == 0 {
                return Err(invalid("step size cannot equal zero in generate_series"));
            }
            let mut rows = Vec::new();
            let mut cur = start;
            let mut ord = 1i64;
            let max_rows = 1_000_000usize;
            let metered = crate::budget::metered();
            let mut gen_guard = crate::budget::BudgetGuard::new();
            let mut pending_bytes = 0usize;
            while (step > 0 && cur <= stop) || (step < 0 && cur >= stop) {
                if (rows.len() & 1023) == 0 {
                    crate::budget::check_cancel()?;
                    if metered && pending_bytes > 0 {
                        gen_guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                if rows.len() >= max_rows {
                    return Err(invalid("generate_series exceeded row limit"));
                }
                if with_ordinality {
                    rows.push(vec![Value::Int64(cur), Value::Int64(ord)]);
                    ord = ord.saturating_add(1);
                } else {
                    rows.push(vec![Value::Int64(cur)]);
                }
                if metered {
                    pending_bytes =
                        pending_bytes.saturating_add(if with_ordinality { 96 } else { 64 });
                }
                let Some(next) = cur.checked_add(step) else {
                    break;
                };
                cur = next;
            }
            if metered && pending_bytes > 0 {
                gen_guard.reserve(pending_bytes)?;
            }
            Ok(ResultSet::from_rows(schema, rows))
        }
        "PG_PARTITION_ANCESTORS" => Ok(ResultSet::from_rows(schema, Vec::new())),
        other => Err(invalid(format!("unknown table function {other}"))),
    }
}
