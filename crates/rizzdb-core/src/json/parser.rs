//! Pure-Rust RFC 8259 streaming JSON lexer, validator, canonical formatter, and `O(depth)`
//! path/array/indexable extractors (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
//!
//! Operates directly on `&str` with a fixed `O(depth)` explicit stack (no recursive descent on
//! untrusted depth and zero DOM allocation). Matches `serde_json` (with `arbitrary_precision`
//! semantics) for RFC 8259 acceptance, UTF-16 surrogate-pair unescaping, canonical string
//! escaping, verbatim number preservation, and finite `f64` formatting.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::borrow::Cow;
use core::fmt::Write as _;

use crate::error::{Error, Result};
use crate::json::{JsonIndexEvent, JsonScalarRef};

/// Maximum container nesting depth accepted by the JSON parser (matches `serde_json`'s default
/// recursion limit of 127 nested containers so hostile deeply nested inputs never overflow the
/// stack).
pub const MAX_JSON_NESTING_DEPTH: usize = 127;

#[inline]
pub(crate) fn invalid_json(msg: impl Into<String>) -> Error {
    Error::InvalidJson {
        message: msg.into(),
    }
}

/// Borrowed raw JSON string literal payload (interior bytes between opening and closing `"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawJsonStr<'a> {
    pub(crate) raw: &'a str,
    pub(crate) escaped: bool,
}

impl<'a> RawJsonStr<'a> {
    /// Raw interior slice between quotes (may contain backslash escape sequences when
    /// [`RawJsonStr::is_escaped`] is `true`).
    #[inline]
    #[must_use]
    pub const fn raw(&self) -> &'a str {
        self.raw
    }

    /// Returns `true` if the raw slice contains backslash escape sequences.
    #[inline]
    #[must_use]
    pub const fn is_escaped(&self) -> bool {
        self.escaped
    }

    /// Returns the unescaped UTF-8 string, borrowing zero-copy when `!self.is_escaped()`.
    pub fn unescape(&self) -> Result<Cow<'a, str>> {
        if !self.escaped {
            return Ok(Cow::Borrowed(self.raw));
        }
        let mut out = String::with_capacity(self.raw.len());
        self.unescape_into(&mut out)?;
        Ok(Cow::Owned(out))
    }

    /// Appends the unescaped UTF-8 string into `out`.
    pub(crate) fn unescape_into(&self, out: &mut String) -> Result<()> {
        if !self.escaped {
            out.push_str(self.raw);
            return Ok(());
        }
        unescape_json_str_into(self.raw, out)
    }

    /// Compares this raw JSON string against an already-unescaped `target` string without
    /// allocating when `!self.is_escaped()`.
    pub fn eq_unescaped(&self, target: &str) -> Result<bool> {
        if !self.escaped {
            return Ok(self.raw == target);
        }
        let dec = self.unescape()?;
        Ok(dec.as_ref() == target)
    }
}

/// Zero-copy view of one validated RFC 8259 JSON value inside an input `&str`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JsonSlice<'a> {
    Null,
    Bool(bool),
    /// Verbatim RFC 8259 number lexeme (e.g. `42`, `-0.0`, `1e20`, `18446744073709551615`).
    Number(&'a str),
    /// Raw interior slice of a JSON string literal (between quotes).
    Str(RawJsonStr<'a>),
    /// Full `[...]` slice in the input text.
    Array(&'a str),
    /// Full `{...}` slice in the input text.
    Object(&'a str),
}

#[inline]
const fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn hex_val(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'a'..=b'f' => Some(u16::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u16::from(b - b'A' + 10)),
        _ => None,
    }
}

fn parse_hex4(bytes: &[u8], pos: usize) -> Result<u16> {
    if pos + 4 > bytes.len() {
        return Err(invalid_json("truncated \\uXXXX unicode escape"));
    }
    let h0 = hex_val(bytes[pos]).ok_or_else(|| invalid_json("invalid hex digit in \\u escape"))?;
    let h1 =
        hex_val(bytes[pos + 1]).ok_or_else(|| invalid_json("invalid hex digit in \\u escape"))?;
    let h2 =
        hex_val(bytes[pos + 2]).ok_or_else(|| invalid_json("invalid hex digit in \\u escape"))?;
    let h3 =
        hex_val(bytes[pos + 3]).ok_or_else(|| invalid_json("invalid hex digit in \\u escape"))?;
    Ok((h0 << 12) | (h1 << 8) | (h2 << 4) | h3)
}

/// Decodes a validated RFC 8259 string interior (containing at least one `\`) into `out`.
pub(crate) fn unescape_json_str_into(raw: &str, out: &mut String) -> Result<()> {
    let b = raw.as_bytes();
    let mut i = 0usize;
    let mut seg_start = 0usize;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        if seg_start < i {
            out.push_str(&raw[seg_start..i]);
        }
        i += 1;
        if i >= b.len() {
            return Err(invalid_json("trailing backslash in JSON string"));
        }
        match b[i] {
            b'"' => {
                out.push('"');
                i += 1;
            }
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'/' => {
                out.push('/');
                i += 1;
            }
            b'b' => {
                out.push('\u{0008}');
                i += 1;
            }
            b'f' => {
                out.push('\u{000C}');
                i += 1;
            }
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'u' => {
                i += 1;
                let code = parse_hex4(b, i)?;
                i += 4;
                if (0xD800..=0xDBFF).contains(&code) {
                    if i + 6 > b.len() || b[i] != b'\\' || b[i + 1] != b'u' {
                        return Err(invalid_json("lone leading UTF-16 surrogate in JSON string"));
                    }
                    let lo = parse_hex4(b, i + 2)?;
                    if !(0xDC00..=0xDFFF).contains(&lo) {
                        return Err(invalid_json(
                            "invalid trailing UTF-16 surrogate in JSON string",
                        ));
                    }
                    i += 6;
                    let cp = 0x10000 + ((u32::from(code - 0xD800) << 10) | u32::from(lo - 0xDC00));
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| invalid_json("invalid unicode scalar value"))?;
                    out.push(ch);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return Err(invalid_json(
                        "lone trailing UTF-16 surrogate in JSON string",
                    ));
                } else {
                    let ch = char::from_u32(u32::from(code))
                        .ok_or_else(|| invalid_json("invalid unicode scalar value"))?;
                    out.push(ch);
                }
            }
            _ => return Err(invalid_json("invalid escape sequence in JSON string")),
        }
        seg_start = i;
    }
    if seg_start < b.len() {
        out.push_str(&raw[seg_start..]);
    }
    Ok(())
}

