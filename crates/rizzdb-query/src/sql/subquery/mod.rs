//! CTE (`WITH ... AS (...)`) and subquery materialization (`FROM (SELECT ...)`,
//! `JOIN (SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
//! subqueries `(SELECT ...)`).

use rizzdb_core::{Error, Result, Value};

use crate::ResultSet;
use crate::reader::Reader;

use super::parser::{
    ColRef, JoinClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr, TableRef,
};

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

mod correlated;
mod decorrelate;
mod virtual_reader;

use correlated::{table_ref_qualifier, try_exec_correlated};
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
    let saved_names = vreader.by_name.clone();
    let saved_next_id = vreader.next_id;
    let res = (|| {
        // 1. Materialize WITH CTEs in order (later CTEs can reference earlier ones).
        for cte in &select.ctes {
            let rs = exec_in_virtual(vreader, &cte.query)?;
            vreader.register(&cte.name, cte.columns.as_deref(), rs)?;
        }

        // 1b. Execute UNION [ALL] branches if present.
        if !select.unions.is_empty() {
            return exec_union_in_virtual(vreader, select);
        }

        // 2. Materialize derived tables in FROM and JOINs.
        let from = match &select.from {
            Some(tr) => Some(materialize_table_ref(vreader, tr)?),
            None => None,
        };
        let mut joins = Vec::with_capacity(select.joins.len());
        for jc in &select.joins {
            let table = materialize_table_ref(vreader, &jc.table)?;
            let on = jc
                .on
                .as_ref()
                .map(|e| materialize_expr(vreader, e))
                .transpose()?;
            joins.push(JoinClause {
                kind: jc.kind,
                natural: jc.natural,
                table,
                on,
            });
        }

        // 2b. If any expression subquery references columns from the outer FROM/JOIN scope,
        // evaluate it per outer row and execute the outer projection/order/limit over the result.
        if let Some(ref outer_from) = from
            && let Some(rs) = try_exec_correlated(vreader, select, outer_from, &joins)?
        {
            return Ok(rs);
        }

        // 3. Materialize expression subqueries in SELECT items, WHERE, and HAVING.
        let mut items = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Expr { expr, alias } => items.push(SelectItem::Expr {
                    expr: materialize_expr(vreader, expr)?,
                    alias: alias.clone(),
                }),
                other => items.push(other.clone()),
            }
        }
        let filter = select
            .filter
            .as_ref()
            .map(|e| materialize_expr(vreader, e))
            .transpose()?;
        let having = select
            .having
            .as_ref()
            .map(|e| materialize_expr(vreader, e))
            .transpose()?;

        let mut order_by = Vec::with_capacity(select.order_by.len());
        for o in &select.order_by {
            let target = match &o.target {
                OrderTarget::Expr(e) => OrderTarget::Expr(materialize_expr(vreader, e)?),
                other => other.clone(),
            };
            order_by.push(OrderItem {
                target,
                order: o.order,
            });
        }

        let group_by = select
            .group_by
            .iter()
            .map(|g| materialize_expr(vreader, g))
            .collect::<Result<Vec<_>>>()?;

        let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
        let resolved = SelectStmt {
            ctes: Vec::new(),
            distinct: select.distinct,
            items,
            from,
            joins,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };

        super::exec_select_core(vreader, &resolved)
    })();
    vreader.by_name = saved_names;
    vreader.prune_since(saved_next_id);
    res
}

fn resolve_limit_offset_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<(Option<usize>, Option<usize>)> {
    let limit = if let Some(le) = &select.limit_expr {
        let mat = materialize_expr(vreader, le)?;
        super::eval_limit_offset_expr(&mat, &[], "LIMIT")?
    } else {
        select.limit
    };
    let offset = if let Some(oe) = &select.offset_expr {
        let mat = materialize_expr(vreader, oe)?;
        super::eval_limit_offset_expr(&mat, &[], "OFFSET")?
    } else {
        select.offset
    };
    Ok((limit, offset))
}

