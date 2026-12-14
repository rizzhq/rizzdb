//! `SlotId`-indexed algebraic subquery decorrelation executor (`ADR-0062`).
//!
//! Executes [`rizzdb_sql::DecorrelatedFilter`] (`EXISTS`, `NOT EXISTS`, `[NOT] IN (SELECT ...)`)
//! and [`rizzdb_sql::DecorrelatedScalarAgg`] (`(SELECT AGG(...) FROM ... WHERE inner.k = outer.k)`)
//! in single-pass `O(outer + inner)` hash joins over integer `SlotId` coordinates and
//! [`rizzdb_core::SqlSetKey`] without per-row AST cloning or `__corr_N` synthetic column rewrites.

use std::collections::{HashMap, HashSet};

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Result, SqlSetKey, Value};
use rizzdb_sql::{
    BindMode, BoundOrderTarget, BoundSelect, CorrEquiKey, DecorrelatedFilter,
    DecorrelatedScalarAgg, InValueSet, SelectItem, SelectStmt, TypedExpr, bind_and_coerce_select,
    expr_has_outer_refs, try_decorrelate_filter, try_decorrelate_scalar_agg,
};

use crate::ResultSet;
use crate::reader::Reader;

use super::super::expr_eval::{
    AggSpec, ExprAggState, apply_post_ops_with_keys, eval_typed_expr, expect_bool_condition,
    rows_to_result_set,
};
use super::super::parser::{JoinClause, TableRef};
use super::virtual_reader::VirtualReader;

