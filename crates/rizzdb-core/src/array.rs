//! Native PostgreSQL array parsing, canonical formatting, subscripting, and v3 binary wire codecs.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::semantics::format_pg_array_element;
use crate::types::DataType;
use crate::value::Value;

/// Maximum number of dimensions supported by PostgreSQL arrays (`MAXDIM`).
pub const MAX_ARRAY_DIMS: usize = 6;

/// Parsed PostgreSQL array (empty, 1D, or multi-dimensional rectangular) in row-major order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgArray {
    /// Length of each dimension (empty for `{}`).
    pub dims: Vec<usize>,
    /// Lower bound of each dimension (same length as `dims`; defaults to `1` per dimension).
    pub lower_bounds: Vec<i32>,
    /// Flat row-major element strings (`None` represents SQL `NULL`).
    pub elems: Vec<Option<String>>,
}

impl PgArray {
    /// Total number of leaf elements (`cardinality`).
    #[must_use]
    pub fn cardinality(&self) -> usize {
        self.elems.len()
    }

    /// Number of dimensions (`0` for empty array `{}`).
    #[must_use]
    pub fn ndims(&self) -> usize {
        self.dims.len()
    }

    /// Length of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_len(&self, dim: i32) -> Option<usize> {
        let idx = usize::try_from(dim.checked_sub(1)?).ok()?;
        self.dims.get(idx).copied()
    }

    /// Lower bound of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_lower(&self, dim: i32) -> Option<i32> {
        let idx = usize::try_from(dim.checked_sub(1)?).ok()?;
        self.lower_bounds.get(idx).copied()
    }

    /// Upper bound of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_upper(&self, dim: i32) -> Option<i32> {
        let len = self.dim_len(dim)?;
        let lb = self.dim_lower(dim)?;
        let span = i32::try_from(len).ok()?;
        lb.checked_add(span)?.checked_sub(1)
    }

    /// Formats this array as a canonical PostgreSQL array literal (`{...}` or `[lb:ub]={...}`).
    #[must_use]
    pub fn format_pg_text(&self) -> String {
        if self.dims.is_empty() {
            return "{}".to_owned();
        }
        let mut out = String::new();
        if self.lower_bounds.iter().any(|&lb| lb != 1) {
            for (&d, &lb) in self.dims.iter().zip(&self.lower_bounds) {
                let ub = i64::from(lb) + (d as i64) - 1;
                out.push_str(&format!("[{lb}:{ub}]"));
            }
            out.push('=');
        }
        let mut cursor = 0usize;
        format_dim_rec(&self.dims, 0, &self.elems, &mut cursor, &mut out);
        out
    }
}

fn format_dim_rec(
    dims: &[usize],
    depth: usize,
    elems: &[Option<String>],
    cursor: &mut usize,
    out: &mut String,
) {
    out.push('{');
    let len = dims[depth];
    for i in 0..len {
        if i > 0 {
            out.push(',');
        }
        if depth + 1 == dims.len() {
            match elems.get(*cursor).and_then(|e| e.as_deref()) {
                None => out.push_str("NULL"),
                Some(s) => out.push_str(&format_pg_array_element(Some(s))),
            }
            *cursor += 1;
        } else {
            format_dim_rec(dims, depth + 1, elems, cursor, out);
        }
    }
    out.push('}');
}

fn malformed(raw: &str, detail: &str) -> Error {
    let preview: String = raw.chars().take(64).collect();
    Error::InvalidValue {
        message: format!("malformed array literal {preview:?}: {detail}"),
    }
}

/// Parses a PostgreSQL array literal (`{...}` or `[lb:ub]={...}`) into a structured [`PgArray`].
pub fn parse_pg_array(raw: &str) -> Result<PgArray> {
    let mut noop_cancel = || Ok(());
    let mut noop_reserve = |_bytes: usize| Ok(());
    parse_pg_array_with_hooks(raw, &mut noop_cancel, &mut noop_reserve)
}

/// Checks that an array dimension length `dim` and lower bound `lb` are positive and cannot
/// overflow `i32` when computing the exclusive upper bound `lb + dim` (matches PostgreSQL
/// `ArrayCheckBoundsSafe` and [`ArrayVal::dim_upper`]).
#[inline]
#[must_use]
pub(crate) const fn check_dim_bound(dim: i32, lb: i32) -> bool {
    dim > 0 && lb.checked_add(dim).is_some()
}

/// Trims leading whitespace from `s` while polling `check_cancel` every [`CANCEL_SCAN_STRIDE`]
/// characters so adversarial multi-megabyte whitespace prefixes remain cooperatively cancellable.
pub(crate) fn trim_start_checked<'a>(
    s: &'a str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<&'a str> {
    let mut steps = 0usize;
    for (idx, ch) in s.char_indices() {
        if !ch.is_whitespace() {
            return Ok(&s[idx..]);
        }
        steps += 1;
        if steps.is_multiple_of(CANCEL_SCAN_STRIDE) {
            check_cancel()?;
        }
    }
    Ok("")
}

/// Trims leading and trailing whitespace from `s` while polling `check_cancel` every
/// [`CANCEL_SCAN_STRIDE`] characters.
pub(crate) fn trim_checked<'a>(
    s: &'a str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<&'a str> {
    let s = trim_start_checked(s, check_cancel)?;
    let mut steps = 0usize;
    for (idx, ch) in s.char_indices().rev() {
        if !ch.is_whitespace() {
            return Ok(&s[..idx + ch.len_utf8()]);
        }
        steps += 1;
        if steps.is_multiple_of(CANCEL_SCAN_STRIDE) {
            check_cancel()?;
        }
    }
    Ok("")
}

fn find_char_checked(
    s: &str,
    needle: char,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<Option<usize>> {
    let mut steps = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == needle {
            return Ok(Some(idx));
        }
        steps += 1;
        if steps.is_multiple_of(CANCEL_SCAN_STRIDE) {
            check_cancel()?;
        }
    }
    Ok(None)
}

