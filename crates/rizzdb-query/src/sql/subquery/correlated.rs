//! Correlated subquery execution and AST-substitution fallback (`ADR-0062`).

use super::super::parser::{
    ColRef, JoinClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr, TableRef,
};
use super::*;
use crate::ResultSet;
use crate::reader::Reader;
use rizzdb_core::{Error, Result, Value};

pub(super) fn table_ref_qualifier(tr: &TableRef) -> String {
    tr.alias.clone().unwrap_or_else(|| {
        tr.name
            .rsplit_once('.')
            .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
    })
}

fn table_ref_column_names<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    tr: &TableRef,
    local_ctes: &[(String, Vec<String>)],
    cap: usize,
) -> Vec<String> {
    let mut cols = Vec::new();
    if tr.table_func.is_some() {
        cols.push(table_ref_qualifier(tr));
        if tr.with_ordinality {
            cols.push("ordinality".to_owned());
        }
    } else if let Some(sub) = &tr.subquery {
        cols.extend(
            select_output_column_names(vreader, sub, local_ctes)
                .into_iter()
                .take(cap),
        );
    } else if let Some((_, cte_cols)) = local_ctes.iter().rev().find(|(n, _)| *n == tr.name) {
        cols.extend(cte_cols.iter().take(cap).cloned());
    } else if let Ok(tid) = vreader.table_id(&tr.name)
        && let Ok(def) = vreader.table_def(tid)
    {
        for (_, col) in def.live_columns() {
            if cols.len() >= cap {
                break;
            }
            cols.push(col.name.clone());
        }
    }
    for (i, alias) in tr.column_aliases.iter().enumerate() {
        if let Some(dst) = cols.get_mut(i) {
            *dst = alias.clone();
        }
    }
    cols.truncate(cap);
    cols
}

type ScopeSchema = Vec<(String, String, rizzdb_core::DataType)>;

pub(super) fn collect_scope_schema<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    from: &TableRef,
    joins: &[JoinClause],
) -> Result<(ScopeSchema, Vec<bool>)> {
    let mut schema = Vec::new();
    let mut shadow = Vec::new();
    let tid = vreader.table_id(&from.name)?;
    let def = vreader.table_def(tid)?;
    let q = table_ref_qualifier(from);
    for (_, col) in def.live_columns() {
        schema.push((q.clone(), col.name.clone(), col.data_type));
        shadow.push(false);
    }
    for jc in joins {
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            let rtid = vreader.table_id(&jc.table.name)?;
            let rdef = vreader.table_def(rtid)?;
            let rq = table_ref_qualifier(&jc.table);
            let left_names: std::collections::HashSet<String> = if jc.natural {
                schema
                    .iter()
                    .zip(&shadow)
                    .filter(|(_, sh)| !**sh)
                    .map(|((_, name, _), _)| name.clone())
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
            for (_, col) in rdef.live_columns() {
                let is_shadow = jc.natural && left_names.contains(&col.name);
                schema.push((rq.clone(), col.name.clone(), col.data_type));
                shadow.push(is_shadow);
            }
        }
    }
    Ok((schema, shadow))
}

fn select_output_column_names<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    select: &SelectStmt,
    local_ctes: &[(String, Vec<String>)],
) -> Vec<String> {
    let mut ctes = local_ctes.to_vec();
    for cte in &select.ctes {
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &ctes));
        ctes.push((cte.name.clone(), cols));
    }
    let cap = rizzdb_sql::MAX_COLUMNS + 1;
    let mut out = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        if out.len() >= cap {
            break;
        }
        match item {
            SelectItem::Wildcard => {
                let mut expand_tr = |tr: &TableRef| {
                    if out.len() >= cap {
                        return;
                    }
                    let rem = cap - out.len();
                    out.extend(table_ref_column_names(vreader, tr, &ctes, rem));
                };
                if let Some(f) = &select.from {
                    expand_tr(f);
                }
                for j in &select.joins {
                    if matches!(j.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
                        expand_tr(&j.table);
                    }
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut expand_tr = |tr: &TableRef| {
                    if out.len() >= cap || table_ref_qualifier(tr) != *qual {
                        return;
                    }
                    let rem = cap - out.len();
                    out.extend(table_ref_column_names(vreader, tr, &ctes, rem));
                };
                if let Some(f) = &select.from {
                    expand_tr(f);
                }
                for j in &select.joins {
                    if matches!(j.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
                        expand_tr(&j.table);
                    }
                }
            }
            SelectItem::Column { col, alias } => {
                out.push(alias.clone().unwrap_or_else(|| col.column.clone()));
            }
            SelectItem::Agg { func, col, alias } => {
                out.push(
                    alias.clone().unwrap_or_else(|| {
                        func.output_name(col.as_ref().map(|c| c.column.as_str()))
                    }),
                );
            }
            SelectItem::Expr { expr, alias } => {
                if let Some(a) = alias {
                    out.push(a.clone());
                } else if let SqlExpr::Column(c) = expr {
                    out.push(c.column.clone());
                } else {
                    out.push(format!("expr_{i}"));
                }
            }
        }
    }
    out
}

fn inner_scope_tables_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    local_ctes: &[(String, Vec<String>)],
) -> (Vec<String>, Vec<String>) {
    let mut quals = Vec::new();
    let mut col_names = Vec::new();
    let cap = rizzdb_sql::MAX_COLUMNS + 1;
    let mut add_tr = |tr: &TableRef| {
        quals.push(table_ref_qualifier(tr));
        col_names.extend(table_ref_column_names(vreader, tr, local_ctes, cap));
    };
    if let Some(f) = &sub.from {
        add_tr(f);
    }
    for j in &sub.joins {
        if matches!(j.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            add_tr(&j.table);
        }
    }
    (quals, col_names)
}

fn extend_inner_scope_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    parent_quals: &[String],
    parent_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> (Vec<String>, Vec<String>) {
    let (sub_q, sub_c) = inner_scope_tables_with_ctes(vreader, sub, enclosing_ctes);
    let mut quals = Vec::with_capacity(parent_quals.len() + sub_q.len());
    quals.extend_from_slice(parent_quals);
    quals.extend(sub_q);
    let mut cols = Vec::with_capacity(parent_cols.len() + sub_c.len());
    cols.extend_from_slice(parent_cols);
    cols.extend(sub_c);
    (quals, cols)
}

/// Extends `(inner_quals, inner_cols)` with the right-hand table of `j` when `j` is a
/// `LEFT SEMI`/`LEFT ANTI` join so its `ON` clause resolves right-hand columns locally instead
/// of hijacking them to outer tables, while keeping them hidden from `SELECT`/`WHERE`.
fn join_on_scope_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    j: &JoinClause,
    inner_quals: &[String],
    inner_cols: &[String],
    local_ctes: &[(String, Vec<String>)],
) -> (Vec<String>, Vec<String>) {
    let mut quals = inner_quals.to_vec();
    let mut cols = inner_cols.to_vec();
    if matches!(j.kind, crate::JoinKind::Semi | crate::JoinKind::Anti) {
        let cap = rizzdb_sql::MAX_COLUMNS + 1;
        quals.push(table_ref_qualifier(&j.table));
        cols.extend(table_ref_column_names(vreader, &j.table, local_ctes, cap));
    }
    (quals, cols)
}