/// Attempts to execute a correlated `SELECT` via pure `SlotId` IR decorrelation (`O(outer + inner)`
/// hash semi/anti/in-map/grouped-agg joins).
///
/// Returns `Ok(None)` whenever the query uses a correlation shape that cannot be algebraically
/// decorrelated (e.g. non-equi correlation, `OR` across correlation, `LIMIT`/`HAVING`/`UNION`
/// inside the subquery, or grouped outer queries), letting the caller fall back to general
/// correlated execution.
pub(super) fn try_exec_decorrelated<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
    outer_from: &TableRef,
    outer_joins: &[JoinClause],
) -> Result<Option<ResultSet>> {
    if !select.group_by.is_empty()
        || select.having.is_some()
        || !select.unions.is_empty()
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
        // scope: a decorrelation bail-out, not a scoping rule.
        || outer_joins.iter().any(|j| j.natural)
    {
        return Ok(None);
    }

    // Bind and type-coerce the full query tree into integer `SlotId` IR.
    // `exec_in_virtual` already materialized `select.ctes` into `vreader`; clear `ctes` here so a
    // CTE that shadows a base table is not re-bound against its own materialized virtual table.
    let mut no_ctes = select.clone();
    no_ctes.ctes.clear();
    let bound = match bind_and_coerce_select(
        &super::super::ReaderCatalog(vreader),
        &no_ctes,
        BindMode::Strict,
        &mut [],
    ) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };

    // 1. Classify WHERE conjuncts into uncorrelated local predicates vs. decorrelated filters.
    let mut local_filters: Vec<TypedExpr> = Vec::new();
    let mut decorr_filters: Vec<DecorrelatedFilter> = Vec::new();
    if let Some(ref f) = bound.filter {
        let mut parts = Vec::new();
        split_typed_and(f, &mut parts);
        for part in parts {
            if typed_expr_has_subquery(part) {
                if let Some(df) = try_decorrelate_filter(part) {
                    decorr_filters.push(df);
                } else {
                    return Ok(None);
                }
            } else if expr_has_outer_refs(part) {
                return Ok(None);
            } else {
                local_filters.push(part.clone());
            }
        }
    }

    // 2. Classify SELECT projections into pure local expressions vs. decorrelated scalar aggs.
    enum ProjPlan {
        Local(TypedExpr),
        ScalarAgg(DecorrelatedScalarAgg),
    }
    let mut proj_plans: Vec<ProjPlan> = Vec::with_capacity(bound.projections.len());
    let mut any_scalar_agg = false;
    for proj in &bound.projections {
        if typed_expr_has_agg(&proj.expr) {
            return Ok(None);
        }
        if typed_expr_has_subquery(&proj.expr) {
            let Some(sa) = try_decorrelate_scalar_agg(&proj.expr) else {
                return Ok(None);
            };
            any_scalar_agg = true;
            proj_plans.push(ProjPlan::ScalarAgg(sa));
        } else if expr_has_outer_refs(&proj.expr) {
            return Ok(None);
        } else {
            proj_plans.push(ProjPlan::Local(proj.expr.clone()));
        }
    }

    // Require at least one algebraically decorrelated node.
    if decorr_filters.is_empty() && !any_scalar_agg {
        return Ok(None);
    }

    // Ensure ORDER BY has no unlowered subqueries/aggregates and respects PG DISTINCT + orderability.
    for item in &bound.order_by {
        if let BoundOrderTarget::Expr(e) = &item.target {
            if bound.distinct
                || typed_expr_has_subquery(e)
                || typed_expr_has_agg(e)
                || expr_has_outer_refs(e)
            {
                return Ok(None);
            }
            if let Some(dt) = e.data_type()
                && !dt.is_orderable()
            {
                return Err(rizzdb_core::Error::InvalidQuery {
                    message: format!("ORDER BY on {dt:?} is not supported"),
                });
            }
        }
    }

    // 3. Scan outer relation ONCE.
    let outer_base = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Wildcard],
        from: Some(outer_from.clone()),
        joins: outer_joins.to_vec(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let mut outer_rows = super::super::exec_select_core(vreader, &outer_base)?.to_rows();

    // Apply uncorrelated local WHERE predicates via `SlotId`-indexed `eval_typed_expr`.
    if !local_filters.is_empty() {
        let mut kept = Vec::with_capacity(outer_rows.len());
        for (idx, row) in outer_rows.into_iter().enumerate() {
            if (idx & 0xff) == 0 {
                crate::budget::check_cancel()?;
            }
            let mut pass = true;
            for f in &local_filters {
                let cond = eval_typed_expr(f, &row, &[])?;
                if !expect_bool_condition(cond, "WHERE")? {
                    pass = false;
                    break;
                }
            }
            if pass {
                kept.push(row);
            }
        }
        outer_rows = kept;
    }

    // 4. Execute every decorrelated WHERE filter as a single-pass hash join (`O(outer + inner)`).
    for df in &decorr_filters {
        if outer_rows.is_empty() {
            break;
        }
        outer_rows = apply_decorrelated_filter(vreader, outer_rows, df)?;
    }

    let mut meta: Vec<(String, DataType)> = bound.output_schema.clone();
    if outer_rows.is_empty() {
        return Ok(Some(ResultSet::new(meta, Vec::new())));
    }

    // 5. Build hash tables for any decorrelated scalar aggregate projections (`O(outer + inner)`).
    struct BuiltScalarAgg {
        keys: Vec<CorrEquiKey>,
        map: HashMap<Vec<SqlSetKey>, Value>,
        empty_default: Value,
        _budget: crate::budget::BudgetGuard,
    }
    let mut built_aggs: Vec<Option<BuiltScalarAgg>> = Vec::with_capacity(proj_plans.len());
    for plan in &proj_plans {
        match plan {
            ProjPlan::Local(_) => built_aggs.push(None),
            ProjPlan::ScalarAgg(sa) => {
                let (map, budget) = build_scalar_agg_map(vreader, sa)?;
                let empty_default = match sa.func {
                    AggFunc::Count | AggFunc::CountDistinct => Value::Int64(0),
                    _ => Value::Null,
                };
                built_aggs.push(Some(BuiltScalarAgg {
                    keys: sa.keys.clone(),
                    map,
                    empty_default,
                    _budget: budget,
                }));
            }
        }
    }

    // 6. Project surviving outer rows and compute ORDER BY sort keys using `SlotId` evaluation.
    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(outer_rows.len());
    let mut sort_keys: Vec<Vec<Value>> = if bound.order_by.is_empty() {
        Vec::new()
    } else {
        Vec::with_capacity(outer_rows.len())
    };

    for (row_idx, outer_row) in outer_rows.iter().enumerate() {
        if (row_idx & 0xff) == 0 {
            crate::budget::check_cancel()?;
        }
        let mut proj_row = Vec::with_capacity(proj_plans.len());
        for (pi, plan) in proj_plans.iter().enumerate() {
            let val = match plan {
                ProjPlan::Local(e) => eval_typed_expr(e, outer_row, &[])?,
                ProjPlan::ScalarAgg(_) => {
                    let built = built_aggs[pi].as_ref().expect("built scalar agg");
                    match eval_key_tuple(&built.keys, outer_row, false)? {
                        Some(k) => built
                            .map
                            .get(&k)
                            .cloned()
                            .unwrap_or_else(|| built.empty_default.clone()),
                        None => built.empty_default.clone(),
                    }
                }
            };
            proj_row.push(val);
        }
        if !bound.order_by.is_empty() {
            let mut keys = Vec::with_capacity(bound.order_by.len());
            for item in &bound.order_by {
                let kv = match &item.target {
                    BoundOrderTarget::OutputSlot(slot) => proj_row[slot.0].clone(),
                    BoundOrderTarget::Expr(e) => eval_typed_expr(e, outer_row, &[])?,
                };
                keys.push(kv);
            }
            sort_keys.push(keys);
        }
        out_rows.push(proj_row);
    }

    if !bound.order_by.is_empty()
        || bound.distinct
        || bound.offset.unwrap_or(0) > 0
        || bound.limit.is_some()
    {
        apply_post_ops_with_keys(
            &mut out_rows,
            if bound.order_by.is_empty() {
                None
            } else {
                Some(sort_keys)
            },
            &mut meta,
            &select.order_by,
            bound.distinct,
            bound.offset.unwrap_or(0),
            bound.limit,
        )?;
    }
    Ok(Some(rows_to_result_set(meta, out_rows)?))
}