/// Returns `true` if a validated RFC 8259 number lexeme is already in canonical form (matching
/// `serde_json` with `arbitrary_precision`: lowercase `e` and explicit `+` or `-` exponent sign).
pub(crate) fn raw_number_is_canonical(raw: &str) -> bool {
    let b = raw.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'E' {
            return false;
        }
        if c == b'e' && !matches!(b.get(i + 1), Some(b'+' | b'-')) {
            return false;
        }
    }
    true
}

/// Writes a validated RFC 8259 number lexeme in canonical form (`E` -> `e`, unsigned exponent
/// gets explicit `+`, matching `serde_json` with `arbitrary_precision`).
pub(crate) fn write_canonical_number(out: &mut String, raw: &str) {
    if raw_number_is_canonical(raw) {
        out.push_str(raw);
        return;
    }
    let b = raw.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'e' || c == b'E' {
            out.push_str(&raw[..i]);
            out.push('e');
            if !matches!(b.get(i + 1), Some(b'+' | b'-')) {
                out.push('+');
            }
            out.push_str(&raw[i + 1..]);
            return;
        }
    }
    out.push_str(raw);
}

/// Writes a JSON string literal matching `serde_json`'s canonical escaping into `out`.
pub(crate) fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&str> = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0x08 => Some("\\b"),
            0x0C => Some("\\f"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1F => None,
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        if let Some(seq) = esc {
            out.push_str(seq);
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let buf = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0x0F) as usize],
            ];
            // Safe: all 6 bytes are ASCII.
            if let Ok(seq) = core::str::from_utf8(&buf) {
                out.push_str(seq);
            }
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

