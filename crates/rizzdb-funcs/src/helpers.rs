//! Bounded string, JSON quoting, LIKE/ILIKE matching, and array parsing helpers (`ADR-0062`).

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::VALUE_OVERHEAD;
use rizzdb_core::{ArrayElemType, ArrayVal, DataType, Error, Result, Value};

use super::{
    MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, safe_sql_cmp, value_data_type,
};

/// Performs `REPLACE(s, from, to)` while computing and charging the exact output size before
/// allocating the result buffer, with cooperative cancellation across long inputs.
pub(super) fn bounded_replace(rc: &dyn Resources, s: &str, from: &str, to: &str) -> Result<String> {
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
    // alloc-bounded: pre-reserved via reserve_scalar_bytes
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

pub(super) fn push_scalar_str_checked(
    out: &mut String,
    s: &str,
    guard: &mut Reservation<'_>,
) -> Result<()> {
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

pub(super) fn push_json_quoted_checked(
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
pub(super) enum LikeToken {
    AnySeq,
    AnyChar,
    Literal(char),
}

pub(super) fn like_match_escape(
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
pub(super) fn parse_pg_array<'a>(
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
pub fn parse_pg_array_metered<'a>(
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

/// Decodes all leaf elements of `arr` while reserving the estimated `Vec<Value>` and
/// variable-length `Arc` payload memory against `rc` and polling cancellation every 256 items.
pub(super) fn decode_array_values_metered<'a>(
    rc: &'a dyn Resources,
    arr: &ArrayVal,
) -> Result<(Vec<Value>, Reservation<'a>)> {
    rc.check_cancel()?;
    let card = arr.cardinality();
    let fixed = card.saturating_mul(std::mem::size_of::<Value>());
    let is_var_arc = matches!(
        arr.elem_type(),
        ArrayElemType::Text | ArrayElemType::Json | ArrayElemType::Bytes
    );
    let heap = if is_var_arc {
        arr.byte_len()
            .saturating_add(card.saturating_mul(VALUE_OVERHEAD))
    } else {
        0
    };
    let mut guard = Reservation::new(rc);
    if rc.metered() {
        guard.grow(fixed.saturating_add(heap))?;
    }
    let mut out = Vec::with_capacity(card.min(4096));
    for (idx, val) in arr.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        out.push(val);
    }
    Ok((out, guard))
}

pub(super) fn eval_pg_array_cmp(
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
            return Err(invalid(format!(
                "op ANY/ALL (array) requires array on right side, found {:?}",
                value_data_type(other)
            )));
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

pub(super) fn format_pg_concat_arg(v: &Value, rc: &dyn Resources) -> Result<String> {
    match v {
        Value::Bool(b) => Ok(if *b { "t" } else { "f" }.to_owned()),
        other => other
            .format_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
            .ok_or_else(|| {
                invalid(format!(
                    "CONCAT cannot convert {:?} to Text",
                    value_data_type(other)
                ))
            }),
    }
}

pub(super) fn eval_math_f64(v: Value) -> Result<Option<f64>> {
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
