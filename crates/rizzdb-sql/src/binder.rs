//! SQL binder: lowers parsed [`SelectStmt`] into a typed [`LogicalPlan`] under
//! ADR-0010 / ADR-0026 type rules.

use rizzdb_core::ast::{AggFunc, BoundAgg, BoundExpr, CmpOp, InList, Order, eval_like};
use rizzdb_core::types::TypeKind;
use rizzdb_core::{ColumnId, DataType, Error, Result, TableDef, Value};

use crate::logical::{JoinKind, LogicalPlan, Schema};
use crate::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr, TableRef};
use crate::{CatalogLookup, combine_conjuncts};

#[derive(Clone, Debug)]
struct ScopeCol {
    qualifier: String,
    name: String,
    col_id: ColumnId,
    data_type: DataType,
    /// True for the right-hand common column of a `NATURAL JOIN`, hidden from `SELECT *` and
    /// unqualified column resolution (still accessible when qualified with its table/alias).
    natural_shadow: bool,
}

#[derive(Clone, Debug)]
struct BindScope {
    cols: Vec<ScopeCol>,
}

impl BindScope {
    fn from_table(tr: &TableRef, def: &TableDef, positional: bool) -> Self {
        let qualifier = tr.alias.clone().unwrap_or_else(|| {
            tr.name
                .rsplit_once('.')
                .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
        });
        let cols = def
            .live_columns()
            .enumerate()
            .map(|(pos, (id, col))| ScopeCol {
                qualifier: qualifier.clone(),
                name: col.name.clone(),
                col_id: if positional {
                    ColumnId::new(u16::try_from(pos).expect("columns fit in u16"))
                } else {
                    id
                },
                data_type: col.data_type,
                natural_shadow: false,
            })
            .collect();
        Self { cols }
    }