/// Parses a PostgreSQL array literal (`{...}` or `[lb:ub]={...}`) directly from `&str` while
/// polling `check_cancel` every 256 elements and reserving element/container heap bytes via
/// `reserve_bytes` (`ADR-0105`, `ADR-0113`).
///
/// # Errors
///
/// Returns [`Error::InvalidValue`] for malformed array literals, or any refusal from
/// `check_cancel` / `reserve_bytes`.
pub fn parse_pg_array_with_hooks(
    raw: &str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
    reserve_bytes: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<PgArray> {
    check_cancel()?;
    let s = trim_checked(raw, check_cancel)?;
    if s.is_empty() {
        return Err(malformed(raw, "empty input"));
    }

    let (header_bounds, rest) = parse_dim_headers(raw, s, check_cancel)?;
    if !rest.starts_with('{') {
        return Err(malformed(
            raw,
            "array value must start with \"{\" or dimension information",
        ));
    }

    let mut ctx = ArrayParseCtx {
        src: rest,
        raw,
        pos: 0,
        elem_count: 0,
        check_cancel,
        reserve_bytes,
    };
    let mut elems = Vec::new();
    let dims = ctx.parse_brace(0, &mut elems)?;
    ctx.skip_ws()?;
    if ctx.pos != rest.len() {
        return Err(malformed(raw, "trailing characters after array literal"));
    }

    if dims.is_empty() {
        if !header_bounds.is_empty() {
            return Err(malformed(
                raw,
                "dimension header not allowed on empty array",
            ));
        }
        return Ok(PgArray {
            dims,
            lower_bounds: Vec::new(),
            elems,
        });
    }

    let lower_bounds = validate_header_bounds(raw, header_bounds, &dims)?;
    Ok(PgArray {
        dims,
        lower_bounds,
        elems,
    })
}

fn parse_dim_headers<'a>(
    raw: &str,
    mut rest: &'a str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<(Vec<(i32, usize)>, &'a str)> {
    let mut header_bounds: Vec<(i32, usize)> = Vec::new();
    if !rest.starts_with('[') {
        return Ok((header_bounds, rest));
    }
    while rest.starts_with('[') {
        let Some(close) = find_char_checked(rest, ']', check_cancel)? else {
            return Err(malformed(raw, "unterminated dimension header"));
        };
        let Some((lb_s, ub_s)) = rest[1..close].split_once(':') else {
            return Err(malformed(raw, "dimension header missing ':'"));
        };
        let lb: i32 = trim_checked(lb_s, check_cancel)?
            .parse()
            .map_err(|_| malformed(raw, "invalid lower bound"))?;
        let ub: i32 = trim_checked(ub_s, check_cancel)?
            .parse()
            .map_err(|_| malformed(raw, "invalid upper bound"))?;
        if ub < lb {
            return Err(malformed(raw, "upper bound less than lower bound"));
        }
        let len_i64 = i64::from(ub) - i64::from(lb) + 1;
        let len_i32 =
            i32::try_from(len_i64).map_err(|_| malformed(raw, "dimension length overflow"))?;
        if !check_dim_bound(len_i32, lb) {
            return Err(malformed(raw, "dimension lower bound overflow"));
        }
        let len = len_i32 as usize;
        header_bounds.push((lb, len));
        if header_bounds.len() > MAX_ARRAY_DIMS {
            return Err(malformed(raw, "exceeds maximum array dimensions"));
        }
        rest = trim_start_checked(&rest[close + 1..], check_cancel)?;
    }
    let Some(after_eq) = rest.strip_prefix('=') else {
        return Err(malformed(raw, "expected '=' after dimension header"));
    };
    Ok((header_bounds, trim_start_checked(after_eq, check_cancel)?))
}

fn validate_header_bounds(
    raw: &str,
    header_bounds: Vec<(i32, usize)>,
    dims: &[usize],
) -> Result<Vec<i32>> {
    if header_bounds.is_empty() {
        return Ok(vec![1; dims.len()]);
    }
    if header_bounds.len() != dims.len() {
        return Err(malformed(raw, "dimension header rank mismatch"));
    }
    for ((_, hlen), &dlen) in header_bounds.iter().zip(dims) {
        if *hlen != dlen {
            return Err(malformed(raw, "dimension header length mismatch"));
        }
    }
    Ok(header_bounds.into_iter().map(|(lb, _)| lb).collect())
}

pub(crate) const CANCEL_SCAN_STRIDE: usize = 4096;

struct ArrayParseCtx<'a> {
    src: &'a str,
    raw: &'a str,
    pos: usize,
    elem_count: usize,
    check_cancel: &'a mut dyn FnMut() -> Result<()>,
    reserve_bytes: &'a mut dyn FnMut(usize) -> Result<()>,
}