fn scan_uncorrelated_inner<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    inner: &BoundSelect,
) -> Result<Vec<Vec<Value>>> {
    let Some(original) = inner.original.as_deref() else {
        return Err(rizzdb_core::Error::InvalidQuery {
            message: "a decorrelated subquery keeps its parsed statement".into(),
        });
    };
    let inner_scan = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Wildcard],
        from: original.from.clone(),
        joins: original.joins.clone(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    Ok(super::exec_in_virtual(vreader, &inner_scan)?.to_rows())
}

fn eval_key_tuple(
    keys: &[CorrEquiKey],
    row: &[Value],
    is_inner: bool,
) -> Result<Option<Vec<SqlSetKey>>> {
    let mut tuple = Vec::with_capacity(keys.len());
    for k in keys {
        let expr = if is_inner {
            &k.inner_expr
        } else {
            &k.outer_expr
        };
        let v = eval_typed_expr(expr, row, &[])?;
        if v == Value::Null {
            return Ok(None);
        }
        tuple.push(SqlSetKey(v));
    }
    Ok(Some(tuple))
}

fn apply_decorrelated_filter<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    outer_rows: Vec<Vec<Value>>,
    df: &DecorrelatedFilter,
) -> Result<Vec<Vec<Value>>> {
    match df {
        DecorrelatedFilter::HashSemiAnti {
            inner,
            residual_filter,
            keys,
            negated,
        } => {
            let inner_rows = scan_uncorrelated_inner(vreader, inner)?;
            let mut key_set: HashSet<Vec<SqlSetKey>> = HashSet::new();
            let mut budget = crate::budget::BudgetGuard::new();
            let metered = budget.metered();
            for (idx, irow) in inner_rows.iter().enumerate() {
                if (idx & 0xff) == 0 {
                    crate::budget::check_cancel()?;
                }
                if let Some(rf) = residual_filter {
                    let cond = eval_typed_expr(rf, irow, &[])?;
                    if !expect_bool_condition(cond, "WHERE")? {
                        continue;
                    }
                }
                if let Some(kt) = eval_key_tuple(keys, irow, true)? {
                    let key_bytes = if metered {
                        kt.iter()
                            .map(|k| crate::budget::value_bytes(&k.0))
                            .sum::<usize>()
                            .saturating_add(64)
                    } else {
                        0
                    };
                    if key_set.insert(kt) && metered {
                        budget.reserve(key_bytes)?;
                    }
                }
            }

            let mut kept = Vec::with_capacity(outer_rows.len());
            for (idx, orow) in outer_rows.into_iter().enumerate() {
                if (idx & 0xff) == 0 {
                    crate::budget::check_cancel()?;
                }
                let matched = match eval_key_tuple(keys, &orow, false)? {
                    Some(kt) => key_set.contains(&kt),
                    None => false,
                };
                if matched ^ *negated {
                    kept.push(orow);
                }
            }
            Ok(kept)
        }
        DecorrelatedFilter::HashInSubquery {
            lhs,
            inner,
            residual_filter,
            inner_value,
            keys,
            negated,
        } => {
            let inner_rows = scan_uncorrelated_inner(vreader, inner)?;
            let val_dt = inner_value.data_type();
            let mut groups: HashMap<Vec<SqlSetKey>, InValueSet> = HashMap::new();
            let mut budget = crate::budget::BudgetGuard::new();
            let metered = budget.metered();
            for (idx, irow) in inner_rows.iter().enumerate() {
                if (idx & 0xff) == 0 {
                    crate::budget::check_cancel()?;
                }
                if let Some(rf) = residual_filter {
                    let cond = eval_typed_expr(rf, irow, &[])?;
                    if !expect_bool_condition(cond, "WHERE")? {
                        continue;
                    }
                }
                let Some(kt) = eval_key_tuple(keys, irow, true)? else {
                    continue;
                };
                let v = eval_typed_expr(inner_value, irow, &[])?;
                let is_new = !groups.contains_key(&kt);
                let key_bytes = if metered && is_new {
                    kt.iter()
                        .map(|k| crate::budget::value_bytes(&k.0))
                        .sum::<usize>()
                        .saturating_add(128)
                } else {
                    0
                };
                let val_bytes = if metered {
                    crate::budget::value_bytes(&v).saturating_add(32)
                } else {
                    0
                };
                let set = groups.entry(kt).or_insert_with(|| InValueSet::new(val_dt));
                let added = set.insert(v);
                if metered && (is_new || added) {
                    budget.reserve(key_bytes.saturating_add(if added { val_bytes } else { 0 }))?;
                }
            }

            let empty_set = InValueSet::new(val_dt);
            let mut kept = Vec::with_capacity(outer_rows.len());
            for (idx, orow) in outer_rows.into_iter().enumerate() {
                if (idx & 0xff) == 0 {
                    crate::budget::check_cancel()?;
                }
                let lv = eval_typed_expr(lhs, &orow, &[])?;
                let set = match eval_key_tuple(keys, &orow, false)? {
                    Some(kt) => groups.get(&kt).unwrap_or(&empty_set),
                    None => &empty_set,
                };
                let res = set.eval(&lv, *negated)?;
                if expect_bool_condition(res, "WHERE")? {
                    kept.push(orow);
                }
            }
            Ok(kept)
        }
    }
}

