//! Phase 46 SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`), and `SELECT` without `FROM`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};

use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};

use super::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlArithOp, SqlExpr};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Returns `true` if `expr` uses Phase 46 computed constructs (`BinOp`, `Neg`, `Case`, `Func`,
/// or an aggregate over a non-column expression).
pub(crate) fn expr_needs_row_eval(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::BinOp(..) | SqlExpr::Neg(_) | SqlExpr::Case { .. } | SqlExpr::Func { .. } => true,
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| !matches!(a, SqlExpr::Column(_))),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_) => false,
        SqlExpr::Cmp(_, a, b) | SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            expr_needs_row_eval(a) || expr_needs_row_eval(b)
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) => expr_needs_row_eval(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_needs_row_eval(expr) || expr_needs_row_eval(pattern)
        }
    }
}

fn expr_contains_agg(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Agg { .. } => true,
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_contains_agg(a) || expr_contains_agg(b),
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => expr_contains_agg(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_contains_agg(expr) || expr_contains_agg(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_contains_agg(w) || expr_contains_agg(t))
                || else_expr.as_deref().is_some_and(expr_contains_agg)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_contains_agg),
    }
}

/// Returns `true` if `select` requires the Phase 46 expression evaluator instead of the plain
/// `LogicalPlan` fast path.
pub(crate) fn select_needs_expr_eval(select: &SelectStmt) -> bool {
    select.from.is_none()
        || select
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Expr { .. }))
        || select.filter.as_ref().is_some_and(expr_needs_row_eval)
        || select.having.as_ref().is_some_and(expr_needs_row_eval)
        || select
            .order_by
            .iter()
            .any(|o| matches!(o.target, OrderTarget::Expr(_)))
}

fn collect_aggs(expr: &SqlExpr, out: &mut Vec<(AggFunc, Option<SqlExpr>)>) -> Result<()> {
    match expr {
        SqlExpr::Agg { func, arg } => {
            if arg.as_deref().is_some_and(expr_contains_agg) {
                return Err(invalid("nested aggregate functions are not allowed"));
            }
            let key = (*func, arg.as_deref().cloned());
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_aggs(a, out)?;
            collect_aggs(b, out)?;
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => collect_aggs(a, out)?,
        SqlExpr::Like { expr, pattern, .. } => {
            collect_aggs(expr, out)?;
            collect_aggs(pattern, out)?;
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_aggs(op, out)?;
            }
            for (w, t) in branches {
                collect_aggs(w, out)?;
                collect_aggs(t, out)?;
            }
            if let Some(el) = else_expr {
                collect_aggs(el, out)?;
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_aggs(a, out)?;
            }
        }
    }
    Ok(())
}

/// Evaluates a `SqlArithOp` on two runtime values with checked `Int64` overflow / divide-by-zero
/// and SQL `NULL` propagation.
pub(crate) fn eval_arith(op: SqlArithOp, lhs: Value, rhs: Value) -> Result<Value> {
    if lhs == Value::Null || rhs == Value::Null {
        return Ok(Value::Null);
    }
    match (lhs, rhs) {
        (Value::Int64(a), Value::Int64(b)) => {
            let res = match op {
                SqlArithOp::Add => a.checked_add(b),
                SqlArithOp::Sub => a.checked_sub(b),
                SqlArithOp::Mul => a.checked_mul(b),
                SqlArithOp::Div => {
                    if b == 0 {
                        return Err(invalid("division by zero"));
                    }
                    a.checked_div(b)
                }
            }
            .ok_or_else(|| invalid("integer arithmetic overflow"))?;
            Ok(Value::Int64(res))
        }
        (Value::Float64(a), Value::Float64(b)) => {
            let (a, b) = (a.get(), b.get());
            let res = match op {
                SqlArithOp::Add => a + b,
                SqlArithOp::Sub => a - b,
                SqlArithOp::Mul => a * b,
                SqlArithOp::Div => {
                    if b == 0.0 {
                        return Err(invalid("division by zero"));
                    }
                    a / b
                }
            };
            Ok(Value::float(res))
        }
        (l, r) => Err(invalid(format!(
            "arithmetic {op:?} requires matching numeric operands, found {:?} and {:?}",
            value_data_type(&l),
            value_data_type(&r)
        ))),
    }
}