impl ArrayParseCtx<'_> {
    #[inline]
    fn peek_char(&self) -> Option<char> {
        self.src.get(self.pos..)?.chars().next()
    }

    #[inline]
    fn next_char(&mut self) -> Option<char> {
        let c = self.peek_char()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    #[inline]
    fn skip_ws(&mut self) -> Result<()> {
        let mut next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
        while let Some(c) = self.peek_char() {
            if !c.is_whitespace() {
                break;
            }
            self.pos += c.len_utf8();
            if self.pos >= next_cancel {
                (self.check_cancel)()?;
                next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
            }
        }
        Ok(())
    }

    fn reserve_elem(&mut self, elems: &[Option<String>], cap: usize, payload: usize) -> Result<()> {
        self.elem_count = self.elem_count.saturating_add(1);
        if (self.elem_count & 0xff) == 0 {
            (self.check_cancel)()?;
        }
        let vec_delta = if elems.len() == cap {
            let next = if cap == 0 { 4 } else { cap.saturating_mul(2) };
            next.saturating_sub(cap)
                .saturating_mul(core::mem::size_of::<Option<String>>())
        } else {
            0
        };
        let bytes = payload.saturating_add(vec_delta);
        if bytes > 0 {
            (self.reserve_bytes)(bytes)?;
        }
        Ok(())
    }

    fn push_escaped(&mut self, buf: &mut String, reserved: &mut usize, c: char) -> Result<()> {
        let need = buf.len().saturating_add(c.len_utf8());
        if need > *reserved {
            (self.check_cancel)()?;
            let next = need.max(buf.capacity().saturating_mul(2)).max(64);
            (self.reserve_bytes)(next.saturating_sub(*reserved))?;
            *reserved = next;
        }
        buf.push(c);
        Ok(())
    }

    fn init_escaped(&mut self, slice: &str, reserved: &mut usize) -> Result<String> {
        if !slice.is_empty() {
            (self.reserve_bytes)(slice.len())?;
            *reserved = slice.len();
        }
        Ok(slice.to_owned())
    }

    fn parse_quoted(&mut self, elems: &mut Vec<Option<String>>) -> Result<()> {
        self.pos += 1; // opening '"'
        let start = self.pos;
        let mut next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
        let mut escaped: Option<String> = None;
        let mut escaped_reserved = 0usize;
        while let Some(c) = self.next_char() {
            if c == '\\' {
                let slash_at = self.pos - 1;
                if escaped.is_none() {
                    escaped =
                        Some(self.init_escaped(&self.src[start..slash_at], &mut escaped_reserved)?);
                }
                let Some(esc) = self.next_char() else {
                    return Err(malformed(self.raw, "unterminated escape in quoted element"));
                };
                if let Some(buf) = &mut escaped {
                    self.push_escaped(buf, &mut escaped_reserved, esc)?;
                }
            } else if c == '"' {
                let end = self.pos - 1;
                let val = match escaped {
                    Some(buf) => {
                        let extra = buf.len().saturating_sub(escaped_reserved);
                        self.reserve_elem(elems, elems.capacity(), extra)?;
                        buf
                    }
                    None => {
                        let slice = &self.src[start..end];
                        self.reserve_elem(elems, elems.capacity(), slice.len())?;
                        slice.to_owned()
                    }
                };
                elems.push(Some(val));
                return Ok(());
            } else if let Some(buf) = &mut escaped {
                self.push_escaped(buf, &mut escaped_reserved, c)?;
            }
            if self.pos >= next_cancel {
                (self.check_cancel)()?;
                next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
            }
        }
        Err(malformed(self.raw, "unterminated quoted element"))
    }

    fn parse_unquoted(&mut self, elems: &mut Vec<Option<String>>) -> Result<()> {
        let start = self.pos;
        let mut next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
        let mut escaped: Option<String> = None;
        let mut escaped_reserved = 0usize;
        while let Some(c) = self.peek_char() {
            if c == ',' || c == '}' {
                break;
            }
            if c == '{' || c == '"' {
                return Err(malformed(
                    self.raw,
                    "unexpected quote or brace in unquoted element",
                ));
            }
            let ch_start = self.pos;
            self.pos += c.len_utf8();
            if c == '\\' {
                if escaped.is_none() {
                    escaped =
                        Some(self.init_escaped(&self.src[start..ch_start], &mut escaped_reserved)?);
                }
                let Some(esc) = self.next_char() else {
                    return Err(malformed(self.raw, "trailing backslash in element"));
                };
                if let Some(buf) = &mut escaped {
                    self.push_escaped(buf, &mut escaped_reserved, esc)?;
                }
            } else if let Some(buf) = &mut escaped {
                self.push_escaped(buf, &mut escaped_reserved, c)?;
            }
            if self.pos >= next_cancel {
                (self.check_cancel)()?;
                next_cancel = self.pos.saturating_add(CANCEL_SCAN_STRIDE);
            }
        }
        match escaped {
            Some(mut buf) => {
                let trimmed = buf.as_str().trim();
                if trimmed.eq_ignore_ascii_case("NULL") {
                    self.reserve_elem(elems, elems.capacity(), 0)?;
                    elems.push(None);
                } else {
                    let trim_start = trimmed.as_ptr() as usize - buf.as_ptr() as usize;
                    let trim_end = trim_start + trimmed.len();
                    if trim_end < buf.len() {
                        buf.truncate(trim_end);
                    }
                    if trim_start > 0 {
                        buf.drain(..trim_start);
                    }
                    let extra = buf.len().saturating_sub(escaped_reserved);
                    self.reserve_elem(elems, elems.capacity(), extra)?;
                    elems.push(Some(buf));
                }
            }
            None => {
                let trimmed = self.src[start..self.pos].trim();
                if trimmed.eq_ignore_ascii_case("NULL") {
                    self.reserve_elem(elems, elems.capacity(), 0)?;
                    elems.push(None);
                } else {
                    self.reserve_elem(elems, elems.capacity(), trimmed.len())?;
                    elems.push(Some(trimmed.to_owned()));
                }
            }
        }
        Ok(())
    }

    fn parse_brace(&mut self, depth: usize, elems: &mut Vec<Option<String>>) -> Result<Vec<usize>> {
        if depth >= MAX_ARRAY_DIMS {
            return Err(malformed(self.raw, "exceeds maximum array dimensions"));
        }
        if self.next_char() != Some('{') {
            return Err(malformed(self.raw, "expected '{'"));
        }
        self.skip_ws()?;
        if self.peek_char() == Some('}') {
            self.pos += 1;
            if depth > 0 {
                return Err(malformed(
                    self.raw,
                    "nested empty sub-arrays are not allowed",
                ));
            }
            return Ok(Vec::new());
        }

        let mut count = 0usize;
        let mut is_nested: Option<bool> = None;
        let mut expected_sub: Option<Vec<usize>> = None;
        loop {
            self.skip_ws()?;
            match self.peek_char() {
                Some('{') => {
                    if is_nested == Some(false) {
                        return Err(malformed(
                            self.raw,
                            "mixed scalar and nested array elements",
                        ));
                    }
                    is_nested = Some(true);
                    let sub = self.parse_brace(depth + 1, elems)?;
                    match &expected_sub {
                        None => expected_sub = Some(sub),
                        Some(prev) if *prev != sub => {
                            return Err(malformed(
                                self.raw,
                                "multidimensional arrays must have sub-arrays with matching dimensions",
                            ));
                        }
                        Some(_) => {}
                    }
                }
                Some('}') | Some(',') | None => {
                    return Err(malformed(self.raw, "unexpected empty element"));
                }
                Some(ch) => {
                    if is_nested == Some(true) {
                        return Err(malformed(
                            self.raw,
                            "mixed nested array and scalar elements",
                        ));
                    }
                    is_nested = Some(false);
                    if ch == '"' {
                        self.parse_quoted(elems)?;
                    } else {
                        self.parse_unquoted(elems)?;
                    }
                }
            }
            count += 1;
            self.skip_ws()?;
            match self.peek_char() {
                Some(',') => self.pos += 1,
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(malformed(self.raw, "expected ',' or '}'")),
            }
        }
        let mut dims = Vec::with_capacity(1 + expected_sub.as_ref().map_or(0, Vec::len));
        dims.push(count);
        if let Some(sub) = expected_sub {
            dims.extend(sub);
        }
        Ok(dims)
    }
}

