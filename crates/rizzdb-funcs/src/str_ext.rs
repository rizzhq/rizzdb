//! Everyday PostgreSQL string, formatting, hashing, and encoding built-ins:
//! `split_part`, `lpad`, `rpad`, `initcap`, `translate`, `ascii`, `chr`, `format`, `md5`,
//! `encode`, and `decode`.

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{Error, Result, Value};

use super::{MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, value_data_type};

fn param_err(message: impl Into<String>) -> Error {
    Error::InvalidParameterValue {
        message: message.into(),
    }
}

fn as_text<'a>(v: &'a Value, fn_name: &str) -> Result<Option<&'a str>> {
    match v {
        Value::Null => Ok(None),
        Value::Text(s) => Ok(Some(s.as_ref())),
        other => Err(invalid(format!(
            "{fn_name} requires text argument, found {:?}",
            value_data_type(other)
        ))),
    }
}

fn as_i64_arg(v: &Value, fn_name: &str) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        _ => match v.as_i64() {
            Some(n) => Ok(Some(n)),
            None => Err(invalid(format!(
                "{fn_name} requires integer argument, found {:?}",
                value_data_type(v)
            ))),
        },
    }
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    match name {
        "SPLIT_PART" => Some(eval_split_part(args, rc)),
        "LPAD" => Some(eval_pad(args, rc, true)),
        "RPAD" => Some(eval_pad(args, rc, false)),
        "INITCAP" => Some(eval_initcap(args, rc)),
        "TRANSLATE" => Some(eval_translate(args, rc)),
        "ASCII" => Some(eval_ascii(args)),
        "CHR" => Some(eval_chr(args)),
        "FORMAT" => Some(eval_format(args, rc)),
        "MD5" => Some(eval_md5(args, rc)),
        "ENCODE" => Some(eval_encode(args, rc)),
        "DECODE" => Some(eval_decode(args, rc)),
        _ => None,
    }
}

fn eval_split_part(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 3 {
        return Err(invalid("SPLIT_PART requires exactly 3 arguments"));
    }
    let (Some(s), Some(delim), Some(field)) = (
        as_text(&args[0], "SPLIT_PART")?,
        as_text(&args[1], "SPLIT_PART")?,
        as_i64_arg(&args[2], "SPLIT_PART")?,
    ) else {
        return Ok(Value::Null);
    };
    if field == 0 {
        return Err(param_err("field position must not be zero"));
    }
    if delim.is_empty() {
        return if field == 1 || field == -1 {
            Ok(Value::text(s))
        } else {
            Ok(Value::text(""))
        };
    }
    if field > 0 {
        let target = usize::try_from(field - 1).unwrap_or(usize::MAX);
        for (idx, part) in s.split(delim).enumerate() {
            if idx & 0xff == 0 {
                rc.check_cancel()?;
            }
            if idx == target {
                return Ok(Value::text(part));
            }
        }
        Ok(Value::text(""))
    } else {
        // Negative index counts from the right (PG 14+). Two forward passes preserve exact
        // left-to-right delimiter matching on overlapping patterns with O(1) extra memory.
        let from_right = field.unsigned_abs() as usize;
        let mut total = 0usize;
        for (idx, _) in s.split(delim).enumerate() {
            if idx & 0xff == 0 {
                rc.check_cancel()?;
            }
            total += 1;
        }
        if from_right > total {
            Ok(Value::text(""))
        } else {
            let target = total - from_right;
            for (idx, part) in s.split(delim).enumerate() {
                if idx & 0xff == 0 {
                    rc.check_cancel()?;
                }
                if idx == target {
                    return Ok(Value::text(part));
                }
            }
            Ok(Value::text(""))
        }
    }
}