/// Evaluates a `SqlExpr` against a single row using caller-supplied column and aggregate resolvers.
pub(crate) fn eval_sql_expr(
    expr: &SqlExpr,
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
) -> Result<Value> {
    match expr {
        SqlExpr::Column(c) => resolve_col(c),
        SqlExpr::Agg { func, arg } => resolve_agg(*func, arg.as_deref()),
        SqlExpr::Literal(v) => Ok(v.clone()),
        SqlExpr::Param(idx) => Err(invalid(format!(
            "unbound parameter ${idx}; execute via PreparedSql with params"
        ))),
        SqlExpr::BinOp(op, a, b) => {
            let lv = eval_sql_expr(a, resolve_col, resolve_agg)?;
            let rv = eval_sql_expr(b, resolve_col, resolve_agg)?;
            eval_arith(*op, lv, rv)
        }
        SqlExpr::Neg(a) => match eval_sql_expr(a, resolve_col, resolve_agg)? {
            Value::Null => Ok(Value::Null),
            Value::Int64(x) => x
                .checked_neg()
                .map(Value::Int64)
                .ok_or_else(|| invalid("integer negation overflow")),
            Value::Float64(f) => Ok(Value::float(-f.get())),
            other => Err(invalid(format!(
                "unary '-' requires numeric operand, found {:?}",
                value_data_type(&other)
            ))),
        },
        SqlExpr::Cmp(op, a, b) => {
            let lv = eval_sql_expr(a, resolve_col, resolve_agg)?;
            let rv = eval_sql_expr(b, resolve_col, resolve_agg)?;
            if let (Some(lt), Some(rt)) = (value_data_type(&lv), value_data_type(&rv))
                && !DataType::comparable(lt, rt)
            {
                return Err(invalid(format!("comparison of {lt:?} with {rt:?}")));
            }
            Ok(match lv.sql_cmp(&rv) {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        SqlExpr::And(a, b) => {
            let lv = eval_sql_expr(a, resolve_col, resolve_agg)?;
            let rv = eval_sql_expr(b, resolve_col, resolve_agg)?;
            Ok(match (lv, rv) {
                (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        SqlExpr::Or(a, b) => {
            let lv = eval_sql_expr(a, resolve_col, resolve_agg)?;
            let rv = eval_sql_expr(b, resolve_col, resolve_agg)?;
            Ok(match (lv, rv) {
                (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        SqlExpr::Not(a) => match eval_sql_expr(a, resolve_col, resolve_agg)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        SqlExpr::IsNull(a) => {
            let v = eval_sql_expr(a, resolve_col, resolve_agg)?;
            Ok(Value::Bool(v == Value::Null))
        }
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let s = eval_sql_expr(expr, resolve_col, resolve_agg)?;
            let p = eval_sql_expr(pattern, resolve_col, resolve_agg)?;
            for (side, val) in [("LIKE subject", &s), ("LIKE pattern", &p)] {
                if let Some(dt) = value_data_type(val)
                    && dt != DataType::Text
                {
                    return Err(invalid(format!("{side} requires Text, found {dt:?}")));
                }
            }
            Ok(crate::ast::eval_like(&s, &p, *negated))
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_sql_expr(op_expr, resolve_col, resolve_agg)?;
                if ov != Value::Null {
                    for (when_expr, then_expr) in branches {
                        let wv = eval_sql_expr(when_expr, resolve_col, resolve_agg)?;
                        if ov.sql_cmp(&wv) == Some(Ordering::Equal) {
                            return eval_sql_expr(then_expr, resolve_col, resolve_agg);
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond = eval_sql_expr(when_expr, resolve_col, resolve_agg)?;
                    if cond == Value::Bool(true) {
                        return eval_sql_expr(then_expr, resolve_col, resolve_agg);
                    }
                }
            }
            match else_expr {
                Some(el) => eval_sql_expr(el, resolve_col, resolve_agg),
                None => Ok(Value::Null),
            }
        }
        SqlExpr::Func { name, args } => eval_scalar_func(name, args, resolve_col, resolve_agg),
        SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) => {
            Err(invalid("unmaterialized subquery in expression evaluation"))
        }
    }
}

fn eval_scalar_func(
    name: &str,
    args: &[SqlExpr],
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
) -> Result<Value> {
    match name {
        "COALESCE" => {
            if args.is_empty() {
                return Err(invalid("COALESCE requires at least 1 argument"));
            }
            for a in args {
                let v = eval_sql_expr(a, resolve_col, resolve_agg)?;
                if v != Value::Null {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        "NULLIF" => {
            if args.len() != 2 {
                return Err(invalid("NULLIF requires exactly 2 arguments"));
            }
            let a = eval_sql_expr(&args[0], resolve_col, resolve_agg)?;
            let b = eval_sql_expr(&args[1], resolve_col, resolve_agg)?;
            if a != Value::Null && b != Value::Null && a.sql_cmp(&b) == Some(Ordering::Equal) {
                Ok(Value::Null)
            } else {
                Ok(a)
            }
        }
        "ABS" => {
            if args.len() != 1 {
                return Err(invalid("ABS requires exactly 1 argument"));
            }
            match eval_sql_expr(&args[0], resolve_col, resolve_agg)? {
                Value::Null => Ok(Value::Null),
                Value::Int64(x) => x
                    .checked_abs()
                    .map(Value::Int64)
                    .ok_or_else(|| invalid("ABS integer overflow")),
                Value::Float64(f) => Ok(Value::float(f.get().abs())),
                other => Err(invalid(format!(
                    "ABS requires numeric argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "LOWER" | "UPPER" | "TRIM" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires exactly 1 argument")));
            }
            match eval_sql_expr(&args[0], resolve_col, resolve_agg)? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let out = match name {
                        "LOWER" => s.to_lowercase(),
                        "UPPER" => s.to_uppercase(),
                        _ => s.trim().to_owned(),
                    };
                    Ok(Value::text(&out))
                }
                other => Err(invalid(format!(
                    "{name} requires Text argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "LENGTH" => {
            if args.len() != 1 {
                return Err(invalid("LENGTH requires exactly 1 argument"));
            }
            match eval_sql_expr(&args[0], resolve_col, resolve_agg)? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Int64(s.chars().count() as i64)),
                other => Err(invalid(format!(
                    "LENGTH requires Text argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "SUBSTR" | "SUBSTRING" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(invalid(format!("{name} requires 2 or 3 arguments")));
            }
            let s = eval_sql_expr(&args[0], resolve_col, resolve_agg)?;
            let start = eval_sql_expr(&args[1], resolve_col, resolve_agg)?;
            let len = if args.len() == 3 {
                Some(eval_sql_expr(&args[2], resolve_col, resolve_agg)?)
            } else {
                None
            };
            if s == Value::Null || start == Value::Null || len == Some(Value::Null) {
                return Ok(Value::Null);
            }
            let Value::Text(text) = s else {
                return Err(invalid(format!("{name} first argument must be Text")));
            };
            let Value::Int64(start_i) = start else {
                return Err(invalid(format!("{name} start argument must be Int64")));
            };
            let chars: Vec<char> = text.chars().collect();
            // 1-based SQL indexing (start <= 1 starts at index 0).
            let begin = if start_i <= 1 {
                0usize
            } else {
                usize::try_from(start_i - 1).unwrap_or(chars.len())
            };
            if begin >= chars.len() {
                return Ok(Value::text(""));
            }
            let slice = match len {
                None => &chars[begin..],
                Some(Value::Int64(n)) if n <= 0 => &[],
                Some(Value::Int64(n)) => {
                    let take = usize::try_from(n).unwrap_or(chars.len());
                    let end = begin.saturating_add(take).min(chars.len());
                    &chars[begin..end]
                }
                Some(_) => {
                    return Err(invalid(format!("{name} length argument must be Int64")));
                }
            };
            let out: String = slice.iter().collect();
            Ok(Value::text(&out))
        }
        _ => Err(invalid(format!("unknown scalar function {name:?}"))),
    }
}

/// Executes a `SELECT` statement that uses Phase 46 features (`SELECT` without `FROM`,
/// `SelectItem::Expr`, or computed `WHERE`/`HAVING` expressions).
pub(crate) fn exec_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    if select.from.is_none() {
        return exec_select_no_from(select);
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

    if is_agg {
        exec_agg_with_exprs(reader, select, exec_plain)
    } else {
        exec_scan_with_exprs(reader, select, exec_plain)
    }
}

fn exec_select_no_from(select: &SelectStmt) -> Result<ResultSet> {
    if !select.joins.is_empty() || !select.group_by.is_empty() || select.having.is_some() {
        return Err(invalid("JOIN, GROUP BY, and HAVING require a FROM clause"));
    }
    let no_col = |c: &ColRef| -> Result<Value> {
        Err(invalid(format!(
            "column {:?} requires a FROM clause",
            c.column
        )))
    };
    let no_agg = |f: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid(format!("aggregate {f:?} requires a FROM clause")))
    };
    if let Some(f) = &select.filter
        && eval_sql_expr(f, &no_col, &no_agg)? != Value::Bool(true)
    {
        let meta = select
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| (select_item_name(it, i), DataType::Int64))
            .collect();
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let mut row = Vec::with_capacity(select.items.len());
    let mut meta = Vec::with_capacity(select.items.len());
    for (i, item) in select.items.iter().enumerate() {
        let val = match item {
            SelectItem::Wildcard => return Err(invalid("SELECT * requires a FROM clause")),
            SelectItem::Column { col, .. } => no_col(col)?,
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                no_agg(*func, arg.as_ref())?
            }
            SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &no_col, &no_agg)?,
        };
        let dt = value_data_type(&val).unwrap_or(DataType::Int64);
        meta.push((select_item_name(item, i), dt));
        row.push(val);
    }
    let eval_order_keys = select
        .order_by
        .iter()
        .any(|o| matches!(o.target, OrderTarget::Expr(_) | OrderTarget::Agg { .. }));
    let sort_keys = if eval_order_keys {
        Some(vec![eval_row_order_keys(
            &select.order_by,
            &row,
            &meta,
            &no_col,
            &no_agg,
        )?])
    } else {
        None
    };
    let mut rows = vec![row];
    apply_post_ops_with_keys(
        &mut rows,
        sort_keys,
        &meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    Ok(rows_to_result_set(meta, rows))
}

fn exec_scan_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let (pushable_filter, post_filter) = split_pushable_filter(select.filter.as_ref());

    let mut extra_cols = Vec::new();
    collect_order_by_cols(select, &mut extra_cols);
    let (base_items, col_qualifiers, kept, schema) =
        build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, true)?;

    let pushed_order = try_push_order_limit(select, post_filter.as_ref(), kept.as_deref(), &schema);
    let pushed_order_limit = pushed_order.is_some();

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: pushable_filter,
        group_by: Vec::new(),
        having: None,
        order_by: pushed_order.unwrap_or_default(),
        limit: if pushed_order_limit {
            select.limit
        } else {
            None
        },
        offset: if pushed_order_limit {
            select.offset
        } else {
            None
        },
    };
    let base_rs = exec_plain(&base_stmt)?;
    let base_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let base_rows = base_rs.to_rows();

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let eval_order_keys = !pushed_order_limit
        && select
            .order_by
            .iter()
            .any(|o| matches!(o.target, OrderTarget::Expr(_) | OrderTarget::Agg { .. }));
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut out_meta: Option<Vec<(String, DataType)>> = None;
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    for row in &base_rows {
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &base_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && eval_sql_expr(pf, &resolve_col, &no_agg)? != Value::Bool(true)
        {
            continue;
        }
        let mut out_row = Vec::new();
        let mut meta_builder = if out_meta.is_none() {
            Some(Vec::new())
        } else {
            None
        };
        for (i, item) in select.items.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    for (ci, val) in row.iter().enumerate() {
                        out_row.push(val.clone());
                        if let Some(mb) = meta_builder.as_mut() {
                            mb.push(base_cols[ci].clone());
                        }
                    }
                }
                SelectItem::Column { col, alias } => {
                    let idx = resolve_col_in_meta(col, &base_cols, &col_qualifiers)?;
                    out_row.push(row[idx].clone());
                    if let Some(mb) = meta_builder.as_mut() {
                        let name = alias.clone().unwrap_or_else(|| base_cols[idx].0.clone());
                        mb.push((name, base_cols[idx].1));
                    }
                }
                SelectItem::Agg { .. } => {
                    return Err(invalid("unexpected aggregate in non-aggregate query"));
                }
                SelectItem::Expr { expr, alias } => {
                    let val = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    if let Some(mb) = meta_builder.as_mut() {
                        let name = alias.clone().unwrap_or_else(|| format!("expr_{i}"));
                        mb.push((name, value_data_type(&val).unwrap_or(DataType::Int64)));
                    }
                    out_row.push(val);
                }
            }
        }
        if let Some(mb) = meta_builder {
            out_meta = Some(mb);
        }
        if eval_order_keys {
            let cur_meta = out_meta.as_deref().unwrap_or(&[]);
            sort_keys.push(eval_row_order_keys(
                &select.order_by,
                &out_row,
                cur_meta,
                &resolve_col,
                &no_agg,
            )?);
        }
        if metered {
            pending_bytes += std::mem::size_of::<Vec<Value>>()
                + out_row
                    .iter()
                    .map(crate::budget::value_bytes)
                    .sum::<usize>();
            if pending_bytes >= 64 * 1024 {
                crate::budget::charge_checked(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        out_rows.push(out_row);
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    let meta = match out_meta {
        Some(mut m) => {
            // Refine any column whose first row was NULL using later non-NULL rows.
            for (ci, (_, dt)) in m.iter_mut().enumerate() {
                if let Some(found) = out_rows.iter().find_map(|r| value_data_type(&r[ci])) {
                    *dt = found;
                }
            }
            m
        }
        None => infer_empty_meta(&select.items, &base_cols, &col_qualifiers)?,
    };

    if !pushed_order_limit {
        apply_post_ops_with_keys(
            &mut out_rows,
            eval_order_keys.then_some(sort_keys),
            &meta,
            &select.order_by,
            select.distinct,
            select.offset.unwrap_or(0),
            select.limit,
        )?;
    }
    Ok(rows_to_result_set(meta, out_rows))
}

enum ExprAggState {
    Count(i64),
    CountDistinct(HashSet<Value>),
    Sum {
        distinct: Option<HashSet<Value>>,
        int_sum: i64,
        float_sum: f64,
        is_float: Option<bool>,
    },
    Avg {
        distinct: Option<HashSet<Value>>,
        int_sum: i128,
        float_sum: f64,
        is_float: Option<bool>,
        count: u64,
    },
    Extreme {
        is_min: bool,
        best: Option<Value>,
    },
}

impl ExprAggState {
    fn new(func: AggFunc) -> Self {
        match func {
            AggFunc::Count => Self::Count(0),
            AggFunc::CountDistinct => Self::CountDistinct(HashSet::new()),
            AggFunc::Sum => Self::Sum {
                distinct: None,
                int_sum: 0,
                float_sum: 0.0,
                is_float: None,
            },
            AggFunc::SumDistinct => Self::Sum {
                distinct: Some(HashSet::new()),
                int_sum: 0,
                float_sum: 0.0,
                is_float: None,
            },
            AggFunc::Avg => Self::Avg {
                distinct: None,
                int_sum: 0,
                float_sum: 0.0,
                is_float: None,
                count: 0,
            },
            AggFunc::AvgDistinct => Self::Avg {
                distinct: Some(HashSet::new()),
                int_sum: 0,
                float_sum: 0.0,
                is_float: None,
                count: 0,
            },
            AggFunc::Min => Self::Extreme {
                is_min: true,
                best: None,
            },
            AggFunc::Max => Self::Extreme {
                is_min: false,
                best: None,
            },
        }
    }

    fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    fn push(&mut self, val: Value) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                set.insert(val);
            }
            Self::Sum {
                distinct,
                int_sum,
                float_sum,
                is_float,
            } => {
                if let Some(set) = distinct
                    && !set.insert(val.clone())
                {
                    return Ok(());
                }
                match val {
                    Value::Int64(x) => {
                        if *is_float == Some(true) {
                            return Err(invalid("SUM expression produced mixed Int64 and Float64"));
                        }
                        *is_float = Some(false);
                        *int_sum = int_sum
                            .checked_add(x)
                            .ok_or_else(|| invalid("SUM integer overflow"))?;
                    }
                    Value::Float64(f) => {
                        if *is_float == Some(false) {
                            return Err(invalid("SUM expression produced mixed Int64 and Float64"));
                        }
                        *is_float = Some(true);
                        *float_sum += f.get();
                    }
                    other => {
                        return Err(invalid(format!(
                            "SUM requires numeric expression, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                }
            }
            Self::Avg {
                distinct,
                int_sum,
                float_sum,
                is_float,
                count,
            } => {
                if let Some(set) = distinct
                    && !set.insert(val.clone())
                {
                    return Ok(());
                }
                match val {
                    Value::Int64(x) => {
                        if *is_float == Some(true) {
                            return Err(invalid("AVG expression produced mixed Int64 and Float64"));
                        }
                        *is_float = Some(false);
                        *int_sum += i128::from(x);
                        *count += 1;
                    }
                    Value::Float64(f) => {
                        if *is_float == Some(false) {
                            return Err(invalid("AVG expression produced mixed Int64 and Float64"));
                        }
                        *is_float = Some(true);
                        *float_sum += f.get();
                        *count += 1;
                    }
                    other => {
                        return Err(invalid(format!(
                            "AVG requires numeric expression, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                }
            }
            Self::Extreme { is_min, best } => match best {
                None => *best = Some(val),
                Some(cur) => {
                    let ord = val.sql_cmp(cur).ok_or_else(|| {
                        invalid("MIN/MAX expression produced non-comparable values")
                    })?;
                    let replace = if *is_min {
                        ord == Ordering::Less
                    } else {
                        ord == Ordering::Greater
                    };
                    if replace {
                        *cur = val;
                    }
                }
            },
        }
        Ok(())
    }

    fn finish(self) -> Value {
        match self {
            Self::Count(n) => Value::Int64(n),
            Self::CountDistinct(set) => Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)),
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
                ..
            } => match is_float {
                None => Value::Null,
                Some(false) => Value::Int64(int_sum),
                Some(true) => Value::float(float_sum),
            },
            Self::Avg {
                int_sum,
                float_sum,
                is_float,
                count,
                ..
            } => {
                if count == 0 {
                    Value::Null
                } else {
                    let total = match is_float {
                        Some(true) => float_sum,
                        _ => int_sum as f64,
                    };
                    Value::float(total / count as f64)
                }
            }
            Self::Extreme { best, .. } => best.unwrap_or(Value::Null),
        }
    }
}

fn default_agg_type(func: AggFunc) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => DataType::Float64,
        _ => DataType::Int64,
    }
}

fn exec_agg_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    // Collect every aggregate call referenced in SELECT items and HAVING.
    let mut aggs: Vec<(AggFunc, Option<SqlExpr>)> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let k = (*func, col.clone().map(SqlExpr::Column));
                if !aggs.contains(&k) {
                    aggs.push(k);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs)?,
            SelectItem::Wildcard => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { .. } => {}
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Agg { func, col } => {
                let expr = SqlExpr::Agg {
                    func: *func,
                    arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                };
                collect_aggs(&expr, &mut aggs)?;
            }
            OrderTarget::Expr(e) => {
                collect_aggs(e, &mut aggs)?;
            }
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => {}
        }
    }

    let all_plain_aggs = aggs
        .iter()
        .all(|(_, arg)| arg.is_none() || matches!(arg.as_ref(), Some(SqlExpr::Column(_))));
    if !all_plain_aggs || select.filter.as_ref().is_some_and(expr_needs_row_eval) {
        return exec_agg_from_rows(reader, select, &aggs, exec_plain);
    }

    let mut base_items: Vec<SelectItem> = Vec::new();
    for g in &select.group_by {
        base_items.push(SelectItem::Column {
            col: g.clone(),
            alias: None,
        });
    }
    for (func, arg) in &aggs {
        let col = match arg {
            None => None,
            Some(SqlExpr::Column(c)) => Some(c.clone()),
            Some(_) => unreachable!("checked all_plain_aggs"),
        };
        base_items.push(SelectItem::Agg {
            func: *func,
            col,
            alias: None,
        });
    }
    if base_items.is_empty() {
        base_items.push(SelectItem::Agg {
            func: AggFunc::Count,
            col: None,
            alias: None,
        });
    }

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by: select.group_by.clone(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
    };
    let base_rs = exec_plain(&base_stmt)?;
    let base_cols = base_rs.columns().to_vec();
    let base_rows = base_rs.to_rows();
    let gb_len = select.group_by.len();

    finish_agg_rows(select, &aggs, &base_cols, &base_rows, gb_len)
}

fn exec_agg_from_rows(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[(AggFunc, Option<SqlExpr>)],
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let (pushable_filter, post_filter) = split_pushable_filter(select.filter.as_ref());

    let mut extra_cols: Vec<ColRef> = select.group_by.clone();
    for (_, arg) in aggs {
        if let Some(expr) = arg {
            collect_expr_cols(expr, &mut extra_cols);
        }
    }
    let (base_items, col_qualifiers, _, _) =
        build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, false)?;

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: pushable_filter,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
    };
    let base_rs = exec_plain(&base_stmt)?;
    let scan_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let scan_rows = base_rs.to_rows();

    let gb_indices: Vec<usize> = select
        .group_by
        .iter()
        .map(|g| resolve_col_in_meta(g, &scan_cols, &col_qualifiers))
        .collect::<Result<_>>()?;

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    let mut group_map: HashMap<Vec<Value>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();

    for row in &scan_rows {
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &scan_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && eval_sql_expr(pf, &resolve_col, &no_agg)? != Value::Bool(true)
        {
            continue;
        }
        let key: Vec<Value> = gb_indices.iter().map(|&idx| row[idx].clone()).collect();
        let gid = match group_map.get(&key) {
            Some(&id) => id,
            None => {
                let id = groups.len();
                let states = aggs.iter().map(|(f, _)| ExprAggState::new(*f)).collect();
                group_map.insert(key.clone(), id);
                groups.push((key, states));
                id
            }
        };
        let states = &mut groups[gid].1;
        for (state, (_, arg)) in states.iter_mut().zip(aggs.iter()) {
            match arg {
                None => state.push_star(),
                Some(expr) => {
                    let v = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    state.push(v)?;
                }
            }
        }
    }

    if groups.is_empty() && select.group_by.is_empty() {
        let states = aggs.iter().map(|(f, _)| ExprAggState::new(*f)).collect();
        groups.push((Vec::new(), states));
    }

    let gb_len = select.group_by.len();
    let mut agg_cols: Vec<(String, DataType)> = Vec::with_capacity(gb_len + aggs.len());
    for &idx in &gb_indices {
        agg_cols.push(scan_cols[idx].clone());
    }
    for (i, (func, _)) in aggs.iter().enumerate() {
        agg_cols.push((format!("agg_{i}"), default_agg_type(*func)));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish());
        }
        agg_rows.push(key);
    }

    // Refine aggregate column metadata from observed non-null values.
    for (ci, (_, dt)) in agg_cols.iter_mut().enumerate().skip(gb_len) {
        if let Some(found) = agg_rows.iter().find_map(|r| value_data_type(&r[ci])) {
            *dt = found;
        }
    }

    finish_agg_rows(select, aggs, &agg_cols, &agg_rows, gb_len)
}

fn finish_agg_rows(
    select: &SelectStmt,
    aggs: &[(AggFunc, Option<SqlExpr>)],
    base_cols: &[(String, DataType)],
    base_rows: &[Vec<Value>],
    gb_len: usize,
) -> Result<ResultSet> {
    let eval_order_keys = select
        .order_by
        .iter()
        .any(|o| matches!(o.target, OrderTarget::Expr(_) | OrderTarget::Agg { .. }));
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut out_meta: Option<Vec<(String, DataType)>> = None;

    for row in base_rows {
        let resolve_col = |c: &ColRef| -> Result<Value> {
            for (i, g) in select.group_by.iter().enumerate() {
                if col_ref_matches(c, g) {
                    return Ok(row[i].clone());
                }
            }
            Err(invalid(format!(
                "column {:?} must appear in GROUP BY",
                c.column
            )))
        };
        let resolve_agg = |func: AggFunc, arg: Option<&SqlExpr>| -> Result<Value> {
            let pos = aggs
                .iter()
                .position(|(f, a)| *f == func && a.as_ref() == arg)
                .ok_or_else(|| invalid(format!("aggregate {func:?} not found")))?;
            Ok(row[gb_len + pos].clone())
        };

        if let Some(h) = &select.having {
            let resolve_having_col = |c: &ColRef| -> Result<Value> {
                if let Ok(v) = resolve_col(c) {
                    return Ok(v);
                }
                if c.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| match it {
                            SelectItem::Column { alias: Some(a), .. }
                            | SelectItem::Agg { alias: Some(a), .. }
                            | SelectItem::Expr { alias: Some(a), .. } => {
                                a.eq_ignore_ascii_case(&c.column)
                            }
                            _ => false,
                        })
                        .collect();
                    if let [item] = matches.as_slice() {
                        return match item {
                            SelectItem::Column { col, .. } => resolve_col(col),
                            SelectItem::Agg { func, col, .. } => {
                                let arg = col.clone().map(SqlExpr::Column);
                                resolve_agg(*func, arg.as_ref())
                            }
                            SelectItem::Expr { expr, .. } => {
                                eval_sql_expr(expr, &resolve_col, &resolve_agg)
                            }
                            SelectItem::Wildcard => unreachable!(),
                        };
                    }
                }
                Err(invalid(format!(
                    "HAVING column {:?} must appear in GROUP BY or be an aggregate alias",
                    c.column
                )))
            };
            if eval_sql_expr(h, &resolve_having_col, &resolve_agg)? != Value::Bool(true) {
                continue;
            }
        }

        let mut out_row = Vec::with_capacity(select.items.len());
        let mut meta_builder = if out_meta.is_none() {
            Some(Vec::with_capacity(select.items.len()))
        } else {
            None
        };
        for (i, item) in select.items.iter().enumerate() {
            let val = match item {
                SelectItem::Wildcard => unreachable!(),
                SelectItem::Column { col, .. } => resolve_col(col)?,
                SelectItem::Agg { func, col, .. } => {
                    let arg = col.clone().map(SqlExpr::Column);
                    resolve_agg(*func, arg.as_ref())?
                }
                SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &resolve_col, &resolve_agg)?,
            };
            if let Some(mb) = meta_builder.as_mut() {
                let dt = value_data_type(&val).unwrap_or_else(|| match item {
                    SelectItem::Agg { func, .. } => default_agg_type(*func),
                    SelectItem::Expr {
                        expr: SqlExpr::Agg { func, .. },
                        ..
                    } => default_agg_type(*func),
                    _ => DataType::Int64,
                });
                mb.push((select_item_name(item, i), dt));
            }
            out_row.push(val);
        }
        if let Some(mb) = meta_builder {
            out_meta = Some(mb);
        }
        if eval_order_keys {
            let cur_meta = out_meta.as_deref().unwrap_or(&[]);
            sort_keys.push(eval_row_order_keys(
                &select.order_by,
                &out_row,
                cur_meta,
                &resolve_col,
                &resolve_agg,
            )?);
        }
        out_rows.push(out_row);
    }

    let meta = match out_meta {
        Some(mut m) => {
            for (ci, (_, dt)) in m.iter_mut().enumerate() {
                if let Some(found) = out_rows.iter().find_map(|r| value_data_type(&r[ci])) {
                    *dt = found;
                }
            }
            m
        }
        None => select
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let dt = match it {
                    SelectItem::Column { col, .. } => select
                        .group_by
                        .iter()
                        .position(|g| col_ref_matches(col, g))
                        .map_or(DataType::Int64, |p| base_cols[p].1),
                    SelectItem::Agg { func, col, .. } => {
                        let arg = col.clone().map(SqlExpr::Column);
                        aggs.iter()
                            .position(|(f, a)| f == func && a == &arg)
                            .map_or_else(|| default_agg_type(*func), |p| base_cols[gb_len + p].1)
                    }
                    SelectItem::Expr {
                        expr: SqlExpr::Agg { func, .. },
                        ..
                    } => default_agg_type(*func),
                    _ => DataType::Int64,
                };
                (select_item_name(it, i), dt)
            })
            .collect(),
    };

    apply_post_ops_with_keys(
        &mut out_rows,
        eval_order_keys.then_some(sort_keys),
        &meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    Ok(rows_to_result_set(meta, out_rows))
}

fn collect_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            collect_and_conjuncts(a, out);
            collect_and_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

fn combine_sql_and(mut exprs: Vec<SqlExpr>) -> Option<SqlExpr> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| SqlExpr::And(Box::new(acc), Box::new(e))))
}

