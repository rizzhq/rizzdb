//! Streaming `COPY` text and CSV record parser and scalar value decoder.

use std::sync::Arc;

use rizzdb_core::{DataType, Error, Result, Row, Value};
use rizzdb_query::QueryMemoryPool;

use super::{CopyFormat, CopySpec, MAX_COPY_ROW_BYTES, ResolvedCopyTarget};

pub(super) struct CopyRecordParser {
    format: CopyFormat,
    delimiter: u8,
    null_bytes: Vec<u8>,
    header_pending: bool,
    quote: u8,
    escape: u8,
    pub(super) buf: rizzdb_core::TrackedBuf,
    pub(super) pos: usize,
    /// Bytes past `pos` already scanned without finding a complete record terminator.
    scan_offset: usize,
    /// Persisted CSV quote state at `pos + scan_offset` so multi-chunk records parse in O(N).
    csv_in_quotes: bool,
    /// Whether `pos + scan_offset` is at the start of a CSV field (only field-start quotes open
    /// a quoted field; embedded unquoted quotes are rejected).
    csv_at_field_start: bool,
    saw_eof_marker: bool,
    pub(super) scratch: rizzdb_core::TrackedBuf,
    line_num: usize,
    tz: rizzdb_core::TimeZone,
    enums: crate::wire::EnumSnapshot,
}

impl CopyRecordParser {
    pub(super) fn new(
        spec: &CopySpec,
        pool: Option<&Arc<QueryMemoryPool>>,
        tz: rizzdb_core::TimeZone,
        enums: crate::wire::EnumSnapshot,
    ) -> Self {
        let res = pool
            .map(QueryMemoryPool::shared_resources)
            .unwrap_or_default();
        Self {
            format: spec.format,
            delimiter: spec.delimiter,
            null_bytes: spec.null_str.as_bytes().to_vec(),
            header_pending: spec.header,
            quote: spec.quote,
            escape: spec.escape,
            buf: rizzdb_core::TrackedBuf::new_query(res.clone()),
            pos: 0,
            scan_offset: 0,
            csv_in_quotes: false,
            csv_at_field_start: true,
            saw_eof_marker: false,
            scratch: rizzdb_core::TrackedBuf::new_query(res),
            line_num: 0,
            tz,
            enums,
        }
    }

    fn compact_buf(&mut self) {
        if self.pos == 0 {
            return;
        }
        let unread = self.buf.len().saturating_sub(self.pos);
        if unread == 0 {
            self.buf.clear();
            self.scan_offset = 0;
            self.csv_in_quotes = false;
            self.csv_at_field_start = true;
        } else {
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(unread);
        }
        self.pos = 0;
    }

    pub(super) fn clear(&mut self) {
        self.buf.clear();
        self.buf.shrink_to(0);
        self.scratch.clear();
        self.scratch.shrink_to(0);
        self.pos = 0;
        self.scan_offset = 0;
        self.csv_in_quotes = false;
        self.csv_at_field_start = true;
    }

    pub(super) fn reconcile_memory(&mut self) {
        if self.scratch.capacity() > 1024 * 1024 {
            self.scratch.clear();
            self.scratch.shrink_to(256);
        }
        let unread = self.buf.len().saturating_sub(self.pos);
        if unread == 0 {
            self.buf.clear();
            self.pos = 0;
            self.scan_offset = 0;
            self.csv_in_quotes = false;
            self.csv_at_field_start = true;
            if self.buf.capacity() > 1024 * 1024 {
                self.buf.shrink_to(64 * 1024);
            }
        } else {
            if self.pos >= 64 * 1024 {
                self.compact_buf();
            }
            if self.buf.capacity() > 1024 * 1024 && self.buf.len() <= 64 * 1024 {
                self.buf.shrink_to(64 * 1024);
            }
        }
    }