/// Parses one array element string according to `elem_dt`, preserving full precision/scale for
/// `NUMERIC[]` elements instead of rounding to the default `Decimal(38, 6)` scale.
fn parse_array_elem(elem_dt: DataType, s: &str) -> Result<Value> {
    elem_dt.parse_array_element(s)
}

/// Validates and canonicalizes a PostgreSQL array literal against element type `elem_dt`.
pub fn canonicalize_pg_array(raw: &str, elem_dt: DataType) -> Result<String> {
    let mut arr = parse_pg_array(raw)?;
    for elem in &mut arr.elems {
        if let Some(s) = elem.take() {
            let v = parse_array_elem(elem_dt, &s)?;
            *elem = v.pg_text();
        }
    }
    Ok(arr.format_pg_text())
}

/// Returns `true` if `raw` is a syntactically valid PostgreSQL array literal whose non-NULL
/// elements all parse cleanly as `elem_dt` (used by [`DataType::admits`]).
#[must_use]
pub fn validate_pg_array(raw: &str, elem_dt: DataType) -> bool {
    let Ok(arr) = parse_pg_array(raw) else {
        return false;
    };
    if elem_dt == DataType::Text {
        return true;
    }
    arr.elems.iter().all(|e| {
        e.as_deref()
            .is_none_or(|s| parse_array_elem(elem_dt, s).is_ok())
    })
}

/// Converts one parsed PG array element token into a typed [`Value`].
pub fn parse_pg_array_elem(elem_dt: DataType, s: &str) -> Result<Value> {
    parse_array_elem(elem_dt, s)
}

/// Parses a PostgreSQL array literal and converts all leaf elements into typed [`Value`]s in
/// row-major order (for `unnest(array)`).
pub fn parse_pg_array_values(raw: &str, elem_dt: DataType) -> Result<Vec<Value>> {
    let arr = parse_pg_array(raw)?;
    let mut out = Vec::with_capacity(arr.elems.len());
    for elem in arr.elems {
        match elem {
            None => out.push(Value::Null),
            Some(s) => out.push(parse_array_elem(elem_dt, &s)?),
        }
    }
    Ok(out)
}

/// Formats a 1D slice of typed [`Value`]s as a canonical PostgreSQL array literal (`{...}`).
#[must_use]
pub fn format_pg_array_1d(values: &[Value]) -> String {
    if values.is_empty() {
        return "{}".to_owned();
    }
    let mut out = String::with_capacity(values.len() * 6 + 2);
    out.push('{');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v.pg_text() {
            None => out.push_str("NULL"),
            Some(s) => out.push_str(&format_pg_array_element(Some(&s))),
        }
    }
    out.push('}');
    out
}

/// Encodes a canonical PG array literal `raw` with element type `elem_dt` into PostgreSQL v3
/// binary array wire format.
pub fn encode_pg_binary_array(raw: &str, elem_dt: DataType, out: &mut Vec<u8>) -> Result<()> {
    let arr = parse_pg_array(raw)?;
    let ndim = i32::try_from(arr.dims.len()).map_err(|_| Error::InvalidValue {
        message: "array dimension count exceeds i32".to_owned(),
    })?;
    let has_null: i32 = i32::from(arr.elems.iter().any(Option::is_none));
    let elem_oid = elem_dt.pg_oid();

    out.extend_from_slice(&ndim.to_be_bytes());
    out.extend_from_slice(&has_null.to_be_bytes());
    out.extend_from_slice(&elem_oid.to_be_bytes());
    for (&d, &lb) in arr.dims.iter().zip(&arr.lower_bounds) {
        let d_i32 = i32::try_from(d).map_err(|_| Error::InvalidValue {
            message: "array dimension length exceeds i32".to_owned(),
        })?;
        out.extend_from_slice(&d_i32.to_be_bytes());
        out.extend_from_slice(&lb.to_be_bytes());
    }
    let mut cell_buf = Vec::new();
    for elem in &arr.elems {
        match elem {
            None => out.extend_from_slice(&(-1_i32).to_be_bytes()),
            Some(s) => {
                let val = parse_array_elem(elem_dt, s)?;
                cell_buf.clear();
                if elem_dt.write_pg_binary_value(&val, &mut cell_buf)? {
                    let len = i32::try_from(cell_buf.len()).map_err(|_| Error::InvalidValue {
                        message: "binary array element exceeds i32".to_owned(),
                    })?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(&cell_buf);
                } else {
                    out.extend_from_slice(&(-1_i32).to_be_bytes());
                }
            }
        }
    }
    Ok(())
}

/// Parses a PostgreSQL `int2vector` (OID 22) text literal: whitespace-separated `i16`s, 1D,
/// 0-based (`lbound = 0`), no `NULL`s (`docs/internals/sql-and-types.md`).
pub fn parse_pg_int2vector(raw: &str) -> Result<crate::array_val::ArrayVal> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(crate::array_val::ArrayVal::empty(
            crate::types::ArrayElemType::Int16,
        ));
    }
    let mut vals = Vec::new();
    for tok in s.split_whitespace() {
        let n: i16 = tok.parse().map_err(|_| Error::InvalidValue {
            message: format!("invalid input syntax for type int2vector: {tok:?}"),
        })?;
        vals.push(Value::Int16(n));
    }
    crate::array_val::ArrayVal::from_values(
        crate::types::ArrayElemType::Int16,
        &[vals.len()],
        &[0],
        &vals,
    )
}

/// Parses a PostgreSQL `oidvector` (OID 30) text literal: whitespace-separated OIDs (`u32` stored
/// as `Int64`), 1D, 0-based (`lbound = 0`), no `NULL`s (`docs/internals/sql-and-types.md`).
pub fn parse_pg_oidvector(raw: &str) -> Result<crate::array_val::ArrayVal> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(crate::array_val::ArrayVal::empty(
            crate::types::ArrayElemType::Int64,
        ));
    }
    let mut vals = Vec::new();
    for tok in s.split_whitespace() {
        let n: u32 = tok.parse().map_err(|_| Error::InvalidValue {
            message: format!("invalid input syntax for type oidvector: {tok:?}"),
        })?;
        vals.push(Value::Int64(i64::from(n)));
    }
    crate::array_val::ArrayVal::from_values(
        crate::types::ArrayElemType::Int64,
        &[vals.len()],
        &[0],
        &vals,
    )
}