/// Splits top-level `AND` conjuncts of `filter` into plain predicates (pushable into the base
/// planner/index scan) and row-expression predicates that stay in `post_filter`.
fn split_pushable_filter(filter: Option<&SqlExpr>) -> (Option<SqlExpr>, Option<SqlExpr>) {
    let Some(f) = filter else {
        return (None, None);
    };
    let mut parts = Vec::new();
    collect_and_conjuncts(f, &mut parts);
    let mut plain = Vec::new();
    let mut post = Vec::new();
    for part in parts {
        if expr_needs_row_eval(part) {
            post.push(part.clone());
        } else {
            plain.push(part.clone());
        }
    }
    (combine_sql_and(plain), combine_sql_and(post))
}

fn collect_expr_cols(expr: &SqlExpr, out: &mut Vec<ColRef>) {
    match expr {
        SqlExpr::Column(c) => out.push(c.clone()),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_expr_cols(a, out);
            collect_expr_cols(b, out);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => collect_expr_cols(a, out),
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
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_expr_cols(a, out);
            }
        }
    }
}

fn select_item_output_name(item: &SelectItem) -> Option<&str> {
    match item {
        SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
        SelectItem::Expr { alias, .. } | SelectItem::Agg { alias, .. } => alias.as_deref(),
        SelectItem::Wildcard => None,
    }
}

