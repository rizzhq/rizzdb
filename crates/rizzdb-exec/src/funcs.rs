//! Scalar SQL functions, string/math/JSON/array helpers, and pattern matching (`ADR-0062`).

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    DataType, Error, Result, Value, json_extract_bool, json_extract_f64, json_extract_i64,
    json_extract_index_bool, json_extract_index_f64, json_extract_index_i64,
    json_extract_index_raw, json_extract_index_text, json_extract_raw, json_extract_text,
    json_field_raw, json_field_text,
};

#[inline(never)]
fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

fn value_data_type(v: &Value) -> Option<DataType> {
    rizzdb_core::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Type-checked SQL comparison: `NULL` is `Ok(None)`, incompatible types are an error, and
/// decimals of different scales compare exactly (ADR-0026).
fn safe_sql_cmp(a: &Value, b: &Value) -> Result<Option<Ordering>> {
    a.sql_cmp_mixed(b)
}

/// The scalar functions [`eval_scalar`] implements, sorted (`COALESCE`, which evaluates its
/// arguments lazily, is the evaluator's).
pub const SCALAR_FUNCTIONS: [&str; 108] = [
    "ABS",
    "ARRAY_APPEND",
    "ARRAY_CAT",
    "ARRAY_LENGTH",
    "ARRAY_LOWER",
    "ARRAY_NDIMS",
    "ARRAY_POSITION",
    "ARRAY_PREPEND",
    "ARRAY_TO_STRING",
    "ARRAY_UPPER",
    "BTRIM",
    "CARDINALITY",
    "CEIL",
    "CEILING",
    "CHARACTER_LENGTH",
    "CHAR_LENGTH",
    "COL_DESCRIPTION",
    "CONCAT",
    "CONCAT_OP",
    "CONCAT_WS",
    "CURRENT_DATABASE",
    "CURRENT_DATE",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "CURRENT_SETTING",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DATE_PART",
    "DATE_TRUNC",
    "EXP",
    "EXTRACT",
    "FLOOR",
    "FORMAT_TYPE",
    "GEN_RANDOM_UUID",
    "GREATEST",
    "IS_DISTINCT_FROM",
    "IS_NOT_DISTINCT_FROM",
    "JSONB_BUILD_OBJECT",
    "JSON_BOOL",
    "JSON_BUILD_OBJECT",
    "JSON_EXTRACT",
    "JSON_FIELD",
    "JSON_FIELD_TEXT",
    "JSON_FLOAT",
    "JSON_INT",
    "JSON_TEXT",
    "LEAST",
    "LEFT",
    "LENGTH",
    "LN",
    "LOWER",
    "LTRIM",
    "MOD",
    "NOW",
    "NULLIF",
    "OBJ_DESCRIPTION",
    "OCTET_LENGTH",
    "PG_ANY_EQ",
    "PG_ARRAY",
    "PG_ARRAY_INDEX",
    "PG_ARRAY_SUBQUERY",
    "PG_BACKEND_PID",
    "PG_BETWEEN",
    "PG_CMP_ALL_ARRAY",
    "PG_CMP_ALL_LIST",
    "PG_CMP_ANY_ARRAY",
    "PG_CMP_ANY_LIST",
    "PG_COLLATION_IS_VISIBLE",
    "PG_ENCODING_TO_CHAR",
    "PG_GET_EXPR",
    "PG_GET_SERIAL_SEQUENCE",
    "PG_GET_STATISTICSOBJDEF_COLUMNS",
    "PG_GET_TRIGGERDEF",
    "PG_GET_USERBYID",
    "PG_ILIKE_ESCAPE",
    "PG_IN_LIST",
    "PG_IS_FALSE",
    "PG_IS_NOT_FALSE",
    "PG_IS_NOT_TRUE",
    "PG_IS_TRUE",
    "PG_LIKE_ESCAPE",
    "PG_PARTITION_ROOT",
    "PG_REGEX_IMATCH",
    "PG_REGEX_MATCH",
    "PG_RELATION_IS_PUBLISHABLE",
    "PG_TABLE_IS_VISIBLE",
    "PG_TYPEOF",
    "PG_TYPE_IS_VISIBLE",
    "POSITION",
    "POW",
    "POWER",
    "QUOTE_IDENT",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "ROUND",
    "RTRIM",
    "SESSION_USER",
    "SQRT",
    "STRING_TO_ARRAY",
    "STRPOS",
    "SUBSTR",
    "SUBSTRING",
    "TO_REGTYPE",
    "TRIM",
    "UPPER",
    "VERSION",
];

/// Whether [`eval_scalar`] implements `name`.
#[must_use]
pub fn is_scalar(name: &str) -> bool {
    SCALAR_FUNCTIONS.binary_search(&name).is_ok()
}

/// The functions that read the system catalog: the old engine evaluates them itself, and the
/// new engine leaves a statement calling one uncovered until system tables are its scan
/// sources.
pub const CATALOG_FUNCTIONS: [&str; 14] = [
    "PG_GET_CONSTRAINTDEF",
    "PG_GET_INDEXDEF",
    "PG_REGCLASS",
    "TO_REGCLASS",
    "TO_REGNAMESPACE",
    "PG_PARTITION_ANCESTORS",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "PG_TABLE_IS_VISIBLE",
    "PG_GET_SERIAL_SEQUENCE",
    "NEXTVAL",
    "CURRVAL",
    "SETVAL",
    "LASTVAL",
];

/// Evaluates the scalar function `name` on argument values: one implementation per function
/// for both engines. Memory, cancellation and the statement time come from `rc` (ADR-0080).
///
/// # Errors
///
/// The function's SQL error, `MemoryBudgetExceeded` or the cancel reason.
pub fn eval_scalar(name: &str, args: &[Value], rc: &dyn Resources) -> Result<Value> {
    let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
    match name {
        "NULLIF" => {
            if args.len() != 2 {
                return Err(invalid("NULLIF requires exactly 2 arguments"));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            if safe_sql_cmp(&a, &b)? == Some(Ordering::Equal) {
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
                    let _guard = reserve_scalar_bytes(rc, s.len())?;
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
            let mut non_ascii: std::collections::HashSet<char> = std::collections::HashSet::new();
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
                _ => safe_sql_cmp(&a, &b)? != Some(Ordering::Equal),
            };
            Ok(Value::Bool(if name == "IS_NOT_DISTINCT_FROM" {
                !distinct
            } else {
                distinct
            }))
        }
        "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires 1 argument")));
            }
            let v = eval(&args[0])?;
            let res = match v {
                Value::Bool(b) => match name {
                    "PG_IS_TRUE" => b,
                    "PG_IS_NOT_TRUE" => !b,
                    "PG_IS_FALSE" => !b,
                    _ => b,
                },
                Value::Null => matches!(name, "PG_IS_NOT_TRUE" | "PG_IS_NOT_FALSE"),
                other => {
                    return Err(invalid(format!(
                        "IS TRUE/FALSE requires Bool operand, found {:?}",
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
            let ge = if v == Value::Null || lo == Value::Null {
                None
            } else {
                Some(matches!(
                    safe_sql_cmp(&v, &lo)?,
                    Some(Ordering::Greater | Ordering::Equal)
                ))
            };
            let le = if v == Value::Null || hi == Value::Null {
                None
            } else {
                Some(matches!(
                    safe_sql_cmp(&v, &hi)?,
                    Some(Ordering::Less | Ordering::Equal)
                ))
            };
            Ok(match (ge, le) {
                (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                (Some(true), Some(true)) => Value::Bool(true),
                _ => Value::Null,
            })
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
                } else if safe_sql_cmp(&lhs, &rv)? == Some(Ordering::Equal) {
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
                let matched = match safe_sql_cmp(&lhs, &rv)? {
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
            let sep_str = format_pg_concat_arg(&sep)?;
            let mut out = String::new();
            let mut guard = Reservation::new(rc);
            let mut has_any = false;
            for arg in &args[1..] {
                rc.check_cancel()?;
                let v = eval(arg)?;
                if v != Value::Null {
                    let piece = format_pg_concat_arg(&v)?;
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
                        let ord = safe_sql_cmp(&v, cur)?.ok_or_else(|| {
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
            let sa = a.format_text().ok_or_else(|| {
                invalid(format!(
                    "operator || cannot convert {:?} to Text",
                    value_data_type(&a)
                ))
            })?;
            let sb = b.format_text().ok_or_else(|| {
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
                let piece = format_pg_concat_arg(&v)?;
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
        "MOD" => {
            if args.len() != 2 {
                return Err(invalid("MOD requires exactly 2 arguments"));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            Value::eval_numeric_arith(rizzdb_core::NumericOp::Rem, a, b)
        }
        "ROUND" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(invalid("ROUND requires 1 or 2 arguments"));
            }
            let v = eval(&args[0])?;
            let digits = if args.len() == 2 {
                match eval(&args[1])? {
                    Value::Null => return Ok(Value::Null),
                    d if d.as_i64().is_some() => d.as_i64().expect("checked integer"),
                    other => {
                        return Err(invalid(format!(
                            "ROUND second argument must be integer, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                }
            } else {
                0
            };
            v.eval_round(digits)
        }
        "FLOOR" => {
            if args.len() != 1 {
                return Err(invalid("FLOOR requires exactly 1 argument"));
            }
            eval(&args[0])?.eval_floor()
        }
        "CEIL" | "CEILING" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires exactly 1 argument")));
            }
            eval(&args[0])?.eval_ceil()
        }
        "SQRT" => {
            if args.len() != 1 {
                return Err(invalid("SQRT requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            if x < 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message: "cannot take square root of a negative number".to_owned(),
                });
            }
            Ok(Value::float(x.sqrt()))
        }
        "POWER" | "POW" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            let Some(base) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            let Some(exp) = eval_math_f64(eval(&args[1])?)? else {
                return Ok(Value::Null);
            };
            if base == 0.0 && exp < 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message: "zero raised to a negative power is undefined".to_owned(),
                });
            }
            if base < 0.0 && exp.is_finite() && exp.fract() != 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message:
                        "a negative number raised to a non-integer power yields a complex result"
                            .to_owned(),
                });
            }
            let out = base.powf(exp);
            if base.is_finite() && exp.is_finite() && !out.is_finite() {
                return Err(Error::NumericOverflow);
            }
            Ok(Value::float(out))
        }
        "EXP" => {
            if args.len() != 1 {
                return Err(invalid("EXP requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            let out = x.exp();
            if x.is_finite() && !out.is_finite() {
                return Err(Error::NumericOverflow);
            }
            Ok(Value::float(out))
        }
        "LN" => {
            if args.len() != 1 {
                return Err(invalid("LN requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            if x <= 0.0 {
                return Err(Error::InvalidArgumentForLogarithm {
                    message: "cannot take logarithm of zero or a negative number".to_owned(),
                });
            }
            Ok(Value::float(x.ln()))
        }
        "CURRENT_TIMESTAMP" => {
            if args.len() > 1 {
                return Err(invalid("CURRENT_TIMESTAMP accepts at most 1 argument"));
            }
            let mut micros = rc.statement_micros();
            if let Some(arg) = args.first() {
                let prec = match eval(arg)? {
                    v if v.as_i64().is_some_and(|p| (0..=6).contains(&p)) => {
                        v.as_i64().expect("checked integer") as u32
                    }
                    other => {
                        return Err(invalid(format!(
                            "CURRENT_TIMESTAMP precision must be integer 0..=6, found {other:?}"
                        )));
                    }
                };
                if prec < 6 {
                    let step = 10_i64.pow(6 - prec);
                    micros = micros.div_euclid(step) * step;
                }
            }
            Value::from_utc_micros(micros)
        }
        "NOW" => {
            if !args.is_empty() {
                return Err(invalid("NOW takes no arguments"));
            }
            Value::from_utc_micros(rc.statement_micros())
        }
        "GEN_RANDOM_UUID" => {
            if !args.is_empty() {
                return Err(invalid("GEN_RANDOM_UUID takes no arguments"));
            }
            let hi = rc.random_u64().to_be_bytes();
            let lo = rc.random_u64().to_be_bytes();
            let mut bytes = [0u8; 16];
            bytes[..8].copy_from_slice(&hi);
            bytes[8..].copy_from_slice(&lo);
            bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
            bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122/9562 variant
            Ok(Value::Uuid(bytes))
        }
        "CURRENT_DATE" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_DATE takes no arguments"));
            }
            Value::date_from_utc_micros(rc.statement_micros())
        }
        "DATE_TRUNC" => {
            if args.len() != 2 {
                return Err(invalid("DATE_TRUNC requires exactly 2 arguments"));
            }
            let field = eval(&args[0])?;
            let source = eval(&args[1])?;
            if field == Value::Null || source == Value::Null {
                return Ok(Value::Null);
            }
            let Value::Text(field_str) = field else {
                return Err(invalid(format!(
                    "DATE_TRUNC field must be Text, found {:?}",
                    value_data_type(&field)
                )));
            };
            source.eval_date_trunc(&field_str)
        }
        "EXTRACT" | "DATE_PART" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            let field = eval(&args[0])?;
            let source = eval(&args[1])?;
            if field == Value::Null || source == Value::Null {
                return Ok(Value::Null);
            }
            let Value::Text(field_str) = field else {
                return Err(invalid(format!(
                    "{name} field must be Text, found {:?}",
                    value_data_type(&field)
                )));
            };
            source.eval_extract(&field_str)
        }
        "VERSION" => {
            if !args.is_empty() {
                return Err(invalid("VERSION takes no arguments"));
            }
            Ok(Value::text("PostgreSQL 19.0 (RizzDB)"))
        }
        "CURRENT_DATABASE" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_DATABASE takes no arguments"));
            }
            Ok(Value::text("rizzdb"))
        }
        "CURRENT_SCHEMA" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_SCHEMA takes no arguments"));
            }
            Ok(Value::text("public"))
        }
        "CURRENT_SCHEMAS" => {
            if args.len() != 1 {
                return Err(invalid("CURRENT_SCHEMAS requires 1 boolean argument"));
            }
            let include_implicit = match eval(&args[0])? {
                Value::Bool(b) => b,
                Value::Null => return Ok(Value::Null),
                other => {
                    return Err(invalid(format!(
                        "CURRENT_SCHEMAS expects Bool, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            let vals: Vec<Value> = if include_implicit {
                vec![Value::text("pg_catalog"), Value::text("public")]
            } else {
                vec![Value::text("public")]
            };
            Ok(Value::Array(rizzdb_core::ArrayVal::from_1d(
                rizzdb_core::ArrayElemType::Text,
                &vals,
            )?))
        }
        "CURRENT_USER" | "SESSION_USER" => {
            if !args.is_empty() {
                return Err(invalid(format!("{name} takes no arguments")));
            }
            Ok(Value::text("rizzdb"))
        }
        "PG_BACKEND_PID" => {
            if !args.is_empty() {
                return Err(invalid("PG_BACKEND_PID takes no arguments"));
            }
            Ok(Value::Int64(i64::from(std::process::id())))
        }
        "PG_TABLE_IS_VISIBLE" | "PG_TYPE_IS_VISIBLE" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires 1 argument")));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::Bool(true)),
            }
        }
        "PG_GET_USERBYID" => {
            if args.len() != 1 {
                return Err(invalid("PG_GET_USERBYID requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::text("rizzdb")),
            }
        }
        "FORMAT_TYPE" => {
            if args.len() != 2 {
                return Err(invalid("FORMAT_TYPE requires 2 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                Value::Text(s) => s
                    .parse::<i64>()
                    .map_err(|_| invalid(format!("invalid type oid {s:?}")))?,
                other => {
                    return Err(invalid(format!(
                        "FORMAT_TYPE expects integer oid, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            let typmod = match eval(&args[1])? {
                Value::Null => -1,
                v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                Value::Text(s) => s.parse::<i64>().unwrap_or(-1),
                other => {
                    return Err(invalid(format!(
                        "FORMAT_TYPE expects integer typmod, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            Ok(Value::text(&DataType::format_pg_type_oid(oid, typmod)))
        }
        "PG_TYPEOF" => {
            if args.len() != 2 {
                return Err(invalid("pg_typeof requires exactly 1 argument"));
            }
            // Evaluate the operand so runtime errors such as 1/0 are still raised,
            // matching PostgreSQL's strict evaluation of pg_typeof(expr).
            let _ = eval(&args[0])?;
            eval(&args[1])
        }
        "PG_GET_EXPR" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("PG_GET_EXPR requires 2 or 3 arguments"));
            }
            let expr_val = eval(&args[0])?;
            let _ = eval(&args[1])?;
            if let Some(a2) = args.get(2) {
                let _ = eval(a2)?;
            }
            match expr_val {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Text(s)),
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "OBJ_DESCRIPTION" | "COL_DESCRIPTION" | "PG_GET_SERIAL_SEQUENCE" => {
            for a in args {
                let _ = eval(a)?;
            }
            Ok(Value::Null)
        }
        "PG_ENCODING_TO_CHAR" => {
            if args.len() != 1 {
                return Err(invalid("PG_ENCODING_TO_CHAR requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::text("UTF8")),
            }
        }
        "QUOTE_IDENT" => {
            if args.len() != 1 {
                return Err(invalid("QUOTE_IDENT requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let simple = !s.is_empty()
                        && s.bytes().enumerate().all(|(i, b)| {
                            b.is_ascii_lowercase() || b == b'_' || (i > 0 && b.is_ascii_digit())
                        });
                    if simple {
                        Ok(Value::Text(s))
                    } else {
                        let quotes = s.bytes().filter(|&b| b == b'"').count();
                        let out_len = s.len().saturating_add(quotes).saturating_add(2);
                        let _guard = reserve_scalar_bytes(rc, out_len)?;
                        let mut out = String::with_capacity(out_len);
                        out.push('"');
                        for ch in s.chars() {
                            if ch == '"' {
                                out.push_str("\"\"");
                            } else {
                                out.push(ch);
                            }
                        }
                        out.push('"');
                        Ok(Value::text(&out))
                    }
                }
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "CURRENT_SETTING" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("CURRENT_SETTING requires 1 or 2 arguments"));
            }
            let key = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Text(s) => s.to_ascii_lowercase(),
                other => {
                    return Err(invalid(format!(
                        "CURRENT_SETTING expects Text, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            let missing_ok = match args.get(1) {
                Some(a) => matches!(eval(a)?, Value::Bool(true)),
                None => false,
            };
            let val = match key.as_str() {
                "server_version" => Some("19.0 (RizzDB)"),
                "server_version_num" => Some("190000"),
                "server_encoding" | "client_encoding" => Some("UTF8"),
                "standard_conforming_strings" => Some("on"),
                "timezone" => Some("UTC"),
                "datestyle" => Some("ISO, MDY"),
                "intervalstyle" => Some("postgres"),
                "search_path" => Some("\"$user\", public"),
                "transaction_isolation" | "default_transaction_isolation" => {
                    Some("repeatable read")
                }
                "transaction_read_only" | "default_transaction_read_only" => Some("off"),
                _ => None,
            };
            match val {
                Some(v) => Ok(Value::text(v)),
                None if missing_ok => Ok(Value::Null),
                None => Err(invalid(format!(
                    "unrecognized configuration parameter {key:?}"
                ))),
            }
        }
        "PG_ARRAY" => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                rc.check_cancel()?;
                vals.push(eval(a)?);
            }
            let elem = infer_array_elem_type(&vals);
            build_pg_array_values(rc, elem, &vals)
        }
        "PG_ARRAY_SUBQUERY" => {
            if args.len() != 1 {
                return Err(invalid("ARRAY(subquery) requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Array(rizzdb_core::ArrayVal::empty(
                    rizzdb_core::ArrayElemType::Text,
                ))),
                other => {
                    let elem = infer_array_elem_type(std::slice::from_ref(&other));
                    build_pg_array_values(rc, elem, &[other])
                }
            }
        }
        "ARRAY_TO_STRING" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("ARRAY_TO_STRING requires 2 or 3 arguments"));
            }
            let arr = eval(&args[0])?;
            let delim = eval(&args[1])?;
            let null_str_val = match args.get(2) {
                Some(a2) => eval(a2)?,
                None => Value::Null,
            };
            if arr == Value::Null || delim == Value::Null {
                return Ok(Value::Null);
            }
            let delim_str = match &delim {
                Value::Text(s) => s.as_ref(),
                other => {
                    return Err(invalid(format!(
                        "ARRAY_TO_STRING delimiter must be Text, found {:?}",
                        value_data_type(other)
                    )));
                }
            };
            let null_replacement: Option<&str> = match &null_str_val {
                Value::Null => None,
                Value::Text(s) => Some(s.as_ref()),
                other => {
                    return Err(invalid(format!(
                        "ARRAY_TO_STRING null_string must be Text, found {:?}",
                        value_data_type(other)
                    )));
                }
            };
            let mut out = String::new();
            let mut guard = Reservation::new(rc);
            let mut first = true;
            let mut push_piece = |piece: &str| -> Result<()> {
                let extra = piece
                    .len()
                    .saturating_add(if first { 0 } else { delim_str.len() });
                let next_len = out.len().saturating_add(extra);
                if next_len > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: next_len,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                guard.grow(extra)?;
                if !first {
                    out.push_str(delim_str);
                }
                out.push_str(piece);
                first = false;
                Ok(())
            };
            match &arr {
                Value::Array(a) => {
                    for (idx, val) in a.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        match val {
                            Value::Null => {
                                if let Some(repl) = null_replacement {
                                    push_piece(repl)?;
                                }
                            }
                            other => {
                                if let Some(s) = other.pg_text() {
                                    push_piece(&s)?;
                                }
                            }
                        }
                    }
                }
                Value::Text(raw) => {
                    let (parsed, _parse_guard) = parse_pg_array_metered(rc, raw)?;
                    for (idx, elem) in parsed.elems.into_iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        match elem {
                            Some(s) => push_piece(&s)?,
                            None => {
                                if let Some(repl) = null_replacement {
                                    push_piece(repl)?;
                                }
                            }
                        }
                    }
                }
                other => {
                    return Ok(Value::text(&other.format_text().unwrap_or_default()));
                }
            }
            Ok(Value::text(&out))
        }
        "PG_ANY_EQ" => {
            if args.len() != 2 {
                return Err(invalid("ANY() requires 2 operands"));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            eval_pg_array_cmp(rc, CmpOp::Eq, false, lhs, rhs)
        }
        "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY" => {
            if args.len() != 3 {
                return Err(invalid(format!("{name} requires 3 operands")));
            }
            let op_val = eval(&args[0])?;
            let Value::Text(tag) = op_val else {
                return Err(invalid(format!("{name} expects operator tag")));
            };
            let op = match tag.as_ref() {
                "=" => CmpOp::Eq,
                "<>" => CmpOp::Ne,
                "<" => CmpOp::Lt,
                "<=" => CmpOp::Le,
                ">" => CmpOp::Gt,
                ">=" => CmpOp::Ge,
                other => return Err(invalid(format!("unknown comparison operator {other:?}"))),
            };
            let lhs = eval(&args[1])?;
            let rhs = eval(&args[2])?;
            eval_pg_array_cmp(rc, op, name == "PG_CMP_ALL_ARRAY", lhs, rhs)
        }
        "PG_REGEX_MATCH" | "PG_REGEX_IMATCH" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires 2 arguments")));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            if lhs == Value::Null || rhs == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(text), Value::Text(pat)) = (lhs, rhs) else {
                return Err(invalid("regex match requires Text operands"));
            };
            let case_insensitive = name == "PG_REGEX_IMATCH";
            Ok(Value::Bool(crate::regex::pg_regex_match(
                rc,
                &text,
                &pat,
                case_insensitive,
            )?))
        }
        "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE" => {
            if args.len() != 3 {
                return Err(invalid(format!("{name} requires 3 arguments")));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            let esc = eval(&args[2])?;
            if lhs == Value::Null || rhs == Value::Null || esc == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(text), Value::Text(pat), Value::Text(esc_s)) = (lhs, rhs, esc) else {
                return Err(invalid("LIKE ESCAPE requires Text operands"));
            };
            let mut esc_chars = esc_s.chars();
            let raw_esc = esc_chars.next();
            if esc_chars.next().is_some() {
                return Err(invalid(
                    "invalid escape string: Escape string must be empty or one character",
                ));
            }
            let ci = name == "PG_ILIKE_ESCAPE";
            let mut work_guard = Reservation::new(rc);
            let est_bytes = text
                .len()
                .saturating_add(pat.len())
                .saturating_mul(std::mem::size_of::<char>() + usize::from(ci) * 2)
                .saturating_add(pat.len().saturating_mul(std::mem::size_of::<LikeToken>()));
            work_guard.grow(est_bytes)?;
            let (t, p, esc_ch): (Vec<char>, Vec<char>, Option<char>) = if ci {
                let folded_esc = raw_esc.and_then(|c| c.to_lowercase().next());
                (
                    text.to_lowercase().chars().collect(),
                    pat.to_lowercase().chars().collect(),
                    folded_esc,
                )
            } else {
                (text.chars().collect(), pat.chars().collect(), raw_esc)
            };
            let matched = like_match_escape(rc, &t, &p, esc_ch)?;
            drop(work_guard);
            Ok(Value::Bool(matched))
        }
        "TO_REGTYPE" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGTYPE requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            let bare = s
                .trim()
                .trim_matches('"')
                .strip_prefix("pg_catalog.")
                .unwrap_or(s.trim().trim_matches('"'));
            let oid = match bare.to_ascii_lowercase().as_str() {
                "bool" | "boolean" => Some(16),
                "bytea" => Some(17),
                "name" => Some(19),
                "int8" | "bigint" => Some(20),
                "int2" | "smallint" => Some(21),
                "int4" | "int" | "integer" => Some(23),
                "text" => Some(25),
                "oid" => Some(26),
                "json" => Some(114),
                "float4" | "real" => Some(700),
                "float8" | "double precision" => Some(701),
                "bpchar" | "char" | "character" => Some(1042),
                "varchar" | "character varying" => Some(1043),
                "date" => Some(1082),
                "timestamp" | "timestamp without time zone" => Some(1114),
                "timestamptz" | "timestamp with time zone" => Some(1184),
                "numeric" | "decimal" => Some(1700),
                "regclass" => Some(2205),
                "regtype" => Some(2206),
                "uuid" => Some(2950),
                "jsonb" => Some(3802),
                _ => None,
            };
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "PG_GET_TRIGGERDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_TRIGGERDEF requires 1 or 2 arguments"));
            }
            for a in args {
                let _ = eval(a)?;
            }
            Ok(Value::Null)
        }
        "PG_COLLATION_IS_VISIBLE" => {
            if args.len() != 1 {
                return Err(invalid("PG_COLLATION_IS_VISIBLE requires 1 argument"));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Bool(true))
        }
        "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
            let (pairs, rem) = args.as_chunks::<2>();
            if !rem.is_empty() {
                return Err(invalid(
                    "JSON_BUILD_OBJECT requires an even number of arguments",
                ));
            }
            let mut guard = Reservation::new(rc);
            let mut out = String::from("{");
            for pair in pairs {
                if out.len() > 1 {
                    out.push(',');
                }
                let k = eval(&pair[0])?;
                let v = eval(&pair[1])?;
                let k_owned;
                let k_str: &str = match &k {
                    Value::Text(s) => s.as_ref(),
                    Value::Null => return Err(invalid("JSON_BUILD_OBJECT key must not be NULL")),
                    other => {
                        k_owned = other.format_text().unwrap_or_default();
                        &k_owned
                    }
                };
                push_json_quoted_checked(rc, &mut out, k_str, &mut guard)?;
                out.push(':');
                match v {
                    Value::Null => push_scalar_str_checked(&mut out, "null", &mut guard)?,
                    Value::Bool(b) => push_scalar_str_checked(
                        &mut out,
                        if b { "true" } else { "false" },
                        &mut guard,
                    )?,
                    Value::Json(j) => push_scalar_str_checked(&mut out, j.as_str(), &mut guard)?,
                    Value::Text(s) => push_json_quoted_checked(rc, &mut out, &s, &mut guard)?,
                    other => {
                        if let Some(num) = other.format_json_number() {
                            push_scalar_str_checked(&mut out, &num, &mut guard)?;
                        } else {
                            let s = other.format_text().unwrap_or_default();
                            push_json_quoted_checked(rc, &mut out, &s, &mut guard)?;
                        }
                    }
                }
            }
            out.push('}');
            let parsed = rizzdb_core::Json::parse(&out).map(Value::Json);
            drop(guard);
            parsed
        }
        "PG_PARTITION_ROOT" => {
            if args.len() != 1 {
                return Err(invalid("PG_PARTITION_ROOT requires 1 argument"));
            }
            // No table is partitioned, and the root of a relation that is neither a partition
            // nor partitioned is NULL.
            let _ = eval(&args[0])?;
            Ok(Value::Null)
        }
        "PG_RELATION_IS_PUBLISHABLE" => {
            if args.len() != 1 {
                return Err(invalid("PG_RELATION_IS_PUBLISHABLE requires 1 argument"));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Bool(false))
        }
        "PG_GET_STATISTICSOBJDEF_COLUMNS" => {
            if args.len() != 1 {
                return Err(invalid(
                    "PG_GET_STATISTICSOBJDEF_COLUMNS requires 1 argument",
                ));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Null)
        }
        "ARRAY_UPPER" | "ARRAY_LOWER" | "ARRAY_LENGTH" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires 2 arguments")));
            }
            let arr = eval(&args[0])?;
            let dim = eval(&args[1])?;
            let Some(d) = dim.as_i64().and_then(|v| i32::try_from(v).ok()) else {
                return Ok(Value::Null);
            };
            let out = match arr {
                Value::Array(a) => match name {
                    "ARRAY_UPPER" => a.dim_upper(d),
                    "ARRAY_LOWER" => a.dim_lower(d),
                    "ARRAY_LENGTH" => a.dim_len(d).and_then(|n| i32::try_from(n).ok()),
                    _ => None,
                },
                Value::Text(raw) => {
                    let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                    match name {
                        "ARRAY_UPPER" => parsed.dim_upper(d),
                        "ARRAY_LOWER" => parsed.dim_lower(d),
                        "ARRAY_LENGTH" => parsed.dim_len(d).and_then(|n| i32::try_from(n).ok()),
                        _ => None,
                    }
                }
                _ => return Ok(Value::Null),
            };
            Ok(out.map_or(Value::Null, Value::Int32))
        }
        "ARRAY_NDIMS" => {
            if args.len() != 1 {
                return Err(invalid("ARRAY_NDIMS requires 1 argument"));
            }
            let nd = match eval(&args[0])? {
                Value::Array(a) => a.ndims(),
                Value::Text(raw) => {
                    let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                    parsed.ndims()
                }
                _ => return Ok(Value::Null),
            };
            if nd == 0 {
                Ok(Value::Null)
            } else {
                Ok(Value::Int32(nd as i32))
            }
        }
        "CARDINALITY" => {
            if args.len() != 1 {
                return Err(invalid("CARDINALITY requires 1 argument"));
            }
            let card = match eval(&args[0])? {
                Value::Array(a) => a.cardinality(),
                Value::Text(raw) => {
                    let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                    parsed.cardinality()
                }
                _ => return Ok(Value::Null),
            };
            let len = i32::try_from(card).map_err(|_| Error::NumericOverflow)?;
            Ok(Value::Int32(len))
        }
        "STRING_TO_ARRAY" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("STRING_TO_ARRAY requires 2 or 3 arguments"));
            }
            let input = eval(&args[0])?;
            let delim = eval(&args[1])?;
            let null_str = match args.get(2) {
                Some(a) => match eval(a)? {
                    Value::Null => None,
                    Value::Text(s) => Some(s.to_string()),
                    other => {
                        return Err(invalid(format!(
                            "STRING_TO_ARRAY null_string must be Text, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                },
                None => None,
            };
            let Value::Text(s) = input else {
                return Ok(Value::Null);
            };
            if s.is_empty() {
                return Ok(Value::Array(rizzdb_core::ArrayVal::empty(
                    rizzdb_core::ArrayElemType::Text,
                )));
            }
            let mut elems: Vec<Value> = Vec::new();
            let mut split_guard = Reservation::new(rc);
            let mut split_bytes = 0usize;
            match delim {
                Value::Null => {
                    for (idx, c) in s.chars().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        let add = std::mem::size_of::<Value>()
                            .saturating_add(c.len_utf8())
                            .saturating_add(16);
                        split_bytes = split_bytes.saturating_add(add);
                        if split_bytes > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: split_bytes,
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        split_guard.grow(add)?;
                        let mut buf = [0u8; 4];
                        let cs = c.encode_utf8(&mut buf);
                        if null_str.as_deref() == Some(cs) {
                            elems.push(Value::Null);
                        } else {
                            elems.push(Value::text(cs));
                        }
                    }
                }
                Value::Text(d) if d.is_empty() => {
                    let add = std::mem::size_of::<Value>().saturating_add(s.len());
                    split_guard.grow(add)?;
                    let v = if null_str.as_deref() == Some(s.as_ref()) {
                        Value::Null
                    } else {
                        Value::Text(s.clone())
                    };
                    elems.push(v);
                }
                Value::Text(d) => {
                    for (idx, part) in s.split(d.as_ref()).enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        let add = std::mem::size_of::<Value>()
                            .saturating_add(part.len())
                            .saturating_add(16);
                        split_bytes = split_bytes.saturating_add(add);
                        if split_bytes > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: split_bytes,
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        split_guard.grow(add)?;
                        if null_str.as_deref() == Some(part) {
                            elems.push(Value::Null);
                        } else {
                            elems.push(Value::text(part));
                        }
                    }
                }
                other => {
                    return Err(invalid(format!(
                        "STRING_TO_ARRAY delimiter must be Text, found {:?}",
                        value_data_type(&other)
                    )));
                }
            }
            drop(split_guard);
            build_pg_array_values(rc, rizzdb_core::ArrayElemType::Text, &elems)
        }
        "ARRAY_APPEND" => {
            if args.len() != 2 {
                return Err(invalid("ARRAY_APPEND requires 2 arguments"));
            }
            let arr_val = eval(&args[0])?;
            let elem_val = eval(&args[1])?;
            match arr_val {
                Value::Null => {
                    let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                    build_pg_array_values(rc, elem, &[elem_val])
                }
                Value::Array(a) => {
                    if a.ndims() > 1 {
                        return Err(invalid(
                            "ARRAY_APPEND is only supported on 1-dimensional arrays",
                        ));
                    }
                    let elem = a.elem_type();
                    let lb = a.dim_lower(1).unwrap_or(1);
                    let target_dt = elem.to_data_type();
                    let coerced = if elem_val == Value::Null || target_dt.admits(&elem_val) {
                        elem_val
                    } else {
                        rizzdb_core::CastRegistry::cast_scalar(elem_val, target_dt)?
                    };
                    let est = a
                        .byte_len()
                        .saturating_add(coerced.heap_bytes())
                        .saturating_add(
                            a.cardinality().saturating_mul(std::mem::size_of::<Value>()),
                        )
                        .saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    let mut vals = Vec::with_capacity((a.cardinality() + 1).min(1 << 16));
                    for (idx, v) in a.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        vals.push(v);
                    }
                    vals.push(coerced);
                    let res =
                        rizzdb_core::ArrayVal::from_values(elem, &[vals.len()], &[lb], &vals)?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                Value::Text(raw) => {
                    let (mut parsed, _parse_guard) = parse_pg_array_metered(rc, &raw)?;
                    if parsed.dims.len() > 1 {
                        return Err(invalid(
                            "ARRAY_APPEND is only supported on 1-dimensional arrays",
                        ));
                    }
                    let elem_opt = match &elem_val {
                        Value::Null => None,
                        Value::Text(s) => Some(s.to_string()),
                        other => other.pg_text(),
                    };
                    let est = raw
                        .len()
                        .saturating_add(elem_opt.as_ref().map_or(0, String::len))
                        .saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    if parsed.dims.is_empty() {
                        parsed.dims.push(1);
                        parsed.lower_bounds.push(1);
                    } else {
                        parsed.dims[0] += 1;
                    }
                    parsed.elems.push(elem_opt);
                    let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                    let res = rizzdb_core::ArrayVal::from_pg_array(elem, &parsed)?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                other => Err(invalid(format!(
                    "ARRAY_APPEND expects an array, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "ARRAY_PREPEND" => {
            if args.len() != 2 {
                return Err(invalid("ARRAY_PREPEND requires 2 arguments"));
            }
            let elem_val = eval(&args[0])?;
            let arr_val = eval(&args[1])?;
            match arr_val {
                Value::Null => {
                    let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                    build_pg_array_values(rc, elem, &[elem_val])
                }
                Value::Array(a) => {
                    if a.ndims() > 1 {
                        return Err(invalid(
                            "ARRAY_PREPEND is only supported on 1-dimensional arrays",
                        ));
                    }
                    let elem = a.elem_type();
                    let lb = a.dim_lower(1).unwrap_or(1);
                    let target_dt = elem.to_data_type();
                    let coerced = if elem_val == Value::Null || target_dt.admits(&elem_val) {
                        elem_val
                    } else {
                        rizzdb_core::CastRegistry::cast_scalar(elem_val, target_dt)?
                    };
                    let est = a
                        .byte_len()
                        .saturating_add(coerced.heap_bytes())
                        .saturating_add(
                            a.cardinality().saturating_mul(std::mem::size_of::<Value>()),
                        )
                        .saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    let mut vals = Vec::with_capacity((a.cardinality() + 1).min(1 << 16));
                    vals.push(coerced);
                    for (idx, v) in a.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        vals.push(v);
                    }
                    let res =
                        rizzdb_core::ArrayVal::from_values(elem, &[vals.len()], &[lb], &vals)?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                Value::Text(raw) => {
                    let (mut parsed, _parse_guard) = parse_pg_array_metered(rc, &raw)?;
                    if parsed.dims.len() > 1 {
                        return Err(invalid(
                            "ARRAY_PREPEND is only supported on 1-dimensional arrays",
                        ));
                    }
                    let elem_opt = match &elem_val {
                        Value::Null => None,
                        Value::Text(s) => Some(s.to_string()),
                        other => other.pg_text(),
                    };
                    let est = raw
                        .len()
                        .saturating_add(elem_opt.as_ref().map_or(0, String::len))
                        .saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    if parsed.dims.is_empty() {
                        parsed.dims.push(1);
                        parsed.lower_bounds.push(1);
                    } else {
                        parsed.dims[0] += 1;
                    }
                    parsed.elems.insert(0, elem_opt);
                    let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                    let res = rizzdb_core::ArrayVal::from_pg_array(elem, &parsed)?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                other => Err(invalid(format!(
                    "ARRAY_PREPEND expects an array, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "ARRAY_CAT" => {
            if args.len() != 2 {
                return Err(invalid("ARRAY_CAT requires 2 arguments"));
            }
            let left = eval(&args[0])?;
            let right = eval(&args[1])?;
            match (left, right) {
                (Value::Null, Value::Null) => Ok(Value::Null),
                (Value::Null, v) | (v, Value::Null) => Ok(v),
                (Value::Array(la), Value::Array(ra)) => {
                    if la.ndims() == 0 {
                        return Ok(Value::Array(ra));
                    }
                    if ra.ndims() == 0 {
                        return Ok(Value::Array(la));
                    }
                    let mut ldims = la.dims();
                    let rdims = ra.dims();
                    if ldims.len() != rdims.len() || ldims[1..] != rdims[1..] {
                        return Err(invalid("cannot concatenate incompatible arrays"));
                    }
                    let total_card = la.cardinality().saturating_add(ra.cardinality());
                    let est = la
                        .byte_len()
                        .saturating_add(ra.byte_len())
                        .saturating_add(total_card.saturating_mul(std::mem::size_of::<Value>()))
                        .saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    let elem = la.elem_type();
                    let target_dt = elem.to_data_type();
                    let lbounds = la.lbounds();
                    ldims[0] += rdims[0];
                    let mut vals = Vec::with_capacity(total_card.min(1 << 16));
                    for (idx, v) in la.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        vals.push(v);
                    }
                    for (idx, v) in ra.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            rc.check_cancel()?;
                        }
                        if v == Value::Null || target_dt.admits(&v) {
                            vals.push(v);
                        } else {
                            vals.push(rizzdb_core::CastRegistry::cast_scalar(v, target_dt)?);
                        }
                    }
                    let res = rizzdb_core::ArrayVal::from_values(elem, &ldims, &lbounds, &vals)?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                (Value::Text(lraw), Value::Text(rraw)) => {
                    let est = lraw.len().saturating_add(rraw.len()).saturating_add(64);
                    let _guard = reserve_scalar_bytes(rc, est)?;
                    let (mut la, _lg) = parse_pg_array_metered(rc, &lraw)?;
                    let (ra, _rg) = parse_pg_array_metered(rc, &rraw)?;
                    if la.dims.is_empty() {
                        let res = rizzdb_core::ArrayVal::from_pg_array(
                            rizzdb_core::ArrayElemType::Text,
                            &ra,
                        )?;
                        return Ok(Value::Array(res));
                    }
                    if ra.dims.is_empty() {
                        let res = rizzdb_core::ArrayVal::from_pg_array(
                            rizzdb_core::ArrayElemType::Text,
                            &la,
                        )?;
                        return Ok(Value::Array(res));
                    }
                    if la.dims.len() != ra.dims.len() || la.dims[1..] != ra.dims[1..] {
                        return Err(invalid("cannot concatenate incompatible arrays"));
                    }
                    la.dims[0] += ra.dims[0];
                    la.elems.extend(ra.elems);
                    let res = rizzdb_core::ArrayVal::from_pg_array(
                        rizzdb_core::ArrayElemType::Text,
                        &la,
                    )?;
                    if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: res.byte_len(),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    Ok(Value::Array(res))
                }
                _ => Err(invalid("ARRAY_CAT expects array arguments")),
            }
        }
        "ARRAY_POSITION" => eval_array_position(args, None, rc),
        "PG_ARRAY_INDEX" => {
            if args.len() != 2 {
                return Err(invalid("array subscript requires 2 operands"));
            }
            let arr = eval(&args[0])?;
            let idx = eval(&args[1])?;
            let Some(idx) = idx.as_i64().and_then(|i| i32::try_from(i).ok()) else {
                return Ok(Value::Null);
            };
            match arr {
                Value::Array(a) => a.subscript(&[idx]),
                Value::Text(raw) => eval_array_subscript_text(rc, &raw, DataType::Text, idx),
                _ => Ok(Value::Null),
            }
        }
        "STRING_AGG" | "STRING_AGG_DISTINCT" => Err(invalid(
            "aggregate function STRING_AGG is not allowed in this clause",
        )),
        _ => Err(invalid(format!("unknown scalar function {name:?}"))),
    }
}

/// Evaluates `raw[idx]` on a text-encoded PostgreSQL array using metered, cancellable parsing
/// (single parse via [`parse_pg_array_metered`]).
pub(crate) fn eval_array_subscript_text(
    rc: &dyn Resources,
    raw: &str,
    elem_dt: DataType,
    idx: i32,
) -> Result<Value> {
    let (parsed, _guard) = parse_pg_array_metered(rc, raw)?;
    parsed.subscript_1d(elem_dt, idx)
}

/// Evaluates `ARRAY_POSITION(arr, target [, start])` using typed SQL equality when `elem_dt` is
/// known (handling `TIMESTAMPTZ[]`, mixed-scale `NUMERIC[]`, and cross-numeric matches) and
/// checked start-bound arithmetic.
pub(crate) fn eval_array_position(
    args: &[Value],
    elem_dt: Option<DataType>,
    rc: &dyn Resources,
) -> Result<Value> {
    if !(2..=3).contains(&args.len()) {
        return Err(invalid("ARRAY_POSITION requires 2 or 3 arguments"));
    }
    let start = match args.get(2) {
        Some(a) => match a.as_i64() {
            Some(v) => Some(v),
            None => return Ok(Value::Null),
        },
        None => None,
    };
    if let Value::Array(a) = &args[0] {
        if a.ndims() == 0 {
            return Ok(Value::Null);
        }
        if a.ndims() != 1 {
            return Err(invalid(
                "searching for elements in multidimensional arrays is not supported",
            ));
        }
        let lb = i64::from(a.dim_lower(1).unwrap_or(1));
        let start_idx = match start {
            Some(s) if s > lb => match s.checked_sub(lb).and_then(|d| usize::try_from(d).ok()) {
                Some(idx) => idx,
                None => return Ok(Value::Null),
            },
            _ => 0,
        };
        let target = &args[1];
        if *target == Value::Null {
            for (i, elem) in a.iter().enumerate().skip(start_idx) {
                if (i & 0x3ff) == 0 {
                    rc.check_cancel()?;
                }
                if elem == Value::Null {
                    let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                    return Ok(Value::Int32(pos));
                }
            }
            return Ok(Value::Null);
        }
        let dt = elem_dt.unwrap_or_else(|| a.elem_type().to_data_type());
        let target_val = match target {
            Value::Text(s) if dt != DataType::Text => dt.parse_array_element(s)?,
            other => other.clone(),
        };
        for (i, elem) in a.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if elem != Value::Null && safe_sql_cmp(&elem, &target_val)? == Some(Ordering::Equal) {
                let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                return Ok(Value::Int32(pos));
            }
        }
        return Ok(Value::Null);
    }
    let Value::Text(raw) = &args[0] else {
        return Ok(Value::Null);
    };
    let (parsed, _guard) = parse_pg_array_metered(rc, raw)?;
    if parsed.dims.is_empty() {
        return Ok(Value::Null);
    }
    if parsed.dims.len() != 1 {
        return Err(invalid(
            "searching for elements in multidimensional arrays is not supported",
        ));
    }
    let lb = i64::from(parsed.lower_bounds[0]);
    let start_idx = match start {
        Some(s) if s > lb => match s.checked_sub(lb).and_then(|d| usize::try_from(d).ok()) {
            Some(idx) => idx,
            None => return Ok(Value::Null),
        },
        _ => 0,
    };
    let target = &args[1];
    if *target == Value::Null {
        for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if elem.is_none() {
                let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                return Ok(Value::Int32(pos));
            }
        }
        return Ok(Value::Null);
    }
    if let Some(dt) = elem_dt {
        let target_val = match target {
            Value::Text(s) if dt != DataType::Text => dt.parse_array_element(s)?,
            other => other.clone(),
        };
        for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if let Some(s) = elem {
                let elem_val = dt.parse_array_element(s)?;
                if safe_sql_cmp(&elem_val, &target_val)? == Some(Ordering::Equal) {
                    let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                    return Ok(Value::Int32(pos));
                }
            }
        }
        return Ok(Value::Null);
    }
    let target_opt = match target {
        Value::Null => None,
        Value::Text(s) => Some(s.to_string()),
        other => other.pg_text(),
    };
    for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
        if (i & 0x3ff) == 0 {
            rc.check_cancel()?;
        }
        if elem == &target_opt {
            let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
            return Ok(Value::Int32(pos));
        }
    }
    Ok(Value::Null)
}

/// Hard ceiling on a single dynamically constructed scalar string/array/JSON result.
pub const MAX_SCALAR_STRING_BYTES: usize = 16 * 1024 * 1024;

/// Checks cancellation, enforces both the active [`QueryMemoryPool`] and the per-value
/// hard ceiling before allocating a dynamically constructed scalar string/buffer, and returns
/// a guard that refunds transient bytes once the intermediate buffer is dropped.
fn reserve_scalar_bytes(rc: &dyn Resources, bytes: usize) -> Result<Reservation<'_>> {
    rc.check_cancel()?;
    let mut guard = Reservation::new(rc);
    guard.grow(bytes)?;
    if bytes > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: bytes,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    Ok(guard)
}

/// Infers an [`rizzdb_core::ArrayElemType`] from the first non-null value in `values`
/// (defaulting to [`rizzdb_core::ArrayElemType::Text`]).
pub(crate) fn infer_array_elem_type(values: &[Value]) -> rizzdb_core::ArrayElemType {
    values
        .iter()
        .find_map(|v| {
            if *v == Value::Null {
                None
            } else {
                DataType::of_literal(v).and_then(rizzdb_core::ArrayElemType::from_data_type)
            }
        })
        .unwrap_or(rizzdb_core::ArrayElemType::Text)
}

/// Builds a typed 1D [`Value::Array`] with cooperative cancellation and `QueryMemoryPool` +
/// `MAX_SCALAR_STRING_BYTES` enforcement.
pub(crate) fn build_pg_array_values(
    rc: &dyn Resources,
    elem: rizzdb_core::ArrayElemType,
    values: &[Value],
) -> Result<Value> {
    let target_dt = elem.to_data_type();
    let mut coerced = Vec::with_capacity(values.len());
    let mut est_bytes = 12usize;
    let mut guard = Reservation::new(rc);
    for (idx, val) in values.iter().enumerate() {
        if (idx & 255) == 0 {
            rc.check_cancel()?;
        }
        let v = if *val == Value::Null || target_dt.admits(val) {
            val.clone()
        } else {
            rizzdb_core::CastRegistry::cast_scalar(val.clone(), target_dt)?
        };
        let added = rizzdb_core::query_memory::value_bytes(&v).max(8);
        est_bytes = est_bytes.saturating_add(added);
        if est_bytes > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.grow(added)?;
        coerced.push(v);
    }
    let arr = rizzdb_core::ArrayVal::from_1d(elem, &coerced)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(invalid(format!(
            "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
        )));
    }
    Ok(Value::Array(arr))
}

/// Builds a multidimensional [`Value::Array`] by stacking rectangular sub-arrays.
pub(crate) fn build_multidim_array(
    rc: &dyn Resources,
    elem: rizzdb_core::ArrayElemType,
    values: &[Value],
) -> Result<Value> {
    let target_dt = elem.to_data_type();
    let mut sub_dims: Option<Vec<usize>> = None;
    let mut sub_lbounds: Option<Vec<i32>> = None;
    let mut flat: Vec<Value> = Vec::new();
    let mut est_bytes = 12usize;
    let mut guard = Reservation::new(rc);
    for (idx, v) in values.iter().enumerate() {
        if (idx & 63) == 0 {
            rc.check_cancel()?;
        }
        let sub = match v {
            Value::Array(a) => a.clone(),
            Value::Text(s) => {
                let _parse_guard = reserve_scalar_bytes(rc, s.len().saturating_mul(2))?;
                rizzdb_core::ArrayVal::parse_pg_text(elem, s)?
            }
            Value::Null => {
                return Err(invalid(
                    "multidimensional arrays must have array expressions with matching dimensions",
                ));
            }
            other => {
                return Err(invalid(format!(
                    "cannot mix array and scalar {:?} in ARRAY constructor",
                    value_data_type(other)
                )));
            }
        };
        let d = sub.dims();
        if let Some(ref expected) = sub_dims {
            if *expected != d {
                return Err(invalid(
                    "multidimensional arrays must have array expressions with matching dimensions",
                ));
            }
        } else {
            sub_dims = Some(d);
            sub_lbounds = Some(sub.lbounds());
        }
        let added = sub.byte_len().saturating_add(
            sub.cardinality()
                .saturating_mul(std::mem::size_of::<Value>()),
        );
        est_bytes = est_bytes.saturating_add(added);
        if est_bytes > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.grow(added)?;
        for (item_idx, item) in sub.iter().enumerate() {
            if (item_idx & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if item == Value::Null || target_dt.admits(&item) {
                flat.push(item);
            } else {
                flat.push(rizzdb_core::CastRegistry::cast_scalar(item, target_dt)?);
            }
        }
    }
    let inner_dims = sub_dims.unwrap_or_default();
    let inner_lbounds = sub_lbounds.unwrap_or_default();
    if inner_dims.is_empty() {
        return Ok(Value::Array(rizzdb_core::ArrayVal::empty(elem)));
    }
    let inner_card: usize = inner_dims.iter().product();
    let outer_len = flat.len() / inner_card;
    let mut dims = Vec::with_capacity(1 + inner_dims.len());
    dims.push(outer_len);
    dims.extend_from_slice(&inner_dims);
    let mut lbounds = Vec::with_capacity(1 + inner_lbounds.len());
    lbounds.push(1);
    lbounds.extend_from_slice(&inner_lbounds);
    let arr = rizzdb_core::ArrayVal::from_values(elem, &dims, &lbounds, &flat)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(invalid(format!(
            "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
        )));
    }
    Ok(Value::Array(arr))
}

/// Builds a 1D [`Value::Array`] from a sequence of SQL values with cooperative cancellation and
/// `QueryMemoryPool` + `MAX_SCALAR_STRING_BYTES` enforcement.
pub fn format_pg_array_values(rc: &dyn Resources, values: &[Value]) -> Result<Value> {
    let elem = infer_array_elem_type(values);
    build_pg_array_values(rc, elem, values)
}

/// Performs `REPLACE(s, from, to)` while computing and charging the exact output size before
/// allocating the result buffer, with cooperative cancellation across long inputs.
fn bounded_replace(rc: &dyn Resources, s: &str, from: &str, to: &str) -> Result<String> {
    if from.is_empty() {
        return Ok(s.to_owned());
    }
    let growth_per_match = to.len().saturating_sub(from.len());
    let mut matches = 0usize;
    for (i, _) in s.match_indices(from).enumerate() {
        matches += 1;
        if i & 0x3ff == 0 {
            rc.check_cancel()?;
            if growth_per_match > 0 {
                let est = s
                    .len()
                    .saturating_add(matches.saturating_mul(growth_per_match));
                if est > MAX_SCALAR_STRING_BYTES {
                    let _ = reserve_scalar_bytes(rc, est)?;
                }
            }
        }
    }
    if matches == 0 {
        return Ok(s.to_owned());
    }
    let removed = matches.saturating_mul(from.len());
    let added = matches.saturating_mul(to.len());
    let out_len = s.len().saturating_sub(removed).saturating_add(added);
    let _guard = reserve_scalar_bytes(rc, out_len)?;
    let mut out = String::with_capacity(out_len);
    let mut last = 0usize;
    for (i, (pos, _)) in s.match_indices(from).enumerate() {
        if i & 0x3ff == 0 {
            rc.check_cancel()?;
        }
        out.push_str(&s[last..pos]);
        out.push_str(to);
        last = pos + from.len();
    }
    out.push_str(&s[last..]);
    Ok(out)
}

fn push_scalar_str_checked(out: &mut String, s: &str, guard: &mut Reservation<'_>) -> Result<()> {
    let next_len = out.len().saturating_add(s.len());
    if next_len > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: next_len,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    guard.grow(s.len())?;
    out.push_str(s);
    Ok(())
}

fn push_json_quoted_checked(
    rc: &dyn Resources,
    out: &mut String,
    s: &str,
    guard: &mut Reservation<'_>,
) -> Result<()> {
    push_scalar_str_checked(out, "\"", guard)?;
    let mut pending = 0usize;
    let mut chunk_start = out.len();
    for (idx, ch) in s.chars().enumerate() {
        if (idx & 0x3ff) == 0 {
            rc.check_cancel()?;
        }
        let added = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
        let next_len = out.len().saturating_add(added).saturating_add(1);
        if next_len > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: next_len,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        pending = pending.saturating_add(added);
        if pending >= 4096 {
            guard.grow(pending)?;
            pending = 0;
            chunk_start = out.len();
        }
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    let _ = chunk_start;
    if pending > 0 {
        guard.grow(pending)?;
    }
    push_scalar_str_checked(out, "\"", guard)?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum LikeToken {
    AnySeq,
    AnyChar,
    Literal(char),
}

fn like_match_escape(
    rc: &dyn Resources,
    text: &[char],
    pat: &[char],
    esc: Option<char>,
) -> Result<bool> {
    let mut tokens = Vec::with_capacity(pat.len());
    let mut i = 0usize;
    while i < pat.len() {
        if (i & 0x3ff) == 0 {
            rc.check_cancel()?;
        }
        if esc == Some(pat[i]) {
            if i + 1 >= pat.len() {
                return Err(invalid("LIKE pattern must not end with escape character"));
            }
            tokens.push(LikeToken::Literal(pat[i + 1]));
            i += 2;
        } else if pat[i] == '%' {
            if !matches!(tokens.last(), Some(LikeToken::AnySeq)) {
                tokens.push(LikeToken::AnySeq);
            }
            i += 1;
        } else if pat[i] == '_' {
            tokens.push(LikeToken::AnyChar);
            i += 1;
        } else {
            tokens.push(LikeToken::Literal(pat[i]));
            i += 1;
        }
    }
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let mut steps = 0usize;
    while ti < text.len() {
        steps = steps.wrapping_add(1);
        if steps & 0x3ff == 0 {
            rc.check_cancel()?;
        }
        if pi < tokens.len() {
            match tokens[pi] {
                LikeToken::AnySeq => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                LikeToken::AnyChar => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                LikeToken::Literal(ch) if text[ti] == ch => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                LikeToken::Literal(_) => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return Ok(false);
        }
    }
    while pi < tokens.len() && matches!(tokens[pi], LikeToken::AnySeq) {
        pi += 1;
    }
    Ok(pi == tokens.len())
}

/// Quotes one element of a PostgreSQL text array (`NULL` for `None`).
pub fn format_pg_array_element(val: Option<&str>) -> String {
    rizzdb_core::format_pg_array_element(val)
}

/// Parses a PostgreSQL array literal (`{...}`) via [`rizzdb_core::parse_pg_array_elements`],
/// metering element memory against the active query budget.
fn parse_pg_array<'a>(
    rc: &'a dyn Resources,
    raw: &str,
) -> Result<(Vec<Option<String>>, Reservation<'a>)> {
    let mut guard = Reservation::new(rc);
    let metered = rc.metered();
    let mut reserve = |bytes: usize| -> Result<()> {
        if metered {
            guard.grow(bytes)?;
        }
        Ok(())
    };
    let mut cancel = || rc.check_cancel();
    let mut ctx =
        rizzdb_core::CastContext::with_hooks(MAX_SCALAR_STRING_BYTES, &mut cancel, &mut reserve);
    let elems = rizzdb_core::parse_pg_array_elements(raw, false, &mut ctx)?;
    Ok((elems, guard))
}

/// Parses a (possibly multi-dimensional) PostgreSQL array literal via
/// [`rizzdb_core::array::parse_pg_array`], metering amplification against the active query budget
/// and checking cancellation before allocating.
pub(crate) fn parse_pg_array_metered<'a>(
    rc: &'a dyn Resources,
    raw: &str,
) -> Result<(rizzdb_core::array::PgArray, Reservation<'a>)> {
    rc.check_cancel()?;
    let mut guard = Reservation::new(rc);
    if rc.metered() {
        let est_elems = raw
            .bytes()
            .filter(|&b| b == b',' || b.is_ascii_whitespace())
            .count()
            .saturating_add(1);
        let est_bytes = raw
            .len()
            .saturating_add(est_elems.saturating_mul(std::mem::size_of::<Option<String>>()));
        guard.grow(est_bytes)?;
    }
    let parsed = rizzdb_core::array::parse_pg_array(raw)?;
    rc.check_cancel()?;
    Ok((parsed, guard))
}

fn eval_pg_array_cmp(
    rc: &dyn Resources,
    op: CmpOp,
    is_all: bool,
    lhs: Value,
    rhs: Value,
) -> Result<Value> {
    if rhs == Value::Null {
        return Ok(Value::Null);
    }
    if let Value::Array(arr) = &rhs {
        if arr.cardinality() == 0 {
            return Ok(Value::Bool(is_all));
        }
        if lhs == Value::Null {
            return Ok(Value::Null);
        }
        let mut saw_null = false;
        for (idx, elem_val) in arr.iter().enumerate() {
            if (idx & 0xff) == 0 {
                rc.check_cancel()?;
            }
            if elem_val == Value::Null {
                saw_null = true;
                continue;
            }
            match safe_sql_cmp(&lhs, &elem_val)? {
                None => saw_null = true,
                Some(ord) => {
                    let holds = op.holds(ord);
                    if !is_all && holds {
                        return Ok(Value::Bool(true));
                    }
                    if is_all && !holds {
                        return Ok(Value::Bool(false));
                    }
                }
            }
        }
        return if saw_null {
            Ok(Value::Null)
        } else {
            Ok(Value::Bool(is_all))
        };
    }
    let rhs_str = match &rhs {
        Value::Text(s) => s.as_ref(),
        other => {
            if lhs == Value::Null {
                return Ok(Value::Null);
            }
            return Ok(match safe_sql_cmp(&lhs, other)? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            });
        }
    };
    let (elems, _parse_guard) = parse_pg_array(rc, rhs_str)?;
    if elems.is_empty() {
        return Ok(Value::Bool(is_all));
    }
    if lhs == Value::Null {
        return Ok(Value::Null);
    }
    let lhs_dt = value_data_type(&lhs);
    let mut saw_null = false;
    for (idx, elem) in elems.into_iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        let Some(elem_str) = elem else {
            saw_null = true;
            continue;
        };
        let elem_val = match lhs_dt {
            Some(DataType::Text) | None => Value::text(&elem_str),
            Some(dt) => dt.parse_comparison_value(&elem_str)?,
        };
        match safe_sql_cmp(&lhs, &elem_val)? {
            None => saw_null = true,
            Some(ord) => {
                let holds = op.holds(ord);
                if !is_all && holds {
                    return Ok(Value::Bool(true));
                }
                if is_all && !holds {
                    return Ok(Value::Bool(false));
                }
            }
        }
    }
    if saw_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bool(is_all))
    }
}

fn format_pg_concat_arg(v: &Value) -> Result<String> {
    match v {
        Value::Bool(b) => Ok(if *b { "t" } else { "f" }.to_owned()),
        other => other.format_text().ok_or_else(|| {
            invalid(format!(
                "CONCAT cannot convert {:?} to Text",
                value_data_type(other)
            ))
        }),
    }
}

fn eval_math_f64(v: Value) -> Result<Option<f64>> {
    if v == Value::Null {
        return Ok(None);
    }
    match rizzdb_core::CastRegistry::cast_scalar(v, DataType::Float64)? {
        Value::Null => Ok(None),
        Value::Float64(f) => Ok(Some(f.get())),
        other => Err(invalid(format!(
            "math function expects numeric argument, found {:?}",
            value_data_type(&other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ctx::Unmetered;

    #[test]
    fn the_function_list_is_what_the_dispatch_knows() {
        let rc = Unmetered { micros: 0 };
        assert!(SCALAR_FUNCTIONS.windows(2).all(|w| w[0] < w[1]));
        for name in SCALAR_FUNCTIONS {
            if let Err(Error::InvalidQuery { message }) = eval_scalar(name, &[], &rc) {
                assert!(!message.starts_with("unknown scalar function"), "{name}");
            }
        }
        assert!(matches!(
            eval_scalar("NO_SUCH_FUNCTION", &[], &rc),
            Err(Error::InvalidQuery { message }) if message.starts_with("unknown scalar function")
        ));
    }

    #[test]
    fn left_right_utf8_and_array_funcs_pre_reserve_and_cancel() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct TightRes {
            budget: usize,
            used: AtomicUsize,
            cancelled: AtomicBool,
        }
        impl Resources for TightRes {
            fn check_cancel(&self) -> Result<()> {
                if self.cancelled.load(Ordering::Relaxed) {
                    Err(Error::QueryCancelled {
                        reason: "test".into(),
                    })
                } else {
                    Ok(())
                }
            }
            fn reserve(&self, bytes: usize) -> Result<()> {
                let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
                if prev.saturating_add(bytes) > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: prev + bytes,
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn metered(&self) -> bool {
                true
            }
            fn statement_micros(&self) -> i64 {
                0
            }
        }

        let rc = Unmetered { micros: 0 };
        let s = Value::text("héllo🌍!");
        assert_eq!(
            eval_scalar("LEFT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
            Value::text("hé")
        );
        assert_eq!(
            eval_scalar("LEFT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
            Value::text("héllo")
        );
        assert_eq!(
            eval_scalar("LEFT", &[s.clone(), Value::Int64(0)], &rc).unwrap(),
            Value::text("")
        );
        assert_eq!(
            eval_scalar("RIGHT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
            Value::text("🌍!")
        );
        assert_eq!(
            eval_scalar("RIGHT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
            Value::text("llo🌍!")
        );
        assert_eq!(
            eval_scalar("RIGHT", &[s.clone(), Value::Int64(99)], &rc).unwrap(),
            s
        );

        let big_str = Value::text(&"a,".repeat(256));
        let arr_val =
            eval_scalar("STRING_TO_ARRAY", &[big_str.clone(), Value::text(",")], &rc).unwrap();
        let tight = TightRes {
            budget: 128,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        };
        assert!(matches!(
            eval_scalar("STRING_TO_ARRAY", &[big_str, Value::text(",")], &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);
        assert!(matches!(
            eval_scalar(
                "ARRAY_TO_STRING",
                &[arr_val.clone(), Value::text("-")],
                &tight
            ),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);
        assert!(matches!(
            eval_scalar("ARRAY_APPEND", &[arr_val.clone(), Value::text("z")], &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);
        assert!(matches!(
            eval_scalar(
                "ARRAY_PREPEND",
                &[Value::text("z"), arr_val.clone()],
                &tight
            ),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);
        assert!(matches!(
            eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val.clone()], &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);

        let cancelled = TightRes {
            budget: 1 << 20,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(true),
        };
        assert!(matches!(
            eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val], &cancelled),
            Err(Error::QueryCancelled { .. })
        ));
    }
}
