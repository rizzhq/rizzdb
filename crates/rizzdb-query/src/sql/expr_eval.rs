//! Phase 46 SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`), and `SELECT` without `FROM`.

use std::cmp::Ordering;

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};

use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};

use super::parser::{ColRef, SelectItem, SelectStmt, SqlArithOp, SqlExpr};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Returns `true` if `expr` uses Phase 46 computed constructs (`BinOp`, `Neg`, `Case`, `Func`).
pub(crate) fn expr_needs_row_eval(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::BinOp(..) | SqlExpr::Neg(_) | SqlExpr::Case { .. } | SqlExpr::Func { .. } => true,
        SqlExpr::Column(_)
        | SqlExpr::Agg { .. }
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
}

fn collect_aggs(expr: &SqlExpr, out: &mut Vec<(AggFunc, Option<ColRef>)>) {
    match expr {
        SqlExpr::Agg { func, col } => {
            let key = (*func, col.clone());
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
            collect_aggs(a, out);
            collect_aggs(b, out);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => collect_aggs(a, out),
        SqlExpr::Like { expr, pattern, .. } => {
            collect_aggs(expr, out);
            collect_aggs(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_aggs(op, out);
            }
            for (w, t) in branches {
                collect_aggs(w, out);
                collect_aggs(t, out);
            }
            if let Some(el) = else_expr {
                collect_aggs(el, out);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_aggs(a, out);
            }
        }
    }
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
    resolve_agg: &dyn Fn(AggFunc, Option<&ColRef>) -> Result<Value>,
) -> Result<Value> {
    match expr {
        SqlExpr::Column(c) => resolve_col(c),
        SqlExpr::Agg { func, col } => resolve_agg(*func, col.as_ref()),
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
    resolve_agg: &dyn Fn(AggFunc, Option<&ColRef>) -> Result<Value>,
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
        });

    if is_agg {
        exec_agg_with_exprs(select, exec_plain)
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
    let no_agg = |f: AggFunc, _: Option<&ColRef>| -> Result<Value> {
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
            SelectItem::Agg { func, col, .. } => no_agg(*func, col.as_ref())?,
            SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &no_col, &no_agg)?,
        };
        let dt = value_data_type(&val).unwrap_or(DataType::Int64);
        meta.push((select_item_name(item, i), dt));
        row.push(val);
    }
    let mut rows = vec![row];
    apply_post_ops(
        &mut rows,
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
    // Build qualifier metadata for FROM + JOINs so qualified column refs (`a.id`) resolve accurately.
    let col_qualifiers = build_scan_qualifiers(reader, select)?;

    let pushable_filter = select
        .filter
        .as_ref()
        .filter(|f| !expr_needs_row_eval(f))
        .cloned();
    let post_filter = select.filter.as_ref().filter(|f| expr_needs_row_eval(f));

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Wildcard],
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
    let base_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let base_rows = base_rs.to_rows();

    let no_agg = |_: AggFunc, _: Option<&ColRef>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut out_meta: Option<Vec<(String, DataType)>> = None;
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    for row in &base_rows {
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &base_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter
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

    apply_post_ops(
        &mut out_rows,
        &meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    Ok(rows_to_result_set(meta, out_rows))
}

fn exec_agg_with_exprs(
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    if select.filter.as_ref().is_some_and(expr_needs_row_eval) {
        return Err(invalid(
            "computed WHERE expressions with GROUP BY/aggregates are not supported yet",
        ));
    }

    // Collect every aggregate call referenced in SELECT items and HAVING.
    let mut aggs: Vec<(AggFunc, Option<ColRef>)> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let k = (*func, col.clone());
                if !aggs.contains(&k) {
                    aggs.push(k);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs),
            SelectItem::Wildcard => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { .. } => {}
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs);
    }

    let mut base_items: Vec<SelectItem> = Vec::new();
    for g in &select.group_by {
        base_items.push(SelectItem::Column {
            col: g.clone(),
            alias: None,
        });
    }
    for (func, col) in &aggs {
        base_items.push(SelectItem::Agg {
            func: *func,
            col: col.clone(),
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

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut out_meta: Option<Vec<(String, DataType)>> = None;

    for row in &base_rows {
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
        let resolve_agg = |func: AggFunc, col: Option<&ColRef>| -> Result<Value> {
            let pos = aggs
                .iter()
                .position(|(f, c)| *f == func && c.as_ref() == col)
                .ok_or_else(|| invalid(format!("aggregate {func:?} not found")))?;
            Ok(row[gb_len + pos].clone())
        };

        if let Some(h) = &select.having
            && eval_sql_expr(h, &resolve_col, &resolve_agg)? != Value::Bool(true)
        {
            continue;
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
                SelectItem::Agg { func, col, .. } => resolve_agg(*func, col.as_ref())?,
                SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &resolve_col, &resolve_agg)?,
            };
            if let Some(mb) = meta_builder.as_mut() {
                let dt = value_data_type(&val).unwrap_or(DataType::Int64);
                mb.push((select_item_name(item, i), dt));
            }
            out_row.push(val);
        }
        if let Some(mb) = meta_builder {
            out_meta = Some(mb);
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
                    SelectItem::Agg { func, col, .. } => aggs
                        .iter()
                        .position(|(f, c)| f == func && c == col)
                        .map_or(DataType::Int64, |p| base_cols[gb_len + p].1),
                    _ => DataType::Int64,
                };
                (select_item_name(it, i), dt)
            })
            .collect(),
    };

    apply_post_ops(
        &mut out_rows,
        &meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    Ok(rows_to_result_set(meta, out_rows))
}