/// Collects base-table column references needed to evaluate `select.order_by` (excluding
/// unqualified names that resolve to an output alias in `select.items`).
fn collect_order_by_cols(select: &SelectStmt, out: &mut Vec<ColRef>) {
    for item in &select.order_by {
        match &item.target {
            OrderTarget::Expr(e) => collect_expr_cols(e, out),
            OrderTarget::Col(col) => {
                let matches_output = col.table.is_none()
                    && select.items.iter().any(|it| {
                        select_item_output_name(it)
                            .is_some_and(|name| name.eq_ignore_ascii_case(&col.column))
                    });
                if !matches_output {
                    out.push(col.clone());
                }
            }
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }
}

/// Returns `(qualifier, column_name, data_type)` for every live column exposed by `FROM` and
/// `INNER`/`LEFT` `JOIN`s in `SELECT *` order.
fn build_scan_schema(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Vec<(String, String, DataType)>> {
    let mut schema = Vec::new();
    let Some(from) = &select.from else {
        return Ok(schema);
    };
    let tid = reader.table_id(&from.name)?;
    let def = reader.table_def(tid)?;
    let q = from.alias.as_deref().unwrap_or(&from.name).to_owned();
    for (_, col) in def.live_columns() {
        schema.push((q.clone(), col.name.clone(), col.data_type));
    }
    for jc in &select.joins {
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            let rtid = reader.table_id(&jc.table.name)?;
            let rdef = reader.table_def(rtid)?;
            let rq = jc
                .table
                .alias
                .as_deref()
                .unwrap_or(&jc.table.name)
                .to_owned();
            for (_, col) in rdef.live_columns() {
                schema.push((rq.clone(), col.name.clone(), col.data_type));
            }
        }
    }
    Ok(schema)
}

fn resolve_col_in_schema(c: &ColRef, schema: &[(String, String, DataType)]) -> Option<usize> {
    let mut found = None;
    for (i, (qual, name, _)) in schema.iter().enumerate() {
        if name.eq_ignore_ascii_case(&c.column)
            && c.table
                .as_ref()
                .is_none_or(|t| qual.eq_ignore_ascii_case(t))
        {
            if found.is_some() {
                return None;
            }
            found = Some(i);
        }
    }
    found
}

/// Builds a column-pruned `base_stmt.items` projection (falling back to `SelectItem::Wildcard`
/// when the query selects `*` or any column reference cannot be unambiguously resolved) along
/// with its aligned qualifier vector, optional kept schema indices, and full scan schema.
#[allow(clippy::type_complexity)]
fn build_pruned_base(
    reader: &impl Reader,
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    extra_cols: &[ColRef],
    include_select_items: bool,
) -> Result<(
    Vec<SelectItem>,
    Vec<String>,
    Option<Vec<usize>>,
    Vec<(String, String, DataType)>,
)> {
    let schema = build_scan_schema(reader, select)?;
    let all_quals = || schema.iter().map(|(q, _, _)| q.clone()).collect();
    if schema.is_empty()
        || select
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Wildcard))
    {
        return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
    }

    let mut refs = Vec::new();
    if include_select_items {
        for item in &select.items {
            match item {
                SelectItem::Column { col, .. } => refs.push(col.clone()),
                SelectItem::Expr { expr, .. } => collect_expr_cols(expr, &mut refs),
                SelectItem::Agg { col: Some(c), .. } => refs.push(c.clone()),
                SelectItem::Agg { col: None, .. } | SelectItem::Wildcard => {}
            }
        }
    }
    if let Some(pf) = post_filter {
        collect_expr_cols(pf, &mut refs);
    }
    refs.extend_from_slice(extra_cols);

    let mut kept = Vec::new();
    for c in &refs {
        let Some(idx) = resolve_col_in_schema(c, &schema) else {
            return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
        };
        kept.push(idx);
    }
    kept.sort_unstable();
    kept.dedup();
    if kept.is_empty() {
        // Constant expressions (`SELECT 1 + 1 FROM t`) still need one column to preserve row count.
        kept.push(0);
    }

    let qualified = !select.joins.is_empty();
    let items: Vec<SelectItem> = kept
        .iter()
        .map(|&idx| SelectItem::Column {
            col: ColRef {
                table: qualified.then(|| schema[idx].0.clone()),
                column: schema[idx].1.clone(),
            },
            alias: None,
        })
        .collect();
    let quals: Vec<String> = kept.iter().map(|&idx| schema[idx].0.clone()).collect();
    Ok((items, quals, Some(kept), schema))
}

