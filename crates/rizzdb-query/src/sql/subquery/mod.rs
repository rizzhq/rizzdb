//! CTE (`WITH ... AS (...)`) and subquery materialization (`FROM (SELECT ...)`,
//! `JOIN (SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
//! subqueries `(SELECT ...)`).

use rizzdb_core::{Error, Result, Value};

use rizzdb_sql::{BoundFrom, BoundOrderTarget, BoundSelect, TypedExpr, ast::InValueSet};

use crate::ResultSet;
use crate::reader::Reader;

use super::parser::{OrderTarget, SelectItem, SelectStmt, SqlExpr};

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
mod flatten;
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
    if let Some(flat) = flatten::flatten_derived(b) {
        return exec_bound_owned(vreader, flat);
    }
    for (name, cte) in &b.ctes {
        let rs = exec_bound_in_virtual(vreader, cte)?;
        vreader.register(name, None, rs)?;
    }
    if !b.unions.is_empty() {
        return exec_union_bound(vreader, b);
    }
    exec_resolved(vreader, statement_copy(b, false))
}

/// [`exec_bound_registered`] for a statement this module built, which it may consume.
fn exec_bound_owned<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    b: BoundSelect,
) -> Result<ResultSet> {
    if let Some(flat) = flatten::flatten_derived(&b) {
        return exec_bound_owned(vreader, flat);
    }
    if !b.ctes.is_empty() || !b.unions.is_empty() {
        return exec_bound_registered(vreader, &b);
    }
    exec_resolved(vreader, b)
}

/// Runs `b`, which has no `WITH` items or `UNION` arms: its `FROM` items and uncorrelated
/// subqueries first, then the statement on the row executor when it still reads an outer row,
/// else on the plain path.
fn exec_resolved<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    mut b: BoundSelect,
) -> Result<ResultSet> {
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
        rizzdb_exec::check_outer_aggregates(&b)?;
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