/// Formats a finite `f64` into `out` matching `serde_json::Number::from_f64` (`zmij` / shortest
/// round-trip representation with fixed decimal notation for exponents in `-5..=15` and explicit
/// `.0` for integral floats).
///
/// # Errors
///
/// Returns [`Error::InvalidJson`] if `f` is `NaN` or infinite.
pub(crate) fn format_json_f64(out: &mut String, f: f64) -> Result<()> {
    if !f.is_finite() {
        return Err(invalid_json(format!("non-finite float in JSON: {f}")));
    }
    if f == 0.0 {
        if f.is_sign_negative() {
            out.push_str("-0.0");
        } else {
            out.push_str("0.0");
        }
        return Ok(());
    }
    if f.is_sign_negative() {
        out.push('-');
    }
    let abs = f.abs();
    // Format shortest round-trip scientific notation using Rust std's Dragonbox formatter into a
    // tiny stack buffer (`d[.dddddddddddddddd]e[-]ddd` is at most 26 bytes).
    let mut sci = String::with_capacity(32);
    let _ = write!(sci, "{abs:e}");
    let Some((mant, exp_str)) = sci.split_once('e') else {
        out.push_str(&sci);
        return Ok(());
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    // Extract pure decimal digits from `mant` (stripping the single `.` if present).
    let mut digits = [0u8; 24];
    let mut n_digits = 0usize;
    for &b in mant.as_bytes() {
        if b != b'.' && n_digits < digits.len() {
            digits[n_digits] = b;
            n_digits += 1;
        }
    }
    let digits = &digits[..n_digits];
    if (-5..=15).contains(&exp) {
        if exp >= 0 {
            let int_len = (exp as usize) + 1;
            if int_len >= digits.len() {
                for &d in digits {
                    out.push(char::from(d));
                }
                for _ in 0..(int_len - digits.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                for &d in &digits[..int_len] {
                    out.push(char::from(d));
                }
                out.push('.');
                for &d in &digits[int_len..] {
                    out.push(char::from(d));
                }
            }
        } else {
            out.push_str("0.");
            let leading_zeros = ((-exp) as usize) - 1;
            for _ in 0..leading_zeros {
                out.push('0');
            }
            for &d in digits {
                out.push(char::from(d));
            }
        }
    } else {
        out.push_str(mant);
        out.push('e');
        if exp >= 0 {
            out.push('+');
        }
        let _ = write!(out, "{exp}");
    }
    Ok(())
}

/// Formats a finite `f64` to a `String` matching `serde_json::Number::from_f64`.
pub(crate) fn format_json_f64_string(f: f64) -> Option<String> {
    if !f.is_finite() {
        return None;
    }
    let mut out = String::with_capacity(24);
    format_json_f64(&mut out, f).ok()?;
    Some(out)
}

#[inline]
pub(crate) fn number_as_i64(raw: &str) -> Option<i64> {
    raw.parse::<i64>().ok()
}

#[inline]
pub(crate) fn number_as_f64(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// Returns `Some(i)` if `raw` parses as an `i64` whose canonical decimal text equals `raw`
/// verbatim (rejecting `-0`, `1.0`, `1e2`, and `u64 > i64::MAX`).
pub(crate) fn number_as_lossless_i64(raw: &str) -> Option<i64> {
    if raw
        .as_bytes()
        .iter()
        .any(|&c| matches!(c, b'.' | b'e' | b'E'))
        || raw == "-0"
    {
        return None;
    }
    raw.parse::<i64>().ok()
}

/// Returns `Some(f)` if `raw` parses as a finite non-`-0.0` `f64` whose canonical JSON float
/// formatting equals `raw` verbatim (guaranteeing lossless subcolumn shredding round-trip).
pub(crate) fn number_as_lossless_f64(raw: &str) -> Option<f64> {
    let f = number_as_f64(raw)?;
    if f.to_bits() == (-0.0_f64).to_bits() {
        return None;
    }
    let formatted = format_json_f64_string(f)?;
    if formatted == raw { Some(f) } else { None }
}

/// Converts a raw RFC 8259 number lexeme into a `JsonScalarRef` if it round-trips losslessly as
/// `Int64` or `Float64`, returning `None` for `-0`, `-0.0`, `u64 > i64::MAX`, non-canonical
/// floats (e.g. `1.00`, `1e2`), or overflowing magnitudes.
pub(crate) fn number_to_lossless_scalar(raw: &str) -> Option<JsonScalarRef<'static>> {
    if let Some(i) = number_as_lossless_i64(raw) {
        Some(JsonScalarRef::Int64(i))
    } else {
        number_as_lossless_f64(raw).map(JsonScalarRef::Float64)
    }
}

/// Streaming RFC 8259 scanner over a UTF-8 `&str`.
pub(crate) struct Scanner<'a> {
    pub(crate) input: &'a str,
    pub(crate) bytes: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Scanner<'a> {
    #[inline]
    pub(crate) fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    pub(crate) fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && is_ws(self.bytes[self.pos]) {
            self.pos += 1;
        }
    }

    #[inline]
    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Scans and strictly validates an RFC 8259 JSON string literal starting at `"`.
    /// Returns the raw interior slice (without surrounding quotes) and whether any escape exists.
    pub(crate) fn scan_string(&mut self) -> Result<RawJsonStr<'a>> {
        if self.peek() != Some(b'"') {
            return Err(invalid_json("expected '\"' to start JSON string"));
        }
        self.pos += 1;
        let start = self.pos;
        let mut escaped = false;
        let b = self.bytes;
        let len = b.len();
        while self.pos < len {
            let c = b[self.pos];
            if c == b'"' {
                let raw = &self.input[start..self.pos];
                self.pos += 1;
                return Ok(RawJsonStr { raw, escaped });
            }
            if c < 0x20 {
                return Err(invalid_json("unescaped control character in JSON string"));
            }
            if c == b'\\' {
                escaped = true;
                self.pos += 1;
                if self.pos >= len {
                    return Err(invalid_json("unterminated escape sequence in JSON string"));
                }
                match b[self.pos] {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        self.pos += 1;
                    }
                    b'u' => {
                        self.pos += 1;
                        let code = parse_hex4(b, self.pos)?;
                        self.pos += 4;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.pos + 6 > len || b[self.pos] != b'\\' || b[self.pos + 1] != b'u'
                            {
                                return Err(invalid_json(
                                    "lone leading UTF-16 surrogate in JSON string",
                                ));
                            }
                            let lo = parse_hex4(b, self.pos + 2)?;
                            if !(0xDC00..=0xDFFF).contains(&lo) {
                                return Err(invalid_json(
                                    "invalid trailing UTF-16 surrogate in JSON string",
                                ));
                            }
                            self.pos += 6;
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(invalid_json(
                                "lone trailing UTF-16 surrogate in JSON string",
                            ));
                        }
                    }
                    _ => return Err(invalid_json("invalid escape character in JSON string")),
                }
                continue;
            }
            self.pos += 1;
        }
        Err(invalid_json("unterminated JSON string"))
    }

    /// Scans and strictly validates an RFC 8259 JSON number starting at `self.pos`.
    pub(crate) fn scan_number(&mut self) -> Result<&'a str> {
        let b = self.bytes;
        let len = b.len();
        let start = self.pos;
        if self.pos < len && b[self.pos] == b'-' {
            self.pos += 1;
        }
        if self.pos >= len {
            return Err(invalid_json("unexpected end of JSON number"));
        }
        if b[self.pos] == b'0' {
            self.pos += 1;
        } else if b[self.pos].is_ascii_digit() {
            self.pos += 1;
            while self.pos < len && b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        } else {
            return Err(invalid_json("invalid digit in JSON number"));
        }
        if self.pos < len && b[self.pos] == b'.' {
            self.pos += 1;
            if self.pos >= len || !b[self.pos].is_ascii_digit() {
                return Err(invalid_json(
                    "expected digit after decimal point in JSON number",
                ));
            }
            while self.pos < len && b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos < len && matches!(b[self.pos], b'e' | b'E') {
            self.pos += 1;
            if self.pos < len && matches!(b[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            if self.pos >= len || !b[self.pos].is_ascii_digit() {
                return Err(invalid_json("expected digit in JSON number exponent"));
            }
            while self.pos < len && b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        Ok(&self.input[start..self.pos])
    }

    /// Scans and validates one complete JSON value iteratively with `O(depth)` fixed stack
    /// (zero heap allocation), enforcing `base_depth + nested_depth <= MAX_JSON_NESTING_DEPTH`.
    pub(crate) fn scan_value(&mut self, base_depth: usize) -> Result<JsonSlice<'a>> {
        self.skip_ws();
        let start = self.pos;
        let first = self
            .peek()
            .ok_or_else(|| invalid_json("unexpected end of JSON input"))?;
        match first {
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Ok(JsonSlice::Null)
                } else {
                    Err(invalid_json("expected 'null'"))
                }
            }
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Ok(JsonSlice::Bool(true))
                } else {
                    Err(invalid_json("expected 'true'"))
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Ok(JsonSlice::Bool(false))
                } else {
                    Err(invalid_json("expected 'false'"))
                }
            }
            b'"' => Ok(JsonSlice::Str(self.scan_string()?)),
            b'-' | b'0'..=b'9' => Ok(JsonSlice::Number(self.scan_number()?)),
            b'[' | b'{' => {
                self.skip_container(base_depth)?;
                let raw = &self.input[start..self.pos];
                if first == b'[' {
                    Ok(JsonSlice::Array(raw))
                } else {
                    Ok(JsonSlice::Object(raw))
                }
            }
            _ => Err(invalid_json(format!(
                "unexpected byte 0x{first:02x} in JSON value"
            ))),
        }
    }

    /// Iteratively skips and validates an array or object starting at `self.pos` using a fixed
    /// stack of container kinds (`0` = array, `1` = object). Zero heap allocations.
    fn skip_container(&mut self, base_depth: usize) -> Result<()> {
        const ARRAY: u8 = 0;
        const OBJECT: u8 = 1;
        let mut stack = [0u8; MAX_JSON_NESTING_DEPTH];
        let mut depth = 0usize;

        let open = self
            .peek()
            .ok_or_else(|| invalid_json("unexpected end of JSON container"))?;
        let push_frame =
            |stack: &mut [u8; MAX_JSON_NESTING_DEPTH], depth: &mut usize, kind: u8| -> Result<()> {
                if base_depth + *depth >= MAX_JSON_NESTING_DEPTH {
                    return Err(invalid_json("recursion limit exceeded"));
                }
                stack[*depth] = kind;
                *depth += 1;
                Ok(())
            };

        if open == b'[' {
            push_frame(&mut stack, &mut depth, ARRAY)?;
        } else if open == b'{' {
            push_frame(&mut stack, &mut depth, OBJECT)?;
        } else {
            return Err(invalid_json("expected '[' or '{'"));
        }
        self.pos += 1;
        let mut expect_first = true;

        while depth > 0 {
            self.skip_ws();
            let top = stack[depth - 1];
            let next = self
                .peek()
                .ok_or_else(|| invalid_json("unterminated JSON container"))?;

            if expect_first {
                if (top == ARRAY && next == b']') || (top == OBJECT && next == b'}') {
                    self.pos += 1;
                    depth -= 1;
                    expect_first = false;
                    continue;
                }
                if top == OBJECT {
                    self.scan_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err(invalid_json("expected ':' after object key"));
                    }
                    self.pos += 1;
                    self.skip_ws();
                }
                // Parse value at current position.
                let v = self
                    .peek()
                    .ok_or_else(|| invalid_json("expected JSON value"))?;
                match v {
                    b'[' => {
                        push_frame(&mut stack, &mut depth, ARRAY)?;
                        self.pos += 1;
                        expect_first = true;
                    }
                    b'{' => {
                        push_frame(&mut stack, &mut depth, OBJECT)?;
                        self.pos += 1;
                        expect_first = true;
                    }
                    b'"' => {
                        self.scan_string()?;
                        expect_first = false;
                    }
                    b'-' | b'0'..=b'9' => {
                        self.scan_number()?;
                        expect_first = false;
                    }
                    b'n' => {
                        if self.bytes.get(self.pos..self.pos + 4) != Some(b"null") {
                            return Err(invalid_json("expected 'null'"));
                        }
                        self.pos += 4;
                        expect_first = false;
                    }
                    b't' => {
                        if self.bytes.get(self.pos..self.pos + 4) != Some(b"true") {
                            return Err(invalid_json("expected 'true'"));
                        }
                        self.pos += 4;
                        expect_first = false;
                    }
                    b'f' => {
                        if self.bytes.get(self.pos..self.pos + 5) != Some(b"false") {
                            return Err(invalid_json("expected 'false'"));
                        }
                        self.pos += 5;
                        expect_first = false;
                    }
                    _ => {
                        return Err(invalid_json(format!(
                            "unexpected byte 0x{v:02x} in JSON container"
                        )));
                    }
                }
            } else {
                // After a completed element/member: expect `,` or closing delimiter.
                match next {
                    b',' => {
                        self.pos += 1;
                        self.skip_ws();
                        if top == OBJECT {
                            self.scan_string()?;
                            self.skip_ws();
                            if self.peek() != Some(b':') {
                                return Err(invalid_json("expected ':' after object key"));
                            }
                            self.pos += 1;
                            self.skip_ws();
                        }
                        let v = self
                            .peek()
                            .ok_or_else(|| invalid_json("expected JSON value after ','"))?;
                        match v {
                            b'[' => {
                                push_frame(&mut stack, &mut depth, ARRAY)?;
                                self.pos += 1;
                                expect_first = true;
                            }
                            b'{' => {
                                push_frame(&mut stack, &mut depth, OBJECT)?;
                                self.pos += 1;
                                expect_first = true;
                            }
                            b'"' => {
                                self.scan_string()?;
                                expect_first = false;
                            }
                            b'-' | b'0'..=b'9' => {
                                self.scan_number()?;
                                expect_first = false;
                            }
                            b'n' => {
                                if self.bytes.get(self.pos..self.pos + 4) != Some(b"null") {
                                    return Err(invalid_json("expected 'null'"));
                                }
                                self.pos += 4;
                                expect_first = false;
                            }
                            b't' => {
                                if self.bytes.get(self.pos..self.pos + 4) != Some(b"true") {
                                    return Err(invalid_json("expected 'true'"));
                                }
                                self.pos += 4;
                                expect_first = false;
                            }
                            b'f' => {
                                if self.bytes.get(self.pos..self.pos + 5) != Some(b"false") {
                                    return Err(invalid_json("expected 'false'"));
                                }
                                self.pos += 5;
                                expect_first = false;
                            }
                            _ => {
                                return Err(invalid_json(format!(
                                    "unexpected byte 0x{v:02x} after ',' in JSON container"
                                )));
                            }
                        }
                    }
                    b']' if top == ARRAY => {
                        self.pos += 1;
                        depth -= 1;
                        expect_first = false;
                    }
                    b'}' if top == OBJECT => {
                        self.pos += 1;
                        depth -= 1;
                        expect_first = false;
                    }
                    _ => return Err(invalid_json("expected ',' or closing delimiter")),
                }
            }
        }
        Ok(())
    }
}