fn exec_union_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let first_branch = SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items: select.items.clone(),
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by: select.group_by.clone(),
        having: select.having.clone(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let metered = crate::budget::metered();
    let mut union_guard = crate::budget::BudgetGuard::new();
    let first_rs = exec_in_virtual(vreader, &first_branch)?;
    if metered {
        union_guard.reserve(crate::budget::result_rows_bytes(&first_rs))?;
    }
    fn resolve_table_ref_col_names<R: Reader>(
        vr: &VirtualReader<'_, R>,
        tr: &TableRef,
        ctes: &std::collections::HashMap<String, Vec<String>>,
        depth: usize,
    ) -> Option<Vec<String>> {
        if depth > 64 {
            return None;
        }
        let mut names = if let Some(sub) = &tr.subquery {
            select_output_col_names(vr, sub, ctes, depth + 1)?
        } else if tr.table_func.is_some() {
            let mut cols = vec![tr.name.clone()];
            if tr.with_ordinality {
                cols.push("ordinality".to_owned());
            }
            cols
        } else if let Some(cte_names) = ctes.get(&tr.name) {
            cte_names.clone()
        } else {
            let tid = vr.table_id(&tr.name).ok()?;
            let def = vr.table_def(tid).ok()?;
            def.live_columns().map(|(_, c)| c.name.clone()).collect()
        };
        for (dst, alias) in names.iter_mut().zip(&tr.column_aliases) {
            *dst = alias.clone();
        }
        Some(names)
    }
    type ScopeColsResult = (
        Vec<(String, String)>,
        Vec<bool>,
        std::collections::HashMap<String, Vec<String>>,
    );
    fn build_scope_cols<R: Reader>(
        vr: &VirtualReader<'_, R>,
        stmt: &SelectStmt,
        outer_ctes: &std::collections::HashMap<String, Vec<String>>,
        depth: usize,
    ) -> Option<ScopeColsResult> {
        if depth > 64 {
            return None;
        }
        let mut local_ctes = outer_ctes.clone();
        for cte in &stmt.ctes {
            let mut cols = select_output_col_names(vr, &cte.query, &local_ctes, depth + 1)?;
            if let Some(rename) = &cte.columns {
                for (dst, new_name) in cols.iter_mut().zip(rename) {
                    *dst = new_name.clone();
                }
            }
            local_ctes.insert(cte.name.clone(), cols);
        }
        let mut scope_cols: Vec<(String, String)> = Vec::new();
        let mut scope_shadow: Vec<bool> = Vec::new();
        let add_tr = |tr: &TableRef,
                      natural: bool,
                      scope_cols: &mut Vec<(String, String)>,
                      scope_shadow: &mut Vec<bool>|
         -> bool {
            let qual = tr.alias.clone().unwrap_or_else(|| {
                tr.name
                    .rsplit_once('.')
                    .map_or_else(|| tr.name.clone(), |(_, bare)| bare.to_owned())
            });
            let Some(col_names) = resolve_table_ref_col_names(vr, tr, &local_ctes, depth + 1)
            else {
                return false;
            };
            let left_names: std::collections::HashSet<String> = if natural {
                scope_cols
                    .iter()
                    .zip(scope_shadow.iter())
                    .filter(|(_, sh)| !**sh)
                    .map(|((_, n), _)| n.clone())
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
            for col_name in col_names {
                let sh = natural && left_names.contains(&col_name);
                scope_cols.push((qual.clone(), col_name));
                scope_shadow.push(sh);
            }
            true
        };
        if let Some(f) = &stmt.from
            && !add_tr(f, false, &mut scope_cols, &mut scope_shadow)
        {
            return None;
        }
        for j in &stmt.joins {
            if matches!(j.kind, crate::JoinKind::Inner | crate::JoinKind::Left)
                && !add_tr(&j.table, j.natural, &mut scope_cols, &mut scope_shadow)
            {
                return None;
            }
        }
        Some((scope_cols, scope_shadow, local_ctes))
    }
    fn select_output_col_names<R: Reader>(
        vr: &VirtualReader<'_, R>,
        stmt: &SelectStmt,
        outer_ctes: &std::collections::HashMap<String, Vec<String>>,
        depth: usize,
    ) -> Option<Vec<String>> {
        let needs_scope = stmt
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)));
        let scope = if needs_scope {
            Some(build_scope_cols(vr, stmt, outer_ctes, depth)?)
        } else {
            None
        };
        let mut out = Vec::with_capacity(stmt.items.len());
        for (idx, item) in stmt.items.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    let (scope_cols, scope_shadow, _) = scope.as_ref()?;
                    for ((_, name), sh) in scope_cols.iter().zip(scope_shadow.iter()) {
                        if !*sh {
                            out.push(name.clone());
                        }
                    }
                }
                SelectItem::QualifiedWildcard(qual) => {
                    let (scope_cols, _, _) = scope.as_ref()?;
                    for (q, name) in scope_cols {
                        if q == qual {
                            out.push(name.clone());
                        }
                    }
                }
                SelectItem::Column { col, alias } => {
                    out.push(alias.clone().unwrap_or_else(|| col.column.clone()));
                }
                SelectItem::Agg { func, col, alias } => {
                    out.push(alias.clone().unwrap_or_else(|| {
                        func.output_name(col.as_ref().map(|c| c.column.as_str()))
                    }));
                }
                SelectItem::Expr { alias, .. } => {
                    out.push(alias.clone().unwrap_or_else(|| format!("expr_{idx}")));
                }
            }
        }
        Some(out)
    }
    fn expanded_untyped_null_mask<R: Reader>(
        vr: &VirtualReader<'_, R>,
        stmt: &SelectStmt,
        ncols: usize,
    ) -> Vec<bool> {
        let mut mask = Vec::with_capacity(ncols);
        let empty_ctes = std::collections::HashMap::new();
        let needs_scope = stmt
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)));
        let scope = if needs_scope {
            build_scope_cols(vr, stmt, &empty_ctes, 0)
        } else {
            None
        };
        for item in &stmt.items {
            match item {
                SelectItem::Wildcard => {
                    let Some((_, scope_shadow, _)) = &scope else {
                        return vec![false; ncols];
                    };
                    for sh in scope_shadow {
                        if !*sh {
                            mask.push(false);
                        }
                    }
                }
                SelectItem::QualifiedWildcard(qual) => {
                    let Some((scope_cols, _, _)) = &scope else {
                        return vec![false; ncols];
                    };
                    for (q, _) in scope_cols {
                        if q == qual {
                            mask.push(false);
                        }
                    }
                }
                SelectItem::Expr {
                    expr: SqlExpr::Literal(Value::Null),
                    ..
                } => mask.push(true),
                _ => mask.push(false),
            }
        }
        if mask.len() != ncols {
            return vec![false; ncols];
        }
        for (_, branch) in &stmt.unions {
            let sub_mask = expanded_untyped_null_mask(vr, branch, ncols);
            for (dst, src) in mask.iter_mut().zip(sub_mask) {
                *dst = *dst && src;
            }
        }
        mask
    }
    let untyped_mask = |vr: &VirtualReader<'_, R>,
                        stmt: &SelectStmt,
                        rows: &[Vec<Value>],
                        ncols: usize|
     -> Vec<bool> {
        let expanded = expanded_untyped_null_mask(vr, stmt, ncols);
        (0..ncols)
            .map(|ci| {
                expanded[ci]
                    && (stmt.unions.is_empty()
                        || rows
                            .iter()
                            .all(|row| matches!(row.get(ci), Some(Value::Null) | None)))
            })
            .collect()
    };
    let mut schema = first_rs.columns().to_vec();
    let first_rows = first_rs.to_rows();
    let mut col_untyped: Vec<bool> =
        untyped_mask(vreader, &first_branch, &first_rows, schema.len());
    let mut branches: Vec<(bool, Vec<Vec<Value>>)> = Vec::with_capacity(1 + select.unions.len());
    branches.push((true, first_rows));

    for (all, branch) in &select.unions {
        crate::budget::check_cancel()?;
        let br_rs = exec_in_virtual(vreader, branch)?;
        if br_rs.columns().len() != schema.len() {
            return Err(invalid(format!(
                "each UNION query must have the same number of columns ({} vs {})",
                schema.len(),
                br_rs.columns().len()
            )));
        }
        if metered {
            union_guard.reserve(crate::budget::result_rows_bytes(&br_rs))?;
        }
        let br_cols = br_rs.columns().to_vec();
        let br_rows = br_rs.to_rows();
        let br_untyped_mask = untyped_mask(vreader, branch, &br_rows, schema.len());
        for (ci, (dst, (_, src_ty))) in schema.iter_mut().zip(br_cols.iter()).enumerate() {
            if br_untyped_mask[ci] {
                continue;
            }
            if col_untyped[ci] {
                dst.1 = *src_ty;
                col_untyped[ci] = false;
            } else if dst.1 != *src_ty {
                dst.1 = dst.1.common_type(*src_ty).ok_or_else(|| {
                    invalid(format!(
                        "UNION types {:?} and {:?} cannot be matched",
                        dst.1, *src_ty
                    ))
                })?;
            }
        }
        branches.push((*all, br_rows));
    }

    // Coerce values in every branch to the unified column types BEFORE deduplication so
    // `SELECT 1 UNION SELECT 1.0`, `SELECT 1.0 UNION SELECT 1.00`, and `DATE UNION TIMESTAMP`
    // collapse equal values. Propagate coercion errors instead of leaving mismatched values.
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

    // Find the last non-ALL `UNION` boundary: every row at or before that branch must be
    // deduplicated once into a single `GroupTable`, while trailing `UNION ALL` branches append
    // directly (matching SQL left-associative `UNION` / `UNION ALL` precedence in O(total rows)).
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

    if !select.order_by.is_empty() {
        let mut keys: Vec<(usize, crate::Order)> = Vec::with_capacity(select.order_by.len());
        for o in &select.order_by {
            let idx =
                match &o.target {
                    OrderTarget::Ordinal(pos) => {
                        if *pos == 0 || *pos > schema.len() {
                            return Err(invalid(format!(
                                "ORDER BY position {pos} is not in select list"
                            )));
                        }
                        pos - 1
                    }
                    OrderTarget::Col(c) => schema
                        .iter()
                        .position(|(n, _)| *n == c.column)
                        .ok_or_else(|| Error::UnknownColumnName {
                            name: c.column.clone(),
                        })?,
                    _ => {
                        return Err(invalid(
                            "UNION ORDER BY supports column names and ordinal positions",
                        ));
                    }
                };
            keys.push((idx, o.order));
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

    let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
    let offset = offset.unwrap_or(0);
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

fn resolve_table_column_aliases(
    tr: &TableRef,
    cols: &[(String, rizzdb_core::DataType)],
) -> Result<Option<Vec<String>>> {
    if tr.column_aliases.is_empty() {
        return Ok(None);
    }
    if tr.column_aliases.len() > cols.len() {
        return Err(invalid(format!(
            "table {:?} has {} columns available but {} columns specified",
            table_ref_qualifier(tr),
            cols.len(),
            tr.column_aliases.len()
        )));
    }
    Ok(Some(
        cols.iter()
            .enumerate()
            .map(|(i, (name, _))| {
                tr.column_aliases
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| name.clone())
            })
            .collect(),
    ))
}

fn materialize_table_ref<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    tr: &TableRef,
) -> Result<TableRef> {
    if let Some((func_name, args)) = &tr.table_func {
        let rs = eval_table_func(vreader, func_name, args, &tr.name, tr.with_ordinality)?;
        let renames = resolve_table_column_aliases(tr, rs.columns())?;
        let exposed = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
        let synth = vreader.register_derived(&exposed, renames.as_deref(), rs)?;
        return Ok(TableRef {
            name: synth,
            alias: Some(exposed),
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        });
    }
    let Some(sub) = &tr.subquery else {
        return Ok(tr.clone());
    };
    let rs = exec_in_virtual(vreader, sub)?;
    let renames = resolve_table_column_aliases(tr, rs.columns())?;
    let exposed = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
    let synth = vreader.register_derived(&exposed, renames.as_deref(), rs)?;
    Ok(TableRef {
        name: synth,
        alias: Some(exposed),
        subquery: None,
        table_func: None,
        with_ordinality: false,
        column_aliases: Vec::new(),
    })
}