fn eval_pad(args: &[Value], rc: &dyn Resources, left: bool) -> Result<Value> {
    let fname = if left { "LPAD" } else { "RPAD" };
    if args.len() != 2 && args.len() != 3 {
        return Err(invalid(format!("{fname} requires 2 or 3 arguments")));
    }
    let (Some(s), Some(len)) = (as_text(&args[0], fname)?, as_i64_arg(&args[1], fname)?) else {
        return Ok(Value::Null);
    };
    let fill = if args.len() == 3 {
        let Some(f) = as_text(&args[2], fname)? else {
            return Ok(Value::Null);
        };
        f
    } else {
        " "
    };
    if len <= 0 {
        return Ok(Value::text(""));
    }
    let target = usize::try_from(len).unwrap_or(usize::MAX);
    let mut src_chars = 0usize;
    let mut cut_byte: Option<usize> = None;
    for (idx, (b, _)) in s.char_indices().enumerate() {
        if idx & 0x3ff == 0 {
            rc.check_cancel()?;
        }
        if idx == target {
            cut_byte = Some(b);
            break;
        }
        src_chars += 1;
    }
    if let Some(cut) = cut_byte {
        let slice = &s[..cut];
        let _guard = reserve_scalar_bytes(rc, slice.len())?;
        return Ok(Value::text(slice));
    }
    if src_chars == target {
        let _guard = reserve_scalar_bytes(rc, s.len())?;
        return Ok(Value::text(s));
    }
    if fill.is_empty() {
        let _guard = reserve_scalar_bytes(rc, s.len())?;
        return Ok(Value::text(s));
    }
    let need_chars = target - src_chars;
    let mut fill_guard = Reservation::new(rc);
    if rc.metered() {
        fill_guard.grow(fill.len().saturating_mul(std::mem::size_of::<char>()))?;
    }
    let mut fill_chars: Vec<char> = Vec::with_capacity(fill.len().min(4096));
    let mut max_char_bytes = 1usize;
    for (idx, ch) in fill.chars().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        max_char_bytes = max_char_bytes.max(ch.len_utf8());
        fill_chars.push(ch);
    }
    let est_bytes = s
        .len()
        .saturating_add(need_chars.saturating_mul(max_char_bytes));
    if est_bytes > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: est_bytes,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    let _guard = reserve_scalar_bytes(rc, est_bytes)?;
    // alloc-bounded: pre-reserved via reserve_scalar_bytes
    let mut out = String::with_capacity(est_bytes);
    if !left {
        out.push_str(s);
    }
    for i in 0..need_chars {
        if i & 0xfff == 0 {
            rc.check_cancel()?;
        }
        out.push(fill_chars[i % fill_chars.len()]);
    }
    if left {
        out.push_str(s);
    }
    Ok(Value::text(&out))
}

fn eval_initcap(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 1 {
        return Err(invalid("INITCAP requires exactly 1 argument"));
    }
    let Some(s) = as_text(&args[0], "INITCAP")? else {
        return Ok(Value::Null);
    };
    let mut guard = Reservation::new(rc);
    if rc.metered() {
        guard.grow(s.len().saturating_mul(3))?;
    }
    // alloc-bounded: pre-reserved via guard (3x UTF-8 expansion)
    let mut out = String::with_capacity(s.len().min(1_048_576));
    let mut start_word = true;
    for (idx, ch) in s.chars().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        if ch.is_alphanumeric() {
            if start_word {
                for u in ch.to_uppercase() {
                    if out.len().saturating_add(u.len_utf8()) > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: out.len().saturating_add(u.len_utf8()),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    out.push(u);
                }
                start_word = false;
            } else {
                for l in ch.to_lowercase() {
                    if out.len().saturating_add(l.len_utf8()) > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: out.len().saturating_add(l.len_utf8()),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    out.push(l);
                }
            }
        } else {
            if out.len().saturating_add(ch.len_utf8()) > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: out.len().saturating_add(ch.len_utf8()),
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            out.push(ch);
            start_word = true;
        }
    }
    drop(guard);
    Ok(Value::text(&out))
}