fn build_scan_qualifiers(reader: &impl Reader, select: &SelectStmt) -> Result<Vec<String>> {
    let mut quals = Vec::new();
    let Some(from) = &select.from else {
        return Ok(quals);
    };
    let tid = reader.table_id(&from.name)?;
    let def = reader.table_def(tid)?;
    let q = from.alias.as_deref().unwrap_or(&from.name).to_owned();
    for _ in def.live_columns() {
        quals.push(q.clone());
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
            for _ in rdef.live_columns() {
                quals.push(rq.clone());
            }
        }
    }
    Ok(quals)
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
        SelectItem::Agg { func, col, alias } => alias.clone().unwrap_or_else(|| {
            let f = format!("{func:?}").to_lowercase();
            match col {
                None => format!("{f}(*)"),
                Some(c) => format!("{f}({})", c.column),
            }
        }),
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

fn apply_post_ops(
    rows: &mut Vec<Vec<Value>>,
    meta: &[(String, DataType)],
    order_by: &[super::parser::OrderItem],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    if !order_by.is_empty() {
        let mut keys: Vec<(usize, Order)> = Vec::with_capacity(order_by.len());
        for item in order_by {
            let matches: Vec<usize> = meta
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| name.eq_ignore_ascii_case(&item.target.column))
                .map(|(i, _)| i)
                .collect();
            let pos = match matches.as_slice() {
                [one] => *one,
                [] => {
                    return Err(Error::UnknownColumnName {
                        name: item.target.column.clone(),
                    });
                }
                _ => {
                    return Err(invalid(format!(
                        "ambiguous ORDER BY column {:?}",
                        item.target.column
                    )));
                }
            };
            keys.push((pos, item.order));
        }
        rows.sort_by(|a, b| {
            for &(pos, order) in &keys {
                let ord = match (&a[pos], &b[pos]) {
                    (Value::Null, Value::Null) => Ordering::Equal,
                    (Value::Null, _) => Ordering::Less,
                    (_, Value::Null) => Ordering::Greater,
                    (x, y) => x.sql_cmp(y).unwrap_or(Ordering::Equal),
                };
                let ord = match order {
                    Order::Asc => ord,
                    Order::Desc => ord.reverse(),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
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