/// Maps `select.order_by` onto 1-based ordinals of `base_stmt.items` when `ORDER BY`, `LIMIT`,
/// and `OFFSET` can be pushed down cleanly into the base query (no residual `post_filter`, no
/// `DISTINCT`, and every sort key resolves unambiguously to an orderable base table column).
fn try_push_order_limit(
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    kept: Option<&[usize]>,
    schema: &[(String, String, DataType)],
) -> Option<Vec<OrderItem>> {
    if post_filter.is_some() || select.distinct {
        return None;
    }
    if select.order_by.is_empty() && select.limit.is_none() && select.offset.is_none() {
        return None;
    }
    let has_wildcard = select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard));
    let base_pos_of = |schema_idx: usize| -> Option<usize> {
        match kept {
            Some(k) => k.iter().position(|&idx| idx == schema_idx),
            None => (schema_idx < schema.len()).then_some(schema_idx),
        }
    };

    let mut pushed = Vec::with_capacity(select.order_by.len());
    for item in &select.order_by {
        let schema_idx = match &item.target {
            OrderTarget::Expr(_) | OrderTarget::Agg { .. } => return None,
            OrderTarget::Ordinal(n) => {
                if has_wildcard {
                    return None;
                }
                match select.items.get(n.checked_sub(1)?)? {
                    SelectItem::Column { col, .. } => resolve_col_in_schema(col, schema)?,
                    _ => return None,
                }
            }
            OrderTarget::Col(col) => {
                if col.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| {
                            select_item_output_name(it)
                                .is_some_and(|name| name.eq_ignore_ascii_case(&col.column))
                        })
                        .collect();
                    match matches.as_slice() {
                        [SelectItem::Column { col: base_col, .. }] => {
                            if has_wildcard {
                                // Wildcard may also emit a column with the same name (ambiguous).
                                return None;
                            }
                            resolve_col_in_schema(base_col, schema)?
                        }
                        [] => resolve_col_in_schema(col, schema)?,
                        // Computed expression alias or ambiguous output alias: evaluate post-scan.
                        _ => return None,
                    }
                } else {
                    resolve_col_in_schema(col, schema)?
                }
            }
        };
        if !schema[schema_idx].2.is_orderable() {
            return None;
        }
        let base_pos = base_pos_of(schema_idx)?;
        pushed.push(OrderItem {
            target: OrderTarget::Ordinal(base_pos + 1),
            order: item.order,
        });
    }
    Some(pushed)
}