fn eval_translate(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 3 {
        return Err(invalid("TRANSLATE requires exactly 3 arguments"));
    }
    let (Some(s), Some(from), Some(to)) = (
        as_text(&args[0], "TRANSLATE")?,
        as_text(&args[1], "TRANSLATE")?,
        as_text(&args[2], "TRANSLATE")?,
    ) else {
        return Ok(Value::Null);
    };
    if from.is_empty() || s.is_empty() {
        return Ok(Value::text(s));
    }
    let mut table_guard = Reservation::new(rc);
    if rc.metered() {
        table_guard.grow(
            from.len()
                .saturating_add(to.len())
                .saturating_mul(std::mem::size_of::<char>()),
        )?;
    }
    let mut from_chars: Vec<char> = Vec::with_capacity(from.len().min(4096));
    for (idx, ch) in from.chars().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        from_chars.push(ch);
    }
    let mut to_chars: Vec<char> = Vec::with_capacity(to.len().min(4096));
    let mut max_to_bytes = 1usize;
    for (idx, ch) in to.chars().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        max_to_bytes = max_to_bytes.max(ch.len_utf8());
        to_chars.push(ch);
    }
    let est = s.len().saturating_mul(max_to_bytes).max(s.len());
    let _guard = reserve_scalar_bytes(rc, est.min(MAX_SCALAR_STRING_BYTES))?;
    let mut out = String::new();
    let mut cmp_steps = 0u64;
    for (idx, ch) in s.chars().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        let mut found = None;
        for (pos, &fc) in from_chars.iter().enumerate() {
            if (cmp_steps & 0xfff) == 0 {
                rc.check_cancel()?;
            }
            cmp_steps = cmp_steps.wrapping_add(1);
            if fc == ch {
                found = Some(pos);
                break;
            }
        }
        let emit = if let Some(pos) = found {
            to_chars.get(pos).copied()
        } else {
            Some(ch)
        };
        if let Some(c) = emit {
            let next_len = out.len().saturating_add(c.len_utf8());
            if next_len > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: next_len,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            out.push(c);
        }
    }
    Ok(Value::text(&out))
}

fn eval_ascii(args: &[Value]) -> Result<Value> {
    if args.len() != 1 {
        return Err(invalid("ASCII requires exactly 1 argument"));
    }
    let Some(s) = as_text(&args[0], "ASCII")? else {
        return Ok(Value::Null);
    };
    let code = s.chars().next().map_or(0i32, |c| c as i32);
    Ok(Value::Int32(code))
}

fn eval_chr(args: &[Value]) -> Result<Value> {
    if args.len() != 1 {
        return Err(invalid("CHR requires exactly 1 argument"));
    }
    let Some(code) = as_i64_arg(&args[0], "CHR")? else {
        return Ok(Value::Null);
    };
    if code == 0 {
        return Err(param_err("null character not permitted"));
    }
    if code < 0 {
        return Err(param_err(
            "requested character not valid for encoding: negative code point",
        ));
    }
    let u = u32::try_from(code).map_err(|_| param_err("requested character too large"))?;
    let ch = char::from_u32(u).ok_or_else(|| {
        param_err(format!(
            "requested character {code} is not a valid Unicode scalar"
        ))
    })?;
    let mut buf = [0u8; 4];
    Ok(Value::text(ch.encode_utf8(&mut buf)))
}

fn quote_ident_pg(s: &str) -> String {
    let simple = !s.is_empty()
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b == b'_' || (i > 0 && b.is_ascii_digit()))
        && !is_pg_reserved_keyword(s);
    if simple {
        return s.to_owned();
    }
    let mut out = String::new();
    out.push('"');
    for ch in s.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