    pub(super) fn push_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        if self.saw_eof_marker || chunk.is_empty() {
            return Ok(());
        }
        if self.pos > 0
            && (self.pos >= self.buf.len()
                || self.pos >= 64 * 1024
                || self.buf.len().saturating_add(chunk.len()) > 64 * 1024)
        {
            self.compact_buf();
        }
        let new_len = self.buf.len().saturating_add(chunk.len());
        if new_len > MAX_COPY_ROW_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: new_len,
                budget: MAX_COPY_ROW_BYTES,
            });
        }
        self.buf.try_extend_from_slice(chunk)?;
        Ok(())
    }

    pub(super) fn next_row(
        &mut self,
        target: &ResolvedCopyTarget,
        eof: bool,
    ) -> Result<Option<Row>> {
        if self.saw_eof_marker {
            return Ok(None);
        }
        match self.format {
            CopyFormat::Text => self.next_text_row(target, eof),
            CopyFormat::Csv => self.next_csv_row(target, eof),
        }
    }

    fn next_text_row(&mut self, target: &ResolvedCopyTarget, eof: bool) -> Result<Option<Row>> {
        loop {
            let rem = &self.buf[self.pos..];
            let scan_start = self.scan_offset.min(rem.len());
            let (line_len, advance) = match rem[scan_start..].iter().position(|&b| b == b'\n') {
                Some(rel) => {
                    let nl = scan_start + rel;
                    self.scan_offset = 0;
                    (nl, nl + 1)
                }
                None => {
                    if !eof || rem.is_empty() {
                        self.scan_offset = rem.len();
                        if self.pos > 0 {
                            self.compact_buf();
                        }
                        return Ok(None);
                    }
                    self.scan_offset = 0;
                    (rem.len(), rem.len())
                }
            };
            let line_start = self.pos;
            let mut line_end = line_start + line_len;
            self.pos += advance;
            if line_end > line_start && self.buf[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            let line = &self.buf[line_start..line_end];
            if line == b"\\." {
                self.saw_eof_marker = true;
                return Ok(None);
            }
            self.line_num += 1;
            if self.header_pending {
                self.header_pending = false;
                continue;
            }

            let mut full = target.row_defaults.clone();
            let expected = target.target_slots.len();
            let mut field_idx = 0usize;
            let mut start = line_start;
            loop {
                let mut end = start;
                while end < line_end {
                    let b = self.buf[end];
                    if b == b'\\' {
                        if end + 1 >= line_end {
                            return Err(Error::InvalidValue {
                                message: format!(
                                    "COPY line {}: trailing backslash at end of line",
                                    self.line_num
                                ),
                            });
                        }
                        end += 2;
                    } else if b == self.delimiter {
                        break;
                    } else {
                        end += 1;
                    }
                }
                if field_idx >= expected {
                    return Err(Error::InvalidValue {
                        message: format!(
                            "COPY line {}: extra data after last expected column (expected {expected})",
                            self.line_num
                        ),
                    });
                }
                let raw_field = &self.buf[start..end];
                let slot = target.target_slots[field_idx];
                let dt = target.def.columns[slot.index()].data_type;
                let val = if raw_field == self.null_bytes.as_slice() {
                    Value::Null
                } else if raw_field.contains(&b'\\') {
                    let raw_field = &self.buf[start..end];
                    unescape_pg_text(raw_field, &mut self.scratch)?;
                    let s = decode_copy_utf8(&self.scratch, self.line_num, "COPY")?;
                    parse_copy_value(dt, s, self.line_num, &self.tz, &|id| self.enums.get(id))?
                } else {
                    let s = decode_copy_utf8(raw_field, self.line_num, "COPY")?;
                    parse_copy_value(dt, s, self.line_num, &self.tz, &|id| self.enums.get(id))?
                };
                full[slot.index()] = val;
                field_idx += 1;
                if end == line_end {
                    break;
                }
                start = end + 1;
            }
            if field_idx != expected {
                return Err(Error::InvalidValue {
                    message: format!(
                        "COPY line {}: missing data for column {} (got {field_idx}, expected {expected})",
                        self.line_num,
                        field_idx + 1
                    ),
                });
            }
            for &cid in &target.volatile_default_cols {
                full[cid.index()] = target.compiled.eval_default_with_context(
                    &target.def,
                    cid,
                    &target.eval_resources,
                    target.default_ctx.as_ref(),
                )?;
            }
            return Ok(Some(target.compiled.finalize_insert_row(
                &target.def,
                full,
                &target.eval_resources,
            )?));
        }
    }

    fn next_csv_row(&mut self, target: &ResolvedCopyTarget, eof: bool) -> Result<Option<Row>> {
        loop {
            if self.pos >= self.buf.len() {
                if self.pos > 0 {
                    self.buf.clear();
                    self.pos = 0;
                }
                self.scan_offset = 0;
                self.csv_in_quotes = false;
                self.csv_at_field_start = true;
                return Ok(None);
            }
            let rec_start = self.pos;
            let Some((end, next_pos)) = self.scan_csv_record_end(rec_start, eof)? else {
                return Ok(None);
            };
            self.pos = next_pos;

            // Ignore PostgreSQL legacy `\.` sentinel line in CSV if unquoted.
            if &self.buf[rec_start..end] == b"\\." {
                self.saw_eof_marker = true;
                return Ok(None);
            }
            self.line_num += 1;
            if self.header_pending {
                self.header_pending = false;
                continue;
            }
            return self.parse_csv_record(target, rec_start, end).map(Some);
        }
    }

    /// Locates the next complete CSV record respecting quotes and escapes, resuming from
    /// `scan_offset` / `csv_in_quotes` / `csv_at_field_start` across chunks for strictly O(N)
    /// scanning while rejecting unquoted embedded quotes.
    fn scan_csv_record_end(
        &mut self,
        rec_start: usize,
        eof: bool,
    ) -> Result<Option<(usize, usize)>> {
        let mut i = (rec_start + self.scan_offset).min(self.buf.len());
        let mut in_quotes = self.csv_in_quotes;
        let mut at_field_start = self.csv_at_field_start;
        let mut rec_end: Option<(usize, usize)> = None;
        while i < self.buf.len() {
            let b = self.buf[i];
            if in_quotes {
                if b == self.escape {
                    if i + 1 < self.buf.len() {
                        if self.escape == self.quote {
                            if self.buf[i + 1] == self.quote {
                                i += 2;
                            } else {
                                in_quotes = false;
                                at_field_start = false;
                                i += 1;
                            }
                        } else {
                            i += 2;
                        }
                    } else if !eof {
                        // Need next chunk to see whether escape/quote continues.
                        break;
                    } else if self.escape == self.quote {
                        in_quotes = false;
                        at_field_start = false;
                        i += 1;
                    } else {
                        return Err(Error::InvalidValue {
                            message: format!(
                                "COPY CSV line {}: unterminated escape at end of input",
                                self.line_num + 1
                            ),
                        });
                    }
                } else if b == self.quote {
                    in_quotes = false;
                    at_field_start = false;
                    i += 1;
                } else {
                    i += 1;
                }
            } else if b == self.quote {
                if !at_field_start {
                    return Err(Error::InvalidValue {
                        message: format!(
                            "COPY CSV line {}: unquoted quote character in field",
                            self.line_num + 1
                        ),
                    });
                }
                in_quotes = true;
                at_field_start = false;
                i += 1;
            } else if b == self.delimiter {
                at_field_start = true;
                i += 1;
            } else if b == b'\n' {
                let end_excl_cr = if i > rec_start && self.buf[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                rec_end = Some((end_excl_cr, i + 1));
                break;
            } else {
                at_field_start = false;
                i += 1;
            }
        }

        if let Some(pair) = rec_end {
            self.scan_offset = 0;
            self.csv_in_quotes = false;
            self.csv_at_field_start = true;
            return Ok(Some(pair));
        }
        if !eof {
            self.scan_offset = i - rec_start;
            self.csv_in_quotes = in_quotes;
            self.csv_at_field_start = at_field_start;
            if self.pos > 0 {
                self.compact_buf();
            }
            return Ok(None);
        }
        self.scan_offset = 0;
        self.csv_in_quotes = false;
        self.csv_at_field_start = true;
        if in_quotes {
            return Err(Error::InvalidValue {
                message: format!(
                    "COPY CSV line {}: unterminated quoted field",
                    self.line_num + 1
                ),
            });
        }
        let mut end = self.buf.len();
        if end > rec_start && self.buf[end - 1] == b'\r' {
            end -= 1;
        }
        Ok(Some((end, self.buf.len())))
    }

    fn parse_csv_quoted_field(&mut self, cur: &mut usize, end: usize) -> Result<()> {
        *cur += 1;
        self.scratch.clear();
        self.scratch.try_reserve_exact(end - *cur)?;
        let mut closed = false;
        while *cur < end {
            let b = self.buf[*cur];
            if b == self.escape {
                if self.escape == self.quote {
                    if *cur + 1 < end && self.buf[*cur + 1] == self.quote {
                        self.scratch.try_push(self.quote)?;
                        *cur += 2;
                    } else {
                        *cur += 1;
                        closed = true;
                        break;
                    }
                } else if *cur + 1 < end {
                    self.scratch.try_push(self.buf[*cur + 1])?;
                    *cur += 2;
                } else {
                    return Err(Error::InvalidValue {
                        message: format!(
                            "COPY CSV line {}: trailing escape in quoted field",
                            self.line_num
                        ),
                    });
                }
            } else if b == self.quote {
                *cur += 1;
                closed = true;
                break;
            } else {
                self.scratch.try_push(b)?;
                *cur += 1;
            }
        }
        if !closed {
            return Err(Error::InvalidValue {
                message: format!(
                    "COPY CSV line {}: unterminated CSV quoted field",
                    self.line_num
                ),
            });
        }
        if *cur < end && self.buf[*cur] != self.delimiter {
            return Err(Error::InvalidValue {
                message: format!(
                    "COPY CSV line {}: unexpected character after closing quote",
                    self.line_num
                ),
            });
        }
        Ok(())
    }

    fn parse_csv_record(
        &mut self,
        target: &ResolvedCopyTarget,
        rec_start: usize,
        end: usize,
    ) -> Result<Row> {
        let mut full = target.row_defaults.clone();
        let expected = target.target_slots.len();
        let mut field_idx = 0usize;
        let mut cur = rec_start;
        loop {
            if field_idx >= expected {
                return Err(Error::InvalidValue {
                    message: format!(
                        "COPY CSV line {}: extra data after last expected column (expected {expected})",
                        self.line_num
                    ),
                });
            }
            let slot = target.target_slots[field_idx];
            let dt = target.def.columns[slot.index()].data_type;
            let (was_quoted, field_slice_opt) = if cur < end && self.buf[cur] == self.quote {
                self.parse_csv_quoted_field(&mut cur, end)?;
                (true, None)
            } else {
                let f_start = cur;
                while cur < end && self.buf[cur] != self.delimiter {
                    if self.buf[cur] == self.quote {
                        return Err(Error::InvalidValue {
                            message: format!(
                                "COPY CSV line {}: unquoted quote character in field",
                                self.line_num
                            ),
                        });
                    }
                    cur += 1;
                }
                (false, Some((f_start, cur)))
            };

            let bytes = match field_slice_opt {
                Some((s, e)) => &self.buf[s..e],
                None => self.scratch.as_slice(),
            };
            let val = if !was_quoted && bytes == self.null_bytes.as_slice() {
                Value::Null
            } else {
                let s = decode_copy_utf8(bytes, self.line_num, "COPY CSV")?;
                parse_copy_value(dt, s, self.line_num, &self.tz, &|id| self.enums.get(id))?
            };
            full[slot.index()] = val;
            field_idx += 1;
            if cur >= end {
                break;
            }
            // Consume delimiter and continue to next field (even if trailing empty field).
            cur += 1;
        }
        if field_idx != expected {
            return Err(Error::InvalidValue {
                message: format!(
                    "COPY CSV line {}: missing data for column {} (got {field_idx}, expected {expected})",
                    self.line_num,
                    field_idx + 1
                ),
            });
        }
        for &cid in &target.volatile_default_cols {
            full[cid.index()] = target.compiled.eval_default_with_context(
                &target.def,
                cid,
                &target.eval_resources,
                target.default_ctx.as_ref(),
            )?;
        }
        target
            .compiled
            .finalize_insert_row(&target.def, full, &target.eval_resources)
    }
}

fn decode_copy_utf8<'a>(bytes: &'a [u8], line_num: usize, label: &str) -> Result<&'a str> {
    if bytes.contains(&0) {
        return Err(Error::InvalidEncoding {
            message: format!(
                "{label} line {line_num}: invalid byte sequence for encoding \"UTF8\": 0x00"
            ),
        });
    }
    std::str::from_utf8(bytes).map_err(|e| Error::InvalidEncoding {
        message: format!(
            "{label} line {line_num}: invalid byte sequence for encoding \"UTF8\": {e}"
        ),
    })
}