/// Decodes a PostgreSQL v3 binary array cell into a typed binary [`crate::array_val::ArrayVal`],
/// resolving enum labels via `enums` (`docs/internals/sql-and-types.md`).
pub fn decode_pg_binary_array_val_with_enums(
    bytes: &[u8],
    expected_elem: Option<DataType>,
    enums: crate::ctx::EnumLookup<'_>,
) -> Result<crate::array_val::ArrayVal> {
    if bytes.len() < 12 {
        return Err(Error::InvalidValue {
            message: format!("binary array header too short ({} bytes)", bytes.len()),
        });
    }
    let ndim = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let flags = i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let wire_elem_oid = i32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);

    if flags != 0 && flags != 1 {
        return Err(Error::InvalidValue {
            message: format!("invalid binary array flags {flags}"),
        });
    }
    if ndim < 0 || (ndim as usize) > MAX_ARRAY_DIMS {
        return Err(Error::InvalidValue {
            message: format!("invalid binary array ndim {ndim}"),
        });
    }
    let ndim_usize = ndim as usize;
    let header_end = 12 + ndim_usize * 8;
    if bytes.len() < header_end {
        return Err(Error::InvalidValue {
            message: "truncated binary array dimension header".to_owned(),
        });
    }

    let elem_dt = DataType::resolve_pg_binary_array_elem(wire_elem_oid, expected_elem)?;
    let elem_type = crate::types::ArrayElemType::from_data_type(elem_dt).ok_or_else(|| {
        Error::InvalidValue {
            message: format!("unsupported array element type {elem_dt:?}"),
        }
    })?;
    if ndim_usize == 0 {
        if bytes.len() != 12 {
            return Err(Error::InvalidValue {
                message: format!(
                    "trailing bytes after empty binary array ({} bytes, expected 12)",
                    bytes.len()
                ),
            });
        }
        return Ok(crate::array_val::ArrayVal::empty(elem_type));
    }

    // 1D zero-length array (`ndim=1, dim=0`, as emitted by Go `pgx/v5` for empty slices)
    // decodes to empty without allocating `dims`, `lower_bounds`, or `elems`.
    if ndim_usize == 1 {
        let d0 = i32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if d0 == 0 {
            if bytes.len() != 20 {
                return Err(Error::InvalidValue {
                    message: format!(
                        "trailing bytes after empty 1D binary array ({} bytes, expected 20)",
                        bytes.len()
                    ),
                });
            }
            return Ok(crate::array_val::ArrayVal::empty(elem_type));
        }
    }

    let mut dims = Vec::with_capacity(ndim_usize);
    let mut lower_bounds = Vec::with_capacity(ndim_usize);
    let mut total: usize = 1;
    let mut pos = 12usize;
    for _ in 0..ndim_usize {
        let d = i32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        let lb = i32::from_be_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]);
        pos += 8;
        if d <= 0 {
            return Err(Error::InvalidValue {
                message: format!("invalid binary array dimension {d}"),
            });
        }
        if !check_dim_bound(d, lb) {
            return Err(Error::InvalidValue {
                message: format!("binary array lower bound {lb} overflows with dimension {d}"),
            });
        }
        let du = d as usize;
        total = total.checked_mul(du).ok_or_else(|| Error::InvalidValue {
            message: "binary array element count overflow".to_owned(),
        })?;
        dims.push(du);
        lower_bounds.push(lb);
    }

    let remaining = bytes.len() - pos;
    if total
        .checked_mul(4)
        .is_none_or(|min_bytes| min_bytes > remaining)
    {
        return Err(Error::InvalidValue {
            message: format!(
                "binary array declares {total} elements, exceeding remaining {remaining} payload bytes"
            ),
        });
    }

    let mut elems = Vec::with_capacity(total);
    for _ in 0..total {
        if pos + 4 > bytes.len() {
            return Err(Error::InvalidValue {
                message: "truncated binary array element length".to_owned(),
            });
        }
        let cell_len =
            i32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        pos += 4;
        if cell_len == -1 {
            elems.push(Value::Null);
        } else if cell_len < -1 {
            return Err(Error::InvalidValue {
                message: format!("invalid binary array element length {cell_len}"),
            });
        } else {
            let cu = cell_len as usize;
            if pos + cu > bytes.len() {
                return Err(Error::InvalidValue {
                    message: "truncated binary array element payload".to_owned(),
                });
            }
            let slice = &bytes[pos..pos + cu];
            pos += cu;
            let val = if let Some(res) =
                DataType::decode_pg_binary_oid_with_enums(wire_elem_oid, slice, enums)
            {
                res?
            } else {
                elem_dt.decode_pg_binary_with_enums(slice, enums)?
            };
            elems.push(val);
        }
    }

    if pos != bytes.len() {
        return Err(Error::InvalidValue {
            message: format!(
                "trailing bytes after binary array payload ({} unread bytes)",
                bytes.len() - pos
            ),
        });
    }

    crate::array_val::ArrayVal::from_values(elem_type, &dims, &lower_bounds, &elems)
}

/// Decodes a PostgreSQL v3 binary array cell into a typed binary [`crate::array_val::ArrayVal`].
pub fn decode_pg_binary_array_val(
    bytes: &[u8],
    expected_elem: Option<DataType>,
) -> Result<crate::array_val::ArrayVal> {
    decode_pg_binary_array_val_with_enums(bytes, expected_elem, &|_| None)
}

/// Decodes a PostgreSQL v3 binary array cell into a canonical PG array text string.
pub fn decode_pg_binary_array(bytes: &[u8], expected_elem: Option<DataType>) -> Result<String> {
    Ok(decode_pg_binary_array_val(bytes, expected_elem)?.format_pg_text())
}

