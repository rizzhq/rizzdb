//! `COPY` SQL statement and option parser.

use rizzdb_core::{Error, Result};

use super::{CopyDirection, CopyForceQuote, CopyFormat, CopySource, CopySpec};

struct CopyOptions {
    format: CopyFormat,
    delimiter: Option<u8>,
    null_str: Option<String>,
    header: bool,
    quote: Option<u8>,
    escape: Option<u8>,
    force_quote: CopyForceQuote,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self {
            format: CopyFormat::Text,
            delimiter: None,
            null_str: None,
            header: false,
            quote: None,
            escape: None,
            force_quote: CopyForceQuote::None,
        }
    }
}

/// Parses `COPY ([schema.]<table> [(cols)] | (<query>)) {FROM STDIN | TO STDOUT} [WITH] [(options) | legacy options]`.
pub(crate) fn parse_copy_command(raw: &str) -> Result<CopySpec> {
    let mut p = CopySqlParser::new(raw);
    p.expect_kw("COPY")?;
    p.skip_ws();
    let source = parse_copy_source(&mut p)?;
    p.skip_ws();
    let direction = parse_copy_direction(&mut p, &source)?;

    let mut opts = CopyOptions::default();
    p.skip_ws();
    if p.try_kw("WITH") {
        p.skip_ws();
    }
    if p.peek() == Some(b'(') {
        parse_parenthesized_options(&mut p, &mut opts)?;
    } else {
        parse_legacy_options(&mut p, &mut opts)?;
    }

    p.skip_ws();
    if !p.is_eof() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("unexpected trailing tokens in COPY: {:?}", p.rest()),
        });
    }
    finalize_copy_spec(source, direction, opts)
}

fn parse_parenthesized_ident_list(p: &mut CopySqlParser<'_>, ctx: &str) -> Result<Vec<String>> {
    p.pos += 1;
    let mut cols = Vec::new();
    loop {
        p.skip_ws();
        if p.peek() == Some(b')') {
            p.pos += 1;
            break;
        }
        cols.push(p.parse_ident()?);
        p.skip_ws();
        match p.peek() {
            Some(b',') => p.pos += 1,
            Some(b')') => {
                p.pos += 1;
                break;
            }
            _ => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("expected ',' or ')' in {ctx} list"),
                });
            }
        }
    }
    if cols.is_empty() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("{ctx} column list cannot be empty"),
        });
    }
    Ok(cols)
}

fn parse_copy_source(p: &mut CopySqlParser<'_>) -> Result<CopySource> {
    if p.peek() == Some(b'(') {
        return Ok(CopySource::Query(p.parse_parenthesized_query()?));
    }
    let first_ident = p.parse_ident()?;
    p.skip_ws();
    let table = if p.peek() == Some(b'.') {
        p.pos += 1;
        let tbl = p.parse_ident()?;
        rizzdb_core::ParsedObjectName::qualified(first_ident, tbl)
    } else {
        rizzdb_core::ParsedObjectName::unqualified(first_ident)
    };
    p.skip_ws();
    let columns = if p.peek() == Some(b'(') {
        Some(parse_parenthesized_ident_list(p, "COPY")?)
    } else {
        None
    };
    Ok(CopySource::Table { table, columns })
}

fn parse_copy_direction(p: &mut CopySqlParser<'_>, source: &CopySource) -> Result<CopyDirection> {
    let dir = p.parse_word()?;
    if dir.eq_ignore_ascii_case("FROM") {
        if matches!(source, CopySource::Query(_)) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "COPY (query) FROM is not supported; use COPY (query) TO STDOUT"
                    .to_owned(),
            });
        }
        p.skip_ws();
        if p.peek() == Some(b'\'') {
            return Err(Error::Unsupported {
                message: "COPY FROM file is not supported; use COPY ... FROM STDIN".to_owned(),
            });
        }
        let src = p.parse_word()?;
        if src.eq_ignore_ascii_case("PROGRAM") {
            return Err(Error::Unsupported {
                message: "COPY FROM PROGRAM is not supported; use COPY ... FROM STDIN".to_owned(),
            });
        }
        if !src.eq_ignore_ascii_case("STDIN") {
            return Err(Error::Unsupported {
                message: format!("unsupported COPY source {src:?}; only FROM STDIN is supported"),
            });
        }
        Ok(CopyDirection::FromStdin)
    } else if dir.eq_ignore_ascii_case("TO") {
        p.skip_ws();
        if p.peek() == Some(b'\'') {
            return Err(Error::Unsupported {
                message: "COPY TO file is not supported; use COPY ... TO STDOUT".to_owned(),
            });
        }
        let dst = p.parse_word()?;
        if dst.eq_ignore_ascii_case("PROGRAM") {
            return Err(Error::Unsupported {
                message: "COPY TO PROGRAM is not supported; use COPY ... TO STDOUT".to_owned(),
            });
        }
        if !dst.eq_ignore_ascii_case("STDOUT") {
            return Err(Error::Unsupported {
                message: format!(
                    "unsupported COPY destination {dst:?}; only TO STDOUT is supported"
                ),
            });
        }
        Ok(CopyDirection::ToStdout)
    } else {
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("expected FROM or TO in COPY statement, got {dir:?}"),
        })
    }
}