fn build_scalar_agg_map<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    sa: &DecorrelatedScalarAgg,
) -> Result<(HashMap<Vec<SqlSetKey>, Value>, crate::budget::BudgetGuard)> {
    let inner_rows = scan_uncorrelated_inner(vreader, &sa.inner)?;
    let mut states: HashMap<Vec<SqlSetKey>, ExprAggState> = HashMap::new();
    let mut budget = crate::budget::BudgetGuard::new();
    let metered = budget.metered();
    for (idx, irow) in inner_rows.iter().enumerate() {
        if (idx & 0xff) == 0 {
            crate::budget::check_cancel()?;
        }
        if let Some(rf) = &sa.residual_filter {
            let cond = eval_typed_expr(rf, irow, &[])?;
            if !expect_bool_condition(cond, "WHERE")? {
                continue;
            }
        }
        let Some(kt) = eval_key_tuple(&sa.keys, irow, true)? else {
            continue;
        };
        let arg_val = match &sa.arg {
            Some(a) => eval_typed_expr(a, irow, &[])?,
            None => Value::Int64(1),
        };
        let is_new = !states.contains_key(&kt);
        let key_bytes = if metered && is_new {
            kt.iter()
                .map(|k| crate::budget::value_bytes(&k.0))
                .sum::<usize>()
                .saturating_add(128)
        } else {
            0
        };
        let val_bytes = if metered && matches!(sa.func, AggFunc::Min | AggFunc::Max) {
            crate::budget::value_bytes(&arg_val)
        } else {
            0
        };
        let spec = AggSpec::Std(sa.func, None);
        let state = states.entry(kt).or_insert_with(|| ExprAggState::new(&spec));
        if sa.arg.is_none() && sa.func == AggFunc::Count {
            state.push_star();
        } else {
            state.push(arg_val)?;
        }
        if metered && (is_new || val_bytes > 64) {
            budget.reserve(key_bytes.saturating_add(val_bytes))?;
        }
    }

    let mut out: HashMap<Vec<SqlSetKey>, Value> = HashMap::with_capacity(states.len());
    for (k, st) in states {
        out.insert(k, st.finish()?);
    }
    Ok((out, budget))
}