fn is_pg_reserved_keyword(s: &str) -> bool {
    matches!(
        s,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "column"
            | "constraint"
            | "create"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "default"
            | "deferrable"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "in"
            | "initially"
            | "intersect"
            | "into"
            | "lateral"
            | "leading"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "not"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "select"
            | "session_user"
            | "some"
            | "symmetric"
            | "system_user"
            | "table"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

fn quote_literal_pg(s: &str) -> String {
    let has_bs = s.contains('\\');
    let mut out = String::new();
    if has_bs {
        out.push('E');
    }
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

fn append_padded_metered(
    rc: &dyn Resources,
    out: &mut String,
    text: &str,
    width: i32,
    left_align: bool,
    guard: &mut Reservation<'_>,
) -> Result<()> {
    let abs_w = width.unsigned_abs() as usize;
    let char_len = text.chars().count();
    let pad = abs_w.saturating_sub(char_len);
    let add = text.len().saturating_add(pad);
    let next_len = out.len().saturating_add(add);
    if next_len > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: next_len,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    guard.grow(add)?;
    let align_left = left_align || width < 0;
    if align_left {
        out.push_str(text);
        for i in 0..pad {
            if (i & 0xfff) == 0 {
                rc.check_cancel()?;
            }
            out.push(' ');
        }
    } else {
        for i in 0..pad {
            if (i & 0xfff) == 0 {
                rc.check_cancel()?;
            }
            out.push(' ');
        }
        out.push_str(text);
    }
    Ok(())
}

fn push_format_lit(out: &mut String, s: &str, guard: &mut Reservation<'_>) -> Result<()> {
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

fn parse_pos_uint(bytes: &[u8], pos: &mut usize) -> Option<usize> {
    let start = *pos;
    let mut n = 0usize;
    while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
        n = n
            .checked_mul(10)?
            .checked_add(usize::from(bytes[*pos] - b'0'))?;
        *pos += 1;
    }
    (*pos > start).then_some(n)
}

fn eval_format(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.is_empty() {
        return Err(invalid("FORMAT requires at least 1 argument"));
    }
    let Some(fmt) = as_text(&args[0], "FORMAT")? else {
        return Ok(Value::Null);
    };
    let params = &args[1..];
    let bytes = fmt.as_bytes();
    let mut guard = Reservation::new(rc);
    let mut out = String::new();
    let mut i = 0usize;
    let mut steps = 0u64;
    let mut next_arg = 1usize; // 1-based into `params`

    while i < bytes.len() {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if bytes[i] != b'%' {
            let ch = fmt[i..].chars().next().expect("valid utf8");
            let end = i + ch.len_utf8();
            push_format_lit(&mut out, &fmt[i..end], &mut guard)?;
            i = end;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            return Err(param_err("unterminated format() type specifier"));
        }
        if bytes[i] == b'%' {
            push_format_lit(&mut out, "%", &mut guard)?;
            i += 1;
            continue;
        }

        // Optional positional argument index: `%n$`
        let mut arg_pos: Option<usize> = None;
        let save = i;
        if let Some(n) = parse_pos_uint(bytes, &mut i) {
            if i < bytes.len() && bytes[i] == b'$' {
                if n == 0 {
                    return Err(param_err(
                        "format specifies argument 0, but arguments are 1-based",
                    ));
                }
                arg_pos = Some(n);
                i += 1;
            } else {
                i = save;
            }
        }

        // Optional `-` left-align flag
        let mut left_align = false;
        while i < bytes.len() && bytes[i] == b'-' {
            left_align = true;
            i += 1;
        }

        // Optional width: integer or `*` or `*n$`
        let mut width: i32 = 0;
        if i < bytes.len() && bytes[i] == b'*' {
            i += 1;
            let w_idx = if let Some(n) = parse_pos_uint(bytes, &mut i) {
                if i < bytes.len() && bytes[i] == b'$' {
                    if n == 0 {
                        return Err(param_err(
                            "format specifies argument 0, but arguments are 1-based",
                        ));
                    }
                    i += 1;
                    n
                } else {
                    return Err(param_err(
                        "width argument position must be terminated by '$'",
                    ));
                }
            } else {
                let idx = next_arg;
                next_arg += 1;
                idx
            };
            let w_val = params
                .get(w_idx - 1)
                .ok_or_else(|| param_err("too few arguments for format()"))?;
            if !matches!(w_val, Value::Null) {
                let n = w_val
                    .as_i64()
                    .ok_or_else(|| param_err("width argument must be an integer"))?;
                width = i32::try_from(n).map_err(|_| param_err("width argument out of range"))?;
            }
        } else if let Some(w_u) = parse_pos_uint(bytes, &mut i) {
            width = i32::try_from(w_u).map_err(|_| param_err("width out of range"))?;
        }

        if i >= bytes.len() {
            return Err(param_err("unterminated format() type specifier"));
        }
        let conv = bytes[i];
        i += 1;
        let idx = match arg_pos {
            Some(p) => p,
            None => {
                let cur = next_arg;
                next_arg += 1;
                cur
            }
        };
        let val = params
            .get(idx - 1)
            .ok_or_else(|| param_err("too few arguments for format()"))?;
        let rendered = match conv {
            b's' => match val {
                Value::Null => String::new(),
                other => other
                    .pg_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
                    .unwrap_or_default(),
            },
            b'I' => match val {
                Value::Null => {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::NullValueNotAllowed,
                        "null values cannot be formatted as an SQL identifier",
                    ));
                }
                other => quote_ident_pg(
                    &other
                        .pg_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
                        .unwrap_or_default(),
                ),
            },
            b'L' => match val {
                Value::Null => "NULL".to_owned(),
                other => quote_literal_pg(
                    &other
                        .pg_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
                        .unwrap_or_default(),
                ),
            },
            _ => {
                return Err(param_err(format!(
                    "unrecognized format() type specifier {:?}",
                    conv as char
                )));
            }
        };
        append_padded_metered(rc, &mut out, &rendered, width, left_align, &mut guard)?;
    }

    drop(guard);
    Ok(Value::text(&out))
}

fn eval_md5(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 1 {
        return Err(invalid("MD5 requires exactly 1 argument"));
    }
    let bytes: &[u8] = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Text(s) => s.as_bytes(),
        Value::Bytes(b) => b.as_ref(),
        other => {
            return Err(invalid(format!(
                "MD5 requires text or bytea argument, found {:?}",
                value_data_type(other)
            )));
        }
    };
    let digest = md5_digest(bytes, rc)?;
    let mut hex = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(Value::text(&hex))
}