    fn resolve(&self, r: &ColRef) -> Result<&ScopeCol> {
        let matches: Vec<&ScopeCol> = self
            .cols
            .iter()
            .filter(|c| {
                c.name == r.column
                    && match &r.table {
                        Some(t) => c.qualifier == *t,
                        None => !c.natural_shadow,
                    }
            })
            .collect();
        match matches.as_slice() {
            [one] => Ok(one),
            [] => Err(Error::UnknownColumnName {
                name: match &r.table {
                    Some(t) => format!("{t}.{}", r.column),
                    None => r.column.clone(),
                },
            }),
            _ => Err(invalid(format!("ambiguous column {:?}", r.column))),
        }
    }
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

fn col_id_from_usize(pos: usize) -> Result<ColumnId> {
    if pos >= crate::parser::MAX_COLUMNS {
        return Err(invalid(format!(
            "query exceeds maximum column limit of {}",
            crate::parser::MAX_COLUMNS
        )));
    }
    u16::try_from(pos)
        .map(ColumnId::new)
        .map_err(|_| invalid("query exceeds maximum column limit"))
}

fn is_boolean(e: &BoundExpr) -> bool {
    e.data_type().is_none_or(|t| t.kind() == TypeKind::Bool)
}

/// Binds a [`SqlExpr`] against `scope` with strict ADR-0010 / ADR-0026 typing (no implicit casts).
fn bind_sql_expr(expr: &SqlExpr, scope: &BindScope) -> Result<BoundExpr> {
    bind_expr_with(expr, &mut |leaf| match leaf {
        SqlExpr::Column(r) => {
            let c = scope.resolve(r)?;
            Ok(BoundExpr::Column(c.col_id, c.data_type))
        }
        SqlExpr::Agg { .. } => Err(invalid("aggregate functions are not allowed in WHERE/ON")),
        _ => unreachable!(),
    })
}

/// Binds a `HAVING` [`SqlExpr`] against the post-`Aggregate` schema (`[group_by..., aggs...]`),
/// appending any aggregate not yet in `aggs` as a hidden output column (stripped by `Project`).
fn bind_having_expr(
    expr: &SqlExpr,
    scope: &BindScope,
    group_by_ids: &[ColumnId],
    aggs: &mut Vec<BoundAgg>,
    agg_schema: &mut Schema,
    proj_positions: &[usize],
    output_meta: &[(String, Option<String>, DataType)],
) -> Result<BoundExpr> {
    bind_expr_with(expr, &mut |leaf| match leaf {
        SqlExpr::Column(r) => {
            // First try resolving against the input scope as a GROUP BY column.
            if let Ok(sc) = scope.resolve(r)
                && let Some(pos) = group_by_ids.iter().position(|id| *id == sc.col_id)
            {
                let cid = col_id_from_usize(pos)?;
                return Ok(BoundExpr::Column(cid, sc.data_type));
            }
            // Fall back to SELECT output aliases (e.g. `HAVING cnt > 1`).
            if r.table.is_none() {
                let matches: Vec<usize> = output_meta
                    .iter()
                    .enumerate()
                    .filter(|(_, (name, _, _))| *name == r.column)
                    .map(|(i, _)| i)
                    .collect();
                if let [idx] = matches.as_slice() {
                    let agg_slot = proj_positions[*idx];
                    let cid = col_id_from_usize(agg_slot)?;
                    return Ok(BoundExpr::Column(cid, output_meta[*idx].2));
                }
            }
            Err(invalid(format!(
                "HAVING column {:?} must appear in GROUP BY or be an aggregate alias",
                r.column
            )))
        }
        SqlExpr::Agg { func, arg } => {
            let col = match arg.as_deref() {
                None => None,
                Some(SqlExpr::Column(c)) => Some(c),
                Some(_) => {
                    return Err(invalid(
                        "aggregate expression in HAVING must run via expression evaluator",
                    ));
                }
            };
            let (bound_agg, default_name, out_type) = bind_agg_item(*func, col, scope)?;
            let pos = if let Some(idx) = aggs.iter().position(|a| a == &bound_agg) {
                group_by_ids.len() + idx
            } else {
                let p = group_by_ids.len() + aggs.len();
                aggs.push(bound_agg);
                agg_schema.push((default_name, out_type));
                p
            };
            let cid = col_id_from_usize(pos)?;
            Ok(BoundExpr::Column(cid, out_type))
        }
        _ => unreachable!(),
    })
}

fn bind_expr_with<F>(expr: &SqlExpr, resolve_leaf: &mut F) -> Result<BoundExpr>
where
    F: FnMut(&SqlExpr) -> Result<BoundExpr>,
{
    let boolean = |b: &BoundExpr, what: &str| {
        if is_boolean(b) {
            Ok(())
        } else {
            Err(invalid(format!("{what} needs boolean operands")))
        }
    };
    Ok(match expr {
        SqlExpr::Column(_) | SqlExpr::Agg { .. } => resolve_leaf(expr)?,
        SqlExpr::Literal(v) => BoundExpr::Literal(v.clone()),
        SqlExpr::Param(idx) => {
            return Err(Error::InvalidQuery {
                message: format!("unbound parameter ${idx}; execute via PreparedSql with params"),
            });
        }
        SqlExpr::Cmp(op, a, b) => {
            let mut a = bind_expr_with(a, resolve_leaf)?;
            let mut b = bind_expr_with(b, resolve_leaf)?;
            // Coerce lossless literals (mixed-scale Decimals and cross-numeric literals such as
            // `float_col > 0`, `dec_col > 10`, `int_col > 1.0`) to the column's exact type so
            // index and zone-map pushdowns apply directly.
            match (&a, &b) {
                (BoundExpr::Column(_, col_dt), BoundExpr::Literal(v))
                    if *v != Value::Null && !col_dt.admits(v) =>
                {
                    if let Some(coerced) = v.try_coerce_cmp_literal(*col_dt) {
                        b = BoundExpr::Literal(coerced);
                    }
                }
                (BoundExpr::Literal(v), BoundExpr::Column(_, col_dt))
                    if *v != Value::Null && !col_dt.admits(v) =>
                {
                    if let Some(coerced) = v.try_coerce_cmp_literal(*col_dt) {
                        a = BoundExpr::Literal(coerced);
                    }
                }
                _ => {}
            }
            match (a.data_type(), b.data_type()) {
                (Some(x), Some(y)) if x.kind() != y.kind() => {
                    return Err(invalid(format!("comparison of {x:?} with {y:?}")));
                }
                (Some(DataType::Json), _) | (_, Some(DataType::Json))
                    if !matches!(op, CmpOp::Eq | CmpOp::Ne) =>
                {
                    return Err(invalid("Json supports only = and <>"));
                }
                _ => {}
            }
            BoundExpr::Cmp(*op, Box::new(a), Box::new(b))
        }
        SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            let x = bind_expr_with(a, resolve_leaf)?;
            let y = bind_expr_with(b, resolve_leaf)?;
            boolean(&x, "AND/OR")?;
            boolean(&y, "AND/OR")?;
            if matches!(expr, SqlExpr::And(..)) {
                BoundExpr::And(Box::new(x), Box::new(y))
            } else {
                BoundExpr::Or(Box::new(x), Box::new(y))
            }
        }
        SqlExpr::Not(a) => {
            let x = bind_expr_with(a, resolve_leaf)?;
            boolean(&x, "NOT")?;
            BoundExpr::Not(Box::new(x))
        }
        SqlExpr::IsNull(a) => BoundExpr::IsNull(Box::new(bind_expr_with(a, resolve_leaf)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let e = bind_expr_with(expr, resolve_leaf)?;
            let p = bind_expr_with(pattern, resolve_leaf)?;
            for (side, operand) in [("LIKE subject", &e), ("LIKE pattern", &p)] {
                if let Some(dt) = operand.data_type()
                    && dt != DataType::Text
                {
                    return Err(invalid(format!("{side} requires Text, found {dt:?}")));
                }
            }
            BoundExpr::Like {
                expr: Box::new(e),
                pattern: Box::new(p),
                negated: *negated,
            }
        }
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let BoundExpr::Column(col_id, col_dt) = bind_expr_with(expr, resolve_leaf)? else {
                return Err(invalid(
                    "non-column IN subquery expressions require the expression evaluator",
                ));
            };
            if values.is_empty() {
                return Ok(BoundExpr::Literal(Value::Bool(*negated)));
            }
            if let Some(set_dt) = values.data_type()
                && col_dt.kind() != set_dt.kind()
            {
                return Err(invalid(format!("comparison of {col_dt:?} with {set_dt:?}")));
            }
            let mut list_vals: Vec<Value> =
                Vec::with_capacity(values.values().len() + usize::from(values.has_null()));
            for v in values.values() {
                if col_dt.admits(v) {
                    list_vals.push(v.clone());
                } else if let Ok(coerced) = v.clone().coerce_to_type(col_dt) {
                    list_vals.push(coerced);
                }
            }
            if values.has_null() {
                list_vals.push(Value::Null);
            }
            let il = BoundExpr::InList(std::sync::Arc::new(InList::new(col_id, col_dt, list_vals)));
            if *negated {
                BoundExpr::Not(Box::new(il))
            } else {
                il
            }
        }
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => {
            if let SqlExpr::Literal(v) = expr.as_ref() {
                let casted = if *v == Value::Null {
                    Value::Null
                } else if data_type.admits(v) {
                    v.clone()
                } else if let Value::Text(s) = v {
                    data_type.parse_assignment_value(s.trim())?
                } else if let Some(res) = v.try_cast_special(*data_type) {
                    res?
                } else if let Ok(casted) = v.clone().coerce_to_type(*data_type) {
                    casted
                } else {
                    return Err(invalid(format!("cannot cast {v:?} to {data_type:?}")));
                };
                let bounded = if let Some(b) = bound {
                    b.enforce_cast(casted)?
                } else {
                    casted
                };
                BoundExpr::Literal(bounded)
            } else {
                return Err(invalid(
                    "arithmetic, CASE, scalar functions, CAST, and subqueries are not supported in this clause",
                ));
            }
        }
        SqlExpr::BinOp(..)
        | SqlExpr::Neg(_)
        | SqlExpr::Case { .. }
        | SqlExpr::Func { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return Err(invalid(
                "arithmetic, CASE, scalar functions, CAST, and subqueries are not supported in this clause",
            ));
        }
    })
}

