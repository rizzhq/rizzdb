//! Planner selectivity and join-key distinctness estimators over native `JSONB` path-level
//! statistics (`docs/internals/query-execution.md`).
//!
//! Recognizes chains of `->`, `->>`, `#>`, `#>>`, `jsonb_extract_path[_text]`, `json_extract`,
//! `json_text`/`json_int`/`json_float`/`json_bool` (optionally wrapped in a typed `CAST`), plus
//! `?`, `?|`, `?&`, and `@>` / `<@` predicates.

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{ColumnId, DataType, JsonbPathStats, TableId, Value};
use rizzdb_sql::TypedExpr;

use crate::storage::Storage;

/// Resolved `JSONB` path extraction chain rooted at a single depth-0 `JSONB` column slot.
#[derive(Clone, Debug)]
pub(crate) struct JsonbChain {
    pub(crate) slot: usize,
    pub(crate) segs: Vec<String>,
    pub(crate) terminal_text: bool,
    pub(crate) numeric_cast: bool,
}

/// Resolves a `JSONB` extraction chain (optionally under an outer typed `CAST`) rooted at a
/// depth-0 `DataType::Json` column slot.
pub(crate) fn resolve_jsonb_chain(expr: &TypedExpr) -> Option<JsonbChain> {
    let mut numeric_cast = false;
    let mut has_cast = false;
    let mut cur = expr;
    if let TypedExpr::Cast {
        expr: inner,
        target,
    } = cur
    {
        let out_dt = target.output_data_type();
        if !(out_dt.is_numeric()
            || matches!(out_dt, DataType::Text | DataType::Bool | DataType::Uuid))
        {
            return None;
        }
        numeric_cast = out_dt.is_numeric();
        has_cast = true;
        cur = inner;
    }

    let mut segs_rev: Vec<String> = Vec::new();
    let mut terminal_text = false;
    let mut first = true;

    loop {
        match cur {
            TypedExpr::Column(b) if b.depth == 0 && b.data_type == DataType::Json => {
                if has_cast && !terminal_text {
                    return None;
                }
                segs_rev.reverse();
                return Some(JsonbChain {
                    slot: b.slot.0,
                    segs: segs_rev,
                    terminal_text,
                    numeric_cast,
                });
            }
            TypedExpr::Func { name, args, .. } => {
                if !parse_chain_step(
                    name,
                    args,
                    first,
                    &mut segs_rev,
                    &mut terminal_text,
                    &mut numeric_cast,
                ) {
                    return None;
                }
                first = false;
                cur = &args[0];
            }
            _ => return None,
        }
    }
}

fn parse_chain_step(
    name: &str,
    args: &[TypedExpr],
    first: bool,
    segs_rev: &mut Vec<String>,
    terminal_text: &mut bool,
    numeric_cast: &mut bool,
) -> bool {
    match name {
        "JSON_EXTRACT" if args.len() == 2 => {
            let Some(p) = literal_text(&args[1]) else {
                return false;
            };
            push_dot_path_rev(p, segs_rev)
        }
        "JSON_TEXT" | "JSON_INT" | "JSON_FLOAT" | "JSON_BOOL" if first && args.len() == 2 => {
            let Some(p) = literal_text(&args[1]) else {
                return false;
            };
            *terminal_text = true;
            if matches!(name, "JSON_INT" | "JSON_FLOAT") {
                *numeric_cast = true;
            }
            push_dot_path_rev(p, segs_rev)
        }
        "JSON_FIELD" if args.len() == 2 => {
            let Some(k) = literal_text(&args[1]) else {
                return false;
            };
            segs_rev.push(k.to_owned());
            true
        }
        "JSON_FIELD_TEXT" if first && args.len() == 2 => {
            let Some(k) = literal_text(&args[1]) else {
                return false;
            };
            *terminal_text = true;
            segs_rev.push(k.to_owned());
            true
        }
        "JSONB_PATH_EXTRACT" if args.len() == 2 => {
            let Some(keys) = literal_text_array(&args[1]) else {
                return false;
            };
            segs_rev.extend(keys.into_iter().rev());
            true
        }
        "JSONB_PATH_EXTRACT_TEXT" if first && args.len() == 2 => {
            let Some(keys) = literal_text_array(&args[1]) else {
                return false;
            };
            *terminal_text = true;
            segs_rev.extend(keys.into_iter().rev());
            true
        }
        "JSONB_EXTRACT_PATH" | "JSON_EXTRACT_PATH" if args.len() >= 2 => {
            let Some(keys) = literal_variadic_text(&args[1..]) else {
                return false;
            };
            segs_rev.extend(keys.into_iter().rev());
            true
        }
        "JSONB_EXTRACT_PATH_TEXT" | "JSON_EXTRACT_PATH_TEXT" if first && args.len() >= 2 => {
            let Some(keys) = literal_variadic_text(&args[1..]) else {
                return false;
            };
            *terminal_text = true;
            segs_rev.extend(keys.into_iter().rev());
            true
        }
        _ => false,
    }
}