fn resolve_col_in_meta(c: &ColRef, cols: &[(String, DataType)], quals: &[String]) -> Result<usize> {
    let matches: Vec<usize> = cols
        .iter()
        .enumerate()
        .filter(|(i, (name, _))| {
            name.eq_ignore_ascii_case(&c.column)
                && match &c.table {
                    Some(t) => quals.get(*i).is_some_and(|q| q.eq_ignore_ascii_case(t)),
                    None => true,
                }
        })
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(Error::UnknownColumnName {
            name: c.column.clone(),
        }),
        _ => Err(invalid(format!("ambiguous column {:?}", c.column))),
    }
}

fn col_ref_matches(a: &ColRef, b: &ColRef) -> bool {
    if !a.column.eq_ignore_ascii_case(&b.column) {
        return false;
    }
    match (&a.table, &b.table) {
        (Some(ta), Some(tb)) => ta.eq_ignore_ascii_case(tb),
        _ => true,
    }
}

fn select_item_name(item: &SelectItem, idx: usize) -> String {
    match item {
        SelectItem::Wildcard => "*".to_owned(),
        SelectItem::Column { col, alias } => alias.clone().unwrap_or_else(|| col.column.clone()),
        SelectItem::Agg { func, col, alias } => alias
            .clone()
            .unwrap_or_else(|| func.output_name(col.as_ref().map(|c| c.column.as_str()))),
        SelectItem::Expr { alias, .. } => alias.clone().unwrap_or_else(|| format!("expr_{idx}")),
    }
}