fn eval_table_func<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    func_name: &str,
    args: &[SqlExpr],
    col_name: &str,
    with_ordinality: bool,
) -> Result<ResultSet> {
    let make_schema = || {
        let mut s = vec![(col_name.to_owned(), rizzdb_core::DataType::Int64)];
        if with_ordinality {
            s.push(("ordinality".to_owned(), rizzdb_core::DataType::Int64));
        }
        s
    };
    match func_name {
        "GENERATE_SERIES" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("generate_series requires 2 or 3 arguments"));
            }
            let mut eval_arg = |a: &SqlExpr| -> Result<Value> {
                let mat = materialize_expr(vreader, a)?;
                super::expr_eval::eval_sql_expr(
                    &mat,
                    &|c| Err(invalid(format!("unknown column {:?}", c.column))),
                    &|_, _| Err(invalid("aggregate not allowed in generate_series")),
                )
            };
            let v_start = eval_arg(&args[0])?;
            let v_stop = eval_arg(&args[1])?;
            let v_step = if let Some(a2) = args.get(2) {
                eval_arg(a2)?
            } else {
                Value::Int64(1)
            };
            let (Value::Int64(start), Value::Int64(stop), Value::Int64(step)) =
                (v_start, v_stop, v_step)
            else {
                return Ok(ResultSet::from_rows(make_schema(), Vec::new()));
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
            Ok(ResultSet::from_rows(make_schema(), rows))
        }
        "PG_PARTITION_ANCESTORS" => Ok(ResultSet::from_rows(make_schema(), Vec::new())),
        other => Err(invalid(format!("unknown table function {other}"))),
    }
}