fn split_typed_and<'a>(expr: &'a TypedExpr, out: &mut Vec<&'a TypedExpr>) {
    match expr {
        TypedExpr::And(a, b) => {
            split_typed_and(a, out);
            split_typed_and(b, out);
        }
        other => out.push(other),
    }
}

fn typed_expr_has_subquery(expr: &TypedExpr) -> bool {
    match expr {
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => true,
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Literal(..)
        | TypedExpr::Param { .. } => false,
        TypedExpr::Cast { expr: e, .. }
        | TypedExpr::Neg { expr: e, .. }
        | TypedExpr::Not(e)
        | TypedExpr::IsNull(e)
        | TypedExpr::InSet { expr: e, .. } => typed_expr_has_subquery(e),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => typed_expr_has_subquery(lhs) || typed_expr_has_subquery(rhs),
        TypedExpr::Like { expr, pattern, .. } => {
            typed_expr_has_subquery(expr) || typed_expr_has_subquery(pattern)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_some_and(typed_expr_has_subquery)
                || branches
                    .iter()
                    .any(|(w, t)| typed_expr_has_subquery(w) || typed_expr_has_subquery(t))
                || else_expr.as_deref().is_some_and(typed_expr_has_subquery)
        }
        TypedExpr::Func { args, .. } => args.iter().any(typed_expr_has_subquery),
        TypedExpr::Agg { arg, .. } => arg.as_deref().is_some_and(typed_expr_has_subquery),
    }
}