/// Returns subscripts for 1-based dimension `dim` (empty if out of bounds or empty array).
pub fn array_subscripts(raw: &str, dim: i32, reverse: bool) -> Result<Vec<i32>> {
    let arr = parse_pg_array(raw)?;
    let Some(lb) = arr.dim_lower(dim) else {
        return Ok(Vec::new());
    };
    let Some(ub) = arr.dim_upper(dim) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<i32> = (lb..=ub).collect();
    if reverse {
        out.reverse();
    }
    Ok(out)
}

impl PgArray {
    /// Evaluates 1-dimensional subscript `self[idx]` on a parsed 1D array, returning
    /// `Ok(Value::Null)` if multi-dimensional or out of bounds (matching PostgreSQL).
    pub fn subscript_1d(&self, elem_dt: DataType, idx: i32) -> Result<Value> {
        if self.dims.len() != 1 {
            return Ok(Value::Null);
        }
        let lb = self.lower_bounds[0];
        let rel = i64::from(idx) - i64::from(lb);
        if rel < 0 || (rel as usize) >= self.elems.len() {
            return Ok(Value::Null);
        }
        match &self.elems[rel as usize] {
            None => Ok(Value::Null),
            Some(s) => parse_array_elem(elem_dt, s),
        }
    }
}

/// Evaluates 1-dimensional subscript `arr[idx]` on a 1D array, returning `Ok(Value::Null)` if out
/// of bounds (matching PostgreSQL) or the typed element value.
pub fn array_subscript_1d(raw: &str, elem_dt: DataType, idx: i32) -> Result<Value> {
    parse_pg_array(raw)?.subscript_1d(elem_dt, idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ArrayElemType, TimestampMicros};

    #[test]
    fn decode_pg_binary_array_rejects_oom_and_zero_dim_headers_without_allocating() {
        // 20-byte hostile header: ndim=1, flags=0, elem_oid=23 (INT4), dim=i32::MAX, lb=1.
        let mut oom = Vec::new();
        oom.extend_from_slice(&1_i32.to_be_bytes());
        oom.extend_from_slice(&0_i32.to_be_bytes());
        oom.extend_from_slice(&23_i32.to_be_bytes());
        oom.extend_from_slice(&i32::MAX.to_be_bytes());
        oom.extend_from_slice(&1_i32.to_be_bytes());
        assert_eq!(oom.len(), 20);
        let err = decode_pg_binary_array(&oom, Some(DataType::Int32)).unwrap_err();
        assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");

        // 28-byte CPU-spin header: ndim=2, dims=[i32::MAX, 0], lbs=[1, 1].
        let mut spin = Vec::new();
        spin.extend_from_slice(&2_i32.to_be_bytes());
        spin.extend_from_slice(&0_i32.to_be_bytes());
        spin.extend_from_slice(&23_i32.to_be_bytes());
        spin.extend_from_slice(&i32::MAX.to_be_bytes());
        spin.extend_from_slice(&1_i32.to_be_bytes());
        spin.extend_from_slice(&0_i32.to_be_bytes());
        spin.extend_from_slice(&1_i32.to_be_bytes());
        assert_eq!(spin.len(), 28);
        let err = decode_pg_binary_array(&spin, Some(DataType::Int32)).unwrap_err();
        assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");

        // 20-byte 1D empty array (ndim=1, dim=0, lb=1, as emitted by pgx/v5 for empty Go slices)
        // decodes to empty without allocating; trailing payload bytes are still rejected.
        for flag in [0_i32, 1_i32] {
            let mut zero_dim = Vec::new();
            zero_dim.extend_from_slice(&1_i32.to_be_bytes());
            zero_dim.extend_from_slice(&flag.to_be_bytes());
            zero_dim.extend_from_slice(&23_i32.to_be_bytes());
            zero_dim.extend_from_slice(&0_i32.to_be_bytes());
            zero_dim.extend_from_slice(&1_i32.to_be_bytes());
            assert_eq!(
                decode_pg_binary_array(&zero_dim, Some(DataType::Int32)).unwrap(),
                "{}"
            );
            zero_dim.extend_from_slice(&0_i32.to_be_bytes());
            let err = decode_pg_binary_array(&zero_dim, Some(DataType::Int32)).unwrap_err();
            assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");
        }

        // Empty array (ndim=0) remains valid only at exact 12-byte length; trailing bytes fail.
        let mut empty = Vec::new();
        empty.extend_from_slice(&0_i32.to_be_bytes());
        empty.extend_from_slice(&0_i32.to_be_bytes());
        empty.extend_from_slice(&23_i32.to_be_bytes());
        assert_eq!(
            decode_pg_binary_array(&empty, Some(DataType::Int32)).unwrap(),
            "{}"
        );
        empty.extend_from_slice(&0xdead_beef_u32.to_be_bytes());
        let err = decode_pg_binary_array(&empty, Some(DataType::Int32)).unwrap_err();
        assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");

        // Non-empty 1D array with trailing garbage bytes must fail.
        let mut trailing_nonempty = Vec::new();
        trailing_nonempty.extend_from_slice(&1_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&0_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&23_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&1_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&1_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&4_i32.to_be_bytes());
        trailing_nonempty.extend_from_slice(&42_i32.to_be_bytes());
        assert_eq!(
            decode_pg_binary_array(&trailing_nonempty, Some(DataType::Int32)).unwrap(),
            "{42}"
        );
        trailing_nonempty.extend_from_slice(&0xdead_beef_u32.to_be_bytes());
        let err = decode_pg_binary_array(&trailing_nonempty, Some(DataType::Int32)).unwrap_err();
        assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");

        // Invalid flags (anything other than 0 or 1) must fail for ndim=0, 1D empty, and 1D non-empty.
        for bad_flag in [2_i32, -1_i32] {
            let mut f0 = Vec::new();
            f0.extend_from_slice(&0_i32.to_be_bytes());
            f0.extend_from_slice(&bad_flag.to_be_bytes());
            f0.extend_from_slice(&23_i32.to_be_bytes());
            assert!(matches!(
                decode_pg_binary_array(&f0, Some(DataType::Int32)),
                Err(Error::InvalidValue { .. })
            ));

            let mut f1_empty = Vec::new();
            f1_empty.extend_from_slice(&1_i32.to_be_bytes());
            f1_empty.extend_from_slice(&bad_flag.to_be_bytes());
            f1_empty.extend_from_slice(&23_i32.to_be_bytes());
            f1_empty.extend_from_slice(&0_i32.to_be_bytes());
            f1_empty.extend_from_slice(&1_i32.to_be_bytes());
            assert!(matches!(
                decode_pg_binary_array(&f1_empty, Some(DataType::Int32)),
                Err(Error::InvalidValue { .. })
            ));

            let mut f1_val = Vec::new();
            f1_val.extend_from_slice(&1_i32.to_be_bytes());
            f1_val.extend_from_slice(&bad_flag.to_be_bytes());
            f1_val.extend_from_slice(&23_i32.to_be_bytes());
            f1_val.extend_from_slice(&1_i32.to_be_bytes());
            f1_val.extend_from_slice(&1_i32.to_be_bytes());
            f1_val.extend_from_slice(&4_i32.to_be_bytes());
            f1_val.extend_from_slice(&99_i32.to_be_bytes());
            assert!(matches!(
                decode_pg_binary_array(&f1_val, Some(DataType::Int32)),
                Err(Error::InvalidValue { .. })
            ));
        }

        // Lower-bound + (dim - 1) i32 overflow (lb=i32::MAX, dim=2) must fail.
        let mut lb_overflow = Vec::new();
        lb_overflow.extend_from_slice(&1_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&0_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&23_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&2_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&i32::MAX.to_be_bytes());
        lb_overflow.extend_from_slice(&4_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&1_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&4_i32.to_be_bytes());
        lb_overflow.extend_from_slice(&2_i32.to_be_bytes());
        assert!(matches!(
            decode_pg_binary_array(&lb_overflow, Some(DataType::Int32)),
            Err(Error::InvalidValue { .. })
        ));
    }

    #[test]
    fn binary_numeric_array_round_trips_losslessly_and_errors_without_text_fallback() {
        let raw = "{0.12345678901234567890,-99999999999999999999.123456789012,NULL}";
        let elem = ArrayElemType::Decimal {
            precision: 38,
            scale: 6,
        };
        let elem_dt = elem.to_data_type();
        let canon = canonicalize_pg_array(raw, elem_dt).unwrap();
        assert_eq!(canon, raw);

        let mut bin = Vec::new();
        encode_pg_binary_array(raw, elem_dt, &mut bin).unwrap();
        let decoded = decode_pg_binary_array(&bin, Some(elem_dt)).unwrap();
        assert_eq!(decoded, raw);

        // Subscript also preserves full scale.
        let first = array_subscript_1d(raw, elem_dt, 1).unwrap();
        assert_eq!(first.pg_text().as_deref(), Some("0.12345678901234567890"));

        // Malformed array text must error in write_pg_binary_value rather than emitting UTF-8.
        let mut out = Vec::new();
        let err = DataType::Array(elem)
            .write_pg_binary_value(&Value::text("{not_a_number}"), &mut out)
            .unwrap_err();
        assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");
        assert!(out.is_empty());
    }

    #[test]
    fn multibyte_utf8_uuid_and_timestamptz_inputs_error_without_panicking() {
        for bad_uuid in [
            "aaaaaaaaé",
            "urn:uuidé",
            "éééééééééééé",
            "12345678-1234-1234-1234-12345678901é",
        ] {
            assert!(
                DataType::Uuid.parse_value(bad_uuid).is_err(),
                "uuid {bad_uuid:?} should fail cleanly"
            );
        }

        for bad_ts in [
            "2026-01-01é",
            "2026-01-01 00:00:00é",
            "2026-01-01 00:00:00+éé",
            "2026-01-01 00:00:00+00é",
            "2026-01-01 00:00:00-01:é",
            "2026-01-01 00:00:00+0102é",
            "2026-01-01 00:00:00 UTCé",
            "ééé",
        ] {
            assert!(
                TimestampMicros::parse_pg_tz(bad_ts).is_err(),
                "timestamptz {bad_ts:?} should fail cleanly"
            );
        }
    }

    #[test]
    fn text_float_overflow_is_rejected_while_explicit_inf_and_nan_succeed() {
        assert!(matches!(
            DataType::Float64.parse_value("1e400"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            DataType::Float64.parse_value("-1e400"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            DataType::Float32.parse_value("1e40"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            DataType::Float64.parse_pg_text_param("1e400"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            DataType::Float32.parse_pg_text_param("1e40"),
            Err(Error::NumericOverflow)
        ));

        for ok_tok in ["Infinity", "-Infinity", "inf", "-inf", "NaN"] {
            assert!(
                DataType::Float64.parse_pg_text_param(ok_tok).is_ok(),
                "float8 token {ok_tok:?} must succeed"
            );
            assert!(
                DataType::Float32.parse_pg_text_param(ok_tok).is_ok(),
                "float4 token {ok_tok:?} must succeed"
            );
        }
    }

    #[test]
    fn decode_pg_binary_array_rejects_nested_array_oid_and_element_oid_mismatch() {
        // 1. Deeply nested self-referential INT4[] (`wire_elem_oid = 1007`) must be rejected
        //    immediately at depth 0 without recursing into `decode_pg_binary_oid`.
        let mut nested = Vec::new();
        let depth = 500usize;
        let inner_len = |rem_levels: usize| -> i32 { (rem_levels * 24) as i32 };
        for level in (1..=depth).rev() {
            nested.extend_from_slice(&1i32.to_be_bytes()); // ndim = 1
            nested.extend_from_slice(&0i32.to_be_bytes()); // flags = 0
            nested.extend_from_slice(&1007i32.to_be_bytes()); // wire_elem_oid = INT4[] (hostile!)
            nested.extend_from_slice(&1i32.to_be_bytes()); // dim = 1
            nested.extend_from_slice(&1i32.to_be_bytes()); // lb = 1
            nested.extend_from_slice(&inner_len(level - 1).to_be_bytes());
        }
        assert!(
            matches!(
                decode_pg_binary_array(&nested, Some(DataType::Int32)),
                Err(Error::InvalidValue { .. })
            ),
            "nested array element OID 1007 must be rejected"
        );
        assert!(
            matches!(
                decode_pg_binary_array(&nested, None),
                Err(Error::InvalidValue { .. })
            ),
            "nested array element OID 1007 must be rejected even without expected_elem"
        );

        // 2. Element OID mismatch (declared INT4[], wire header says TEXT OID 25 with "not_an_int").
        let mut mismatched = Vec::new();
        mismatched.extend_from_slice(&1i32.to_be_bytes()); // ndim = 1
        mismatched.extend_from_slice(&0i32.to_be_bytes()); // flags = 0
        mismatched.extend_from_slice(&25i32.to_be_bytes()); // TEXT OID != INT4
        mismatched.extend_from_slice(&1i32.to_be_bytes()); // dim = 1
        mismatched.extend_from_slice(&1i32.to_be_bytes()); // lb = 1
        mismatched.extend_from_slice(&10i32.to_be_bytes()); // len("not_an_int")
        mismatched.extend_from_slice(b"not_an_int");
        assert!(
            matches!(
                decode_pg_binary_array(&mismatched, Some(DataType::Int32)),
                Err(Error::InvalidValue { .. })
            ),
            "TEXT wire element OID inside INT4[] must be rejected"
        );

        // 3. Compatible scalar alias OIDs (VARCHAR OID 1043 for Text, NUMERIC OID 1700 for Decimal)
        //    continue to decode cleanly.
        let mut varchar_arr = Vec::new();
        varchar_arr.extend_from_slice(&1i32.to_be_bytes());
        varchar_arr.extend_from_slice(&0i32.to_be_bytes());
        varchar_arr.extend_from_slice(&1043i32.to_be_bytes()); // VARCHAR -> Text
        varchar_arr.extend_from_slice(&1i32.to_be_bytes());
        varchar_arr.extend_from_slice(&1i32.to_be_bytes());
        varchar_arr.extend_from_slice(&2i32.to_be_bytes());
        varchar_arr.extend_from_slice(b"hi");
        assert_eq!(
            decode_pg_binary_array(&varchar_arr, Some(DataType::Text)).unwrap(),
            "{hi}"
        );
    }

    #[test]
    fn parse_pg_array_with_hooks_utf8_escapes_dims_and_rejections() {
        // Multi-byte UTF-8 with quotes, backslashes, and unquoted escaped whitespace trimming.
        let mut reserved = 0usize;
        let arr = parse_pg_array_with_hooks(
            r#"[2:3][-1:0]={{"é\"é\\é","🎉"},{  \éa\  ,NULL}}"#,
            &mut || Ok(()),
            &mut |b| {
                reserved += b;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(arr.dims, vec![2, 2]);
        assert_eq!(arr.lower_bounds, vec![2, -1]);
        assert_eq!(
            arr.elems,
            vec![
                Some("é\"é\\é".to_owned()),
                Some("🎉".to_owned()),
                Some("éa".to_owned()),
                None,
            ]
        );
        assert!(reserved > 0);

        // Unquoted escaped token without outer whitespace moves buffer in place cleanly.
        let esc = parse_pg_array_with_hooks(r"{a\b\c,  \x\y  }", &mut || Ok(()), &mut |_| Ok(()))
            .unwrap();
        assert_eq!(
            esc.elems,
            vec![Some("abc".to_owned()), Some("xy".to_owned())]
        );

        // MAX_ARRAY_DIMS (6D) succeeds, 7D fails immediately.
        let d6 =
            parse_pg_array_with_hooks("{{{{{{1}}}}}}", &mut || Ok(()), &mut |_| Ok(())).unwrap();
        assert_eq!(d6.dims, vec![1, 1, 1, 1, 1, 1]);
        assert!(matches!(
            parse_pg_array_with_hooks("{{{{{{{1}}}}}}}", &mut || Ok(()), &mut |_| Ok(())),
            Err(Error::InvalidValue { .. })
        ));

        // Nested empty and non-rectangular arrays are rejected cleanly.
        for bad in ["{{}}", "{{},{}}", "{{1,2},{3}}", "[1:3]={1,2}"] {
            assert!(
                matches!(
                    parse_pg_array_with_hooks(bad, &mut || Ok(()), &mut |_| Ok(())),
                    Err(Error::InvalidValue { .. })
                ),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_pg_array_with_hooks_budget_and_cancel_cadence() {
        // 1. Tight budget fails early on escaped-string buffer doubling.
        let escaped_big = format!("{{\"{}\"}}", "\\a".repeat(2048));
        let mut used = 0usize;
        let err = parse_pg_array_with_hooks(&escaped_big, &mut || Ok(()), &mut |b| {
            used += b;
            if used > 512 {
                Err(Error::MemoryBudgetExceeded { used, budget: 512 })
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");

        // 2. Long whitespace run polls check_cancel every 4,096 bytes and cancels mid-scan.
        let long_ws = format!("{{{}}}", " ".repeat(20_000));
        let mut ws_polls = 0usize;
        let ws_err = parse_pg_array_with_hooks(
            &long_ws,
            &mut || {
                ws_polls += 1;
                if ws_polls >= 3 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(ws_err, Error::QueryCancelled { .. }), "{ws_err:?}");
        assert_eq!(ws_polls, 3);

        // 3. Long unescaped quoted token polls check_cancel every 4,096 bytes.
        let long_quoted = format!("{{\"{}\"}}", "a".repeat(20_000));
        let mut q_polls = 0usize;
        let q_err = parse_pg_array_with_hooks(
            &long_quoted,
            &mut || {
                q_polls += 1;
                if q_polls >= 3 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(q_err, Error::QueryCancelled { .. }), "{q_err:?}");
        assert_eq!(q_polls, 3);

        // 4. Long unescaped unquoted token polls check_cancel every 4,096 bytes.
        let long_unquoted = format!("{{{}}}", "a".repeat(20_000));
        let mut u_polls = 0usize;
        let u_err = parse_pg_array_with_hooks(
            &long_unquoted,
            &mut || {
                u_polls += 1;
                if u_polls >= 3 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(u_err, Error::QueryCancelled { .. }), "{u_err:?}");
        assert_eq!(u_polls, 3);

        // 5. Many-element array polls check_cancel every 256 elements.
        let many = format!("{{{}}}", vec!["x"; 600].join(","));
        let mut elem_polls = 0usize;
        let elem_err = parse_pg_array_with_hooks(
            &many,
            &mut || {
                elem_polls += 1;
                if elem_polls >= 3 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(
            matches!(elem_err, Error::QueryCancelled { .. }),
            "{elem_err:?}"
        );
        assert_eq!(elem_polls, 3);
    }
}