fn validate_utf8_encoding(enc: &str) -> Result<()> {
    if !enc.eq_ignore_ascii_case("UTF8") && !enc.eq_ignore_ascii_case("UTF-8") {
        return Err(Error::Unsupported {
            message: format!("unsupported COPY ENCODING {enc:?} (only UTF8)"),
        });
    }
    Ok(())
}

fn parse_parenthesized_options(p: &mut CopySqlParser<'_>, opts: &mut CopyOptions) -> Result<()> {
    // Modern parenthesized option list: (FORMAT csv, HEADER true, DELIMITER ',', ...)
    p.pos += 1;
    loop {
        p.skip_ws();
        if p.peek() == Some(b')') {
            p.pos += 1;
            return Ok(());
        }
        let opt = p.parse_word()?.to_ascii_uppercase();
        p.skip_ws();
        match opt.as_str() {
            "FORMAT" => opts.format = parse_format_value(&p.parse_ident_or_string()?)?,
            "DELIMITER" => {
                let s = p.parse_string()?;
                opts.delimiter = Some(parse_single_ascii_byte("DELIMITER", &s, true)?);
            }
            "NULL" => opts.null_str = Some(p.parse_string()?),
            "HEADER" => {
                opts.header = if matches!(p.peek(), Some(b',' | b')') | None) {
                    true
                } else {
                    parse_bool_option("HEADER", &p.parse_ident_or_string()?)?
                };
            }
            "QUOTE" => {
                let s = p.parse_string()?;
                opts.quote = Some(parse_single_ascii_byte("QUOTE", &s, true)?);
            }
            "ESCAPE" => {
                let s = p.parse_string()?;
                opts.escape = Some(parse_single_ascii_byte("ESCAPE", &s, true)?);
            }
            "FORCE_QUOTE" => {
                if p.peek() == Some(b'*') {
                    p.pos += 1;
                    opts.force_quote = CopyForceQuote::All;
                } else if p.peek() == Some(b'(') {
                    opts.force_quote = CopyForceQuote::Columns(parse_parenthesized_ident_list(
                        p,
                        "COPY FORCE_QUOTE",
                    )?);
                } else {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "COPY FORCE_QUOTE expects '*' or '(col, ...)'".to_owned(),
                    });
                }
            }
            "ENCODING" => validate_utf8_encoding(&p.parse_string()?)?,
            other => {
                return Err(Error::Unsupported {
                    message: format!("unsupported COPY option {other:?}"),
                });
            }
        }
        p.skip_ws();
        match p.peek() {
            Some(b',') => p.pos += 1,
            Some(b')') => {
                p.pos += 1;
                return Ok(());
            }
            _ => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "expected ',' or ')' in COPY option list".to_owned(),
                });
            }
        }
    }
}