/// Validates RFC 8259 JSON syntax (including UTF-16 surrogate pairs and 127-level nesting cap)
/// with **zero heap allocations**.
///
/// # Errors
///
/// Returns [`Error::InvalidJson`] if `input` is not a valid single RFC 8259 JSON value.
pub fn validate_json(input: &str) -> Result<()> {
    let mut sc = Scanner::new(input);
    sc.scan_value(0)?;
    sc.skip_ws();
    if sc.pos != sc.bytes.len() {
        return Err(invalid_json("trailing characters after JSON value"));
    }
    Ok(())
}

/// Checks that container nesting (`[` / `{`) outside JSON string literals does not exceed
/// `max_depth`, with zero heap allocations.
///
/// # Errors
///
/// Returns [`Error::InvalidJson`] if nesting depth exceeds `max_depth`.
pub(crate) fn check_json_depth(input: &str, max_depth: usize) -> Result<()> {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for &b in input.as_bytes() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'[' | b'{' => {
                if depth >= max_depth {
                    return Err(invalid_json("recursion limit exceeded"));
                }
                depth += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Checks whether a string literal's raw interior (already validated by `scan_string`) is in
/// canonical `serde_json` escaped form (i.e. re-escaping the unescaped string would produce the
/// exact same raw bytes).
fn raw_str_is_canonical(raw: &str) -> bool {
    let b = raw.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= b.len() {
            return false;
        }
        match b[i] {
            b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => {
                i += 1;
            }
            // `\/` canonicalizes to `/`.
            b'/' => return false,
            b'u' => {
                // Only lowercase `\u00XX` for non-shorthand control characters (`< 0x20` excluding
                // `\b`, `\f`, `\n`, `\r`, `\t`) is canonical!
                if i + 5 > b.len() {
                    return false;
                }
                if b[i + 1] != b'0' || b[i + 2] != b'0' {
                    return false;
                }
                let hi = b[i + 3];
                let lo = b[i + 4];
                if !matches!(hi, b'0' | b'1') || !matches!(lo, b'0'..=b'9' | b'a'..=b'f') {
                    return false;
                }
                let code = ((hi - b'0') << 4)
                    | if lo <= b'9' {
                        lo - b'0'
                    } else {
                        lo - b'a' + 10
                    };
                if matches!(code, 0x08 | 0x09 | 0x0A | 0x0C | 0x0D) {
                    return false;
                }
                i += 5;
            }
            _ => return false,
        }
    }
    true
}

/// Fast zero-allocation check: returns `Ok(true)` if `input` is ALREADY valid, compact, canonical
/// JSON (no whitespace outside strings, canonical string escapes, strictly ascending unique object
/// keys at every nesting level), `Ok(false)` if valid-looking but needs normalization via
/// `JsonTape`, or `Err(InvalidJson)` on syntax error.
pub(crate) fn is_already_canonical_json(input: &str) -> Result<bool> {
    if input.is_empty() {
        return Err(invalid_json("empty JSON input"));
    }
    let b = input.as_bytes();
    if is_ws(b[0]) || is_ws(b[b.len() - 1]) {
        return Ok(false);
    }
    let mut sc = Scanner::new(input);
    let canonical = check_canonical_rec(&mut sc, crate::DepthBudget::new(MAX_JSON_NESTING_DEPTH))?;
    if !canonical {
        return Ok(false);
    }
    if sc.pos != sc.bytes.len() {
        if is_ws(sc.bytes[sc.pos]) {
            return Ok(false);
        }
        return Err(invalid_json("trailing characters after JSON value"));
    }
    Ok(true)
}

fn check_canonical_rec(sc: &mut Scanner<'_>, budget: crate::DepthBudget) -> Result<bool> {
    let Some(next) = sc.peek() else {
        return Err(invalid_json("unexpected end of JSON input"));
    };
    if is_ws(next) {
        return Ok(false);
    }
    match next {
        b'n' => {
            if sc.bytes.get(sc.pos..sc.pos + 4) == Some(b"null") {
                sc.pos += 4;
                Ok(true)
            } else {
                Err(invalid_json("expected 'null'"))
            }
        }
        b't' => {
            if sc.bytes.get(sc.pos..sc.pos + 4) == Some(b"true") {
                sc.pos += 4;
                Ok(true)
            } else {
                Err(invalid_json("expected 'true'"))
            }
        }
        b'f' => {
            if sc.bytes.get(sc.pos..sc.pos + 5) == Some(b"false") {
                sc.pos += 5;
                Ok(true)
            } else {
                Err(invalid_json("expected 'false'"))
            }
        }
        b'"' => {
            let s = sc.scan_string()?;
            Ok(!s.escaped || raw_str_is_canonical(s.raw))
        }
        b'-' | b'0'..=b'9' => {
            let num = sc.scan_number()?;
            Ok(raw_number_is_canonical(num))
        }
        b'[' => {
            let Some(next_budget) = budget.try_enter() else {
                return Err(invalid_json("recursion limit exceeded"));
            };
            sc.pos += 1;
            if sc.peek() == Some(b']') {
                sc.pos += 1;
                return Ok(true);
            }
            loop {
                if !check_canonical_rec(sc, next_budget)? {
                    return Ok(false);
                }
                match sc.peek() {
                    Some(b',') => sc.pos += 1,
                    Some(b']') => {
                        sc.pos += 1;
                        return Ok(true);
                    }
                    Some(c) if is_ws(c) => return Ok(false),
                    _ => return Err(invalid_json("expected ',' or ']' in JSON array")),
                }
            }
        }
        b'{' => {
            let Some(next_budget) = budget.try_enter() else {
                return Err(invalid_json("recursion limit exceeded"));
            };
            sc.pos += 1;
            if sc.peek() == Some(b'}') {
                sc.pos += 1;
                return Ok(true);
            }
            let mut prev_key: Option<&str> = None;
            loop {
                if sc.peek().is_some_and(is_ws) {
                    return Ok(false);
                }
                let k = sc.scan_string()?;
                // If any key has escapes, fall back to tape normalization so key ordering uses
                // exact unescaped UTF-8 byte order (e.g. `"\n"` vs `" "` or `"\u001f"`).
                if k.escaped {
                    return Ok(false);
                }
                if let Some(prev) = prev_key
                    && k.raw <= prev
                {
                    return Ok(false);
                }
                prev_key = Some(k.raw);
                if sc.peek() != Some(b':') {
                    if sc.peek().is_some_and(is_ws) {
                        return Ok(false);
                    }
                    return Err(invalid_json("expected ':' after object key"));
                }
                sc.pos += 1;
                if !check_canonical_rec(sc, next_budget)? {
                    return Ok(false);
                }
                match sc.peek() {
                    Some(b',') => sc.pos += 1,
                    Some(b'}') => {
                        sc.pos += 1;
                        return Ok(true);
                    }
                    Some(c) if is_ws(c) => return Ok(false),
                    _ => return Err(invalid_json("expected ',' or '}' in JSON object")),
                }
            }
        }
        _ => Err(invalid_json(format!(
            "unexpected byte 0x{next:02x} in JSON value"
        ))),
    }
}

/// Scans a single object level `obj_str` (already bounded to `{...}`) looking for exact key
/// `target_key`, returning the **last** matching value (matching `serde_json` duplicate-key
/// last-wins semantics) in `O(depth)` stack space with zero DOM allocation.
pub(crate) fn stream_object_field<'a>(
    input: &'a str,
    target_key: &str,
    base_depth: usize,
) -> Result<Option<JsonSlice<'a>>> {
    let mut sc = Scanner::new(input);
    sc.skip_ws();
    if sc.peek() != Some(b'{') {
        // Validate root value if non-object (so malformed JSON still errors).
        sc.scan_value(base_depth)?;
        return Ok(None);
    }
    if base_depth >= MAX_JSON_NESTING_DEPTH {
        return Err(invalid_json("recursion limit exceeded"));
    }
    sc.pos += 1;
    sc.skip_ws();
    if sc.peek() == Some(b'}') {
        return Ok(None);
    }
    let mut found: Option<JsonSlice<'a>> = None;
    loop {
        sc.skip_ws();
        let key = sc.scan_string()?;
        sc.skip_ws();
        if sc.peek() != Some(b':') {
            return Err(invalid_json("expected ':' after object key"));
        }
        sc.pos += 1;
        let val = sc.scan_value(base_depth + 1)?;
        if key.eq_unescaped(target_key)? {
            found = Some(val);
        }
        sc.skip_ws();
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b'}') => break,
            _ => return Err(invalid_json("expected ',' or '}' in JSON object")),
        }
    }
    Ok(found)
}