fn col_is_outer(
    col: &ColRef,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> Option<usize> {
    if let Some(t) = &col.table {
        if inner_quals.iter().any(|iq| iq == t) {
            return None;
        }
        return outer_schema
            .iter()
            .position(|(q, n, _)| q == t && *n == col.column);
    }
    if inner_cols.contains(&col.column) {
        return None;
    }
    let matches: Vec<usize> = outer_schema
        .iter()
        .enumerate()
        .filter(|(_, (_, n, _))| *n == col.column)
        .map(|(i, _)| i)
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn expr_refs_outer<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> bool {
    match expr {
        SqlExpr::Column(c) => col_is_outer(c, outer_schema, inner_quals, inner_cols).is_some(),
        SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(|a| {
            expr_refs_outer(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_refs_outer(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            ) || expr_refs_outer(
                vreader,
                b,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_refs_outer(
            vreader,
            a,
            outer_schema,
            inner_quals,
            inner_cols,
            enclosing_ctes,
        ),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_refs_outer(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            ) || expr_refs_outer(
                vreader,
                pattern,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(|e| {
                expr_refs_outer(
                    vreader,
                    e,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                )
            }) || branches.iter().any(|(w, t)| {
                expr_refs_outer(
                    vreader,
                    w,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                ) || expr_refs_outer(
                    vreader,
                    t,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                )
            }) || else_expr.as_deref().is_some_and(|e| {
                expr_refs_outer(
                    vreader,
                    e,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                )
            })
        }
        SqlExpr::Func { args, .. } => args.iter().any(|a| {
            expr_refs_outer(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            if expr_refs_outer(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            ) {
                return true;
            }
            select_refs_outer_with_ctes(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_refs_outer_with_ctes(
            vreader,
            subquery,
            outer_schema,
            inner_quals,
            inner_cols,
            enclosing_ctes,
        ),
    }
}

fn select_alias_cols(sub: &SelectStmt, inner_cols: &[String]) -> Vec<String> {
    let mut cols = inner_cols.to_vec();
    for item in &sub.items {
        let alias = match item {
            SelectItem::Column { alias, .. }
            | SelectItem::Agg { alias, .. }
            | SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
        };
        if let Some(a) = alias
            && !cols.iter().any(|c| c == a)
        {
            cols.push(a.to_owned());
        }
    }
    cols
}

pub(super) fn select_refs_outer<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
) -> bool {
    select_refs_outer_with_ctes(vreader, sub, outer_schema, parent_quals, parent_cols, &[])
}

fn select_refs_outer_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> bool {
    let mut local_ctes: Vec<(String, Vec<String>)> = enclosing_ctes.to_vec();
    for cte in &sub.ctes {
        if select_refs_outer_with_ctes(
            vreader,
            &cte.query,
            outer_schema,
            parent_quals,
            parent_cols,
            &local_ctes,
        ) {
            return true;
        }
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &local_ctes));
        local_ctes.push((cte.name.clone(), cols));
    }
    let (inner_quals, inner_cols) =
        extend_inner_scope_with_ctes(vreader, sub, parent_quals, parent_cols, &local_ctes);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    let tr_refs_outer = |tr: &TableRef| -> bool {
        tr.table_func.as_ref().is_some_and(|(_, args)| {
            args.iter().any(|a| {
                expr_refs_outer(
                    vreader,
                    a,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                )
            })
        }) || tr.subquery.as_ref().is_some_and(|derived| {
            select_refs_outer_with_ctes(
                vreader,
                derived,
                outer_schema,
                parent_quals,
                parent_cols,
                &local_ctes,
            )
        })
    };
    sub.items.iter().any(|it| match it {
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => false,
        SelectItem::Column { col, .. } => {
            col_is_outer(col, outer_schema, &inner_quals, &inner_cols).is_some()
        }
        SelectItem::Agg { col, .. } => col
            .as_ref()
            .is_some_and(|c| col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some()),
        SelectItem::Expr { expr, .. } => expr_refs_outer(
            vreader,
            expr,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        ),
    }) || sub.filter.as_ref().is_some_and(|f| {
        expr_refs_outer(
            vreader,
            f,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )
    }) || sub.having.as_ref().is_some_and(|h| {
        expr_refs_outer(
            vreader,
            h,
            outer_schema,
            &inner_quals,
            &alias_cols,
            &local_ctes,
        )
    }) || sub.group_by.iter().any(|g| match g {
        SqlExpr::Column(c) if c.table.is_none() => {
            col_is_outer(c, outer_schema, &inner_quals, &alias_cols).is_some()
        }
        other => expr_refs_outer(
            vreader,
            other,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        ),
    }) || sub.order_by.iter().any(|o| match &o.target {
        OrderTarget::Ordinal(_) => false,
        OrderTarget::Col(c) => col_is_outer(c, outer_schema, &inner_quals, &alias_cols).is_some(),
        OrderTarget::Agg { col, .. } => col
            .as_ref()
            .is_some_and(|c| col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some()),
        OrderTarget::Expr(e) => expr_refs_outer(
            vreader,
            e,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        ),
    }) || sub.limit_expr.as_ref().is_some_and(|e| {
        expr_refs_outer(
            vreader,
            e,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )
    }) || sub.offset_expr.as_ref().is_some_and(|e| {
        expr_refs_outer(
            vreader,
            e,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )
    }) || sub.from.as_ref().is_some_and(tr_refs_outer)
        || sub.joins.iter().any(|j| {
            tr_refs_outer(&j.table)
                || j.on.as_ref().is_some_and(|o| {
                    let (on_q, on_c) =
                        join_on_scope_with_ctes(vreader, j, &inner_quals, &inner_cols, &local_ctes);
                    expr_refs_outer(vreader, o, outer_schema, &on_q, &on_c, &local_ctes)
                })
        })
        || sub.unions.iter().any(|(_, b)| {
            select_refs_outer_with_ctes(
                vreader,
                b,
                outer_schema,
                parent_quals,
                parent_cols,
                &local_ctes,
            )
        })
}

pub(super) fn expr_has_correlated<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
) -> bool {
    match expr {
        SqlExpr::ScalarSubquery(sub)
        | SqlExpr::ArraySubquery(sub)
        | SqlExpr::Exists { subquery: sub, .. } => {
            select_refs_outer(vreader, sub, outer_schema, &[], &[])
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_has_correlated(vreader, expr, outer_schema)
                || select_refs_outer(vreader, subquery, outer_schema, &[], &[])
        }
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| expr_has_correlated(vreader, a, outer_schema)),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_correlated(vreader, a, outer_schema)
                || expr_has_correlated(vreader, b, outer_schema)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_correlated(vreader, a, outer_schema),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_correlated(vreader, expr, outer_schema)
                || expr_has_correlated(vreader, pattern, outer_schema)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_has_correlated(vreader, e, outer_schema))
                || branches.iter().any(|(w, t)| {
                    expr_has_correlated(vreader, w, outer_schema)
                        || expr_has_correlated(vreader, t, outer_schema)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_has_correlated(vreader, e, outer_schema))
        }
        SqlExpr::Func { args, .. } => args
            .iter()
            .any(|a| expr_has_correlated(vreader, a, outer_schema)),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
    }
}

fn subst_outer_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    inner_quals: &[String],
    inner_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> SqlExpr {
    let rec = |e: &SqlExpr| {
        subst_outer_in_expr(
            vreader,
            e,
            outer_schema,
            outer_row,
            inner_quals,
            inner_cols,
            enclosing_ctes,
        )
    };
    match expr {
        SqlExpr::Column(c) => {
            if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols) {
                SqlExpr::Literal(outer_row[idx].clone())
            } else {
                expr.clone()
            }
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg.as_deref().map(|a| Box::new(rec(a))),
        },
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(*op, Box::new(rec(a)), Box::new(rec(b))),
        SqlExpr::And(a, b) => SqlExpr::And(Box::new(rec(a)), Box::new(rec(b))),
        SqlExpr::Or(a, b) => SqlExpr::Or(Box::new(rec(a)), Box::new(rec(b))),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(rec(a))),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(rec(a))),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(rec(expr)),
            pattern: Box::new(rec(pattern)),
            negated: *negated,
        },
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(*op, Box::new(rec(a)), Box::new(rec(b))),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rec(a))),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand.as_deref().map(|e| Box::new(rec(e))),
            branches: branches.iter().map(|(w, t)| (rec(w), rec(t))).collect(),
            else_expr: else_expr.as_deref().map(|e| Box::new(rec(e))),
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args.iter().map(rec).collect(),
        },
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(rec(expr)),
            target: target.clone(),
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(rec(expr)),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => SqlExpr::InSubquery {
            expr: Box::new(rec(expr)),
            subquery: Box::new(subst_outer_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )),
            negated: *negated,
        },
        SqlExpr::Exists { subquery, negated } => SqlExpr::Exists {
            subquery: Box::new(subst_outer_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )),
            negated: *negated,
        },
        SqlExpr::ScalarSubquery(subquery) => {
            SqlExpr::ScalarSubquery(Box::new(subst_outer_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )))
        }
        SqlExpr::ArraySubquery(subquery) => {
            SqlExpr::ArraySubquery(Box::new(subst_outer_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )))
        }
    }
}