fn parse_legacy_options(p: &mut CopySqlParser<'_>, opts: &mut CopyOptions) -> Result<()> {
    // Legacy PostgreSQL option sequence: [BINARY] [CSV] [DELIMITER [AS] 'c'] [NULL [AS] 's']
    // [HEADER] [QUOTE [AS] 'c'] [ESCAPE [AS] 'c'] [FORCE QUOTE * | col, ...] [ENCODING 'UTF8']
    while !p.is_eof() {
        let opt = p.parse_word()?.to_ascii_uppercase();
        p.skip_ws();
        match opt.as_str() {
            "BINARY" => {
                return Err(Error::Unsupported {
                    message: "COPY FORMAT binary is not supported; use FORMAT text or csv"
                        .to_owned(),
                });
            }
            "CSV" => opts.format = CopyFormat::Csv,
            "FORMAT" => opts.format = parse_format_value(&p.parse_ident_or_string()?)?,
            "DELIMITER" => {
                p.try_kw("AS");
                p.skip_ws();
                let s = p.parse_string()?;
                opts.delimiter = Some(parse_single_ascii_byte("DELIMITER", &s, true)?);
            }
            "NULL" => {
                p.try_kw("AS");
                p.skip_ws();
                opts.null_str = Some(p.parse_string()?);
            }
            "HEADER" => opts.header = true,
            "QUOTE" => {
                p.try_kw("AS");
                p.skip_ws();
                let s = p.parse_string()?;
                opts.quote = Some(parse_single_ascii_byte("QUOTE", &s, true)?);
            }
            "ESCAPE" => {
                p.try_kw("AS");
                p.skip_ws();
                let s = p.parse_string()?;
                opts.escape = Some(parse_single_ascii_byte("ESCAPE", &s, true)?);
            }
            "FORCE" => {
                p.expect_kw("QUOTE")?;
                p.skip_ws();
                if p.peek() == Some(b'*') {
                    p.pos += 1;
                    opts.force_quote = CopyForceQuote::All;
                } else {
                    let mut cols = vec![p.parse_ident()?];
                    loop {
                        p.skip_ws();
                        if p.peek() == Some(b',') {
                            p.pos += 1;
                            cols.push(p.parse_ident()?);
                        } else {
                            break;
                        }
                    }
                    opts.force_quote = CopyForceQuote::Columns(cols);
                }
            }
            "ENCODING" => validate_utf8_encoding(&p.parse_string()?)?,
            other => {
                return Err(Error::Unsupported {
                    message: format!("unsupported COPY option {other:?}"),
                });
            }
        }
        p.skip_ws();
    }
    Ok(())
}

fn finalize_copy_spec(
    source: CopySource,
    direction: CopyDirection,
    opts: CopyOptions,
) -> Result<CopySpec> {
    if opts.format == CopyFormat::Text && (opts.quote.is_some() || opts.escape.is_some()) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "COPY QUOTE and ESCAPE options require FORMAT csv".to_owned(),
        });
    }
    if opts.force_quote != CopyForceQuote::None {
        if opts.format != CopyFormat::Csv {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "COPY FORCE_QUOTE requires FORMAT csv".to_owned(),
            });
        }
        if direction != CopyDirection::ToStdout {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "COPY FORCE_QUOTE is only supported in COPY TO mode".to_owned(),
            });
        }
    }

    let delimiter = opts.delimiter.unwrap_or(match opts.format {
        CopyFormat::Text => b'\t',
        CopyFormat::Csv => b',',
    });
    let null_str = opts.null_str.unwrap_or_else(|| match opts.format {
        CopyFormat::Text => "\\N".to_owned(),
        CopyFormat::Csv => String::new(),
    });
    let quote = opts.quote.unwrap_or(b'"');
    let escape = opts.escape.unwrap_or(quote);
    if null_str.bytes().any(|b| matches!(b, b'\r' | b'\n')) {
        return Err(Error::InvalidParameterValue {
            message: "COPY null representation cannot use newline or carriage return".to_owned(),
        });
    }
    if null_str.as_bytes().contains(&delimiter) {
        return Err(Error::InvalidParameterValue {
            message: "COPY delimiter character must not appear in the NULL specification"
                .to_owned(),
        });
    }
    if opts.format == CopyFormat::Csv && null_str.as_bytes().contains(&quote) {
        return Err(Error::InvalidParameterValue {
            message: "CSV quote character must not appear in the NULL specification".to_owned(),
        });
    }
    if opts.format == CopyFormat::Csv && delimiter == quote {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "COPY DELIMITER cannot be the same as QUOTE".to_owned(),
        });
    }
    if opts.format == CopyFormat::Text && delimiter == b'\\' {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "COPY DELIMITER cannot be '\\' in text format".to_owned(),
        });
    }

    Ok(CopySpec {
        source,
        direction,
        format: opts.format,
        delimiter,
        null_str,
        header: opts.header,
        quote,
        escape,
        force_quote: opts.force_quote,
    })
}

fn parse_format_value(v: &str) -> Result<CopyFormat> {
    if v.eq_ignore_ascii_case("text") {
        Ok(CopyFormat::Text)
    } else if v.eq_ignore_ascii_case("csv") {
        Ok(CopyFormat::Csv)
    } else if v.eq_ignore_ascii_case("binary") {
        Err(Error::Unsupported {
            message: "COPY FORMAT binary is not supported; use FORMAT text or csv".to_owned(),
        })
    } else {
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("unknown COPY format {v:?}"),
        })
    }
}