/// Walks a dot-separated normalized `path` directly on canonical JSON text `input` in `O(depth)`
/// stack space with zero DOM allocation.
pub(crate) fn stream_extract_normalized_path<'a>(
    input: &'a str,
    path: &str,
) -> Result<Option<JsonSlice<'a>>> {
    if path.is_empty() {
        return Ok(None);
    }
    // Check for empty segments up front (matches `json_extract_normalized_path`).
    if path.split('.').any(str::is_empty) {
        return Ok(None);
    }
    let mut cur_slice = input;
    let mut depth = 0usize;
    let mut segs = path.split('.').peekable();
    while let Some(seg) = segs.next() {
        let Some(val) = stream_object_field(cur_slice, seg, depth)? else {
            return Ok(None);
        };
        if segs.peek().is_none() {
            return Ok(Some(val));
        }
        match val {
            JsonSlice::Object(obj) => {
                cur_slice = obj;
                depth += 1;
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// Extracts array element `idx` (0-based; negative counts from end) directly from `input` in
/// `O(depth)` stack space with zero DOM allocation.
pub(crate) fn stream_array_elem<'a>(input: &'a str, idx: i64) -> Result<Option<JsonSlice<'a>>> {
    let mut sc = Scanner::new(input);
    sc.skip_ws();
    if sc.peek() != Some(b'[') {
        sc.scan_value(0)?;
        return Ok(None);
    }
    let target: usize = if idx >= 0 {
        let Ok(u) = usize::try_from(idx) else {
            return Ok(None);
        };
        u
    } else {
        // Negative index: count elements in one zero-alloc pass, then resolve `len + idx`.
        let mut counter = Scanner::new(input);
        counter.skip_ws();
        counter.pos += 1; // '['
        counter.skip_ws();
        let mut len = 0usize;
        if counter.peek() != Some(b']') {
            loop {
                counter.scan_value(1)?;
                len += 1;
                counter.skip_ws();
                match counter.peek() {
                    Some(b',') => counter.pos += 1,
                    Some(b']') => break,
                    _ => return Err(invalid_json("expected ',' or ']' in JSON array")),
                }
            }
        }
        let Ok(len_i64) = i64::try_from(len) else {
            return Ok(None);
        };
        let Some(pos) = len_i64.checked_add(idx) else {
            return Ok(None);
        };
        if pos < 0 || pos >= len_i64 {
            return Ok(None);
        }
        usize::try_from(pos).unwrap_or(usize::MAX)
    };

    sc.pos += 1; // '['
    sc.skip_ws();
    if sc.peek() == Some(b']') {
        return Ok(None);
    }
    let mut cur = 0usize;
    loop {
        let val = sc.scan_value(1)?;
        if cur == target {
            return Ok(Some(val));
        }
        cur += 1;
        sc.skip_ws();
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b']') => return Ok(None),
            _ => return Err(invalid_json("expected ',' or ']' in JSON array")),
        }
    }
}