fn subst_outer_in_select<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    parent_quals: &[String],
    parent_cols: &[String],
) -> SelectStmt {
    subst_outer_in_select_with_ctes(
        vreader,
        sub,
        outer_schema,
        outer_row,
        parent_quals,
        parent_cols,
        &[],
    )
}

fn subst_outer_in_select_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    parent_quals: &[String],
    parent_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> SelectStmt {
    let mut local_ctes: Vec<(String, Vec<String>)> = enclosing_ctes.to_vec();
    let mut ctes = Vec::with_capacity(sub.ctes.len());
    for cte in &sub.ctes {
        let rewritten = subst_outer_in_select_with_ctes(
            vreader,
            &cte.query,
            outer_schema,
            outer_row,
            parent_quals,
            parent_cols,
            &local_ctes,
        );
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &local_ctes));
        local_ctes.push((cte.name.clone(), cols));
        ctes.push(super::super::parser::CteDef {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: rewritten,
        });
    }
    let (inner_quals_vec, inner_cols_vec) =
        extend_inner_scope_with_ctes(vreader, sub, parent_quals, parent_cols, &local_ctes);
    let inner_quals: &[String] = &inner_quals_vec;
    let inner_cols: &[String] = &inner_cols_vec;
    let items = sub
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Wildcard => SelectItem::Wildcard,
            SelectItem::QualifiedWildcard(q) => SelectItem::QualifiedWildcard(q.clone()),
            SelectItem::Column { col, alias } => {
                if let Some(idx) = col_is_outer(col, outer_schema, inner_quals, inner_cols) {
                    SelectItem::Expr {
                        expr: SqlExpr::Literal(outer_row[idx].clone()),
                        alias: alias.clone().or_else(|| Some(col.column.clone())),
                    }
                } else {
                    SelectItem::Column {
                        col: col.clone(),
                        alias: alias.clone(),
                    }
                }
            }
            SelectItem::Agg { func, col, alias } => {
                if let Some(c) = col
                    && let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                {
                    SelectItem::Expr {
                        expr: SqlExpr::Agg {
                            func: *func,
                            arg: Some(Box::new(SqlExpr::Literal(outer_row[idx].clone()))),
                        },
                        alias: alias
                            .clone()
                            .or_else(|| Some(func.output_name(Some(&c.column)))),
                    }
                } else {
                    SelectItem::Agg {
                        func: *func,
                        col: col.clone(),
                        alias: alias.clone(),
                    }
                }
            }
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: subst_outer_in_expr(
                    vreader,
                    expr,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                    &local_ctes,
                ),
                alias: alias.clone(),
            },
        })
        .collect();
    let subst_tr = |tr: &TableRef| TableRef {
        name: tr.name.clone(),
        alias: tr.alias.clone(),
        subquery: tr.subquery.as_ref().map(|derived| {
            Box::new(subst_outer_in_select_with_ctes(
                vreader,
                derived,
                outer_schema,
                outer_row,
                parent_quals,
                parent_cols,
                &local_ctes,
            ))
        }),
        table_func: tr.table_func.as_ref().map(|(f, args)| {
            (
                f.clone(),
                args.iter()
                    .map(|a| {
                        subst_outer_in_expr(
                            vreader,
                            a,
                            outer_schema,
                            outer_row,
                            inner_quals,
                            inner_cols,
                            &local_ctes,
                        )
                    })
                    .collect(),
            )
        }),
        with_ordinality: tr.with_ordinality,
        column_aliases: tr.column_aliases.clone(),
    };
    let joins = sub
        .joins
        .iter()
        .map(|j| JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: subst_tr(&j.table),
            on: j.on.as_ref().map(|o| {
                let (on_q, on_c) =
                    join_on_scope_with_ctes(vreader, j, inner_quals, inner_cols, &local_ctes);
                subst_outer_in_expr(
                    vreader,
                    o,
                    outer_schema,
                    outer_row,
                    &on_q,
                    &on_c,
                    &local_ctes,
                )
            }),
        })
        .collect();
    let alias_cols = select_alias_cols(sub, inner_cols);
    let order_by = sub
        .order_by
        .iter()
        .map(|o| {
            let target = match &o.target {
                OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
                OrderTarget::Col(c) => {
                    if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, &alias_cols) {
                        OrderTarget::Expr(SqlExpr::Literal(outer_row[idx].clone()))
                    } else {
                        OrderTarget::Col(c.clone())
                    }
                }
                OrderTarget::Agg { func, col } => {
                    if let Some(c) = col
                        && let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                    {
                        OrderTarget::Expr(SqlExpr::Agg {
                            func: *func,
                            arg: Some(Box::new(SqlExpr::Literal(outer_row[idx].clone()))),
                        })
                    } else {
                        OrderTarget::Agg {
                            func: *func,
                            col: col.clone(),
                        }
                    }
                }
                OrderTarget::Expr(e) => OrderTarget::Expr(subst_outer_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                    &local_ctes,
                )),
            };
            OrderItem {
                target,
                order: o.order,
            }
        })
        .collect();
    SelectStmt {
        ctes,
        distinct: sub.distinct,
        items,
        from: sub.from.as_ref().map(subst_tr),
        joins,
        filter: sub.filter.as_ref().map(|f| {
            subst_outer_in_expr(
                vreader,
                f,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                &local_ctes,
            )
        }),
        group_by: sub
            .group_by
            .iter()
            .map(|g| match g {
                SqlExpr::Column(c) if c.table.is_none() => {
                    if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, &alias_cols) {
                        SqlExpr::Literal(outer_row[idx].clone())
                    } else {
                        SqlExpr::Column(c.clone())
                    }
                }
                other => subst_outer_in_expr(
                    vreader,
                    other,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                    &local_ctes,
                ),
            })
            .collect(),
        having: sub.having.as_ref().map(|h| {
            subst_outer_in_expr(
                vreader,
                h,
                outer_schema,
                outer_row,
                inner_quals,
                &alias_cols,
                &local_ctes,
            )
        }),
        order_by,
        limit: sub.limit,
        offset: sub.offset,
        limit_expr: sub.limit_expr.as_ref().map(|e| {
            Box::new(subst_outer_in_expr(
                vreader,
                e,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                &local_ctes,
            ))
        }),
        offset_expr: sub.offset_expr.as_ref().map(|e| {
            Box::new(subst_outer_in_expr(
                vreader,
                e,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
                &local_ctes,
            ))
        }),
        unions: sub
            .unions
            .iter()
            .map(|(all, b)| {
                (
                    *all,
                    subst_outer_in_select_with_ctes(
                        vreader,
                        b,
                        outer_schema,
                        outer_row,
                        parent_quals,
                        parent_cols,
                        &local_ctes,
                    ),
                )
            })
            .collect(),
    }
}

struct CorrelatedNode {
    expr: SqlExpr,
    default_dt: rizzdb_core::DataType,
}

pub(super) fn split_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            split_and_conjuncts(a, out);
            split_and_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

pub(super) fn combine_and_exprs(mut exprs: Vec<SqlExpr>) -> Option<SqlExpr> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| SqlExpr::And(Box::new(acc), Box::new(e))))
}

fn expect_bool_or_null(v: Value, ctx: &str) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(b)),
        Value::Null => Ok(None),
        other => Err(invalid(format!("{ctx} requires Bool, got {other:?}"))),
    }
}