fn parse_bool_option(name: &str, v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "t" | "yes" | "y" => Ok(true),
        "false" | "off" | "0" | "f" | "no" | "n" => Ok(false),
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("COPY {name} requires a boolean value, got {v:?}"),
        }),
    }
}

fn parse_single_ascii_byte(name: &str, s: &str, forbid_cr_lf: bool) -> Result<u8> {
    let bytes = s.as_bytes();
    if bytes.len() != 1 || !bytes[0].is_ascii() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("COPY {name} must be a single one-byte ASCII character"),
        });
    }
    if forbid_cr_lf && matches!(bytes[0], b'\r' | b'\n') {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("COPY {name} cannot be newline or carriage return"),
        });
    }
    Ok(bytes[0])
}

struct CopySqlParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CopySqlParser<'a> {
    fn new(src: &'a str) -> Self {
        let trimmed = src.trim().trim_end_matches(';').trim();
        Self {
            src: trimmed,
            bytes: trimmed.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn try_kw(&mut self, kw: &str) -> bool {
        self.skip_ws();
        let Some(end) = self.pos.checked_add(kw.len()) else {
            return false;
        };
        let Some(slice) = self.bytes.get(self.pos..end) else {
            return false;
        };
        if !slice.eq_ignore_ascii_case(kw.as_bytes()) {
            return false;
        }
        if let Some(&next) = self.bytes.get(end)
            && (next.is_ascii_alphanumeric() || next == b'_')
        {
            return false;
        }
        self.pos = end;
        true
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.try_kw(kw) {
            Ok(())
        } else {
            Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("expected keyword {kw} in COPY statement"),
            })
        }
    }

    fn parse_word(&mut self) -> Result<&'a str> {
        self.skip_ws();
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unexpected token in COPY near {:?}", self.rest()),
            });
        }
        Ok(&self.src[start..self.pos])
    }

    fn parse_ident(&mut self) -> Result<String> {
        self.skip_ws();
        if self.peek() == Some(b'"') {
            self.pos += 1;
            let mut out = String::new();
            while let Some(b) = self.peek() {
                if b == b'"' {
                    self.pos += 1;
                    if self.peek() == Some(b'"') {
                        self.pos += 1;
                        out.push('"');
                    } else {
                        if out.is_empty() {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: "zero-length delimited identifier in COPY".to_owned(),
                            });
                        }
                        return Ok(out);
                    }
                } else {
                    let Some(ch) = self.src[self.pos..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "unterminated quoted identifier in COPY".to_owned(),
            });
        }
        Ok(self.parse_word()?.to_ascii_lowercase())
    }

    fn parse_string(&mut self) -> Result<String> {
        self.skip_ws();
        let escaped = if matches!(self.peek(), Some(b'E' | b'e'))
            && self.bytes.get(self.pos + 1) == Some(&b'\'')
        {
            self.pos += 1;
            true
        } else {
            false
        };
        if self.peek() != Some(b'\'') {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "expected single-quoted string in COPY near {:?}",
                    self.rest()
                ),
            });
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            if b == b'\'' {
                self.pos += 1;
                if self.peek() == Some(b'\'') {
                    self.pos += 1;
                    out.push('\'');
                } else {
                    return Ok(out);
                }
            } else if escaped && b == b'\\' {
                self.pos += 1;
                let Some(ch) = self.src[self.pos..].chars().next() else {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "unterminated escape in COPY string literal".to_owned(),
                    });
                };
                self.pos += ch.len_utf8();
                match ch {
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    '\\' => out.push('\\'),
                    '\'' => out.push('\''),
                    other => out.push(other),
                }
            } else {
                let Some(ch) = self.src[self.pos..].chars().next() else {
                    break;
                };
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "unterminated string literal in COPY".to_owned(),
        })
    }

    fn parse_ident_or_string(&mut self) -> Result<String> {
        self.skip_ws();
        if self.peek() == Some(b'\'')
            || (matches!(self.peek(), Some(b'E' | b'e'))
                && self.bytes.get(self.pos + 1) == Some(&b'\''))
        {
            self.parse_string()
        } else {
            self.parse_ident()
        }
    }

    fn parse_parenthesized_query(&mut self) -> Result<String> {
        self.skip_ws();
        let (inner, next_pos) = rizzdb_query::scan_parenthesized_sql(self.src, self.pos)?;
        self.pos = next_pos;
        Ok(inner)
    }
}