fn push_dot_path_rev(raw: &str, segs_rev: &mut Vec<String>) -> bool {
    let p = raw.strip_prefix("$.").unwrap_or(raw);
    if p.is_empty() {
        return false;
    }
    let parts: Vec<&str> = p.split('.').collect();
    if parts.iter().any(|s| s.is_empty()) {
        return false;
    }
    for s in parts.into_iter().rev() {
        segs_rev.push(s.to_owned());
    }
    true
}

// recursion-bounded: expression depth is capped at parse time (`MAX_EXPR_DEPTH`).
fn literal_text(e: &TypedExpr) -> Option<&str> {
    match e {
        TypedExpr::Literal(Value::Text(s), _) => Some(s.as_ref()),
        TypedExpr::Cast { expr, target } if target.output_data_type() == DataType::Text => {
            literal_text(expr)
        }
        _ => None,
    }
}

// recursion-bounded: expression depth is capped at parse time (`MAX_EXPR_DEPTH`).
fn literal_text_array(e: &TypedExpr) -> Option<Vec<String>> {
    match e {
        TypedExpr::Literal(Value::Array(arr), _) => {
            if arr.has_nulls() || arr.byte_len() > rizzdb_core::json::MAX_SELECTIVITY_LITERAL_BYTES
            {
                return None;
            }
            let mut out = Vec::with_capacity(arr.cardinality().min(4096));
            for v in arr.iter() {
                match v {
                    Value::Text(s) => out.push(s.to_string()),
                    _ => return None,
                }
            }
            Some(out)
        }
        TypedExpr::Func { name, args, .. } if name == "ARRAY_CONSTRUCT" => {
            let mut out = Vec::with_capacity(args.len());
            for el in args {
                out.push(literal_text(el)?.to_owned());
            }
            Some(out)
        }
        TypedExpr::Cast { expr, .. } => literal_text_array(expr),
        _ => None,
    }
}

fn literal_variadic_text(args: &[TypedExpr]) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        out.push(literal_text(a)?.to_owned());
    }
    Some(out)
}

// recursion-bounded: expression depth is capped at parse time (`MAX_EXPR_DEPTH`).
fn literal_scalar(e: &TypedExpr) -> Option<(String, Option<f64>)> {
    match e {
        TypedExpr::Literal(Value::Null, _) => None,
        TypedExpr::Literal(Value::Json(j), _) => {
            if j.as_str().len() > rizzdb_core::json::MAX_SELECTIVITY_LITERAL_BYTES {
                return None;
            }
            // alloc-bounded: j.as_str().len() <= MAX_SELECTIVITY_LITERAL_BYTES checked above
            let tape = rizzdb_core::JsonTape::parse(j.as_str()).ok()?;
            let text = tape.root().to_text_value()?;
            let num = match tape.root().node() {
                rizzdb_core::TapeNode::Number { .. } => {
                    text.parse::<f64>().ok().filter(|x| x.is_finite())
                }
                _ => None,
            };
            Some((text, num))
        }
        TypedExpr::Literal(v, _) => {
            let text = v.format_text()?;
            let num = if DataType::of_literal(v).is_some_and(DataType::is_numeric) {
                text.parse::<f64>().ok().filter(|x| x.is_finite())
            } else {
                None
            };
            Some((text, num))
        }
        TypedExpr::Neg { expr, .. } => {
            let (t, n) = literal_scalar(expr)?;
            let neg_n = n.map(|x| -x);
            let neg_t = if let Some(rest) = t.strip_prefix('-') {
                rest.to_owned()
            } else {
                format!("-{t}")
            };
            Some((neg_t, neg_n))
        }
        TypedExpr::Cast { expr, target } => {
            let (t, n) = literal_scalar(expr)?;
            let num = if target.output_data_type().is_numeric() {
                n.or_else(|| t.parse::<f64>().ok().filter(|x| x.is_finite()))
            } else {
                n
            };
            Some((t, num))
        }
        _ => None,
    }
}