fn agg_arg_outer_inner_refs(
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> (bool, bool) {
    match expr {
        SqlExpr::Column(c) => {
            if col_is_outer(c, outer_schema, inner_quals, inner_cols).is_some() {
                (true, false)
            } else {
                (false, true)
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            let (oa, ia) = agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
            let (ob, ib) = agg_arg_outer_inner_refs(b, outer_schema, inner_quals, inner_cols);
            (oa || ob, ia || ib)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. }
        | SqlExpr::InSubquery { expr: a, .. } => {
            agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            let (oe, ie) = agg_arg_outer_inner_refs(expr, outer_schema, inner_quals, inner_cols);
            let (op, ip) = agg_arg_outer_inner_refs(pattern, outer_schema, inner_quals, inner_cols);
            (oe || op, ie || ip)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let (mut ho, mut hi) = (false, false);
            if let Some(op) = operand {
                let (o, i) = agg_arg_outer_inner_refs(op, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            for (w, t) in branches {
                let (ow, iw) = agg_arg_outer_inner_refs(w, outer_schema, inner_quals, inner_cols);
                let (ot, it) = agg_arg_outer_inner_refs(t, outer_schema, inner_quals, inner_cols);
                ho |= ow || ot;
                hi |= iw || it;
            }
            if let Some(el) = else_expr {
                let (o, i) = agg_arg_outer_inner_refs(el, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            (ho, hi)
        }
        SqlExpr::Func { args, .. } => {
            let (mut ho, mut hi) = (false, false);
            for a in args {
                let (o, i) = agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            (ho, hi)
        }
        SqlExpr::Agg { arg, .. } => arg.as_deref().map_or((false, false), |a| {
            agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols)
        }),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => (false, false),
    }
}

fn outer_agg_unsupported() -> Error {
    Error::Unsupported {
        message:
            "aggregate function over outer query columns in correlated subquery is not supported"
                .to_owned(),
    }
}

fn validate_correlated_outer_aggs_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> Result<()> {
    let rec = |e: &SqlExpr| {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            e,
            outer_schema,
            inner_quals,
            inner_cols,
            enclosing_ctes,
        )
    };
    match expr {
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                let (has_outer, has_inner) =
                    agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
                if has_outer && !has_inner {
                    return Err(outer_agg_unsupported());
                }
                rec(a)?;
            }
            Ok(())
        }
        SqlExpr::Func { name, args } => {
            if matches!(name.as_str(), "STRING_AGG" | "STRING_AGG_DISTINCT")
                && let Some(first) = args.first()
            {
                let (has_outer, has_inner) =
                    agg_arg_outer_inner_refs(first, outer_schema, inner_quals, inner_cols);
                if has_outer && !has_inner {
                    return Err(outer_agg_unsupported());
                }
            }
            for a in args {
                rec(a)?;
            }
            Ok(())
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            rec(a)?;
            rec(b)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => rec(a),
        SqlExpr::Like { expr, pattern, .. } => {
            rec(expr)?;
            rec(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                rec(op)?;
            }
            for (w, t) in branches {
                rec(w)?;
                rec(t)?;
            }
            if let Some(el) = else_expr {
                rec(el)?;
            }
            Ok(())
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            rec(expr)?;
            validate_correlated_outer_aggs_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
            )
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => validate_correlated_outer_aggs_in_select_with_ctes(
            vreader,
            subquery,
            outer_schema,
            inner_quals,
            inner_cols,
            enclosing_ctes,
        ),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => Ok(()),
    }
}

fn validate_correlated_outer_aggs_in_select<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
) -> Result<()> {
    validate_correlated_outer_aggs_in_select_with_ctes(
        vreader,
        sub,
        outer_schema,
        parent_quals,
        parent_cols,
        &[],
    )
}

fn validate_correlated_outer_aggs_in_select_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
) -> Result<()> {
    let mut local_ctes: Vec<(String, Vec<String>)> = enclosing_ctes.to_vec();
    for cte in &sub.ctes {
        validate_correlated_outer_aggs_in_select_with_ctes(
            vreader,
            &cte.query,
            outer_schema,
            parent_quals,
            parent_cols,
            &local_ctes,
        )?;
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &local_ctes));
        local_ctes.push((cte.name.clone(), cols));
    }
    let (inner_quals, inner_cols) =
        extend_inner_scope_with_ctes(vreader, sub, parent_quals, parent_cols, &local_ctes);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    for it in &sub.items {
        match it {
            SelectItem::Agg { col: Some(c), .. }
                if col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some() =>
            {
                return Err(outer_agg_unsupported());
            }
            SelectItem::Expr { expr, .. } => {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    expr,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                )?;
            }
            _ => {}
        }
    }
    let check_tr = |tr: &TableRef| -> Result<()> {
        if let Some(derived) = &tr.subquery {
            validate_correlated_outer_aggs_in_select_with_ctes(
                vreader,
                derived,
                outer_schema,
                parent_quals,
                parent_cols,
                &local_ctes,
            )?;
        }
        if let Some((_, args)) = &tr.table_func {
            for a in args {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                )?;
            }
        }
        Ok(())
    };
    if let Some(from) = &sub.from {
        check_tr(from)?;
    }
    for j in &sub.joins {
        check_tr(&j.table)?;
        if let Some(on) = &j.on {
            let (on_q, on_c) =
                join_on_scope_with_ctes(vreader, j, &inner_quals, &inner_cols, &local_ctes);
            validate_correlated_outer_aggs_in_expr(
                vreader,
                on,
                outer_schema,
                &on_q,
                &on_c,
                &local_ctes,
            )?;
        }
    }
    if let Some(f) = &sub.filter {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            f,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )?;
    }
    for g in &sub.group_by {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            g,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )?;
    }
    if let Some(h) = &sub.having {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            h,
            outer_schema,
            &inner_quals,
            &alias_cols,
            &local_ctes,
        )?;
    }
    for o in &sub.order_by {
        match &o.target {
            OrderTarget::Agg { col: Some(c), .. }
                if col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some() =>
            {
                return Err(outer_agg_unsupported());
            }
            OrderTarget::Expr(e) => {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                )?;
            }
            _ => {}
        }
    }
    if let Some(le) = &sub.limit_expr {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            le,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )?;
    }
    if let Some(oe) = &sub.offset_expr {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            oe,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
        )?;
    }
    for (_, branch) in &sub.unions {
        validate_correlated_outer_aggs_in_select_with_ctes(
            vreader,
            branch,
            outer_schema,
            parent_quals,
            parent_cols,
            &local_ctes,
        )?;
    }
    Ok(())
}

