//! Core comparison, string, and JSON extraction scalar functions (`ADR-0062`).

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    Error, Result, Value, json_extract_bool, json_extract_f64, json_extract_i64,
    json_extract_index_bool, json_extract_index_f64, json_extract_index_i64,
    json_extract_index_raw, json_extract_index_text, json_extract_raw, json_extract_text,
    json_field_raw, json_field_text,
};

use super::helpers::{bounded_replace, format_pg_concat_arg};
use super::{
    MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, safe_sql_cmp, value_data_type,
};

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    let mut matched = true;
    let res = (|| -> Result<Value> {
        let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
        match name {
            "NULLIF" => {
                if args.len() != 2 {
                    return Err(invalid("NULLIF requires exactly 2 arguments"));
                }
                let a = eval(&args[0])?;
                let b = eval(&args[1])?;
                if safe_sql_cmp(&a, &b, rc.time_zone())? == Some(Ordering::Equal) {
                    Ok(Value::Null)
                } else {
                    Ok(a)
                }
            }
            "ABS" => {
                if args.len() != 1 {
                    return Err(invalid("ABS requires exactly 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Int16(x) => x
                        .checked_abs()
                        .map(Value::Int16)
                        .ok_or(Error::NumericOverflow),
                    Value::Int32(x) => x
                        .checked_abs()
                        .map(Value::Int32)
                        .ok_or(Error::NumericOverflow),
                    Value::Int64(x) => x
                        .checked_abs()
                        .map(Value::Int64)
                        .ok_or(Error::NumericOverflow),
                    Value::Float32(f) => Ok(Value::float32(f.get().abs())),
                    Value::Float64(f) => Ok(Value::float(f.get().abs())),
                    other => {
                        if let Some(res) = other.try_abs_decimal() {
                            return res;
                        }
                        Err(invalid(format!(
                            "ABS requires numeric argument, found {:?}",
                            value_data_type(&other)
                        )))
                    }
                }
            }
            "LOWER" | "UPPER" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires exactly 1 argument")));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => {
                        let est = if s.is_ascii() {
                            s.len()
                        } else {
                            let non_ascii = s.bytes().filter(|&b| b >= 0x80).count();
                            s.len().saturating_add(non_ascii.saturating_mul(2))
                        };
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        let out = match name {
                            "LOWER" => s.to_lowercase(),
                            _ => s.to_uppercase(),
                        };
                        Ok(Value::text(&out))
                    }
                    other => Err(invalid(format!(
                        "{name} requires Text argument, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "TRIM" | "LTRIM" | "RTRIM" | "BTRIM" => {
                if args.len() != 1 && args.len() != 2 {
                    return Err(invalid(format!("{name} requires 1 or 2 arguments")));
                }
                let src = eval(&args[0])?;
                let chars = if args.len() == 2 {
                    Some(eval(&args[1])?)
                } else {
                    None
                };
                if src == Value::Null || matches!(chars, Some(Value::Null)) {
                    return Ok(Value::Null);
                }
                let Value::Text(s) = src else {
                    return Err(invalid(format!(
                        "{name} first argument must be Text, found {:?}",
                        value_data_type(&src)
                    )));
                };
                let set_str: &str = match &chars {
                    None => " ",
                    Some(Value::Text(c)) => c.as_ref(),
                    Some(other) => {
                        return Err(invalid(format!(
                            "{name} second argument must be Text, found {:?}",
                            value_data_type(other)
                        )));
                    }
                };
                let mut ascii_mask = 0u128;
                let mut non_ascii: rizzdb_core::FoldSet<char> =
                    rizzdb_core::FoldSet::with_seed(rc.hash_seed());
                let mut set_guard = Reservation::new(rc);
                for (idx, ch) in set_str.chars().enumerate() {
                    if (idx & 0x3ff) == 0 {
                        rc.check_cancel()?;
                    }
                    let code = ch as u32;
                    if code < 128 {
                        ascii_mask |= 1u128 << code;
                    } else if non_ascii.insert(ch) && rc.metered() {
                        set_guard.grow(std::mem::size_of::<char>() + 24)?;
                    }
                }
                let in_set = |ch: char| -> bool {
                    let code = ch as u32;
                    if code < 128 {
                        (ascii_mask & (1u128 << code)) != 0
                    } else {
                        non_ascii.contains(&ch)
                    }
                };
                let mut start = 0usize;
                let mut end = s.len();
                if name == "LTRIM" || name == "BTRIM" || name == "TRIM" {
                    start = s.len();
                    for (step, (byte_idx, ch)) in s.char_indices().enumerate() {
                        if (step & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        if !in_set(ch) {
                            start = byte_idx;
                            break;
                        }
                    }
                }
                if (name == "RTRIM" || name == "BTRIM" || name == "TRIM") && start < end {
                    let tail = &s[start..end];
                    let mut rel_end = 0usize;
                    for (step, (byte_idx, ch)) in tail.char_indices().rev().enumerate() {
                        if (step & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        if !in_set(ch) {
                            rel_end = byte_idx + ch.len_utf8();
                            break;
                        }
                    }
                    end = start + rel_end;
                }
                Ok(Value::text(&s[start..end]))
            }
            "POSITION" => {
                if args.len() != 2 {
                    return Err(invalid("POSITION requires 2 arguments"));
                }
                let sub = eval(&args[0])?;
                let hay = eval(&args[1])?;
                if sub == Value::Null || hay == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(needle), Value::Text(haystack)) = (sub, hay) else {
                    return Err(invalid("POSITION requires Text arguments"));
                };
                let pos = if needle.is_empty() {
                    1
                } else {
                    match haystack.find(needle.as_ref()) {
                        Some(byte_idx) => haystack[..byte_idx].chars().count() as i64 + 1,
                        None => 0,
                    }
                };
                Ok(Value::Int64(pos))
            }
            "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                let a = eval(&args[0])?;
                let b = eval(&args[1])?;
                let distinct = match (&a, &b) {
                    (Value::Null, Value::Null) => false,
                    (Value::Null, _) | (_, Value::Null) => true,
                    _ => safe_sql_cmp(&a, &b, rc.time_zone())? != Some(Ordering::Equal),
                };
                Ok(Value::Bool(if name == "IS_NOT_DISTINCT_FROM" {
                    !distinct
                } else {
                    distinct
                }))
            }
            "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE"
            | "PG_IS_UNKNOWN" | "PG_IS_NOT_UNKNOWN" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires 1 argument")));
                }
                let v = eval(&args[0])?;
                let res = match v {
                    Value::Bool(b) => match name {
                        "PG_IS_TRUE" => b,
                        "PG_IS_NOT_TRUE" => !b,
                        "PG_IS_FALSE" => !b,
                        "PG_IS_NOT_FALSE" => b,
                        "PG_IS_UNKNOWN" => false,
                        _ => true,
                    },
                    Value::Null => {
                        matches!(name, "PG_IS_NOT_TRUE" | "PG_IS_NOT_FALSE" | "PG_IS_UNKNOWN")
                    }
                    other => {
                        return Err(invalid(format!(
                            "IS TRUE/FALSE/UNKNOWN requires Bool operand, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                Ok(Value::Bool(res))
            }
            "PG_BETWEEN" => {
                if args.len() != 3 {
                    return Err(invalid("BETWEEN requires 3 operands"));
                }
                let v = eval(&args[0])?;
                let lo = eval(&args[1])?;
                let hi = eval(&args[2])?;
                if matches!(v, Value::Json(_))
                    || matches!(lo, Value::Json(_))
                    || matches!(hi, Value::Json(_))
                {
                    return Err(invalid("Json supports only = and <>"));
                }
                let ge = if v == Value::Null || lo == Value::Null {
                    None
                } else {
                    Some(matches!(
                        safe_sql_cmp(&v, &lo, rc.time_zone())?,
                        Some(Ordering::Greater | Ordering::Equal)
                    ))
                };
                let le = if v == Value::Null || hi == Value::Null {
                    None
                } else {
                    Some(matches!(
                        safe_sql_cmp(&v, &hi, rc.time_zone())?,
                        Some(Ordering::Less | Ordering::Equal)
                    ))
                };
                Ok(match (ge, le) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            "PG_BETWEEN_SYMMETRIC" => {
                if args.len() != 3 {
                    return Err(invalid("BETWEEN SYMMETRIC requires 3 operands"));
                }
                let v = eval(&args[0])?;
                let lo = eval(&args[1])?;
                let hi = eval(&args[2])?;
                if matches!(v, Value::Json(_))
                    || matches!(lo, Value::Json(_))
                    || matches!(hi, Value::Json(_))
                {
                    return Err(invalid("Json supports only = and <>"));
                }
                let cmp_lo = if v == Value::Null || lo == Value::Null {
                    None
                } else {
                    safe_sql_cmp(&v, &lo, rc.time_zone())?
                };
                let cmp_hi = if v == Value::Null || hi == Value::Null {
                    None
                } else {
                    safe_sql_cmp(&v, &hi, rc.time_zone())?
                };
                let ge_lo = cmp_lo.map(|o| matches!(o, Ordering::Greater | Ordering::Equal));
                let le_lo = cmp_lo.map(|o| matches!(o, Ordering::Less | Ordering::Equal));
                let ge_hi = cmp_hi.map(|o| matches!(o, Ordering::Greater | Ordering::Equal));
                let le_hi = cmp_hi.map(|o| matches!(o, Ordering::Less | Ordering::Equal));
                let and3 = |a: Option<bool>, b: Option<bool>| match (a, b) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                let or3 = |a: Option<bool>, b: Option<bool>| match (a, b) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
                Ok(or3(and3(ge_lo, le_hi), and3(ge_hi, le_lo)).map_or(Value::Null, Value::Bool))
            }
            "PG_IN_LIST" => {
                if args.len() < 2 {
                    return Err(invalid("IN list requires at least 2 operands"));
                }
                let lhs = eval(&args[0])?;
                if lhs == Value::Null {
                    return Ok(Value::Null);
                }
                let mut saw_null = false;
                for item in &args[1..] {
                    let rv = eval(item)?;
                    if rv == Value::Null {
                        saw_null = true;
                    } else if safe_sql_cmp(&lhs, &rv, rc.time_zone())? == Some(Ordering::Equal) {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(if saw_null {
                    Value::Null
                } else {
                    Value::Bool(false)
                })
            }
            "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" => {
                if args.len() < 3 {
                    return Err(invalid(format!("{name} requires op, lhs, and elements")));
                }
                let op_str = match eval(&args[0])? {
                    Value::Text(s) => s,
                    _ => return Err(invalid(format!("{name} requires operator tag"))),
                };
                let cmp_op = match op_str.as_ref() {
                    "=" => CmpOp::Eq,
                    "<>" => CmpOp::Ne,
                    "<" => CmpOp::Lt,
                    "<=" => CmpOp::Le,
                    ">" => CmpOp::Gt,
                    ">=" => CmpOp::Ge,
                    other => return Err(invalid(format!("unknown comparison operator {other:?}"))),
                };
                let lhs = eval(&args[1])?;
                let is_all = name == "PG_CMP_ALL_LIST";
                let mut saw_null = false;
                for item in &args[2..] {
                    let rv = eval(item)?;
                    if lhs == Value::Null || rv == Value::Null {
                        saw_null = true;
                        continue;
                    }
                    let matched = match safe_sql_cmp(&lhs, &rv, rc.time_zone())? {
                        Some(ord) => matches!(
                            (cmp_op, ord),
                            (CmpOp::Eq, Ordering::Equal)
                                | (CmpOp::Ne, Ordering::Less | Ordering::Greater)
                                | (CmpOp::Lt, Ordering::Less)
                                | (CmpOp::Le, Ordering::Less | Ordering::Equal)
                                | (CmpOp::Gt, Ordering::Greater)
                                | (CmpOp::Ge, Ordering::Greater | Ordering::Equal)
                        ),
                        None => false,
                    };
                    if is_all && !matched {
                        return Ok(Value::Bool(false));
                    }
                    if !is_all && matched {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(if saw_null {
                    Value::Null
                } else {
                    Value::Bool(is_all)
                })
            }
            "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires exactly 1 argument")));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => Ok(Value::Int64(s.chars().count() as i64)),
                    Value::Bytes(b) if name == "LENGTH" => Ok(Value::Int64(b.len() as i64)),
                    other => Err(invalid(format!(
                        "{name} requires Text argument, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "OCTET_LENGTH" => {
                if args.len() != 1 {
                    return Err(invalid("OCTET_LENGTH requires exactly 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => Ok(Value::Int64(s.len() as i64)),
                    Value::Bytes(b) => Ok(Value::Int64(b.len() as i64)),
                    other => Err(invalid(format!(
                        "OCTET_LENGTH requires Text or Bytes argument, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "STRPOS" => {
                if args.len() != 2 {
                    return Err(invalid("STRPOS requires 2 arguments"));
                }
                let hay = eval(&args[0])?;
                let sub = eval(&args[1])?;
                if hay == Value::Null || sub == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(haystack), Value::Text(needle)) = (hay, sub) else {
                    return Err(invalid("STRPOS requires Text arguments"));
                };
                let pos = if needle.is_empty() {
                    1
                } else {
                    match haystack.find(needle.as_ref()) {
                        Some(byte_idx) => haystack[..byte_idx].chars().count() as i64 + 1,
                        None => 0,
                    }
                };
                Ok(Value::Int64(pos))
            }
            "REPEAT" => {
                if args.len() != 2 {
                    return Err(invalid("REPEAT requires 2 arguments"));
                }
                let s = eval(&args[0])?;
                let n = eval(&args[1])?;
                if s == Value::Null || n == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(s), Some(n)) = (s, n.as_i64()) else {
                    return Err(invalid("REPEAT requires (Text, Int) arguments"));
                };
                if n <= 0 || s.is_empty() {
                    return Ok(Value::text(""));
                }
                let count = usize::try_from(n).unwrap_or(usize::MAX);
                const MAX_REPEAT_BYTES: usize = 1024 * 1024;
                let out_len = count.saturating_mul(s.len());
                if out_len > MAX_REPEAT_BYTES {
                    return Err(invalid("REPEAT result exceeds maximum allowed length"));
                }
                let _guard = reserve_scalar_bytes(rc, out_len)?;
                Ok(Value::text(&s.repeat(count)))
            }
            "LEFT" | "RIGHT" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                let s = eval(&args[0])?;
                let n = eval(&args[1])?;
                if s == Value::Null || n == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(s), Some(n)) = (s, n.as_i64()) else {
                    return Err(invalid(format!("{name} requires (Text, Int) arguments")));
                };
                let out_slice: &str = if n == 0 {
                    ""
                } else if name == "LEFT" {
                    if n > 0 {
                        let take = usize::try_from(n).unwrap_or(usize::MAX);
                        let end = s.char_indices().nth(take).map_or(s.len(), |(i, _)| i);
                        &s[..end]
                    } else {
                        let total = s.chars().count();
                        let drop = usize::try_from(n.unsigned_abs())
                            .unwrap_or(total)
                            .min(total);
                        let keep = total - drop;
                        let end = s.char_indices().nth(keep).map_or(s.len(), |(i, _)| i);
                        &s[..end]
                    }
                } else if n > 0 {
                    let take = usize::try_from(n).unwrap_or(usize::MAX);
                    let start = s
                        .char_indices()
                        .rev()
                        .nth(take.saturating_sub(1))
                        .map_or(0, |(i, _)| i);
                    &s[start..]
                } else {
                    let drop = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
                    let start = s.char_indices().nth(drop).map_or(s.len(), |(i, _)| i);
                    &s[start..]
                };
                let _guard = reserve_scalar_bytes(rc, out_slice.len())?;
                Ok(Value::text(out_slice))
            }
            "REVERSE" => {
                if args.len() != 1 {
                    return Err(invalid("REVERSE requires 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => {
                        let _guard = reserve_scalar_bytes(rc, s.len())?;
                        let rev: String = s.chars().rev().collect();
                        Ok(Value::text(&rev))
                    }
                    other => Err(invalid(format!(
                        "REVERSE requires Text argument, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "REPLACE" => {
                if args.len() != 3 {
                    return Err(invalid("REPLACE requires 3 arguments"));
                }
                let s = eval(&args[0])?;
                let from = eval(&args[1])?;
                let to = eval(&args[2])?;
                if s == Value::Null || from == Value::Null || to == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(s), Value::Text(from), Value::Text(to)) = (s, from, to) else {
                    return Err(invalid("REPLACE requires Text arguments"));
                };
                if from.is_empty() {
                    return Ok(Value::Text(s));
                }
                let out = bounded_replace(rc, s.as_ref(), from.as_ref(), to.as_ref())?;
                Ok(Value::text(&out))
            }
            "CONCAT_WS" => {
                if args.is_empty() {
                    return Err(invalid("CONCAT_WS requires at least 1 argument"));
                }
                let sep = eval(&args[0])?;
                if sep == Value::Null {
                    return Ok(Value::Null);
                }
                let sep_str = format_pg_concat_arg(&sep, rc)?;
                let mut out = String::new();
                let mut guard = Reservation::new(rc);
                let mut has_any = false;
                for arg in &args[1..] {
                    rc.check_cancel()?;
                    let v = eval(arg)?;
                    if v != Value::Null {
                        let piece = format_pg_concat_arg(&v, rc)?;
                        let added = if has_any {
                            sep_str.len().saturating_add(piece.len())
                        } else {
                            piece.len()
                        };
                        let new_len = out.len().saturating_add(added);
                        if new_len > MAX_SCALAR_STRING_BYTES {
                            return Err(invalid(format!(
                                "CONCAT_WS result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
                            )));
                        }
                        guard.grow(added)?;
                        if has_any {
                            out.push_str(&sep_str);
                        }
                        out.push_str(&piece);
                        has_any = true;
                    }
                }
                Ok(Value::text(&out))
            }
            "GREATEST" | "LEAST" => {
                if args.is_empty() {
                    return Err(invalid(format!("{name} requires at least 1 argument")));
                }
                let want = if name == "GREATEST" {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
                let mut best: Option<Value> = None;
                for arg in args {
                    let v = eval(arg)?;
                    if v == Value::Null {
                        continue;
                    }
                    match &best {
                        None => best = Some(v),
                        Some(cur) => {
                            let ord = safe_sql_cmp(&v, cur, rc.time_zone())?.ok_or_else(|| {
                                invalid(format!("{name} arguments are not comparable"))
                            })?;
                            if ord == want {
                                best = Some(v);
                            }
                        }
                    }
                }
                Ok(best.unwrap_or(Value::Null))
            }
            "SUBSTR" | "SUBSTRING" => {
                if args.len() != 2 && args.len() != 3 {
                    return Err(invalid(format!("{name} requires 2 or 3 arguments")));
                }
                let s = eval(&args[0])?;
                let start = eval(&args[1])?;
                let len = if args.len() == 3 {
                    Some(eval(&args[2])?)
                } else {
                    None
                };
                if s == Value::Null || start == Value::Null || len == Some(Value::Null) {
                    return Ok(Value::Null);
                }
                let Value::Text(text) = s else {
                    return Err(invalid(format!("{name} first argument must be Text")));
                };
                let Some(start_i) = start.as_i64() else {
                    return Err(invalid(format!("{name} start argument must be integer")));
                };
                // 1-based SQL indexing (PostgreSQL/SQLite): start <= 0 begins before character 1, so
                // any explicit length consumes positions [start, start + len - 1] intersected with
                // [1, char_count]. Slice `&str` directly via `char_indices` with zero intermediate
                // `Vec<char>` allocation.
                let (begin_char, end_char_opt): (usize, Option<usize>) = if start_i <= 0 {
                    match len {
                        None => (0, None),
                        Some(v) if v.as_i64().is_some() => {
                            let n = v.as_i64().expect("checked integer");
                            let end_1based = i128::from(start_i) + i128::from(n) - 1;
                            if end_1based <= 0 {
                                return Ok(Value::text(""));
                            }
                            (0, usize::try_from(end_1based).ok())
                        }
                        Some(_) => {
                            return Err(invalid(format!("{name} length argument must be integer")));
                        }
                    }
                } else {
                    let Some(begin) = usize::try_from(start_i - 1).ok() else {
                        return Ok(Value::text(""));
                    };
                    match len {
                        None => (begin, None),
                        Some(v) if v.as_i64().is_some() => {
                            let n = v.as_i64().expect("checked integer");
                            if n <= 0 {
                                return Ok(Value::text(""));
                            }
                            let end = usize::try_from(n)
                                .ok()
                                .and_then(|take| begin.checked_add(take));
                            (begin, end)
                        }
                        Some(_) => {
                            return Err(invalid(format!("{name} length argument must be integer")));
                        }
                    }
                };
                let mut start_byte: Option<usize> = (begin_char == 0).then_some(0);
                let mut end_byte: usize = text.len();
                if begin_char > 0 || end_char_opt.is_some() {
                    for (idx, (b_idx, _)) in text.char_indices().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        if idx == begin_char {
                            start_byte = Some(b_idx);
                            if end_char_opt.is_none() {
                                break;
                            }
                        }
                        if end_char_opt == Some(idx) {
                            end_byte = b_idx;
                            break;
                        }
                    }
                }
                let Some(sb) = start_byte else {
                    return Ok(Value::text(""));
                };
                let eb = end_byte.max(sb);
                Ok(Value::text(&text[sb..eb]))
            }
            "JSON_EXTRACT" | "JSON_TEXT" | "JSON_FIELD" | "JSON_FIELD_TEXT" | "JSON_INT"
            | "JSON_FLOAT" | "JSON_BOOL" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires exactly 2 arguments")));
                }
                let doc = eval(&args[0])?;
                let path = eval(&args[1])?;
                if doc == Value::Null || path == Value::Null {
                    return Ok(Value::Null);
                }
                let Value::Json(j) = doc else {
                    return Err(invalid(format!(
                        "{name} first argument must be Json, found {:?}",
                        value_data_type(&doc)
                    )));
                };
                match path {
                    Value::Text(p) => match name {
                        "JSON_EXTRACT" => json_extract_raw(&j, &p),
                        "JSON_TEXT" => json_extract_text(&j, &p),
                        "JSON_FIELD" => json_field_raw(&j, &p),
                        "JSON_FIELD_TEXT" => json_field_text(&j, &p),
                        "JSON_INT" => json_extract_i64(&j, &p),
                        "JSON_FLOAT" => json_extract_f64(&j, &p),
                        "JSON_BOOL" => json_extract_bool(&j, &p),
                        _ => unreachable!(),
                    },
                    v if v.as_i64().is_some() => {
                        let idx = v.as_i64().expect("checked integer");
                        match name {
                            "JSON_EXTRACT" | "JSON_FIELD" => json_extract_index_raw(&j, idx),
                            "JSON_TEXT" | "JSON_FIELD_TEXT" => json_extract_index_text(&j, idx),
                            "JSON_INT" => json_extract_index_i64(&j, idx),
                            "JSON_FLOAT" => json_extract_index_f64(&j, idx),
                            "JSON_BOOL" => json_extract_index_bool(&j, idx),
                            _ => unreachable!(),
                        }
                    }
                    other => Err(invalid(format!(
                        "{name} path argument must be Text or integer, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "CONCAT_OP" => {
                if args.len() != 2 {
                    return Err(invalid("operator || requires exactly 2 operands"));
                }
                let a = eval(&args[0])?;
                let b = eval(&args[1])?;
                if a == Value::Null || b == Value::Null {
                    return Ok(Value::Null);
                }
                if !matches!(a, Value::Text(_)) && !matches!(b, Value::Text(_)) {
                    return Err(invalid(format!(
                        "operator || requires at least one Text operand, found {:?} and {:?}",
                        value_data_type(&a),
                        value_data_type(&b)
                    )));
                }
                let sa = a
                    .try_format_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))?
                    .ok_or_else(|| {
                        invalid(format!(
                            "operator || cannot convert {:?} to Text",
                            value_data_type(&a)
                        ))
                    })?;
                let sb = b
                    .try_format_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))?
                    .ok_or_else(|| {
                        invalid(format!(
                            "operator || cannot convert {:?} to Text",
                            value_data_type(&b)
                        ))
                    })?;
                let out_len = sa.len().saturating_add(sb.len());
                let _guard = reserve_scalar_bytes(rc, out_len)?;
                let mut out = String::with_capacity(out_len);
                out.push_str(&sa);
                out.push_str(&sb);
                Ok(Value::text(&out))
            }
            "CONCAT" => {
                if args.is_empty() {
                    return Err(invalid("CONCAT requires at least 1 argument"));
                }
                let mut guard = Reservation::new(rc);
                let mut out = String::new();
                for a in args {
                    let v = eval(a)?;
                    if v == Value::Null {
                        continue;
                    }
                    let piece = format_pg_concat_arg(&v, rc)?;
                    let next_len = out.len().saturating_add(piece.len());
                    guard.grow(piece.len())?;
                    if next_len > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: next_len,
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    out.push_str(&piece);
                }
                Ok(Value::text(&out))
            }
            _ => {
                matched = false;
                Ok(Value::Null)
            }
        }
    })();
    matched.then_some(res)
}