/// Pure-Rust RFC 1321 MD5 digest with cooperative cancellation on large inputs.
pub(crate) fn md5_digest(input: &[u8], rc: &dyn Resources) -> Result<[u8; 16]> {
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let compress = |st: &mut [u32; 4], block: &[u8; 64]| {
        let mut m = [0u32; 16];
        for (j, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            m[j] = u32::from_le_bytes(*chunk);
        }
        let [mut a, mut b, mut c, mut d] = *st;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = tmp;
        }
        st[0] = st[0].wrapping_add(a);
        st[1] = st[1].wrapping_add(b);
        st[2] = st[2].wrapping_add(c);
        st[3] = st[3].wrapping_add(d);
    };

    let full_blocks = input.len() / 64;
    for b_idx in 0..full_blocks {
        if b_idx & 0xff == 0 {
            rc.check_cancel()?;
        }
        let mut block = [0u8; 64];
        block.copy_from_slice(&input[b_idx * 64..(b_idx + 1) * 64]);
        compress(&mut state, &block);
    }

    let rem = &input[full_blocks * 64..];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut pad = [0u8; 128];
    pad[..rem.len()].copy_from_slice(rem);
    pad[rem.len()] = 0x80;
    let pad_len = if rem.len() < 56 { 64 } else { 128 };
    pad[pad_len - 8..pad_len].copy_from_slice(&bit_len.to_le_bytes());

    let mut blk = [0u8; 64];
    blk.copy_from_slice(&pad[..64]);
    compress(&mut state, &blk);
    if pad_len == 128 {
        blk.copy_from_slice(&pad[64..128]);
        compress(&mut state, &blk);
    }

    let mut out = [0u8; 16];
    for (j, word) in state.iter().enumerate() {
        out[j * 4..(j + 1) * 4].copy_from_slice(&word.to_le_bytes());
    }
    Ok(out)
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn eval_encode(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 2 {
        return Err(invalid("ENCODE requires exactly 2 arguments"));
    }
    let bytes: &[u8] = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Bytes(b) => b.as_ref(),
        other => {
            return Err(invalid(format!(
                "ENCODE first argument must be bytea, found {:?}",
                value_data_type(other)
            )));
        }
    };
    let Some(fmt) = as_text(&args[1], "ENCODE")? else {
        return Ok(Value::Null);
    };
    let fmt_low = fmt.to_ascii_lowercase();
    match fmt_low.as_str() {
        "hex" => {
            let out_len = bytes.len().saturating_mul(2);
            if out_len > MAX_SCALAR_STRING_BYTES {
                return Err(invalid(
                    "ENCODE output exceeds maximum scalar string length",
                ));
            }
            let _guard = reserve_scalar_bytes(rc, out_len)?;
            // alloc-bounded: pre-reserved via reserve_scalar_bytes
            let mut out = String::with_capacity(out_len);
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for (idx, &b) in bytes.iter().enumerate() {
                if idx & 0xfff == 0 {
                    rc.check_cancel()?;
                }
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xf) as usize] as char);
            }
            Ok(Value::text(&out))
        }
        "base64" | "base64url" => {
            let url = fmt_low == "base64url";
            let out = b64_encode_pg(bytes, url, rc)?;
            Ok(Value::text(&out))
        }
        "escape" => {
            let est = bytes.len().saturating_mul(4);
            let _guard = reserve_scalar_bytes(rc, est.min(MAX_SCALAR_STRING_BYTES))?;
            let mut out = String::new();
            for (idx, &b) in bytes.iter().enumerate() {
                if idx & 0xfff == 0 {
                    rc.check_cancel()?;
                }
                if b == 0 || b >= 0x80 {
                    out.push('\\');
                    out.push((b'0' + (b >> 6)) as char);
                    out.push((b'0' + ((b >> 3) & 7)) as char);
                    out.push((b'0' + (b & 7)) as char);
                } else if b == b'\\' {
                    out.push_str("\\\\");
                } else {
                    out.push(b as char);
                }
                if out.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(invalid(
                        "ENCODE output exceeds maximum scalar string length",
                    ));
                }
            }
            Ok(Value::text(&out))
        }
        _ => Err(param_err(format!("unrecognized encoding: {fmt:?}"))),
    }
}