/// Binds a parsed [`SelectStmt`] into a typed [`LogicalPlan`].
pub fn bind_select(reader: &impl CatalogLookup, stmt: &SelectStmt) -> Result<LogicalPlan> {
    let from = stmt
        .from
        .as_ref()
        .ok_or_else(|| invalid("FROM clause is required for logical planning"))?;
    let has_joins = !stmt.joins.is_empty();
    let base_id = reader.table_id(&from.name)?;
    let base_def = reader.table_def(base_id)?;
    let mut scope = BindScope::from_table(from, &base_def, has_joins);
    let mut plan = LogicalPlan::TableScan {
        table: base_id,
        def: base_def,
        projection: None,
        filters: Vec::new(),
        force: None,
    };

    for jc in &stmt.joins {
        let right_id = reader.table_id(&jc.table.name)?;
        let right_def = reader.table_def(right_id)?;
        let left_len = plan.schema().len();
        let right_scope_raw = BindScope::from_table(&jc.table, &right_def, true);
        let right_plan = LogicalPlan::TableScan {
            table: right_id,
            def: right_def,
            projection: None,
            filters: Vec::new(),
            force: None,
        };

        let mut on_pairs = Vec::new();
        let mut extra_filters = Vec::new();
        let mut natural_matched_right = vec![false; right_scope_raw.cols.len()];

        if jc.natural {
            for (r_idx, rc) in right_scope_raw.cols.iter().enumerate() {
                let left_matches: Vec<&ScopeCol> = scope
                    .cols
                    .iter()
                    .filter(|lc| !lc.natural_shadow && lc.name == rc.name)
                    .collect();
                match left_matches.as_slice() {
                    [] => {}
                    [lc] => {
                        if !DataType::comparable(lc.data_type, rc.data_type) {
                            return Err(invalid(format!(
                                "NATURAL JOIN column {:?} has incompatible types {:?} and {:?}",
                                rc.name, lc.data_type, rc.data_type
                            )));
                        }
                        on_pairs.push((lc.col_id.index(), r_idx));
                        natural_matched_right[r_idx] = true;
                    }
                    _ => {
                        return Err(invalid(format!(
                            "NATURAL JOIN column {:?} is ambiguous on left side",
                            rc.name
                        )));
                    }
                }
            }
        }

        // Combined scope for binding the ON clause: left at 0..L, right at L..L+R.
        if left_len.saturating_add(right_scope_raw.cols.len()) > crate::parser::MAX_COLUMNS {
            return Err(invalid(format!(
                "query exceeds maximum column limit of {}",
                crate::parser::MAX_COLUMNS
            )));
        }
        let mut combined_cols = scope.cols.clone();
        for (r_idx, mut rc) in right_scope_raw.cols.into_iter().enumerate() {
            rc.col_id = col_id_from_usize(left_len + rc.col_id.index())?;
            rc.natural_shadow = natural_matched_right[r_idx];
            combined_cols.push(rc);
        }
        let combined_scope = BindScope {
            cols: combined_cols,
        };

        if let Some(on_expr) = &jc.on {
            let bound_on = bind_sql_expr(on_expr, &combined_scope)?;
            if !is_boolean(&bound_on) {
                return Err(invalid("JOIN ON condition is not boolean"));
            }
            let mut conjuncts = Vec::new();
            bound_on.push_conjuncts(&mut conjuncts);
            for c in conjuncts {
                if let BoundExpr::Cmp(CmpOp::Eq, a, b) = c
                    && let (BoundExpr::Column(ca, ta), BoundExpr::Column(cb, tb)) =
                        (a.as_ref(), b.as_ref())
                    && DataType::comparable(*ta, *tb)
                {
                    let ia = ca.index();
                    let ib = cb.index();
                    if ia < left_len && ib >= left_len {
                        on_pairs.push((ia, ib - left_len));
                        continue;
                    }
                    if ib < left_len && ia >= left_len {
                        on_pairs.push((ib, ia - left_len));
                        continue;
                    }
                }
                extra_filters.push(c.clone());
            }
        }

        plan = LogicalPlan::join(
            jc.kind,
            plan,
            right_plan,
            on_pairs,
            combine_conjuncts(extra_filters),
        )?;

        if matches!(jc.kind, JoinKind::Inner | JoinKind::Left) {
            scope = combined_scope;
        }
        // Semi / Anti keep only left scope.
    }

    if let Some(filter_expr) = &stmt.filter {
        let pred = bind_sql_expr(filter_expr, &scope)?;
        if !is_boolean(&pred) {
            return Err(invalid("the WHERE filter is not boolean"));
        }
        plan = LogicalPlan::Filter {
            predicate: pred,
            input: Box::new(plan),
        };
    }

    let is_agg = !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Agg { .. }));

    // Track `(output_name, optional_qualifier, data_type)` for ORDER BY resolution.
    let mut output_meta: Vec<(String, Option<String>, DataType)> = Vec::new();

    if is_agg {
        let mut group_by_ids = Vec::new();
        let mut group_by_meta: Vec<(ColumnId, String, Option<String>, DataType)> = Vec::new();
        for g in &stmt.group_by {
            let SqlExpr::Column(col_ref) = g else {
                return Err(invalid(
                    "expression GROUP BY must run via expression evaluator",
                ));
            };
            let sc = match scope.resolve(col_ref) {
                Ok(sc) => sc,
                Err(Error::UnknownColumnName { .. }) if col_ref.table.is_none() => {
                    // PostgreSQL: an unqualified GROUP BY identifier that does not match an input
                    // column may reference a SELECT output alias.
                    let alias_matches: Vec<&SelectItem> = stmt
                        .items
                        .iter()
                        .filter(|it| match it {
                            SelectItem::Column { alias: Some(a), .. }
                            | SelectItem::Expr { alias: Some(a), .. } => a == &col_ref.column,
                            _ => false,
                        })
                        .collect();
                    match alias_matches.as_slice() {
                        [SelectItem::Column { col, .. }] => scope.resolve(col)?,
                        [SelectItem::Expr { .. }] => {
                            return Err(invalid(
                                "expression GROUP BY must run via expression evaluator",
                            ));
                        }
                        [_, _, ..] => {
                            return Err(invalid(format!(
                                "GROUP BY {:?} is ambiguous",
                                col_ref.column
                            )));
                        }
                        _ => {
                            return Err(Error::UnknownColumnName {
                                name: col_ref.column.clone(),
                            });
                        }
                    }
                }
                Err(e) => return Err(e),
            };
            if sc.data_type == DataType::Json {
                return Err(invalid("GROUP BY on Json"));
            }
            group_by_ids.push(sc.col_id);
            group_by_meta.push((
                sc.col_id,
                sc.name.clone(),
                Some(sc.qualifier.clone()),
                sc.data_type,
            ));
        }

        let mut aggs = Vec::new();
        let mut agg_schema: Schema = group_by_meta
            .iter()
            .map(|(_, n, _, t)| (n.clone(), *t))
            .collect();
        let mut proj_positions: Vec<usize> = Vec::new();
        let mut proj_schema: Schema = Vec::new();

        for item in &stmt.items {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    return Err(invalid("SELECT * cannot be used with aggregates"));
                }
                SelectItem::Column { col, alias } => {
                    let sc = scope.resolve(col)?;
                    let Some(pos) = group_by_ids.iter().position(|id| *id == sc.col_id) else {
                        return Err(invalid(format!(
                            "column {:?} must appear in GROUP BY",
                            col.column
                        )));
                    };
                    let out_name = alias.clone().unwrap_or_else(|| sc.name.clone());
                    let qual = if alias.is_some() {
                        None
                    } else {
                        Some(sc.qualifier.clone())
                    };
                    proj_positions.push(pos);
                    proj_schema.push((out_name.clone(), sc.data_type));
                    output_meta.push((out_name, qual, sc.data_type));
                }
                SelectItem::Agg { func, col, alias } => {
                    let (bound_agg, default_name, out_type) =
                        bind_agg_item(*func, col.as_ref(), &scope)?;
                    let out_name = alias.clone().unwrap_or(default_name);
                    let agg_pos = group_by_ids.len() + aggs.len();
                    aggs.push(bound_agg);
                    agg_schema.push((out_name.clone(), out_type));
                    proj_positions.push(agg_pos);
                    proj_schema.push((out_name.clone(), out_type));
                    output_meta.push((out_name, None, out_type));
                }
                SelectItem::Expr { .. } => {
                    return Err(invalid(
                        "expression projection items are evaluated outside the plain planner",
                    ));
                }
            }
        }

        let having_pred = if let Some(having_expr) = &stmt.having {
            let pred = bind_having_expr(
                having_expr,
                &scope,
                &group_by_ids,
                &mut aggs,
                &mut agg_schema,
                &proj_positions,
                &output_meta,
            )?;
            if !is_boolean(&pred) {
                return Err(invalid("the HAVING predicate is not boolean"));
            }
            Some(pred)
        } else {
            None
        };

        let mut agg_order_keys: Vec<(usize, Option<usize>, Order)> =
            Vec::with_capacity(stmt.order_by.len());
        for item in &stmt.order_by {
            let (agg_pos, out_pos, dt) = match &item.target {
                OrderTarget::Col(col) => {
                    let matches: Vec<usize> = output_meta
                        .iter()
                        .enumerate()
                        .filter(|(_, (name, qual, _))| {
                            *name == col.column
                                && col
                                    .table
                                    .as_ref()
                                    .is_none_or(|t| qual.as_deref() == Some(t.as_str()))
                        })
                        .map(|(i, _)| i)
                        .collect();
                    match matches.as_slice() {
                        [one] => (proj_positions[*one], Some(*one), output_meta[*one].2),
                        [] => {
                            let gb_matches: Vec<usize> = group_by_meta
                                .iter()
                                .enumerate()
                                .filter(|(_, (_, name, qual, _))| {
                                    *name == col.column
                                        && col
                                            .table
                                            .as_ref()
                                            .is_none_or(|t| qual.as_deref() == Some(t.as_str()))
                                })
                                .map(|(i, _)| i)
                                .collect();
                            match gb_matches.as_slice() {
                                [one] => (*one, None, group_by_meta[*one].3),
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
                        [first, rest @ ..]
                            if rest
                                .iter()
                                .all(|&m| proj_positions[m] == proj_positions[*first]) =>
                        {
                            (proj_positions[*first], Some(*first), output_meta[*first].2)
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
                    if *n == 0 || *n > output_meta.len() {
                        return Err(invalid(format!(
                            "ORDER BY position {n} is not in select list"
                        )));
                    }
                    let pos = *n - 1;
                    (proj_positions[pos], Some(pos), output_meta[pos].2)
                }
                OrderTarget::Agg { func, col } => {
                    let (bound_agg, default_name, out_type) =
                        bind_agg_item(*func, col.as_ref(), &scope)?;
                    let agg_pos = if let Some(existing) = aggs.iter().position(|a| a == &bound_agg)
                    {
                        group_by_ids.len() + existing
                    } else {
                        let pos = group_by_ids.len() + aggs.len();
                        aggs.push(bound_agg);
                        agg_schema.push((default_name, out_type));
                        pos
                    };
                    let out_pos = proj_positions.iter().position(|&p| p == agg_pos);
                    (agg_pos, out_pos, out_type)
                }
                OrderTarget::Expr(_) => {
                    return Err(invalid(
                        "ORDER BY expression is evaluated outside the plain planner",
                    ));
                }
            };
            if !dt.is_orderable() {
                return Err(invalid("ORDER BY on Json"));
            }
            agg_order_keys.push((agg_pos, out_pos, item.order));
        }

        let has_unprojected_order = agg_order_keys.iter().any(|(_, out, _)| out.is_none());
        if stmt.distinct && has_unprojected_order {
            return Err(invalid(
                "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
            ));
        }
        let identity_proj = proj_positions.len() == agg_schema.len()
            && proj_positions.iter().enumerate().all(|(i, &p)| i == p);

        if has_unprojected_order {
            plan = LogicalPlan::Aggregate {
                group_by: group_by_ids,
                aggs,
                schema: agg_schema,
                input: Box::new(plan),
            };
            if let Some(pred) = having_pred {
                plan = LogicalPlan::Filter {
                    predicate: pred,
                    input: Box::new(plan),
                };
            }
            let keys: Vec<(usize, Order)> = agg_order_keys
                .into_iter()
                .map(|(agg_pos, _, order)| (agg_pos, order))
                .collect();
            plan = LogicalPlan::Sort {
                keys,
                input: Box::new(plan),
            };
            if !stmt.distinct
                && let Some(count) = stmt.limit
            {
                let fetch = count.saturating_add(stmt.offset.unwrap_or(0));
                plan = LogicalPlan::Limit {
                    count: fetch,
                    input: Box::new(plan),
                };
            }
            plan = LogicalPlan::Project {
                columns: proj_positions
                    .into_iter()
                    .map(col_id_from_usize)
                    .collect::<Result<Vec<_>>>()?,
                schema: proj_schema,
                input: Box::new(plan),
            };
            return Ok(plan);
        }

        if identity_proj {
            // Apply any column aliases directly to the Aggregate schema.
            plan = LogicalPlan::Aggregate {
                group_by: group_by_ids,
                aggs,
                schema: proj_schema,
                input: Box::new(plan),
            };
            if let Some(pred) = having_pred {
                plan = LogicalPlan::Filter {
                    predicate: pred,
                    input: Box::new(plan),
                };
            }
        } else {
            plan = LogicalPlan::Aggregate {
                group_by: group_by_ids,
                aggs,
                schema: agg_schema,
                input: Box::new(plan),
            };
            if let Some(pred) = having_pred {
                plan = LogicalPlan::Filter {
                    predicate: pred,
                    input: Box::new(plan),
                };
            }
            plan = LogicalPlan::Project {
                columns: proj_positions
                    .into_iter()
                    .map(col_id_from_usize)
                    .collect::<Result<Vec<_>>>()?,
                schema: proj_schema,
                input: Box::new(plan),
            };
        }

        if !agg_order_keys.is_empty() {
            let keys: Vec<(usize, Order)> = agg_order_keys
                .into_iter()
                .map(|(_, out_pos, order)| (out_pos.expect("checked projected above"), order))
                .collect();
            plan = LogicalPlan::Sort {
                keys,
                input: Box::new(plan),
            };
        }
        if !stmt.distinct
            && let Some(count) = stmt.limit
        {
            let fetch = count.saturating_add(stmt.offset.unwrap_or(0));
            plan = LogicalPlan::Limit {
                count: fetch,
                input: Box::new(plan),
            };
        }
        return Ok(plan);
    }

    let mut proj_cols = Vec::new();
    let mut proj_schema: Schema = Vec::new();
    let check_col_cap = |len: usize| -> Result<()> {
        if len >= crate::parser::MAX_COLUMNS {
            return Err(invalid(format!(
                "SELECT projection exceeds maximum column limit ({})",
                crate::parser::MAX_COLUMNS
            )));
        }
        Ok(())
    };
    for item in &stmt.items {
        match item {
            SelectItem::Wildcard => {
                for sc in &scope.cols {
                    if sc.natural_shadow {
                        continue;
                    }
                    check_col_cap(proj_cols.len())?;
                    proj_cols.push(sc.col_id);
                    proj_schema.push((sc.name.clone(), sc.data_type));
                    output_meta.push((sc.name.clone(), Some(sc.qualifier.clone()), sc.data_type));
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for sc in &scope.cols {
                    if sc.qualifier == *qual {
                        found = true;
                        check_col_cap(proj_cols.len())?;
                        proj_cols.push(sc.col_id);
                        proj_schema.push((sc.name.clone(), sc.data_type));
                        output_meta.push((
                            sc.name.clone(),
                            Some(sc.qualifier.clone()),
                            sc.data_type,
                        ));
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                check_col_cap(proj_cols.len())?;
                let sc = scope.resolve(col)?;
                let out_name = alias.clone().unwrap_or_else(|| sc.name.clone());
                let qual = if alias.is_some() {
                    None
                } else {
                    Some(sc.qualifier.clone())
                };
                proj_cols.push(sc.col_id);
                proj_schema.push((out_name.clone(), sc.data_type));
                output_meta.push((out_name, qual, sc.data_type));
            }
            SelectItem::Agg { .. } => unreachable!("handled in is_agg branch"),
            SelectItem::Expr { .. } => {
                return Err(invalid(
                    "expression projection items are evaluated outside the plain planner",
                ));
            }
        }
    }

    let out_len = proj_cols.len();
    let mut pre_sort_cols = proj_cols.clone();
    let mut pre_sort_schema = proj_schema.clone();
    let mut keys: Vec<(usize, Order)> = Vec::with_capacity(stmt.order_by.len());

    for item in &stmt.order_by {
        let (pos, dt) = match &item.target {
            OrderTarget::Col(col) => {
                let matches: Vec<usize> = output_meta
                    .iter()
                    .enumerate()
                    .filter(|(_, (name, qual, _))| {
                        *name == col.column
                            && col
                                .table
                                .as_ref()
                                .is_none_or(|t| qual.as_deref() == Some(t.as_str()))
                    })
                    .map(|(i, _)| i)
                    .collect();
                match matches.as_slice() {
                    [one] => (*one, output_meta[*one].2),
                    [] => {
                        let sc = scope.resolve(col)?;
                        if let Some(existing) = pre_sort_cols.iter().position(|&id| id == sc.col_id)
                        {
                            (existing, sc.data_type)
                        } else {
                            let idx = pre_sort_cols.len();
                            pre_sort_cols.push(sc.col_id);
                            pre_sort_schema.push((sc.name.clone(), sc.data_type));
                            (idx, sc.data_type)
                        }
                    }
                    [first, rest @ ..]
                        if rest
                            .iter()
                            .all(|&m| pre_sort_cols[m] == pre_sort_cols[*first]) =>
                    {
                        (*first, output_meta[*first].2)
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
                if *n == 0 || *n > output_meta.len() {
                    return Err(invalid(format!(
                        "ORDER BY position {n} is not in select list"
                    )));
                }
                let pos = *n - 1;
                (pos, output_meta[pos].2)
            }
            OrderTarget::Agg { .. } => {
                return Err(invalid(
                    "aggregate in ORDER BY requires GROUP BY or an aggregate query",
                ));
            }
            OrderTarget::Expr(_) => {
                return Err(invalid(
                    "ORDER BY expression is evaluated outside the plain planner",
                ));
            }
        };
        if !dt.is_orderable() {
            return Err(invalid("ORDER BY on Json"));
        }
        keys.push((pos, item.order));
    }

    let has_extra_order_cols = pre_sort_cols.len() > out_len;
    if stmt.distinct && has_extra_order_cols {
        return Err(invalid(
            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
        ));
    }
    plan = LogicalPlan::Project {
        columns: pre_sort_cols,
        schema: pre_sort_schema,
        input: Box::new(plan),
    };

    if !keys.is_empty() {
        plan = LogicalPlan::Sort {
            keys,
            input: Box::new(plan),
        };
    }

    if !stmt.distinct
        && let Some(count) = stmt.limit
    {
        let fetch = count.saturating_add(stmt.offset.unwrap_or(0));
        plan = LogicalPlan::Limit {
            count: fetch,
            input: Box::new(plan),
        };
    }

    if has_extra_order_cols {
        plan = LogicalPlan::Project {
            columns: (0..out_len)
                .map(col_id_from_usize)
                .collect::<Result<Vec<_>>>()?,
            schema: proj_schema,
            input: Box::new(plan),
        };
    }

    Ok(plan)
}

fn bind_agg_item(
    func: AggFunc,
    col: Option<&ColRef>,
    scope: &BindScope,
) -> Result<(BoundAgg, String, DataType)> {
    let fname = func.name();
    let Some(col) = col else {
        if func != AggFunc::Count {
            return Err(invalid("only COUNT takes *"));
        }
        return Ok((
            BoundAgg {
                func: AggFunc::Count,
                column: None,
                input: DataType::Int64,
            },
            "count(*)".to_owned(),
            DataType::Int64,
        ));
    };
    let sc = scope.resolve(col)?;
    let out_type = func.output_type(sc.data_type);
    let Some(out_type) = out_type else {
        return Err(invalid(format!("{fname}({:?})", sc.data_type)));
    };
    Ok((
        BoundAgg {
            func,
            column: Some(sc.col_id),
            input: sc.data_type,
        },
        func.output_name(Some(&sc.name)),
        out_type,
    ))
}

/// Evaluates a bound single-table expression against a [`rizzdb_core::Row`] (used by `UPDATE` / `DELETE`).
pub fn eval_table_row_expr(e: &BoundExpr, def: &TableDef, row: &rizzdb_core::Row) -> Value {
    match e {
        BoundExpr::Column(c, _) => row.slot(def, *c).clone(),
        BoundExpr::Literal(v) => v.clone(),
        BoundExpr::Cmp(op, a, b) => {
            match eval_table_row_expr(a, def, row).sql_cmp(&eval_table_row_expr(b, def, row)) {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            }
        }
        BoundExpr::And(a, b) => match eval_table_row_expr(a, def, row) {
            Value::Bool(false) => Value::Bool(false),
            lv => match (lv, eval_table_row_expr(b, def, row)) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                _ => Value::Null,
            },
        },
        BoundExpr::Or(a, b) => match eval_table_row_expr(a, def, row) {
            Value::Bool(true) => Value::Bool(true),
            lv => match (lv, eval_table_row_expr(b, def, row)) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                _ => Value::Null,
            },
        },
        BoundExpr::Not(a) => match eval_table_row_expr(a, def, row) {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        BoundExpr::IsNull(a) => Value::Bool(eval_table_row_expr(a, def, row) == Value::Null),
        BoundExpr::InList(list) => list.eval(row.slot(def, list.column())),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => eval_like(
            &eval_table_row_expr(expr, def, row),
            &eval_table_row_expr(pattern, def, row),
            *negated,
        ),
    }
}