fn infer_empty_meta(
    items: &[SelectItem],
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Result<Vec<(String, DataType)>> {
    let mut meta = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => meta.extend(base_cols.iter().cloned()),
            SelectItem::Column { col, alias } => {
                let idx = resolve_col_in_meta(col, base_cols, quals)?;
                let name = alias.clone().unwrap_or_else(|| base_cols[idx].0.clone());
                meta.push((name, base_cols[idx].1));
            }
            SelectItem::Agg { .. } | SelectItem::Expr { .. } => {
                meta.push((select_item_name(item, i), DataType::Int64));
            }
        }
    }
    Ok(meta)
}

fn eval_row_order_keys(
    order_by: &[OrderItem],
    out_row: &[Value],
    meta: &[(String, DataType)],
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let v = match &item.target {
            OrderTarget::Col(col) => {
                let matches: Vec<usize> = meta
                    .iter()
                    .enumerate()
                    .filter(|(_, (name, _))| name.eq_ignore_ascii_case(&col.column))
                    .map(|(i, _)| i)
                    .collect();
                match matches.as_slice() {
                    [one] => out_row[*one].clone(),
                    [] => resolve_col(col)?,
                    _ => {
                        return Err(invalid(format!(
                            "ambiguous ORDER BY column {:?}",
                            col.column
                        )));
                    }
                }
            }
            OrderTarget::Ordinal(n) => {
                if *n == 0 || *n > out_row.len() {
                    return Err(invalid(format!(
                        "ORDER BY position {n} is not in select list"
                    )));
                }
                out_row[*n - 1].clone()
            }
            OrderTarget::Agg { func, col } => {
                let arg = col.clone().map(SqlExpr::Column);
                resolve_agg(*func, arg.as_ref())?
            }
            OrderTarget::Expr(expr) => eval_sql_expr(expr, resolve_col, resolve_agg)?,
        };
        if matches!(v, Value::Json(_)) {
            return Err(invalid("ORDER BY on Json"));
        }
        keys.push(v);
    }
    Ok(keys)
}