/// Streams every lossless indexable scalar and overflow event from a canonical JSON document `s`
/// up to `max_depth` levels in `O(depth)` scratch memory (zero DOM tree allocation).
pub(crate) fn stream_for_each_indexable<F>(s: &str, max_depth: usize, f: &mut F) -> Result<()>
where
    F: FnMut(JsonIndexEvent<'_>),
{
    let mut sc = Scanner::new(s);
    sc.skip_ws();
    match sc.peek() {
        Some(b'n') => {
            sc.scan_value(0)?;
            return Ok(());
        }
        Some(b'{') => {}
        Some(_) => {
            sc.scan_value(0)?;
            f(JsonIndexEvent::OverflowAny);
            return Ok(());
        }
        None => return Err(invalid_json("empty JSON input")),
    }
    if max_depth == 0 {
        sc.pos += 1;
        sc.skip_ws();
        if sc.peek() != Some(b'}') {
            f(JsonIndexEvent::OverflowAny);
        }
        return Ok(());
    }
    let mut prefix = String::new();
    let mut key_buf = String::new();
    let mut val_buf = String::new();
    stream_object_indexable(
        &mut sc,
        crate::DepthBudget::new(max_depth),
        &mut prefix,
        &mut key_buf,
        &mut val_buf,
        f,
    )
}

fn stream_object_indexable<F>(
    sc: &mut Scanner<'_>,
    budget: crate::DepthBudget,
    prefix: &mut String,
    key_buf: &mut String,
    val_buf: &mut String,
    f: &mut F,
) -> Result<()>
where
    F: FnMut(JsonIndexEvent<'_>),
{
    if sc.peek() != Some(b'{') {
        return Err(invalid_json("expected '{'"));
    }
    let open_pos = sc.pos;
    sc.pos += 1;
    sc.skip_ws();
    if sc.peek() == Some(b'}') {
        sc.pos += 1;
        return Ok(());
    }
    let Some(next_budget) = budget.try_enter() else {
        // Non-empty object at `depth >= max_depth` triggers `OverflowAny`; skip its body.
        sc.pos = open_pos;
        sc.scan_value(budget.depth())?;
        f(JsonIndexEvent::OverflowAny);
        return Ok(());
    };
    let next_depth = next_budget.depth();
    let saved_len = prefix.len();
    loop {
        sc.skip_ws();
        let raw_key = sc.scan_string()?;
        sc.skip_ws();
        if sc.peek() != Some(b':') {
            return Err(invalid_json("expected ':' after object key"));
        }
        sc.pos += 1;
        sc.skip_ws();

        let key_str: &str = if !raw_key.escaped {
            raw_key.raw
        } else {
            key_buf.clear();
            raw_key.unescape_into(key_buf)?;
            key_buf.as_str()
        };

        if key_str.is_empty()
            || key_str.as_bytes().contains(&b'.')
            || key_str.as_bytes().contains(&0)
        {
            sc.scan_value(next_depth)?;
            f(JsonIndexEvent::OverflowAny);
        } else {
            if saved_len > 0 {
                prefix.push('.');
            }
            prefix.push_str(key_str);

            match sc.peek() {
                Some(b'{') => {
                    f(JsonIndexEvent::OverflowPath(prefix.as_str()));
                    stream_object_indexable(sc, next_budget, prefix, key_buf, val_buf, f)?;
                }
                Some(b'[') => {
                    sc.scan_value(next_depth)?;
                    f(JsonIndexEvent::OverflowPath(prefix.as_str()));
                }
                Some(b'n') => {
                    sc.scan_value(next_depth)?;
                }
                Some(b't') => {
                    sc.scan_value(next_depth)?;
                    f(JsonIndexEvent::Scalar(
                        prefix.as_str(),
                        JsonScalarRef::Bool(true),
                    ));
                }
                Some(b'f') => {
                    sc.scan_value(next_depth)?;
                    f(JsonIndexEvent::Scalar(
                        prefix.as_str(),
                        JsonScalarRef::Bool(false),
                    ));
                }
                Some(b'"') => {
                    let raw_val = sc.scan_string()?;
                    if !raw_val.escaped {
                        f(JsonIndexEvent::Scalar(
                            prefix.as_str(),
                            JsonScalarRef::Text(raw_val.raw),
                        ));
                    } else {
                        val_buf.clear();
                        raw_val.unescape_into(val_buf)?;
                        f(JsonIndexEvent::Scalar(
                            prefix.as_str(),
                            JsonScalarRef::Text(val_buf.as_str()),
                        ));
                    }
                }
                Some(b'-' | b'0'..=b'9') => {
                    let num = sc.scan_number()?;
                    match number_to_lossless_scalar(num) {
                        Some(sv) => f(JsonIndexEvent::Scalar(prefix.as_str(), sv)),
                        None => f(JsonIndexEvent::OverflowPath(prefix.as_str())),
                    }
                }
                _ => return Err(invalid_json("unexpected token in JSON object value")),
            }

            prefix.truncate(saved_len);
        }

        sc.skip_ws();
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b'}') => {
                sc.pos += 1;
                break;
            }
            _ => return Err(invalid_json("expected ',' or '}' in JSON object")),
        }
    }
    Ok(())
}
