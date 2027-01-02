//! PostgreSQL numeric `to_char(number, format)` formatting.

#![deny(clippy::indexing_slicing)]

use rizzdb_core::ctx::Resources;
use rizzdb_core::{Error, Result, Value};

use super::{MAX_SCALAR_STRING_BYTES, reserve_scalar_bytes};

#[inline]
fn matches_ascii_ci(bytes: &[u8], i: usize, pat: &[u8]) -> bool {
    bytes
        .get(i..i.saturating_add(pat.len()))
        .is_some_and(|slice| slice.eq_ignore_ascii_case(pat))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NumTok {
    Digit9,
    Digit0,
    Dot,
    Comma,
    Dollar,
    SignS,
    SignMi,
    SignPl,
    SignSg,
    Pr,
    Blank,
    Literal(char),
}

fn format_roman(n: i64, lower: bool) -> Result<String> {
    if !(1..=3999).contains(&n) {
        return Ok("#".repeat(15));
    }
    const MAP: &[(i64, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut rem = n;
    let mut out = String::new();
    for &(v, sym) in MAP {
        while rem >= v {
            out.push_str(sym);
            rem -= v;
        }
    }
    if lower {
        Ok(out.to_lowercase())
    } else {
        Ok(out)
    }
}

pub(super) fn eval_to_char_number(val: &Value, fmt: &str, rc: &dyn Resources) -> Result<String> {
    let est = fmt
        .len()
        .saturating_mul(std::mem::size_of::<NumTok>().saturating_add(6))
        .max(64);
    let _guard = reserve_scalar_bytes(rc, est)?;
    let trimmed = fmt.trim();
    if trimmed.eq_ignore_ascii_case("RN") || trimmed.eq_ignore_ascii_case("FMRN") {
        let fm = trimmed.len() == 4;
        let lower = trimmed.ends_with("rn");
        let n = val
            .numeric_to_f64()
            .ok_or_else(|| Error::InvalidValue {
                message: "invalid numeric value for TO_CHAR".to_owned(),
            })?
            .round() as i64;
        let r = format_roman(n, lower)?;
        if fm || r.starts_with('#') {
            return Ok(r);
        }
        return Ok(format!("{r:>15}"));
    }

    let mut fm = false;
    let mut has_explicit_sign = false;
    let mut has_pr = false;
    let mut has_blank_zero = false;
    let mut is_sci = false;
    let mut v_mult: i32 = 0;
    let mut tokens: Vec<NumTok> = Vec::new();
    let bytes = fmt.as_bytes();
    let mut i = 0usize;
    let mut after_dot = false;
    let mut int_digits = 0usize;
    let mut frac_digits = 0usize;
    let mut has_v = false;
    let mut steps = 0u64;

    while let Some(&b) = bytes.get(i) {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if b == b'"' {
            i += 1;
            while let Some(&qb) = bytes.get(i) {
                if qb == b'"' {
                    i += 1;
                    break;
                }
                if (steps & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                steps = steps.wrapping_add(1);
                let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                    break;
                };
                tokens.push(NumTok::Literal(ch));
                i += ch.len_utf8();
            }
            continue;
        }
        if matches_ascii_ci(bytes, i, b"EEEE") {
            is_sci = true;
            i += 4;
            continue;
        }
        if matches_ascii_ci(bytes, i, b"FM") {
            fm = true;
            i += 2;
            continue;
        }
        if matches_ascii_ci(bytes, i, b"MI") {
            has_explicit_sign = true;
            tokens.push(NumTok::SignMi);
            i += 2;
            continue;
        }
        if matches_ascii_ci(bytes, i, b"PL") {
            has_explicit_sign = true;
            tokens.push(NumTok::SignPl);
            i += 2;
            continue;
        }
        if matches_ascii_ci(bytes, i, b"SG") {
            has_explicit_sign = true;
            tokens.push(NumTok::SignSg);
            i += 2;
            continue;
        }
        if matches_ascii_ci(bytes, i, b"PR") {
            has_explicit_sign = true;
            has_pr = true;
            tokens.push(NumTok::Pr);
            i += 2;
            continue;
        }
        match b {
            b'9' => {
                if has_v {
                    v_mult += 1;
                    int_digits += 1;
                } else if after_dot {
                    frac_digits += 1;
                } else {
                    int_digits += 1;
                }
                tokens.push(NumTok::Digit9);
                i += 1;
            }
            b'0' => {
                if has_v {
                    v_mult += 1;
                    int_digits += 1;
                } else if after_dot {
                    frac_digits += 1;
                } else {
                    int_digits += 1;
                }
                tokens.push(NumTok::Digit0);
                i += 1;
            }
            b'.' | b'D' | b'd' => {
                after_dot = true;
                tokens.push(NumTok::Dot);
                i += 1;
            }
            b',' | b'G' | b'g' => {
                tokens.push(NumTok::Comma);
                i += 1;
            }
            b'$' | b'L' | b'l' => {
                tokens.push(NumTok::Dollar);
                i += 1;
            }
            b'S' | b's' => {
                has_explicit_sign = true;
                tokens.push(NumTok::SignS);
                i += 1;
            }
            b'B' | b'b' => {
                has_blank_zero = true;
                tokens.push(NumTok::Blank);
                i += 1;
            }
            b'V' | b'v' => {
                has_v = true;
                i += 1;
            }
            _ => {
                let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                    break;
                };
                tokens.push(NumTok::Literal(ch));
                i += ch.len_utf8();
            }
        }
    }

    let num_f = val.numeric_to_f64().ok_or_else(|| Error::InvalidValue {
        message: "invalid numeric value for TO_CHAR".to_owned(),
    })?;
    if is_sci {
        if !num_f.is_finite() {
            return Ok(if num_f.is_nan() { "NaN" } else { "Infinity" }.to_owned());
        }
        let sci_est = frac_digits.saturating_add(64);
        if sci_est > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: sci_est,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        let _sci_guard = reserve_scalar_bytes(rc, sci_est)?;
        let s = format!("{:.*e}", frac_digits, num_f);
        let Some((mant, exp_s)) = s.split_once('e') else {
            return Ok(s);
        };
        let exp: i32 = exp_s.parse().unwrap_or(0);
        let sign_prefix = if num_f >= 0.0 && !fm { " " } else { "" };
        return Ok(format!("{sign_prefix}{mant}e{:+03}", exp));
    }

    let is_neg = if let Some(d) = val.to_decimal() {
        d.units() < 0
    } else {
        num_f < 0.0
    };
    let scaled_f = num_f.abs() * 10f64.powi(v_mult);
    if val.to_decimal().is_none() && !scaled_f.is_finite() {
        return Ok(if num_f.is_nan() {
            "NaN".to_owned()
        } else if is_neg {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        });
    }
    let (_fmt_guard, formatted_abs) = if let Some(d) = val.to_decimal() {
        let mut units: u128 = d.units().unsigned_abs();
        let sc = i32::from(d.scale()) - v_mult;
        let target = frac_digits as i32;
        if sc < 0 {
            let extra_int_zeros = usize::try_from(sc.unsigned_abs()).unwrap_or(usize::MAX);
            let mut base = units.to_string();
            let int_zeros = if units == 0 { 0 } else { extra_int_zeros };
            let dot_byte = usize::from(frac_digits > 0);
            let total = base
                .len()
                .saturating_add(int_zeros)
                .saturating_add(dot_byte)
                .saturating_add(frac_digits);
            if total > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: total,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            let guard = reserve_scalar_bytes(rc, total)?;
            append_zeros(&mut base, int_zeros, rc)?;
            if frac_digits > 0 {
                base.push('.');
                append_zeros(&mut base, frac_digits, rc)?;
            }
            (Some(guard), base)
        } else if sc > target {
            let diff = (sc - target) as u32;
            units = if diff > 38 {
                0
            } else {
                let div = 10u128.pow(diff);
                let half = div / 2;
                (units / div) + u128::from((units % div) >= half)
            };
            let s = format_u128_fixed(units, frac_digits);
            let guard = reserve_scalar_bytes(rc, s.len())?;
            (Some(guard), s)
        } else if sc < target {
            let extra_zeros = usize::try_from((target - sc) as u64).unwrap_or(usize::MAX);
            let mut base = format_u128_fixed(units, sc as usize);
            let dot_byte = usize::from(sc == 0);
            let total = base
                .len()
                .saturating_add(dot_byte)
                .saturating_add(extra_zeros);
            if total > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: total,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            let guard = reserve_scalar_bytes(rc, total)?;
            if sc == 0 {
                base.push('.');
            }
            append_zeros(&mut base, extra_zeros, rc)?;
            (Some(guard), base)
        } else {
            let s = format_u128_fixed(units, frac_digits);
            let guard = reserve_scalar_bytes(rc, s.len())?;
            (Some(guard), s)
        }
    } else {
        let est_out = frac_digits.saturating_add(64);
        if est_out > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: est_out,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        let guard = reserve_scalar_bytes(rc, est_out)?;
        (Some(guard), format!("{:.*}", frac_digits, scaled_f))
    };

    let (int_str, frac_str) = match formatted_abs.split_once('.') {
        Some((a, b)) => (a, b),
        None => (formatted_abs.as_str(), ""),
    };
    let is_zero = int_str.bytes().all(|b| b == b'0') && frac_str.bytes().all(|b| b == b'0');
    let int_trimmed = int_str.trim_start_matches('0');
    let eff_int = if int_trimmed.is_empty() {
        if int_digits == 0 { "" } else { "0" }
    } else {
        int_trimmed
    };

    if eff_int.len() > int_digits {
        let mut hashes = String::new();
        if !has_explicit_sign && !fm {
            hashes.push(' ');
        }
        for (idx, t) in tokens.iter().enumerate() {
            if (idx & 0xff) == 0 {
                rc.check_cancel()?;
            }
            let add = if matches!(t, NumTok::Pr) { 2 } else { 1 };
            let next_len = hashes.len().saturating_add(add);
            if next_len > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: next_len,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            match t {
                NumTok::Digit9 | NumTok::Digit0 => hashes.push('#'),
                NumTok::Dot => hashes.push('.'),
                NumTok::Comma => hashes.push(','),
                NumTok::Dollar => hashes.push('$'),
                NumTok::SignS | NumTok::SignMi | NumTok::SignPl | NumTok::SignSg => {
                    hashes.push('#');
                }
                NumTok::Pr => hashes.push_str("##"),
                NumTok::Blank => {}
                NumTok::Literal(c) => {
                    let next_len = hashes.len().saturating_add(c.len_utf8());
                    if next_len > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: next_len,
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    hashes.push(*c);
                }
            }
        }
        return Ok(hashes);
    }

    if has_blank_zero && is_zero && !fm {
        let width = tokens
            .iter()
            .filter(|t| !matches!(t, NumTok::Blank))
            .count()
            + usize::from(!has_explicit_sign);
        if width > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: width,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        return Ok(" ".repeat(width));
    }

    if int_digits > 256 {
        return Err(Error::InvalidParameterValue {
            message: "TO_CHAR numeric format pattern too wide".into(),
        });
    }
    // Build integer digit slots (right-aligned into `int_digits` slots).
    // alloc-bounded: int_digits <= 256 checked above
    let mut int_slots: Vec<Option<char>> = vec![None; int_digits.min(256)];
    let pad_left = int_digits - eff_int.len();
    for (k, ch) in eff_int.chars().enumerate() {
        if let Some(slot) = int_slots.get_mut(pad_left + k) {
            *slot = Some(ch);
        }
    }
    // Find first `0` token in integer part: positions at or right of it force '0'.
    let mut first_zero_slot = int_digits;
    let mut slot_i = 0usize;
    let mut seen_dot = false;
    for (idx, t) in tokens.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        if matches!(t, NumTok::Dot) {
            seen_dot = true;
            continue;
        }
        if !seen_dot {
            if matches!(t, NumTok::Digit0) {
                first_zero_slot = first_zero_slot.min(slot_i);
                slot_i += 1;
            } else if matches!(t, NumTok::Digit9) {
                slot_i += 1;
            }
        }
    }
    for (idx, s) in int_slots.iter_mut().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        if s.is_none() && idx >= first_zero_slot {
            *s = Some('0');
        }
    }
    // If value is 0 and no Digit0 forced a '0' and there are integer slots, emit '0' at last slot
    // when `!has_blank_zero` and `!after_dot`.
    if is_zero && !has_blank_zero && int_digits > 0 && first_zero_slot == int_digits && !after_dot {
        if let Some(last) = int_slots.last_mut() {
            *last = Some('0');
        }
    } else if int_trimmed.is_empty() && after_dot && first_zero_slot == int_digits {
        // PG: `to_char(0.5, '9.99')` -> `'  .50'`, `to_char(0.5, '0.99')` -> `' 0.50'`,
        // `to_char(0.5, 'FM9.99')` -> `'.5'`, `to_char(0.0, 'FM9.99')` -> `'0.'`.
        if int_digits > 0
            && !(is_zero && fm)
            && let Some(last) = int_slots.last_mut()
        {
            *last = None;
        }
    }

    let mut out = String::new();
    let mut sign_emitted = false;
    let mut dollar_emitted = false;
    let has_dollar = tokens.contains(&NumTok::Dollar);
    let mut int_idx = 0usize;
    let mut frac_idx = 0usize;
    let frac_chars: Vec<char> = frac_str.chars().collect();
    // Pre-trim trailing zeros for FM fractional digits (up to last Digit0).
    let mut last_req_frac = 0usize;
    {
        let mut f_pos = 0usize;
        let mut in_f = false;
        for (idx, t) in tokens.iter().enumerate() {
            if (idx & 0xff) == 0 {
                rc.check_cancel()?;
            }
            if matches!(t, NumTok::Dot) {
                in_f = true;
            } else if in_f {
                if matches!(t, NumTok::Digit0) {
                    f_pos += 1;
                    last_req_frac = f_pos;
                } else if matches!(t, NumTok::Digit9) {
                    f_pos += 1;
                }
            }
        }
    }
    let mut fm_frac_len = frac_chars.len();
    if fm {
        while fm_frac_len > last_req_frac && frac_chars.get(fm_frac_len - 1).copied() == Some('0') {
            fm_frac_len -= 1;
        }
    }

    let mut pending_leading_s = false;
    let mut pr_open_emitted = false;
    let emit_implicit_sign =
        |out: &mut String, sign_emitted: &mut bool, pending_s: &mut bool, pr_open: &mut bool| {
            if has_pr && !*pr_open {
                if is_neg {
                    out.push('<');
                } else if !fm {
                    out.push(' ');
                }
                *pr_open = true;
            }
            if *pending_s && !*sign_emitted {
                out.push(if is_neg { '-' } else { '+' });
                *sign_emitted = true;
                *pending_s = false;
            } else if !*sign_emitted && !has_explicit_sign {
                if is_neg {
                    out.push('-');
                } else if !fm {
                    out.push(' ');
                }
                *sign_emitted = true;
            }
        };

    let mut in_frac = false;
    let mut emitted_any_int = false;
    for (idx, t) in tokens.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        let add_est = match *t {
            NumTok::Literal(c) => c.len_utf8().saturating_add(3),
            _ => 4,
        };
        if out.len().saturating_add(add_est) > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: out.len().saturating_add(add_est),
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        match *t {
            NumTok::Digit9 | NumTok::Digit0 => {
                if !in_frac {
                    let ch = int_slots.get(int_idx).copied().flatten();
                    int_idx += 1;
                    if let Some(d) = ch {
                        if !emitted_any_int {
                            emit_implicit_sign(
                                &mut out,
                                &mut sign_emitted,
                                &mut pending_leading_s,
                                &mut pr_open_emitted,
                            );
                            if has_dollar && !dollar_emitted {
                                out.push('$');
                                dollar_emitted = true;
                            }
                            emitted_any_int = true;
                        }
                        out.push(d);
                    } else if !fm {
                        out.push(' ');
                    }
                } else {
                    if !emitted_any_int {
                        emit_implicit_sign(
                            &mut out,
                            &mut sign_emitted,
                            &mut pending_leading_s,
                            &mut pr_open_emitted,
                        );
                        if has_dollar && !dollar_emitted {
                            out.push('$');
                            dollar_emitted = true;
                        }
                        emitted_any_int = true;
                    }
                    if frac_idx < fm_frac_len
                        && let Some(&fc) = frac_chars.get(frac_idx)
                    {
                        out.push(fc);
                    }
                    frac_idx += 1;
                }
            }
            NumTok::Dot => {
                if !emitted_any_int {
                    emit_implicit_sign(
                        &mut out,
                        &mut sign_emitted,
                        &mut pending_leading_s,
                        &mut pr_open_emitted,
                    );
                    if has_dollar && !dollar_emitted {
                        out.push('$');
                        dollar_emitted = true;
                    }
                    emitted_any_int = true;
                }
                in_frac = true;
                out.push('.');
            }
            NumTok::Comma => {
                if emitted_any_int {
                    out.push(',');
                } else if !fm {
                    out.push(' ');
                }
            }
            NumTok::Dollar => {
                if !dollar_emitted && int_digits == 0 {
                    emit_implicit_sign(
                        &mut out,
                        &mut sign_emitted,
                        &mut pending_leading_s,
                        &mut pr_open_emitted,
                    );
                    out.push('$');
                    dollar_emitted = true;
                }
            }
            NumTok::SignS => {
                if !emitted_any_int && !in_frac && int_digits > 0 {
                    pending_leading_s = true;
                } else {
                    out.push(if is_neg { '-' } else { '+' });
                    sign_emitted = true;
                }
            }
            NumTok::SignMi => {
                if is_neg {
                    out.push('-');
                } else if !fm {
                    out.push(' ');
                }
                sign_emitted = true;
            }
            NumTok::SignPl => {
                if !is_neg {
                    out.push('+');
                } else if !fm {
                    out.push(' ');
                }
                sign_emitted = true;
            }
            NumTok::SignSg => {
                out.push(if is_neg { '-' } else { '+' });
                sign_emitted = true;
            }
            NumTok::Pr => {
                if is_neg {
                    out.push('>');
                } else if !fm {
                    out.push(' ');
                }
                sign_emitted = true;
            }
            NumTok::Blank => {}
            NumTok::Literal(c) => out.push(c),
        }
    }
    Ok(out)
}

fn append_zeros(out: &mut String, count: usize, rc: &dyn Resources) -> Result<()> {
    for i in 0..count {
        if (i & 0xff) == 0 {
            rc.check_cancel()?;
        }
        out.push('0');
    }
    Ok(())
}

fn format_u128_fixed(units: u128, scale: usize) -> String {
    if scale == 0 {
        return units.to_string();
    }
    let s = units.to_string();
    if s.len() <= scale {
        let zeros = "0".repeat(scale - s.len());
        format!("0.{zeros}{s}")
    } else {
        let split = s.len() - scale;
        if let Some((hi, lo)) = s.split_at_checked(split) {
            format!("{hi}.{lo}")
        } else {
            s
        }
    }
}