/// Validates any correlated subqueries nested inside an outer-query expression `expr` (outer
/// aggregates themselves are valid; only aggregates *inside* a correlated subquery that reference
/// solely outer columns are rejected).
fn validate_outer_expr_correlated_aggs<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
) -> Result<()> {
    match expr {
        SqlExpr::ScalarSubquery(sub)
        | SqlExpr::ArraySubquery(sub)
        | SqlExpr::Exists { subquery: sub, .. } => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            validate_outer_expr_correlated_aggs(vreader, expr, outer_schema)?;
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            validate_outer_expr_correlated_aggs(vreader, b, outer_schema)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_outer_expr_correlated_aggs(vreader, a, outer_schema)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_outer_expr_correlated_aggs(vreader, expr, outer_schema)?;
            validate_outer_expr_correlated_aggs(vreader, pattern, outer_schema)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_outer_expr_correlated_aggs(vreader, op, outer_schema)?;
            }
            for (w, t) in branches {
                validate_outer_expr_correlated_aggs(vreader, w, outer_schema)?;
                validate_outer_expr_correlated_aggs(vreader, t, outer_schema)?;
            }
            if let Some(el) = else_expr {
                validate_outer_expr_correlated_aggs(vreader, el, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => Ok(()),
    }
}

/// Lazily evaluates an outer-row expression containing correlated subqueries with full SQL
/// short-circuiting for `CASE`, `AND`, `OR`, and `COALESCE` so untaken branches never execute
/// failing or multi-row correlated subqueries.
pub(super) fn eval_corr_expr_lazy<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    observed_dt: &mut Option<rizzdb_core::DataType>,
) -> Result<Value> {
    let resolve_outer = |c: &ColRef| -> Result<Value> {
        let idx = if let Some(t) = &c.table {
            outer_schema
                .iter()
                .position(|(q, n, _)| q == t && *n == c.column)
        } else {
            let m: Vec<usize> = outer_schema
                .iter()
                .enumerate()
                .filter(|(_, (_, n, _))| *n == c.column)
                .map(|(i, _)| i)
                .collect();
            match m.as_slice() {
                [one] => Some(*one),
                [] => None,
                _ => return Err(invalid(format!("ambiguous column {:?}", c.column))),
            }
        };
        let Some(idx) = idx else {
            return Err(Error::UnknownColumnName {
                name: match &c.table {
                    Some(t) => format!("{t}.{}", c.column),
                    None => c.column.clone(),
                },
            });
        };
        Ok(outer_row[idx].clone())
    };
    let no_agg = |_: crate::AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };

    if !expr_has_subquery(expr) {
        return super::super::expr_eval::eval_sql_expr(expr, &resolve_outer, &no_agg);
    }

    match expr {
        SqlExpr::ScalarSubquery(sub) => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, sub, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "scalar subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            if observed_dt.is_none() {
                *observed_dt = Some(rs.columns()[0].1);
            }
            let sub_rows = rs.to_rows();
            match sub_rows.len() {
                0 => Ok(Value::Null),
                1 => Ok(sub_rows
                    .into_iter()
                    .next()
                    .expect("single row")
                    .into_iter()
                    .next()
                    .expect("single col")),
                _ => Err(Error::CardinalityViolation {
                    message: "more than one row returned by a subquery used as an expression"
                        .to_owned(),
                }),
            }
        }
        SqlExpr::ArraySubquery(sub) => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, sub, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "subquery must return only one column, got {}",
                    rs.columns().len()
                )));
            }
            *observed_dt = Some(rizzdb_core::DataType::Text);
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
            super::super::expr_eval::format_pg_array_values(&vals)
        }
        SqlExpr::Exists { subquery, negated } => {
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])?;
            let mut bound =
                subst_outer_in_select(vreader, subquery, outer_schema, outer_row, &[], &[]);
            if bound.limit.is_none()
                && bound.offset.is_none()
                && bound.limit_expr.is_none()
                && bound.offset_expr.is_none()
            {
                bound.limit = Some(1);
            }
            let rs = exec_in_virtual(vreader, &bound)?;
            *observed_dt = Some(rizzdb_core::DataType::Bool);
            Ok(Value::Bool(!rs.to_rows().is_empty() ^ *negated))
        }
        SqlExpr::InSubquery {
            expr: lhs,
            subquery,
            negated,
        } => {
            let mut ign = None;
            let lhs_val = eval_corr_expr_lazy(vreader, lhs, outer_schema, outer_row, &mut ign)?;
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, subquery, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "IN subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let col_dt = rs.columns()[0].1;
            let mut set = super::super::parser::InValueSet::new(if rs.row_count() > 0 {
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
            *observed_dt = Some(rizzdb_core::DataType::Bool);
            set.eval(&lhs_val, *negated)
        }
        SqlExpr::And(a, b) => {
            let mut ign = None;
            let va = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?,
                "AND",
            )?;
            if va == Some(false) {
                return Ok(Value::Bool(false));
            }
            let vb = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?,
                "AND",
            )?;
            Ok(match (va, vb) {
                (Some(true), Some(true)) => Value::Bool(true),
                (_, Some(false)) => Value::Bool(false),
                _ => Value::Null,
            })
        }
        SqlExpr::Or(a, b) => {
            let mut ign = None;
            let va = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?,
                "OR",
            )?;
            if va == Some(true) {
                return Ok(Value::Bool(true));
            }
            let vb = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?,
                "OR",
            )?;
            Ok(match (va, vb) {
                (Some(false), Some(false)) => Value::Bool(false),
                (_, Some(true)) => Value::Bool(true),
                _ => Value::Null,
            })
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut ign = None;
            if let Some(op) = operand {
                let op_val = eval_corr_expr_lazy(vreader, op, outer_schema, outer_row, &mut ign)?;
                for (w, t) in branches {
                    let w_val = eval_corr_expr_lazy(vreader, w, outer_schema, outer_row, &mut ign)?;
                    if op_val.sql_cmp_mixed(&w_val)? == Some(std::cmp::Ordering::Equal) {
                        return eval_corr_expr_lazy(
                            vreader,
                            t,
                            outer_schema,
                            outer_row,
                            observed_dt,
                        );
                    }
                }
            } else {
                for (w, t) in branches {
                    let w_val = eval_corr_expr_lazy(vreader, w, outer_schema, outer_row, &mut ign)?;
                    if super::super::expr_eval::expect_bool_condition(w_val, "CASE WHEN")? {
                        return eval_corr_expr_lazy(
                            vreader,
                            t,
                            outer_schema,
                            outer_row,
                            observed_dt,
                        );
                    }
                }
            }
            if let Some(el) = else_expr {
                eval_corr_expr_lazy(vreader, el, outer_schema, outer_row, observed_dt)
            } else {
                Ok(Value::Null)
            }
        }
        SqlExpr::Func { name, args } if name == "COALESCE" => {
            for a in args {
                let v = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, observed_dt)?;
                if v != Value::Null {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        SqlExpr::Cmp(op, a, b) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let vb = eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Cmp(
                *op,
                Box::new(SqlExpr::Literal(va)),
                Box::new(SqlExpr::Literal(vb)),
            );
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::BinOp(op, a, b) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let vb = eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::BinOp(
                *op,
                Box::new(SqlExpr::Literal(va)),
                Box::new(SqlExpr::Literal(vb)),
            );
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Not(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Not(Box::new(SqlExpr::Literal(va)));
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::IsNull(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            Ok(Value::Bool(va == Value::Null))
        }
        SqlExpr::Neg(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Neg(Box::new(SqlExpr::Literal(va)));
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            let vp = eval_corr_expr_lazy(vreader, pattern, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Like {
                expr: Box::new(SqlExpr::Literal(va)),
                pattern: Box::new(SqlExpr::Literal(vp)),
                negated: *negated,
            };
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Cast { expr, target } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Cast {
                expr: Box::new(SqlExpr::Literal(va)),
                target: target.clone(),
            };
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            values.eval(&va, *negated)
        }
        SqlExpr::Func { name, args } => {
            let mut ign = None;
            let mut lit_args = Vec::with_capacity(args.len());
            for a in args {
                let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
                lit_args.push(SqlExpr::Literal(va));
            }
            let shallow = SqlExpr::Func {
                name: name.clone(),
                args: lit_args,
            };
            super::super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) | SqlExpr::Agg { .. } => {
            super::super::expr_eval::eval_sql_expr(expr, &resolve_outer, &no_agg)
        }
    }
}

pub(super) fn try_exec_correlated<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
    outer_from: &TableRef,
    outer_joins: &[JoinClause],
) -> Result<Option<ResultSet>> {
    let (outer_schema, outer_shadow) = collect_scope_schema(vreader, outer_from, outer_joins)?;
    let filter_corr = select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_correlated(vreader, f, &outer_schema));
    let items_corr = select.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_has_correlated(vreader, expr, &outer_schema),
        _ => false,
    });
    let group_corr = select
        .group_by
        .iter()
        .any(|g| expr_has_correlated(vreader, g, &outer_schema));
    let having_corr = select
        .having
        .as_ref()
        .is_some_and(|h| expr_has_correlated(vreader, h, &outer_schema));
    let order_corr = select.order_by.iter().any(|o| match &o.target {
        OrderTarget::Expr(e) => expr_has_correlated(vreader, e, &outer_schema),
        _ => false,
    });
    if !filter_corr && !items_corr && !group_corr && !having_corr && !order_corr {
        return Ok(None);
    }

    // Reject correlated subqueries containing outer-level aggregates (whose argument references
    // outer columns and zero inner columns) up front before scanning outer rows.
    if let Some(ref f) = select.filter {
        validate_outer_expr_correlated_aggs(vreader, f, &outer_schema)?;
    }
    for it in &select.items {
        if let SelectItem::Expr { expr, .. } = it {
            validate_outer_expr_correlated_aggs(vreader, expr, &outer_schema)?;
        }
    }
    for g in &select.group_by {
        validate_outer_expr_correlated_aggs(vreader, g, &outer_schema)?;
    }
    if let Some(ref h) = select.having {
        validate_outer_expr_correlated_aggs(vreader, h, &outer_schema)?;
    }
    for o in &select.order_by {
        if let OrderTarget::Expr(e) = &o.target {
            validate_outer_expr_correlated_aggs(vreader, e, &outer_schema)?;
        }
    }

    // 0. Try pure algebraic SlotId IR decorrelation (O(outer + inner) hash semi/anti/in/agg)
    //    before falling back to per-row correlated evaluation.
    if let Some(rs) =
        super::decorrelate::try_exec_decorrelated(vreader, select, outer_from, outer_joins)?
    {
        return Ok(Some(rs));
    }

    // 1. Split WHERE into pushable uncorrelated AND conjuncts (run in base scan) and correlated
    //    conjuncts (evaluated lazily per outer row BEFORE SELECT/GROUP BY/HAVING/ORDER BY).
    let (base_filter, corr_filter) = if let Some(ref f) = select.filter {
        let mut parts = Vec::new();
        split_and_conjuncts(f, &mut parts);
        let mut uncorr = Vec::new();
        let mut corr = Vec::new();
        for p in parts {
            if expr_has_correlated(vreader, p, &outer_schema) {
                corr.push(p.clone());
            } else {
                uncorr.push(materialize_expr(vreader, p)?);
            }
        }
        (combine_and_exprs(uncorr), combine_and_exprs(corr))
    } else {
        (None, None)
    };
    let base_select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: if outer_joins.iter().any(|j| j.natural) {
            outer_schema
                .iter()
                .map(|(q, cname, _)| SelectItem::Column {
                    col: ColRef {
                        table: Some(q.clone()),
                        column: cname.clone(),
                    },
                    alias: None,
                })
                .collect()
        } else {
            vec![SelectItem::Wildcard]
        },
        from: Some(outer_from.clone()),
        joins: outer_joins.to_vec(),
        filter: base_filter,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let raw_base_rows = super::super::exec_select_core(vreader, &base_select)?.to_rows();

    // 1b. Apply correlated WHERE filter FIRST so filtered-out rows never execute SELECT/ORDER BY
    //     correlated subqueries (preventing false CardinalityViolation / DivisionByZero errors).
    let base_rows = if let Some(ref cf) = corr_filter {
        let mut kept = Vec::with_capacity(raw_base_rows.len());
        for row in raw_base_rows {
            crate::budget::check_cancel()?;
            let mut ign = None;
            let cond = eval_corr_expr_lazy(vreader, cf, &outer_schema, &row, &mut ign)?;
            if super::super::expr_eval::expect_bool_condition(cond, "WHERE")? {
                kept.push(row);
            }
        }
        kept
    } else {
        raw_base_rows
    };

    // 2. Extract correlated subqueries from surviving clauses and rewrite outer expressions to
    //    synthetic columns `__col_i` (outer columns) and `__corr_k` (correlated subquery outputs).
    let mut corr_nodes: Vec<CorrelatedNode> = Vec::new();
    let resolve_outer_col = |c: &ColRef| -> Result<String> {
        let idx = if let Some(t) = &c.table {
            outer_schema
                .iter()
                .position(|(q, n, _)| q == t && *n == c.column)
        } else {
            let m: Vec<usize> = outer_schema
                .iter()
                .enumerate()
                .filter(|(i, (_, n, _))| !outer_shadow[*i] && *n == c.column)
                .map(|(i, _)| i)
                .collect();
            if m.len() == 1 { Some(m[0]) } else { None }
        };
        let Some(idx) = idx else {
            return Err(Error::UnknownColumnName {
                name: match &c.table {
                    Some(t) => format!("{t}.{}", c.column),
                    None => c.column.clone(),
                },
            });
        };
        Ok(format!("__col_{idx}"))
    };

    fn lookup_schema_col_dt(
        c: &ColRef,
        schema: &[(String, String, rizzdb_core::DataType)],
    ) -> Option<rizzdb_core::DataType> {
        let mut hit = None;
        for (q, name, dt) in schema {
            if name == &c.column && c.table.as_deref().is_none_or(|t| t == q) {
                if hit.is_some() {
                    return None;
                }
                hit = Some(*dt);
            }
        }
        hit
    }

    fn infer_select_scalar_dt<R: Reader>(
        vreader: &VirtualReader<'_, R>,
        sub: &SelectStmt,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
        depth: usize,
    ) -> Option<rizzdb_core::DataType> {
        if depth >= 8 {
            return None;
        }
        let mut inner_schema: Vec<(String, String, rizzdb_core::DataType)> = Vec::new();
        let mut add_table = |tr: &TableRef| {
            if tr.subquery.is_none()
                && tr.table_func.is_none()
                && let Ok(tid) = vreader.table_id(&tr.name)
                && let Ok(def) = vreader.table_def(tid)
            {
                let qual = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
                for (_, col) in def.live_columns() {
                    inner_schema.push((qual.clone(), col.name.clone(), col.data_type));
                }
            }
        };
        if let Some(f) = &sub.from {
            add_table(f);
        }
        for j in &sub.joins {
            add_table(&j.table);
        }
        let col_dt = |c: &ColRef| {
            lookup_schema_col_dt(c, &inner_schema).or_else(|| lookup_schema_col_dt(c, outer_schema))
        };
        let subq_dt =
            |nested: &SelectStmt| infer_select_scalar_dt(vreader, nested, &inner_schema, depth + 1);
        match sub.items.as_slice() {
            [SelectItem::Column { col, .. }] => col_dt(col),
            [SelectItem::Agg { func, col, .. }] => super::super::expr_eval::infer_expr_static_dt(
                &SqlExpr::Agg {
                    func: *func,
                    arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                },
                &col_dt,
                &subq_dt,
            ),
            [SelectItem::Expr { expr, .. }] => {
                super::super::expr_eval::infer_expr_static_dt(expr, &col_dt, &subq_dt)
            }
            [SelectItem::Wildcard] if inner_schema.len() == 1 => Some(inner_schema[0].2),
            _ => None,
        }
    }

    fn infer_corr_default_dt<R: Reader>(
        vreader: &VirtualReader<'_, R>,
        expr: &SqlExpr,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
    ) -> rizzdb_core::DataType {
        let col_dt = |c: &ColRef| lookup_schema_col_dt(c, outer_schema);
        let subq_dt = |sub: &SelectStmt| infer_select_scalar_dt(vreader, sub, outer_schema, 0);
        super::super::expr_eval::infer_expr_static_dt(expr, &col_dt, &subq_dt)
            .unwrap_or(rizzdb_core::DataType::Text)
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_corr<R: Reader>(
        vreader: &mut VirtualReader<'_, R>,
        expr: &SqlExpr,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
        resolve_col: &dyn Fn(&ColRef) -> Result<String>,
        corr_nodes: &mut Vec<CorrelatedNode>,
    ) -> Result<SqlExpr> {
        Ok(match expr {
            SqlExpr::Column(c) => SqlExpr::Column(ColRef {
                table: None,
                column: resolve_col(c)?,
            }),
            SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
            SqlExpr::ScalarSubquery(sub) => {
                if select_refs_outer(vreader, sub, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::ArraySubquery(sub) => {
                if select_refs_outer(vreader, sub, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Text,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::Exists { subquery, .. } => {
                if select_refs_outer(vreader, subquery, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Bool,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::InSubquery {
                expr: lhs,
                subquery,
                negated,
            } => {
                if select_refs_outer(vreader, subquery, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Bool,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    // Uncorrelated RHS subquery: materialize RHS once, but rewrite outer columns
                    // in LHS to `__col_i`!
                    let mat = materialize_expr(
                        vreader,
                        &SqlExpr::InSubquery {
                            expr: Box::new(SqlExpr::Literal(Value::Null)),
                            subquery: subquery.clone(),
                            negated: *negated,
                        },
                    )?;
                    let SqlExpr::InSet {
                        values, negated, ..
                    } = mat
                    else {
                        unreachable!("materialize_expr(InSubquery) returns InSet");
                    };
                    let new_lhs =
                        extract_corr(vreader, lhs, outer_schema, resolve_col, corr_nodes)?;
                    SqlExpr::InSet {
                        expr: Box::new(new_lhs),
                        values,
                        negated,
                    }
                }
            }
            SqlExpr::Case { .. }
                if !expr_has_agg(expr) && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                // Evaluate CASE lazily per row so untaken branches never run correlated subqueries.
                let k = corr_nodes.len();
                let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::And(..) | SqlExpr::Or(..)
                if !expr_has_agg(expr) && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                let k = corr_nodes.len();
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt: rizzdb_core::DataType::Bool,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::Func { name, .. }
                if name == "COALESCE"
                    && !expr_has_agg(expr)
                    && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                let k = corr_nodes.len();
                let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::Agg { func, arg } => SqlExpr::Agg {
                func: *func,
                arg: arg
                    .as_deref()
                    .map(|a| {
                        extract_corr(vreader, a, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
            },
            SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
                *op,
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::And(a, b) => SqlExpr::And(
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Or(a, b) => SqlExpr::Or(
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Not(a) => SqlExpr::Not(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => SqlExpr::Like {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                pattern: Box::new(extract_corr(
                    vreader,
                    pattern,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                negated: *negated,
            },
            SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
                *op,
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => SqlExpr::Case {
                operand: operand
                    .as_deref()
                    .map(|e| {
                        extract_corr(vreader, e, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
                branches: branches
                    .iter()
                    .map(|(w, t)| {
                        Ok((
                            extract_corr(vreader, w, outer_schema, resolve_col, corr_nodes)?,
                            extract_corr(vreader, t, outer_schema, resolve_col, corr_nodes)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
                else_expr: else_expr
                    .as_deref()
                    .map(|e| {
                        extract_corr(vreader, e, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
            },
            SqlExpr::Func { name, args } => SqlExpr::Func {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| extract_corr(vreader, a, outer_schema, resolve_col, corr_nodes))
                    .collect::<Result<Vec<_>>>()?,
            },
            SqlExpr::Cast { expr, target } => SqlExpr::Cast {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                target: target.clone(),
            },
            SqlExpr::InSet {
                expr,
                values,
                negated,
            } => SqlExpr::InSet {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                values: std::sync::Arc::clone(values),
                negated: *negated,
            },
        })
    }

    let mut new_items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                let visible_count = outer_shadow.iter().filter(|&&sh| !sh).count();
                if new_items.len().saturating_add(visible_count) > rizzdb_sql::MAX_COLUMNS {
                    return Err(invalid(format!(
                        "SELECT projection exceeds maximum column limit ({})",
                        rizzdb_sql::MAX_COLUMNS
                    )));
                }
                for (i, (_, cname, _)) in outer_schema.iter().enumerate() {
                    if outer_shadow[i] {
                        continue;
                    }
                    new_items.push(SelectItem::Column {
                        col: ColRef {
                            table: None,
                            column: format!("__col_{i}"),
                        },
                        alias: Some(cname.clone()),
                    });
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for (i, (q, cname, _)) in outer_schema.iter().enumerate() {
                    if q == qual {
                        found = true;
                        if new_items.len() >= rizzdb_sql::MAX_COLUMNS {
                            return Err(invalid(format!(
                                "SELECT projection exceeds maximum column limit ({})",
                                rizzdb_sql::MAX_COLUMNS
                            )));
                        }
                        new_items.push(SelectItem::Column {
                            col: ColRef {
                                table: None,
                                column: format!("__col_{i}"),
                            },
                            alias: Some(cname.clone()),
                        });
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                let synth = resolve_outer_col(col)?;
                new_items.push(SelectItem::Column {
                    col: ColRef {
                        table: None,
                        column: synth,
                    },
                    alias: alias.clone().or_else(|| Some(col.column.clone())),
                });
            }
            SelectItem::Agg { func, col, alias } => {
                let synth_col = col
                    .as_ref()
                    .map(|c| {
                        Ok::<_, Error>(ColRef {
                            table: None,
                            column: resolve_outer_col(c)?,
                        })
                    })
                    .transpose()?;
                new_items.push(SelectItem::Agg {
                    func: *func,
                    col: synth_col,
                    alias: alias.clone(),
                });
            }
            SelectItem::Expr { expr, alias } => {
                let rewritten = extract_corr(
                    vreader,
                    expr,
                    &outer_schema,
                    &resolve_outer_col,
                    &mut corr_nodes,
                )?;
                new_items.push(SelectItem::Expr {
                    expr: rewritten,
                    alias: alias.clone(),
                });
            }
        }
    }
    let mut new_group_by = select
        .group_by
        .iter()
        .map(|g| {
            extract_corr(
                vreader,
                g,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let new_having = select
        .having
        .as_ref()
        .map(|h| {
            extract_corr(
                vreader,
                h,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )
        })
        .transpose()?;
    let mut new_order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let target = match &o.target {
            OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
            OrderTarget::Col(c) => {
                // Unqualified ORDER BY names match an explicit SELECT alias before outer columns.
                let matches_explicit_alias = c.table.is_none()
                    && select.items.iter().any(|it| match it {
                        SelectItem::Column { alias: Some(a), .. }
                        | SelectItem::Agg { alias: Some(a), .. }
                        | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                        _ => false,
                    });
                if matches_explicit_alias {
                    OrderTarget::Col(c.clone())
                } else if let Ok(synth) = resolve_outer_col(c) {
                    OrderTarget::Col(ColRef {
                        table: None,
                        column: synth,
                    })
                } else {
                    OrderTarget::Col(c.clone())
                }
            }
            OrderTarget::Agg { func, col } => OrderTarget::Agg {
                func: *func,
                col: col
                    .as_ref()
                    .map(|c| {
                        Ok::<_, Error>(ColRef {
                            table: None,
                            column: resolve_outer_col(c)?,
                        })
                    })
                    .transpose()?,
            },
            OrderTarget::Expr(e) => OrderTarget::Expr(extract_corr(
                vreader,
                e,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )?),
        };
        new_order_by.push(OrderItem {
            target,
            order: o.order,
        });
    }
    if !new_group_by.is_empty() && !corr_nodes.is_empty() {
        let mut needed_corr_cols: Vec<String> = Vec::new();
        for item in &new_items {
            if let SelectItem::Expr { expr, .. } = item {
                collect_non_agg_corr_cols(expr, &mut needed_corr_cols);
            }
        }
        if let Some(h) = &new_having {
            collect_non_agg_corr_cols(h, &mut needed_corr_cols);
        }
        for o in &new_order_by {
            if let OrderTarget::Expr(e) = &o.target {
                collect_non_agg_corr_cols(e, &mut needed_corr_cols);
            }
        }
        for name in needed_corr_cols {
            if let Some(k) = name
                .strip_prefix("__corr_")
                .and_then(|s| s.parse::<usize>().ok())
                && let Some(node) = corr_nodes.get(k)
            {
                let mut outer_refs: Vec<usize> = Vec::new();
                collect_outer_refs_in_expr(
                    vreader,
                    &node.expr,
                    &outer_schema,
                    &[],
                    &[],
                    &mut outer_refs,
                );
                for oi in outer_refs {
                    let expected = SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__col_{oi}"),
                    });
                    if !new_group_by.contains(&expected) {
                        return Err(invalid(format!(
                            "column {:?} must appear in GROUP BY",
                            outer_schema[oi].1
                        )));
                    }
                }
            }
            let col_expr = SqlExpr::Column(ColRef {
                table: None,
                column: name,
            });
            if !new_group_by.contains(&col_expr) {
                new_group_by.push(col_expr);
            }
        }
    }

    // 3. Evaluate each correlated node once per surviving outer row.
    let metered = crate::budget::metered();
    let mut corr_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;
    let mut corr_types: Vec<Option<rizzdb_core::DataType>> = vec![None; corr_nodes.len()];
    let mut enriched_rows: Vec<Vec<Value>> = Vec::with_capacity(base_rows.len());
    for (row_idx, mut row) in base_rows.into_iter().enumerate() {
        crate::budget::check_cancel()?;
        let base_len = outer_schema.len();
        for (k, node) in corr_nodes.iter().enumerate() {
            let val = eval_corr_expr_lazy(
                vreader,
                &node.expr,
                &outer_schema,
                &row[..base_len],
                &mut corr_types[k],
            )?;
            row.push(val);
        }
        if metered {
            let rb: usize = row.iter().map(crate::budget::value_bytes).sum();
            pending_bytes = pending_bytes.saturating_add(rb);
            if pending_bytes >= 65_536 || (row_idx & 63) == 63 {
                corr_guard.reserve(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        enriched_rows.push(row);
    }
    if metered && pending_bytes > 0 {
        corr_guard.reserve(pending_bytes)?;
    }

    // 4. Reconcile column types across ALL enriched rows before building the virtual table so
    //    mixed-scale Decimals / cross-numeric values widen safely and incompatible types error.
    let mut meta: Vec<(String, rizzdb_core::DataType)> = outer_schema
        .iter()
        .enumerate()
        .map(|(i, (_, _, dt))| (format!("__col_{i}"), *dt))
        .collect();
    for (k, node) in corr_nodes.iter().enumerate() {
        let dt = corr_types[k].unwrap_or(node.default_dt);
        meta.push((format!("__corr_{k}"), dt));
    }
    super::super::expr_eval::reconcile_result_columns(&mut meta, &mut enriched_rows)?;
    let vname = format!("__corr_base_{}", vreader.next_id);
    vreader.register(&vname, None, ResultSet::from_rows(meta, enriched_rows))?;

    let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
    let final_select = SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items: new_items,
        from: Some(TableRef {
            name: vname,
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: None,
        group_by: new_group_by,
        having: new_having,
        order_by: new_order_by,
        limit,
        offset,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    Ok(Some(super::super::exec_select_core(
        vreader,
        &final_select,
    )?))
}

fn collect_outer_refs_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
    out: &mut Vec<usize>,
) {
    collect_outer_refs_in_expr_with_ctes(
        vreader,
        expr,
        outer_schema,
        inner_quals,
        inner_cols,
        &[],
        out,
    );
}

fn collect_outer_refs_in_expr_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
    out: &mut Vec<usize>,
) {
    match expr {
        SqlExpr::Column(c) => {
            if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    a,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                b,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                pattern,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    op,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
            }
            for (w, t) in branches {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    w,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    t,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
            }
            if let Some(el) = else_expr {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    el,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    a,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                    enclosing_ctes,
                    out,
                );
            }
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
            collect_outer_refs_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => {
            collect_outer_refs_in_select_with_ctes(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                enclosing_ctes,
                out,
            );
        }
    }
}

fn collect_outer_refs_in_select_with_ctes<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
    enclosing_ctes: &[(String, Vec<String>)],
    out: &mut Vec<usize>,
) {
    let mut local_ctes: Vec<(String, Vec<String>)> = enclosing_ctes.to_vec();
    for cte in &sub.ctes {
        collect_outer_refs_in_select_with_ctes(
            vreader,
            &cte.query,
            outer_schema,
            parent_quals,
            parent_cols,
            &local_ctes,
            out,
        );
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &local_ctes));
        local_ctes.push((cte.name.clone(), cols));
    }
    let (inner_quals, inner_cols) =
        extend_inner_scope_with_ctes(vreader, sub, parent_quals, parent_cols, &local_ctes);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    for it in &sub.items {
        match it {
            SelectItem::Column { col, .. } | SelectItem::Agg { col: Some(col), .. } => {
                if let Some(idx) = col_is_outer(col, outer_schema, &inner_quals, &inner_cols)
                    && !out.contains(&idx)
                {
                    out.push(idx);
                }
            }
            SelectItem::Expr { expr, .. } => {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    expr,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                    out,
                );
            }
            _ => {}
        }
    }
    let visit_tr = |tr: &TableRef, out: &mut Vec<usize>| {
        if let Some(derived) = &tr.subquery {
            collect_outer_refs_in_select_with_ctes(
                vreader,
                derived,
                outer_schema,
                parent_quals,
                parent_cols,
                &local_ctes,
                out,
            );
        }
        if let Some((_, args)) = &tr.table_func {
            for a in args {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    a,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    &local_ctes,
                    out,
                );
            }
        }
    };
    if let Some(from) = &sub.from {
        visit_tr(from, out);
    }
    for j in &sub.joins {
        visit_tr(&j.table, out);
        if let Some(on) = &j.on {
            let (on_q, on_c) =
                join_on_scope_with_ctes(vreader, j, &inner_quals, &inner_cols, &local_ctes);
            collect_outer_refs_in_expr_with_ctes(
                vreader,
                on,
                outer_schema,
                &on_q,
                &on_c,
                &local_ctes,
                out,
            );
        }
    }
    if let Some(f) = &sub.filter {
        collect_outer_refs_in_expr_with_ctes(
            vreader,
            f,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
            out,
        );
    }
    for g in &sub.group_by {
        collect_outer_refs_in_expr_with_ctes(
            vreader,
            g,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
            out,
        );
    }
    if let Some(h) = &sub.having {
        collect_outer_refs_in_expr_with_ctes(
            vreader,
            h,
            outer_schema,
            &inner_quals,
            &alias_cols,
            &local_ctes,
            out,
        );
    }
    for o in &sub.order_by {
        match &o.target {
            OrderTarget::Col(c) | OrderTarget::Agg { col: Some(c), .. } => {
                if let Some(idx) = col_is_outer(c, outer_schema, &inner_quals, &alias_cols)
                    && !out.contains(&idx)
                {
                    out.push(idx);
                }
            }
            OrderTarget::Expr(e) => {
                collect_outer_refs_in_expr_with_ctes(
                    vreader,
                    e,
                    outer_schema,
                    &inner_quals,
                    &alias_cols,
                    &local_ctes,
                    out,
                );
            }
            _ => {}
        }
    }
    if let Some(le) = &sub.limit_expr {
        collect_outer_refs_in_expr_with_ctes(
            vreader,
            le,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
            out,
        );
    }
    if let Some(oe) = &sub.offset_expr {
        collect_outer_refs_in_expr_with_ctes(
            vreader,
            oe,
            outer_schema,
            &inner_quals,
            &inner_cols,
            &local_ctes,
            out,
        );
    }
    for (_, branch) in &sub.unions {
        collect_outer_refs_in_select_with_ctes(
            vreader,
            branch,
            outer_schema,
            parent_quals,
            parent_cols,
            &local_ctes,
            out,
        );
    }
}

fn collect_non_agg_corr_cols(expr: &SqlExpr, out: &mut Vec<String>) {
    match expr {
        SqlExpr::Column(c) => {
            if c.table.is_none() && c.column.starts_with("__corr_") && !out.contains(&c.column) {
                out.push(c.column.clone());
            }
        }
        SqlExpr::Agg { .. }
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_non_agg_corr_cols(a, out);
            collect_non_agg_corr_cols(b, out);
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => collect_non_agg_corr_cols(a, out),
        SqlExpr::Like { expr, pattern, .. } => {
            collect_non_agg_corr_cols(expr, out);
            collect_non_agg_corr_cols(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_non_agg_corr_cols(op, out);
            }
            for (w, t) in branches {
                collect_non_agg_corr_cols(w, out);
                collect_non_agg_corr_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_non_agg_corr_cols(el, out);
            }
        }
        SqlExpr::Func { name, args } => {
            if !name.eq_ignore_ascii_case("STRING_AGG")
                && !name.eq_ignore_ascii_case("STRING_AGG_DISTINCT")
            {
                for a in args {
                    collect_non_agg_corr_cols(a, out);
                }
            }
        }
    }
}