fn typed_expr_has_agg(expr: &TypedExpr) -> bool {
    match expr {
        TypedExpr::Agg { .. } => true,
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Literal(..)
        | TypedExpr::Param { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => false,
        TypedExpr::Cast { expr: e, .. }
        | TypedExpr::Neg { expr: e, .. }
        | TypedExpr::Not(e)
        | TypedExpr::IsNull(e)
        | TypedExpr::InSet { expr: e, .. } => typed_expr_has_agg(e),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => typed_expr_has_agg(lhs) || typed_expr_has_agg(rhs),
        TypedExpr::Like { expr, pattern, .. } => {
            typed_expr_has_agg(expr) || typed_expr_has_agg(pattern)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_some_and(typed_expr_has_agg)
                || branches
                    .iter()
                    .any(|(w, t)| typed_expr_has_agg(w) || typed_expr_has_agg(t))
                || else_expr.as_deref().is_some_and(typed_expr_has_agg)
        }
        TypedExpr::Func { name, args, .. } => {
            name.eq_ignore_ascii_case("STRING_AGG")
                || name.eq_ignore_ascii_case("STRING_AGG_DISTINCT")
                || args.iter().any(typed_expr_has_agg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{SqlResult, execute_sql};
    use rizzdb_core::Value;
    use std::sync::Arc;

    fn query_rows(engine: &rizzdb_txn::Engine, sql: &str) -> Vec<Vec<Value>> {
        let SqlResult::Query(rs) = execute_sql(engine, sql).unwrap() else {
            panic!("expected query result for {sql}");
        };
        rs.to_rows()
    }

    #[test]
    fn decorrelated_exists_in_and_scalar_agg_match_exact_sql_semantics() {
        let engine = rizzdb_txn::Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x9B60)),
            rizzdb_txn::EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE orders (id INT PRIMARY KEY, grp INT, tag INT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE items (id INT PRIMARY KEY, order_id INT, qty INT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO orders VALUES (1, 10, 5), (2, 20, NULL), (3, NULL, 7), (4, 40, 9)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 1, 5), (2, 1, 10), (3, 2, NULL), (4, 2, 20), (5, NULL, 99)",
        )
        .unwrap();

        // EXISTS / NOT EXISTS with NULL outer/inner join keys.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id FROM orders o \
                 WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id AND i.qty >= 10) \
                 ORDER BY o.id"
            ),
            vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id FROM orders o \
                 WHERE NOT EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id) \
                 ORDER BY o.id"
            ),
            vec![vec![Value::Int64(3)], vec![Value::Int64(4)]]
        );

        // Correlated IN / NOT IN with NULL values inside the inner group and empty groups.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id FROM orders o \
                 WHERE o.tag IN (SELECT i.qty FROM items i WHERE i.order_id = o.id) \
                 ORDER BY o.id"
            ),
            vec![vec![Value::Int64(1)]]
        );
        // Order 2 has NULL in items(order_id=2), so `NULL NOT IN {NULL, 20}` is UNKNOWN;
        // Order 3 & 4 have empty inner groups, so `NOT IN {}` is TRUE (even for NULL lhs if any).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id FROM orders o \
                 WHERE o.tag NOT IN (SELECT i.qty FROM items i WHERE i.order_id = o.id) \
                 ORDER BY o.id"
            ),
            vec![vec![Value::Int64(3)], vec![Value::Int64(4)]]
        );

        // Correlated scalar COUNT(*) / SUM(qty) / MAX(qty) with empty-group defaults.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id, \
                 (SELECT COUNT(*) FROM items i WHERE i.order_id = o.id) AS cnt, \
                 (SELECT SUM(i.qty) FROM items i WHERE i.order_id = o.id) AS total \
                 FROM orders o ORDER BY o.id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(2), Value::Int64(15)],
                vec![Value::Int64(2), Value::Int64(2), Value::Int64(20)],
                vec![Value::Int64(3), Value::Int64(0), Value::Null],
                vec![Value::Int64(4), Value::Int64(0), Value::Null],
            ]
        );
    }

    #[test]
    fn decorrelated_500x500_join_runs_linearly_in_hash_pass() {
        let engine = rizzdb_txn::Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x9B61)),
            rizzdb_txn::EngineConfig::default(),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE b (id INT PRIMARY KEY, aid INT, v INT)",
        )
        .unwrap();
        let a_vals: Vec<String> = (1..=500).map(|i| format!("({i})")).collect();
        let b_vals: Vec<String> = (1..=500)
            .map(|i| format!("({i}, {i}, {})", i * 2))
            .collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO a VALUES {}", a_vals.join(",")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO b VALUES {}", b_vals.join(",")),
        )
        .unwrap();

        let rows = query_rows(
            &engine,
            "SELECT a.id, (SELECT SUM(b.v) FROM b WHERE b.aid = a.id) AS s \
             FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.aid = a.id AND b.v >= 990) \
             ORDER BY a.id",
        );
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0], vec![Value::Int64(495), Value::Int64(990)]);
        assert_eq!(rows[5], vec![Value::Int64(500), Value::Int64(1000)]);
    }
}