pub(super) fn unescape_pg_text(raw: &[u8], out: &mut rizzdb_core::TrackedBuf) -> Result<()> {
    out.clear();
    out.try_reserve_exact(raw.len())?;
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b != b'\\' {
            out.try_push(b)?;
            i += 1;
            continue;
        }
        i += 1;
        if i >= raw.len() {
            return Err(Error::InvalidValue {
                message: "trailing backslash escape in COPY text".to_owned(),
            });
        }
        match raw[i] {
            b'b' => {
                out.try_push(0x08)?;
                i += 1;
            }
            b'f' => {
                out.try_push(0x0C)?;
                i += 1;
            }
            b'n' => {
                out.try_push(b'\n')?;
                i += 1;
            }
            b'r' => {
                out.try_push(b'\r')?;
                i += 1;
            }
            b't' => {
                out.try_push(b'\t')?;
                i += 1;
            }
            b'v' => {
                out.try_push(0x0B)?;
                i += 1;
            }
            b'\\' => {
                out.try_push(b'\\')?;
                i += 1;
            }
            b'x' => {
                i += 1;
                let mut val = 0u8;
                let mut digits = 0;
                while digits < 2 && i < raw.len() {
                    if let Some(d) = hex_digit(raw[i]) {
                        val = (val << 4) | d;
                        i += 1;
                        digits += 1;
                    } else {
                        break;
                    }
                }
                if digits == 0 {
                    out.try_push(b'x')?;
                } else {
                    out.try_push(val)?;
                }
            }
            c @ b'0'..=b'7' => {
                let mut val = u16::from(c - b'0');
                i += 1;
                let mut digits = 1;
                while digits < 3 && i < raw.len() && (b'0'..=b'7').contains(&raw[i]) {
                    val = (val << 3) | u16::from(raw[i] - b'0');
                    i += 1;
                    digits += 1;
                }
                if val > 0xFF {
                    return Err(Error::InvalidValue {
                        message: format!("invalid octal escape \\{val:o} in COPY text"),
                    });
                }
                out.try_push(val as u8)?;
            }
            other => {
                out.try_push(other)?;
                i += 1;
            }
        }
    }
    Ok(())
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(super) fn parse_copy_value(
    dt: DataType,
    text: &str,
    line_num: usize,
    tz: &rizzdb_core::TimeZone,
    enums: rizzdb_core::ctx::EnumLookup<'_>,
) -> Result<Value> {
    let map_err = |e: Error| match e {
        Error::InvalidValue { message } => Error::InvalidValue {
            message: format!("COPY line {line_num}: {message}"),
        },
        Error::InvalidJson { message } => Error::InvalidJson {
            message: format!("COPY line {line_num}: {message}"),
        },
        other_err => other_err,
    };
    match dt {
        DataType::Bool => {
            DataType::parse_pg_bool(text)
                .map(Value::Bool)
                .map_err(|_| Error::InvalidValue {
                    message: format!("COPY line {line_num}: {text:?} is not a valid Bool"),
                })
        }
        DataType::Enum(_) | DataType::Array(rizzdb_core::ArrayElemType::Enum(_)) => dt
            .parse_pg_text_param_with_enums(text, tz, enums)
            .map_err(map_err),
        other => other
            .parse_assignment_value_in_tz(text, tz)
            .map_err(map_err),
    }
}