fn literal_json_str(e: &TypedExpr) -> Option<&str> {
    match e {
        TypedExpr::Literal(Value::Json(j), _) => Some(j.as_str()),
        TypedExpr::Cast { expr, target } if target.output_data_type() == DataType::Json => {
            match expr.as_ref() {
                TypedExpr::Literal(Value::Text(s), _) => Some(s.as_ref()),
                TypedExpr::Literal(Value::Json(j), _) => Some(j.as_str()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn lookup_stats(
    table: TableId,
    slot: usize,
    slot_to_col: &dyn Fn(usize) -> Option<ColumnId>,
    storage: &dyn Storage,
) -> Option<std::sync::Arc<JsonbPathStats>> {
    let col = slot_to_col(slot)?;
    storage.jsonb_path_stats(table, col)
}

/// Estimates the selectivity in `[0.0, 1.0]` of a single filter conjunct over `table` using
/// `ANALYZE`-populated `JSONB` path statistics (`docs/internals/query-execution.md`). Returns `None` when the conjunct is
/// not a recognized `JSONB` predicate, no stats exist, or a safety bail-out applies.
// recursion-bounded: recursion depth is strictly bounded by parsed AST depth (`MAX_EXPR_DEPTH`).
pub(crate) fn estimate_conjunct_selectivity(
    expr: &TypedExpr,
    table: TableId,
    slot_to_col: &dyn Fn(usize) -> Option<ColumnId>,
    storage: &dyn Storage,
) -> Option<f64> {
    match expr {
        TypedExpr::Not(inner) => {
            if let TypedExpr::IsNull(target) = inner.as_ref() {
                let chain = resolve_jsonb_chain(target)?;
                let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
                let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
                return stats.presence_selectivity(&segs, chain.terminal_text);
            }
            let inner_sel = estimate_conjunct_selectivity(inner, table, slot_to_col, storage)?;
            Some((1.0 - inner_sel).clamp(0.0, 1.0))
        }
        TypedExpr::IsNull(target) => {
            let chain = resolve_jsonb_chain(target)?;
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            let present = stats.presence_selectivity(&segs, chain.terminal_text)?;
            Some((1.0 - present).clamp(0.0, 1.0))
        }
        TypedExpr::Cmp { op, lhs, rhs } => {
            let (chain, op, val_expr) = if let Some(c) = resolve_jsonb_chain(lhs) {
                (c, *op, rhs.as_ref())
            } else {
                let c = resolve_jsonb_chain(rhs)?;
                (c, flip_cmp(*op), lhs.as_ref())
            };
            if chain.segs.is_empty() {
                return None;
            }
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let (text, raw_num) = literal_scalar(val_expr)?;
            let num = if chain.numeric_cast {
                raw_num.or_else(|| text.parse::<f64>().ok().filter(|x| x.is_finite()))
            } else {
                raw_num
            };
            let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            match op {
                CmpOp::Eq => stats.eq_selectivity(&segs, chain.terminal_text, &text, num),
                CmpOp::Ne => {
                    let pres = stats.presence_selectivity(&segs, chain.terminal_text)?;
                    let eq = stats.eq_selectivity(&segs, chain.terminal_text, &text, num)?;
                    Some((pres - eq).clamp(0.0, 1.0))
                }
                CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                    stats.range_selectivity(&segs, op, &text, num)
                }
            }
        }
        TypedExpr::InSet {
            expr: target,
            values,
            negated,
        } => {
            let chain = resolve_jsonb_chain(target)?;
            if chain.segs.is_empty() || values.values().is_empty() {
                return None;
            }
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            let mut sum = 0.0_f64;
            for v in values.values() {
                if *v == Value::Null {
                    continue;
                }
                let text = v.format_text()?;
                let num = if chain.numeric_cast
                    || DataType::of_literal(v).is_some_and(DataType::is_numeric)
                {
                    text.parse::<f64>().ok().filter(|x| x.is_finite())
                } else {
                    None
                };
                sum += stats.eq_selectivity(&segs, chain.terminal_text, &text, num)?;
            }
            let pres = stats.presence_selectivity(&segs, chain.terminal_text)?;
            let in_sel = sum.min(pres).clamp(0.0, 1.0);
            Some(if *negated {
                (pres - in_sel).clamp(0.0, 1.0)
            } else {
                in_sel
            })
        }
        TypedExpr::Func { name, args, .. } => {
            estimate_func_selectivity(name, args, table, slot_to_col, storage)
        }
        TypedExpr::Or(a, b) => {
            let sa = estimate_conjunct_selectivity(a, table, slot_to_col, storage)?;
            let sb = estimate_conjunct_selectivity(b, table, slot_to_col, storage)?;
            Some((sa + sb - sa * sb).clamp(0.0, 1.0))
        }
        _ => None,
    }
}

fn estimate_func_selectivity(
    name: &str,
    args: &[TypedExpr],
    table: TableId,
    slot_to_col: &dyn Fn(usize) -> Option<ColumnId>,
    storage: &dyn Storage,
) -> Option<f64> {
    match name {
        "PG_IN_LIST" if args.len() >= 2 => {
            let chain = resolve_jsonb_chain(&args[0])?;
            if chain.segs.is_empty() {
                return None;
            }
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            let mut sum = 0.0_f64;
            for item in &args[1..] {
                let (text, raw_num) = literal_scalar(item)?;
                let num = if chain.numeric_cast {
                    raw_num.or_else(|| text.parse::<f64>().ok().filter(|x| x.is_finite()))
                } else {
                    raw_num
                };
                sum += stats.eq_selectivity(&segs, chain.terminal_text, &text, num)?;
            }
            let pres = stats.presence_selectivity(&segs, chain.terminal_text)?;
            Some(sum.min(pres).clamp(0.0, 1.0))
        }
        "JSONB_EXISTS" if args.len() == 2 => {
            let chain = resolve_jsonb_chain(&args[0])?;
            if chain.terminal_text {
                return None;
            }
            let key = literal_text(&args[1])?;
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let prefix: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            stats.exists_selectivity(&prefix, &[key], false)
        }
        "JSONB_EXISTS_ANY" | "JSONB_EXISTS_ALL" if args.len() == 2 => {
            let chain = resolve_jsonb_chain(&args[0])?;
            if chain.terminal_text {
                return None;
            }
            let keys = literal_text_array(&args[1])?;
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            let prefix: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
            let krefs: Vec<&str> = keys.iter().map(String::as_str).collect();
            stats.exists_selectivity(&prefix, &krefs, name == "JSONB_EXISTS_ANY")
        }
        "JSONB_CONTAINS" if args.len() == 2 => {
            let chain = resolve_jsonb_chain(&args[0])?;
            if !chain.segs.is_empty() || chain.terminal_text {
                return None;
            }
            let rhs_json = literal_json_str(&args[1])?;
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            stats.contains_selectivity(rhs_json)
        }
        "JSONB_CONTAINED" if args.len() == 2 => {
            let chain = resolve_jsonb_chain(&args[1])?;
            if !chain.segs.is_empty() || chain.terminal_text {
                return None;
            }
            let lhs_json = literal_json_str(&args[0])?;
            let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
            stats.contains_selectivity(lhs_json)
        }
        _ => None,
    }
}

/// Estimates `ndistinct` for a join-key expression referencing `table` when it is a tracked
/// `JSONB` path extraction (`docs/internals/query-execution.md`). Returns `None` if not a tracked `JSONB` path.
pub(crate) fn estimate_expr_ndistinct(
    expr: &TypedExpr,
    table: TableId,
    slot_to_col: &dyn Fn(usize) -> Option<ColumnId>,
    storage: &dyn Storage,
) -> Option<f64> {
    let chain = resolve_jsonb_chain(expr)?;
    if chain.segs.is_empty() {
        return None;
    }
    let stats = lookup_stats(table, chain.slot, slot_to_col, storage)?;
    let segs: Vec<&str> = chain.segs.iter().map(String::as_str).collect();
    stats.path_ndistinct(&segs, chain.terminal_text)
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_planner_literals_bail_out() {
        let huge = format!(
            r#""{}""#,
            "a".repeat(rizzdb_core::json::MAX_SELECTIVITY_LITERAL_BYTES + 16)
        );
        let expr = TypedExpr::Literal(
            Value::Json(rizzdb_core::Json::parse(&huge).unwrap()),
            rizzdb_sql::ExprType::Known(DataType::Json),
        );
        assert_eq!(literal_scalar(&expr), None);

        let big_elem = Value::text(&"b".repeat(1024));
        let arr = rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Text,
            &[80],
            &[1],
            &vec![big_elem; 80],
        )
        .unwrap();
        let arr_expr = TypedExpr::Literal(
            Value::Array(arr),
            rizzdb_sql::ExprType::Known(DataType::array_of(DataType::Text).unwrap()),
        );
        assert_eq!(literal_text_array(&arr_expr), None);

        // Even a compact all-null array below MAX_SELECTIVITY_LITERAL_BYTES bails out without
        // allocating a Vec<Value> for every null bitmap bit.
        let nulls = rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Text,
            &[4_096],
            &[1],
            &vec![Value::Null; 4_096],
        )
        .unwrap();
        assert!(nulls.has_nulls());
        assert!(nulls.byte_len() < rizzdb_core::json::MAX_SELECTIVITY_LITERAL_BYTES);
        let nulls_expr = TypedExpr::Literal(
            Value::Array(nulls),
            rizzdb_sql::ExprType::Known(DataType::array_of(DataType::Text).unwrap()),
        );
        assert_eq!(literal_text_array(&nulls_expr), None);
    }
}