fn cmp_order_val(a: &Value, b: &Value, order: Order) -> Ordering {
    let ord = match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (x, y) => x.sql_cmp(y).unwrap_or(Ordering::Equal),
    };
    match order {
        Order::Asc => ord,
        Order::Desc => ord.reverse(),
    }
}

fn apply_post_ops_with_keys(
    rows: &mut Vec<Vec<Value>>,
    sort_keys: Option<Vec<Vec<Value>>>,
    meta: &[(String, DataType)],
    order_by: &[OrderItem],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    if !order_by.is_empty() {
        if let Some(keys) = sort_keys {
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
                            .filter(|(_, (name, _))| name.eq_ignore_ascii_case(&col.column))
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
        let mut unique: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        for row in rows.drain(..) {
            if !unique.contains(&row) {
                unique.push(row);
            }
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

fn rows_to_result_set(meta: Vec<(String, DataType)>, rows: Vec<Vec<Value>>) -> ResultSet {
    if rows.is_empty() {
        return ResultSet::new(meta, Vec::new());
    }
    let mut cols: Vec<Column> = meta.iter().map(|(_, dt)| Column::empty(*dt)).collect();
    for row in &rows {
        for (col, val) in cols.iter_mut().zip(row.iter()) {
            col.push(val);
        }
    }
    ResultSet::new(meta, vec![ResultBatch::new(cols)])
}