fn b64_encode_pg(src: &[u8], url: bool, rc: &dyn Resources) -> Result<String> {
    let alphabet = if url { B64_URL } else { B64_STD };
    let est = (src.len() / 3 + 1).saturating_mul(4);
    let est = est.saturating_add(est / 76 + 1);
    if est > MAX_SCALAR_STRING_BYTES {
        return Err(invalid(
            "ENCODE output exceeds maximum scalar string length",
        ));
    }
    let _guard = reserve_scalar_bytes(rc, est)?;
    // alloc-bounded: pre-reserved via reserve_scalar_bytes
    let mut out = String::with_capacity(est);
    let mut line_chars = 0usize;
    let (chunks, rem) = src.as_chunks::<3>();
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        let buf = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(alphabet[((buf >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((buf >> 12) & 0x3f) as usize] as char);
        out.push(alphabet[((buf >> 6) & 0x3f) as usize] as char);
        out.push(alphabet[(buf & 0x3f) as usize] as char);
        line_chars += 4;
        if !url && line_chars >= 76 {
            out.push('\n');
            line_chars = 0;
        }
    }
    if rem.len() == 1 {
        let buf = u32::from(rem[0]) << 16;
        out.push(alphabet[((buf >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((buf >> 12) & 0x3f) as usize] as char);
        if !url {
            out.push_str("==");
        }
    } else if rem.len() == 2 {
        let buf = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
        out.push(alphabet[((buf >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((buf >> 12) & 0x3f) as usize] as char);
        out.push(alphabet[((buf >> 6) & 0x3f) as usize] as char);
        if !url {
            out.push('=');
        }
    }
    Ok(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn eval_decode(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 2 {
        return Err(invalid("DECODE requires exactly 2 arguments"));
    }
    let (Some(src), Some(fmt)) = (as_text(&args[0], "DECODE")?, as_text(&args[1], "DECODE")?)
    else {
        return Ok(Value::Null);
    };
    let fmt_low = fmt.to_ascii_lowercase();
    match fmt_low.as_str() {
        "hex" => {
            let _guard = reserve_scalar_bytes(rc, src.len() / 2 + 1)?;
            let mut out = Vec::new();
            let bytes = src.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                if i & 0xfff == 0 {
                    rc.check_cancel()?;
                }
                let b = bytes[i];
                if matches!(b, b' ' | b'\n' | b'\t' | b'\r') {
                    i += 1;
                    continue;
                }
                let hi = hex_val(b).ok_or_else(|| param_err("invalid hexadecimal digit"))?;
                i += 1;
                if i >= bytes.len() {
                    return Err(param_err("invalid hexadecimal data: odd number of digits"));
                }
                let lo = hex_val(bytes[i]).ok_or_else(|| param_err("invalid hexadecimal digit"))?;
                i += 1;
                out.push((hi << 4) | lo);
            }
            Ok(Value::bytes(out))
        }
        "base64" | "base64url" => {
            let url = fmt_low == "base64url";
            let out = b64_decode_pg(src.as_bytes(), url, rc)?;
            Ok(Value::bytes(out))
        }
        "escape" => {
            let _guard = reserve_scalar_bytes(rc, src.len())?;
            let bytes = src.as_bytes();
            let mut out = Vec::new();
            let mut i = 0usize;
            while i < bytes.len() {
                if i & 0xfff == 0 {
                    rc.check_cancel()?;
                }
                if bytes[i] != b'\\' {
                    out.push(bytes[i]);
                    i += 1;
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                    out.push(b'\\');
                    i += 2;
                } else if i + 3 < bytes.len()
                    && (b'0'..=b'3').contains(&bytes[i + 1])
                    && (b'0'..=b'7').contains(&bytes[i + 2])
                    && (b'0'..=b'7').contains(&bytes[i + 3])
                {
                    let val = ((bytes[i + 1] - b'0') << 6)
                        | ((bytes[i + 2] - b'0') << 3)
                        | (bytes[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                } else {
                    return Err(param_err("invalid input syntax for type bytea escape"));
                }
            }
            Ok(Value::bytes(out))
        }
        _ => Err(param_err(format!("unrecognized encoding: {fmt:?}"))),
    }
}

fn b64_decode_pg(src: &[u8], url: bool, rc: &dyn Resources) -> Result<Vec<u8>> {
    let _guard = reserve_scalar_bytes(rc, src.len())?;
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut pos = 0u8;
    let mut end = 0u8;
    for (idx, &raw) in src.iter().enumerate() {
        if idx & 0xfff == 0 {
            rc.check_cancel()?;
        }
        if matches!(raw, b' ' | b'\t' | b'\n' | b'\r') {
            continue;
        }
        let c = if url {
            match raw {
                b'-' => b'+',
                b'_' => b'/',
                b'+' | b'/' => {
                    return Err(param_err("invalid symbol found while decoding base64url"));
                }
                other => other,
            }
        } else {
            raw
        };
        let b: u32 = if c == b'=' {
            if end == 0 || pos != 3 {
                if pos == 2 {
                    end = 1;
                } else if pos == 3 {
                    end = 2;
                } else {
                    return Err(param_err("unexpected \"=\" while decoding base64 sequence"));
                }
            }
            0
        } else {
            if end != 0 {
                return Err(param_err("invalid symbol after padding in base64 sequence"));
            }
            match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a' + 26),
                b'0'..=b'9' => u32::from(c - b'0' + 52),
                b'+' => 62,
                b'/' => 63,
                _ => {
                    return Err(param_err(
                        "invalid symbol found while decoding base64 sequence",
                    ));
                }
            }
        };
        buf = (buf << 6) | b;
        pos += 1;
        if pos == 4 {
            out.push(((buf >> 16) & 0xff) as u8);
            if end == 0 || end > 1 {
                out.push(((buf >> 8) & 0xff) as u8);
            }
            if end == 0 || end > 2 {
                out.push((buf & 0xff) as u8);
            }
            buf = 0;
            pos = 0;
        }
    }
    if url && end == 0 && pos == 2 {
        buf <<= 12;
        out.push(((buf >> 16) & 0xff) as u8);
    } else if url && end == 0 && pos == 3 {
        buf <<= 6;
        out.push(((buf >> 16) & 0xff) as u8);
        out.push(((buf >> 8) & 0xff) as u8);
    } else if pos != 0 {
        return Err(param_err("invalid base64 end sequence"));
    }
    Ok(out)
}