fn materialize_expr<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    expr: &SqlExpr,
) -> Result<SqlExpr> {
    Ok(match expr {
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg
                .as_deref()
                .map(|a| materialize_expr(vreader, a).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(materialize_expr(vreader, expr)?),
            pattern: Box::new(materialize_expr(vreader, pattern)?),
            negated: *negated,
        },
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand
                .as_deref()
                .map(|e| materialize_expr(vreader, e).map(Box::new))
                .transpose()?,
            branches: branches
                .iter()
                .map(|(w, t)| Ok((materialize_expr(vreader, w)?, materialize_expr(vreader, t)?)))
                .collect::<Result<Vec<_>>>()?,
            else_expr: else_expr
                .as_deref()
                .map(|e| materialize_expr(vreader, e).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| materialize_expr(vreader, a))
                .collect::<Result<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(materialize_expr(vreader, expr)?),
            target: target.clone(),
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(materialize_expr(vreader, expr)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let lhs = materialize_expr(vreader, expr)?;
            let rs = exec_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "IN subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let col_dt = rs.columns()[0].1;
            let mut set = super::parser::InValueSet::new(if rs.row_count() > 0 {
                Some(col_dt)
            } else {
                None
            });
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
            SqlExpr::InSet {
                expr: Box::new(lhs),
                values: std::sync::Arc::new(set),
                negated: *negated,
            }
        }
        SqlExpr::Exists { subquery, negated } => {
            let mut sub = (**subquery).clone();
            if sub.limit.is_none() && sub.offset.is_none() {
                sub.limit = Some(1);
            }
            let rs = exec_in_virtual(vreader, &sub)?;
            let exists = !rs.to_rows().is_empty();
            SqlExpr::Literal(Value::Bool(exists ^ *negated))
        }
        SqlExpr::ScalarSubquery(subquery) => {
            let rs = exec_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "scalar subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let col_dt = rs.columns()[0].1;
            // A NULL keeps the subquery's static type (`CAST(NULL AS t)`), so the expression
            // around it (`COALESCE`, `CASE`, arithmetic) resolves its type as with the subquery.
            let typed_null = || SqlExpr::Cast {
                expr: Box::new(SqlExpr::Literal(Value::Null)),
                target: rizzdb_core::CastTarget::scalar(col_dt),
            };
            let rows = rs.to_rows();
            match rows.len() {
                0 => typed_null(),
                1 => match rows
                    .into_iter()
                    .next()
                    .expect("single row")
                    .into_iter()
                    .next()
                    .expect("single column")
                {
                    Value::Null => typed_null(),
                    v => SqlExpr::Literal(v),
                },
                _ => {
                    return Err(Error::CardinalityViolation {
                        message: "more than one row returned by a subquery used as an expression"
                            .to_owned(),
                    });
                }
            }
        }
        SqlExpr::ArraySubquery(subquery) => {
            let rs = exec_in_virtual(vreader, subquery)?;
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
                    if (i & 255) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    vals.push(col.get(i));
                }
            }
            SqlExpr::Literal(super::expr_eval::format_pg_array_values(&vals)?)
        }
    })
}
