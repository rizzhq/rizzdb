//! PostgreSQL v3.0 `COPY ... FROM STDIN` parser, streaming `text`/`csv` decoder, and direct
//! `bulk_load` / transactional ingest handler.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rizzdb_core::{ColumnId, DataType, Error, Result, Row, TableDef, TableId, Value};
use rizzdb_query::{MemoryReservation, QueryMemoryPool};
use rizzdb_txn::{BulkLoadMode, Engine, OwnedTxn, Session};

/// Maximum buffered bytes allowed for a single unterminated COPY row (hard ceiling in addition
/// to the shared `QueryMemoryPool` limit).
const MAX_COPY_ROW_BYTES: usize = 16 * 1024 * 1024;

use crate::wire::{
    ClientStream, MAX_MESSAGE_LEN, try_drain_message_poll, try_read_message_metered,
    write_command_complete, write_copy_data, write_copy_done, write_copy_in_response,
    write_copy_out_response,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyFormat {
    Text,
    Csv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyDirection {
    FromStdin,
    ToStdout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopySource {
    Table {
        table: String,
        columns: Option<Vec<String>>,
    },
    Query(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyForceQuote {
    None,
    All,
    Columns(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopySpec {
    pub(crate) source: CopySource,
    pub(crate) direction: CopyDirection,
    pub(crate) format: CopyFormat,
    pub(crate) delimiter: u8,
    pub(crate) null_str: String,
    pub(crate) header: bool,
    pub(crate) quote: u8,
    pub(crate) escape: u8,
    pub(crate) force_quote: CopyForceQuote,
}

/// Parses `COPY ([schema.]<table> [(cols)] | (<query>)) {FROM STDIN | TO STDOUT} [WITH] [(options) | legacy options]`.
pub(crate) fn parse_copy_command(raw: &str) -> Result<CopySpec> {
    let mut p = CopySqlParser::new(raw);
    p.expect_kw("COPY")?;
    p.skip_ws();
    let source = if p.peek() == Some(b'(') {
        let query = p.parse_parenthesized_query()?;
        CopySource::Query(query)
    } else {
        let first_ident = p.parse_ident()?;
        p.skip_ws();
        let table = if p.peek() == Some(b'.') {
            p.pos += 1;
            let tbl = p.parse_ident()?;
            format!("{first_ident}.{tbl}")
        } else {
            first_ident
        };

        p.skip_ws();
        let columns = if p.peek() == Some(b'(') {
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
                            message: "expected ',' or ')' in COPY column list".to_owned(),
                        });
                    }
                }
            }
            if cols.is_empty() {
                return Err(Error::InvalidQuery {
                    message: "COPY column list cannot be empty".to_owned(),
                });
            }
            Some(cols)
        } else {
            None
        };
        CopySource::Table { table, columns }
    };

    p.skip_ws();
    let dir = p.parse_word()?;
    let direction = if dir.eq_ignore_ascii_case("FROM") {
        if matches!(source, CopySource::Query(_)) {
            return Err(Error::InvalidQuery {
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
        CopyDirection::FromStdin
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
        CopyDirection::ToStdout
    } else {
        return Err(Error::InvalidQuery {
            message: format!("expected FROM or TO in COPY statement, got {dir:?}"),
        });
    };

    let mut format = CopyFormat::Text;
    let mut delimiter: Option<u8> = None;
    let mut null_str: Option<String> = None;
    let mut header = false;
    let mut quote: Option<u8> = None;
    let mut escape: Option<u8> = None;
    let mut force_quote = CopyForceQuote::None;

    p.skip_ws();
    // Optional `WITH` keyword.
    if p.try_kw("WITH") {
        p.skip_ws();
    }

    if p.peek() == Some(b'(') {
        // Modern parenthesized option list: (FORMAT csv, HEADER true, DELIMITER ',', ...)
        p.pos += 1;
        loop {
            p.skip_ws();
            if p.peek() == Some(b')') {
                p.pos += 1;
                break;
            }
            let opt = p.parse_word()?.to_ascii_uppercase();
            p.skip_ws();
            match opt.as_str() {
                "FORMAT" => {
                    let f = p.parse_ident_or_string()?;
                    format = parse_format_value(&f)?;
                }
                "DELIMITER" => {
                    let s = p.parse_string()?;
                    delimiter = Some(parse_single_ascii_byte("DELIMITER", &s, true)?);
                }
                "NULL" => {
                    null_str = Some(p.parse_string()?);
                }
                "HEADER" => {
                    if matches!(p.peek(), Some(b',' | b')') | None) {
                        header = true;
                    } else {
                        let b = p.parse_ident_or_string()?;
                        header = parse_bool_option("HEADER", &b)?;
                    }
                }
                "QUOTE" => {
                    let s = p.parse_string()?;
                    quote = Some(parse_single_ascii_byte("QUOTE", &s, true)?);
                }
                "ESCAPE" => {
                    let s = p.parse_string()?;
                    escape = Some(parse_single_ascii_byte("ESCAPE", &s, true)?);
                }
                "FORCE_QUOTE" => {
                    if p.peek() == Some(b'*') {
                        p.pos += 1;
                        force_quote = CopyForceQuote::All;
                    } else if p.peek() == Some(b'(') {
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
                                        message: "expected ',' or ')' in COPY FORCE_QUOTE list"
                                            .to_owned(),
                                    });
                                }
                            }
                        }
                        if cols.is_empty() {
                            return Err(Error::InvalidQuery {
                                message: "COPY FORCE_QUOTE column list cannot be empty".to_owned(),
                            });
                        }
                        force_quote = CopyForceQuote::Columns(cols);
                    } else {
                        return Err(Error::InvalidQuery {
                            message: "COPY FORCE_QUOTE expects '*' or '(col, ...)'".to_owned(),
                        });
                    }
                }
                "ENCODING" => {
                    let enc = p.parse_string()?;
                    if !enc.eq_ignore_ascii_case("UTF8") && !enc.eq_ignore_ascii_case("UTF-8") {
                        return Err(Error::Unsupported {
                            message: format!("unsupported COPY ENCODING {enc:?} (only UTF8)"),
                        });
                    }
                }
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
                    break;
                }
                _ => {
                    return Err(Error::InvalidQuery {
                        message: "expected ',' or ')' in COPY option list".to_owned(),
                    });
                }
            }
        }
    } else {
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
                "CSV" => format = CopyFormat::Csv,
                "FORMAT" => {
                    let f = p.parse_ident_or_string()?;
                    format = parse_format_value(&f)?;
                }
                "DELIMITER" => {
                    p.try_kw("AS");
                    p.skip_ws();
                    let s = p.parse_string()?;
                    delimiter = Some(parse_single_ascii_byte("DELIMITER", &s, true)?);
                }
                "NULL" => {
                    p.try_kw("AS");
                    p.skip_ws();
                    null_str = Some(p.parse_string()?);
                }
                "HEADER" => {
                    header = true;
                }
                "QUOTE" => {
                    p.try_kw("AS");
                    p.skip_ws();
                    let s = p.parse_string()?;
                    quote = Some(parse_single_ascii_byte("QUOTE", &s, true)?);
                }
                "ESCAPE" => {
                    p.try_kw("AS");
                    p.skip_ws();
                    let s = p.parse_string()?;
                    escape = Some(parse_single_ascii_byte("ESCAPE", &s, true)?);
                }
                "FORCE" => {
                    p.expect_kw("QUOTE")?;
                    p.skip_ws();
                    if p.peek() == Some(b'*') {
                        p.pos += 1;
                        force_quote = CopyForceQuote::All;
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
                        force_quote = CopyForceQuote::Columns(cols);
                    }
                }
                "ENCODING" => {
                    let enc = p.parse_string()?;
                    if !enc.eq_ignore_ascii_case("UTF8") && !enc.eq_ignore_ascii_case("UTF-8") {
                        return Err(Error::Unsupported {
                            message: format!("unsupported COPY ENCODING {enc:?} (only UTF8)"),
                        });
                    }
                }
                other => {
                    return Err(Error::Unsupported {
                        message: format!("unsupported COPY option {other:?}"),
                    });
                }
            }
            p.skip_ws();
        }
    }

    p.skip_ws();
    if !p.is_eof() {
        return Err(Error::InvalidQuery {
            message: format!("unexpected trailing tokens in COPY: {:?}", p.rest()),
        });
    }

    if format == CopyFormat::Text && (quote.is_some() || escape.is_some()) {
        return Err(Error::InvalidQuery {
            message: "COPY QUOTE and ESCAPE options require FORMAT csv".to_owned(),
        });
    }
    if force_quote != CopyForceQuote::None {
        if format != CopyFormat::Csv {
            return Err(Error::InvalidQuery {
                message: "COPY FORCE_QUOTE requires FORMAT csv".to_owned(),
            });
        }
        if direction != CopyDirection::ToStdout {
            return Err(Error::InvalidQuery {
                message: "COPY FORCE_QUOTE is only supported in COPY TO mode".to_owned(),
            });
        }
    }

    let delimiter = delimiter.unwrap_or(match format {
        CopyFormat::Text => b'\t',
        CopyFormat::Csv => b',',
    });
    let null_str = null_str.unwrap_or_else(|| match format {
        CopyFormat::Text => "\\N".to_owned(),
        CopyFormat::Csv => String::new(),
    });
    let quote = quote.unwrap_or(b'"');
    let escape = escape.unwrap_or(quote);
    if format == CopyFormat::Csv && delimiter == quote {
        return Err(Error::InvalidQuery {
            message: "COPY DELIMITER cannot be the same as QUOTE".to_owned(),
        });
    }
    if format == CopyFormat::Text && delimiter == b'\\' {
        return Err(Error::InvalidQuery {
            message: "COPY DELIMITER cannot be '\\' in text format".to_owned(),
        });
    }

    Ok(CopySpec {
        source,
        direction,
        format,
        delimiter,
        null_str,
        header,
        quote,
        escape,
        force_quote,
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
            message: format!("unknown COPY format {v:?}"),
        })
    }
}

fn parse_bool_option(name: &str, v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "t" | "yes" | "y" => Ok(true),
        "false" | "off" | "0" | "f" | "no" | "n" => Ok(false),
        _ => Err(Error::InvalidQuery {
            message: format!("COPY {name} requires a boolean value, got {v:?}"),
        }),
    }
}

fn parse_single_ascii_byte(name: &str, s: &str, forbid_cr_lf: bool) -> Result<u8> {
    let bytes = s.as_bytes();
    if bytes.len() != 1 || !bytes[0].is_ascii() {
        return Err(Error::InvalidQuery {
            message: format!("COPY {name} must be a single one-byte ASCII character"),
        });
    }
    if forbid_cr_lf && matches!(bytes[0], b'\r' | b'\n') {
        return Err(Error::InvalidQuery {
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
                                message: "zero-length delimited identifier in COPY".to_owned(),
                            });
                        }
                        return Ok(out);
                    }
                } else {
                    let ch = self.src[self.pos..].chars().next().expect("valid utf8");
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
            return Err(Error::InvalidQuery {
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
                let ch = self.src[self.pos..].chars().next().expect("valid utf8");
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(Error::InvalidQuery {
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

/// Resolved target table and column mapping validated before emitting `CopyInResponse`.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct ResolvedCopyTarget {
    table_id: TableId,
    catalog_version: rizzdb_core::CatalogVersion,
    def: std::sync::Arc<TableDef>,
    target_slots: Vec<ColumnId>,
    row_defaults: Vec<Value>,
    volatile_default_cols: Vec<ColumnId>,
    default_ctx: Option<rizzdb_query::CatalogDefaultContext>,
    compiled: rizzdb_query::CompiledTableConstraints,
    /// The `COPY` statement: its time for `DEFAULT` and `CHECK` expressions (ADR-0080).
    statement: Arc<rizzdb_query::Statement>,
}

fn resolve_copy_table_id(
    txn: &rizzdb_txn::Txn<'_>,
    table: &str,
    search_path: &[String],
    for_copy_to: bool,
) -> Result<TableId> {
    match txn.resolve_catalog_object(table, search_path) {
        Some(rizzdb_txn::ResolvedCatalogObject::Table { id, .. }) => Ok(id),
        Some(rizzdb_txn::ResolvedCatalogObject::View { .. }) => Err(Error::InvalidQuery {
            message: if for_copy_to {
                format!(
                    "cannot copy from view {table:?}; use COPY (SELECT * FROM {table}) TO STDOUT"
                )
            } else {
                format!("cannot copy to view {table:?}")
            },
        }),
        Some(rizzdb_txn::ResolvedCatalogObject::Sequence { .. }) => Err(Error::InvalidQuery {
            message: if for_copy_to {
                format!("cannot copy from sequence {table:?}")
            } else {
                format!("cannot copy to sequence {table:?}")
            },
        }),
        None => Err(Error::UnknownTableName {
            name: table.to_owned(),
        }),
    }
}

fn resolve_copy_target(
    engine: &Engine,
    txn: Option<&OwnedTxn>,
    spec: &CopySpec,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<ResolvedCopyTarget> {
    let CopySource::Table { table, columns } = &spec.source else {
        return Err(Error::InvalidQuery {
            message: "COPY FROM STDIN requires a target table".to_owned(),
        });
    };
    let (table_id, catalog_version, def, default_ctx) = if let Some(tx) = txn {
        let tid = resolve_copy_table_id(tx, table, statement.search_path(), false)?;
        let def = tx.table_def(tid)?;
        let ctx = rizzdb_query::CatalogDefaultContext::from_txn(tx);
        (tid, tx.snapshot().catalog_version, def, ctx)
    } else {
        let ro = engine.begin_read_only();
        let entered = ro.enter_statement(statement.shared());
        let tid = resolve_copy_table_id(&ro, table, statement.search_path(), false)?;
        let def = ro.table_def(tid)?;
        let ctx = rizzdb_query::CatalogDefaultContext::from_txn(&ro);
        drop(entered);
        (tid, ro.snapshot().catalog_version, def, ctx)
    };

    let target_slots: Vec<ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        message: format!("column {name:?} specified more than once in COPY"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };

    let compiled = rizzdb_query::CompiledTableConstraints::compile(&def)?;
    let mut specified = vec![false; def.columns.len()];
    for &slot in &target_slots {
        specified[slot.index()] = true;
    }
    let mut volatile_default_cols = Vec::new();
    let row_defaults: Vec<Value> = {
        let mut vals = Vec::with_capacity(def.columns.len());
        for (i, &is_spec) in specified.iter().enumerate() {
            let cid = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
            if def.is_dropped(cid) || is_spec {
                vals.push(Value::Null);
            } else if compiled.is_volatile_default(cid) {
                volatile_default_cols.push(cid);
                vals.push(Value::Null);
            } else {
                vals.push(compiled.eval_default(&def, cid, &**statement)?);
            }
        }
        vals
    };

    Ok(ResolvedCopyTarget {
        table_id,
        catalog_version,
        def,
        target_slots,
        row_defaults,
        default_ctx: (!volatile_default_cols.is_empty()).then_some(default_ctx),
        volatile_default_cols,
        compiled,
        statement: Arc::clone(statement),
    })
}

/// Executes a validated `COPY ... FROM STDIN` over `stream`, streaming `CopyData` chunks directly
/// into `bulk_load_try_with_mode` (`BulkLoadMode::Atomic`) or an active transaction (`OwnedTxn` /
/// `TxnSavepoint`). Any failure or `CopyFail` commits zero rows.
#[allow(clippy::too_many_arguments, clippy::disallowed_methods)]
pub(crate) fn handle_copy_from_stdin(
    stream: &mut ClientStream,
    engine: &Engine,
    session: &mut Session,
    txn: &mut Option<OwnedTxn>,
    spec: &CopySpec,
    shutdown: &AtomicBool,
    frame_timeout: Duration,
    query_pool: Option<&Arc<QueryMemoryPool>>,
    statement_timeout: Option<Duration>,
    cancel_flag: &AtomicBool,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<()> {
    if let Some(tx) = txn.as_ref()
        && tx.kind() == rizzdb_txn::TxnKind::ReadOnly
    {
        return Err(Error::ReadOnlyTransaction);
    }
    let _entered = txn
        .as_ref()
        .map(|tx| tx.enter_statement(statement.shared()));
    handle_copy_from_stdin_inner(
        stream,
        engine,
        session,
        txn,
        spec,
        shutdown,
        frame_timeout,
        query_pool,
        statement_timeout,
        cancel_flag,
        statement,
    )
}

/// Chunk flush threshold for streaming `CopyData` frames in `COPY ... TO STDOUT`.
const COPY_OUT_CHUNK_BYTES: usize = 64 * 1024;
/// Upper bound above which `handle_copy_to_stdout` shrinks its reusable chunk buffer after flush.
const COPY_OUT_SHRINK_THRESHOLD: usize = 256 * 1024;

fn write_copy_text_field(
    raw: &[u8],
    delimiter: u8,
    out: &mut rizzdb_core::TrackedBuf,
) -> Result<()> {
    out.try_reserve(raw.len())?;
    for &b in raw {
        match b {
            b'\\' => out.try_extend_from_slice(b"\\\\")?,
            b'\n' => out.try_extend_from_slice(b"\\n")?,
            b'\r' => out.try_extend_from_slice(b"\\r")?,
            b'\t' => out.try_extend_from_slice(b"\\t")?,
            0x08 => out.try_extend_from_slice(b"\\b")?,
            0x0c => out.try_extend_from_slice(b"\\f")?,
            0x0b => out.try_extend_from_slice(b"\\v")?,
            other if other == delimiter => {
                out.try_push(b'\\')?;
                out.try_push(other)?;
            }
            other => out.try_push(other)?,
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_copy_csv_field(
    raw: &[u8],
    delimiter: u8,
    quote: u8,
    escape: u8,
    null_str: &str,
    force_quote: bool,
    out: &mut rizzdb_core::TrackedBuf,
) -> Result<()> {
    let needs_quote = force_quote
        || raw == null_str.as_bytes()
        || raw == b"\\."
        || raw
            .iter()
            .any(|&b| b == delimiter || b == quote || b == b'\n' || b == b'\r');
    if !needs_quote {
        return out.try_extend_from_slice(raw);
    }
    out.try_reserve(raw.len() + 2)?;
    out.try_push(quote)?;
    for &b in raw {
        if b == quote || b == escape {
            out.try_push(escape)?;
        }
        out.try_push(b)?;
    }
    out.try_push(quote)
}

fn write_copy_bytes_hex(bytes: &[u8], out: &mut rizzdb_core::TrackedBuf) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.try_reserve(2 + bytes.len().saturating_mul(2))?;
    out.try_extend_from_slice(b"\\x")?;
    for &b in bytes {
        out.try_push(HEX[(b >> 4) as usize])?;
        out.try_push(HEX[(b & 0x0f) as usize])?;
    }
    Ok(())
}

/// Executes a validated `COPY ... TO STDOUT` over `stream`, streaming `CopyData` chunks in
/// PostgreSQL text or CSV format without materializing the full result set.
pub(crate) fn handle_copy_to_stdout(
    stream: &mut ClientStream,
    engine: &Engine,
    txn: Option<&OwnedTxn>,
    spec: &CopySpec,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<()> {
    statement.check_now()?;
    let query_sql = match &spec.source {
        CopySource::Query(q) => q.clone(),
        CopySource::Table { table, columns } => {
            let sp = statement.search_path();
            let def = if let Some(tx) = txn {
                let tid = resolve_copy_table_id(tx, table, sp, true)?;
                tx.table_def(tid)?
            } else {
                let ro = engine.begin_read_only();
                let tid = resolve_copy_table_id(&ro, table, sp, true)?;
                ro.table_def(tid)?
            };
            let col_names: Vec<String> = match columns {
                None => def
                    .live_columns()
                    .map(|(_, col)| col.name.clone())
                    .collect(),
                Some(names) => {
                    let mut seen = Vec::with_capacity(names.len());
                    for name in names {
                        let cid = def
                            .live_column_named(name)
                            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                        if seen.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "column {name:?} specified more than once in COPY"
                                ),
                            });
                        }
                        seen.push(cid);
                    }
                    seen.into_iter()
                        .map(|cid| def.columns[cid.index()].name.clone())
                        .collect()
                }
            };
            let projection = col_names
                .iter()
                .map(|c| rizzdb_query::quote_sql_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let (schema, bare) = rizzdb_core::split_schema_name(&def.name);
            format!(
                "SELECT {projection} FROM {}",
                rizzdb_query::quote_qualified_ident(schema, bare)
            )
        }
    };

    let prepared = rizzdb_query::prepare_sql_with(&query_sql, statement)?;
    if !prepared.is_select() {
        return Err(Error::InvalidQuery {
            message: "COPY (query) TO STDOUT requires a SELECT query".to_owned(),
        });
    }

    let tracked_res = rizzdb_core::ctx::SharedResources::new(
        Arc::clone(statement) as Arc<dyn rizzdb_core::ctx::Resources + Send + Sync>
    );
    let mut col_types: Vec<DataType> = Vec::new();
    let mut force_quote_mask: Vec<bool> = Vec::new();
    let mut out_buf = rizzdb_core::TrackedBuf::new_query(tracked_res.clone());
    let mut cell_buf = rizzdb_core::TrackedBuf::new_query(tracked_res);
    let mut scalar_scratch: Vec<u8> = Vec::new();
    let mut scalar_res = rizzdb_core::ctx::Reservation::new(statement.as_ref());

    let run_res = {
        let sink = |item: rizzdb_query::StreamItem<'_>| -> Result<()> {
            match item {
                rizzdb_query::StreamItem::Columns(cols) => {
                    col_types = cols.iter().map(|(_, dt)| *dt).collect();
                    force_quote_mask = match &spec.force_quote {
                        CopyForceQuote::None => vec![false; cols.len()],
                        CopyForceQuote::All => vec![true; cols.len()],
                        CopyForceQuote::Columns(names) => {
                            let mut mask = vec![false; cols.len()];
                            for name in names {
                                let pos = cols
                                    .iter()
                                    .position(|(c, _)| c.eq_ignore_ascii_case(name))
                                    .ok_or_else(|| Error::UnknownColumnName {
                                        name: name.clone(),
                                    })?;
                                mask[pos] = true;
                            }
                            mask
                        }
                    };
                    write_copy_out_response(stream, cols.len())
                        .map_err(|e| crate::io_err("copy_out_response", e))?;
                    if spec.header {
                        for (idx, (name, _)) in cols.iter().enumerate() {
                            if idx > 0 {
                                out_buf.try_push(spec.delimiter)?;
                            }
                            match spec.format {
                                CopyFormat::Text => {
                                    write_copy_text_field(
                                        name.as_bytes(),
                                        spec.delimiter,
                                        &mut out_buf,
                                    )?;
                                }
                                CopyFormat::Csv => {
                                    write_copy_csv_field(
                                        name.as_bytes(),
                                        spec.delimiter,
                                        spec.quote,
                                        spec.escape,
                                        &spec.null_str,
                                        false,
                                        &mut out_buf,
                                    )?;
                                }
                            }
                        }
                        out_buf.try_push(b'\n')?;
                    }
                }
                rizzdb_query::StreamItem::Batch(batch) => {
                    for (row_idx, row) in batch.rows().enumerate() {
                        if (row_idx & 63) == 0 {
                            statement.check_now()?;
                        }
                        for col_idx in 0..row.len() {
                            if col_idx > 0 {
                                out_buf.try_push(spec.delimiter)?;
                            }
                            let val = row.get(col_idx);
                            if val == Value::Null {
                                out_buf.try_extend_from_slice(spec.null_str.as_bytes())?;
                                continue;
                            }
                            let field_bytes: &[u8] = match &val {
                                Value::Text(s) => s.as_bytes(),
                                Value::Json(j) => j.as_str().as_bytes(),
                                Value::Bytes(b) => {
                                    cell_buf.clear();
                                    write_copy_bytes_hex(b, &mut cell_buf)?;
                                    cell_buf.as_slice()
                                }
                                _ => {
                                    let est = val.heap_bytes().saturating_mul(2).max(64);
                                    if est > scalar_res.bytes() {
                                        scalar_res.grow(est - scalar_res.bytes())?;
                                    }
                                    scalar_scratch.clear();
                                    let dt = col_types
                                        .get(col_idx)
                                        .copied()
                                        .unwrap_or_else(|| row.column_type(col_idx));
                                    dt.write_pg_text_value(&val, &mut scalar_scratch);
                                    let cap = scalar_scratch.capacity();
                                    if cap > scalar_res.bytes() {
                                        scalar_res.grow(cap - scalar_res.bytes())?;
                                    }
                                    &scalar_scratch
                                }
                            };
                            match spec.format {
                                CopyFormat::Text => {
                                    write_copy_text_field(
                                        field_bytes,
                                        spec.delimiter,
                                        &mut out_buf,
                                    )?;
                                }
                                CopyFormat::Csv => {
                                    let fq =
                                        force_quote_mask.get(col_idx).copied().unwrap_or(false);
                                    write_copy_csv_field(
                                        field_bytes,
                                        spec.delimiter,
                                        spec.quote,
                                        spec.escape,
                                        &spec.null_str,
                                        fq,
                                        &mut out_buf,
                                    )?;
                                }
                            }
                            if cell_buf.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                cell_buf.clear();
                                cell_buf.shrink_to(4 * 1024);
                            }
                            if scalar_scratch.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                scalar_scratch = Vec::new();
                                scalar_res.clear();
                            }
                        }
                        out_buf.try_push(b'\n')?;
                        if out_buf.len() >= COPY_OUT_CHUNK_BYTES {
                            write_copy_data(stream, out_buf.as_slice())
                                .map_err(|e| crate::io_err("copy_out_data", e))?;
                            out_buf.clear();
                            if out_buf.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                out_buf.shrink_to(COPY_OUT_CHUNK_BYTES);
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        if let Some(tx) = txn {
            statement.run(tx, || prepared.stream_query(tx, &[], sink))
        } else {
            let ro = engine.begin_read_only();
            statement.run(&ro, || prepared.stream_query(&ro, &[], sink))
        }
    };
    let row_count = run_res?;
    if !out_buf.is_empty() {
        write_copy_data(stream, out_buf.as_slice())
            .map_err(|e| crate::io_err("copy_out_data", e))?;
    }
    write_copy_done(stream).map_err(|e| crate::io_err("copy_out_done", e))?;
    write_command_complete(stream, &format!("COPY {row_count}"))
        .map_err(|e| crate::io_err("copy_out_complete", e))?;
    stream
        .flush()
        .map_err(|e| crate::io_err("copy_out_flush", e))?;
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::disallowed_methods)]
fn handle_copy_from_stdin_inner(
    stream: &mut ClientStream,
    engine: &Engine,
    session: &mut Session,
    txn: &mut Option<OwnedTxn>,
    spec: &CopySpec,
    shutdown: &AtomicBool,
    frame_timeout: Duration,
    query_pool: Option<&Arc<QueryMemoryPool>>,
    statement_timeout: Option<Duration>,
    cancel_flag: &AtomicBool,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<()> {
    let target = resolve_copy_target(engine, txn.as_ref(), spec, statement)?;
    let deadline = statement_timeout.map(|d| Instant::now() + d);

    write_copy_in_response(stream, target.target_slots.len())
        .map_err(|e| crate::io_err("pgwire_write", e))?;
    stream
        .flush()
        .map_err(|e| crate::io_err("pgwire_write", e))?;

    let mut wire_iter = CopyWireIter::new(
        stream,
        shutdown,
        frame_timeout,
        spec,
        &target,
        query_pool,
        deadline,
        cancel_flag,
    );

    let has_fks = !target.def.constraints.foreign_keys.is_empty();

    let insert_with_fks =
        |tx: &mut rizzdb_txn::Txn<'_>, iter: &mut CopyWireIter<'_>| -> Result<usize> {
            let mut count = 0usize;
            let mut fk_validator = rizzdb_query::InsertFkValidator::new(&target.def);
            for row_res in iter {
                let row = row_res?;
                fk_validator.insert_and_check(tx, target.table_id, &target.def, row, query_pool)?;
                count += 1;
            }
            fk_validator.finish(tx, target.table_id, &target.def, query_pool)?;
            Ok(count)
        };

    let result: Result<usize> = if let Some(tx) = txn.as_mut() {
        let sp = tx.savepoint();
        match insert_with_fks(tx, &mut wire_iter) {
            Ok(count) => {
                tx.release_savepoint(sp);
                Ok(count)
            }
            Err(err) => {
                tx.rollback_to(sp);
                Err(err)
            }
        }
    } else if !has_fks
        && target.volatile_default_cols.is_empty()
        && engine.can_direct_bulk_load(target.table_id)
    {
        // Buffer a small prefix first so empty or small unprivileged `COPY` streams commit
        // via a normal transaction without triggering a flushing checkpoint or manifest rewrite.
        // Only streams exceeding the threshold enter direct-run bulk load (whose staging now runs
        // without holding `checkpoint_run` across client TCP I/O).
        const DIRECT_BULK_MIN_ROWS: usize = 4_096;
        const DIRECT_BULK_MIN_BYTES: usize = 1024 * 1024;
        let mut prefix: Vec<Row> = Vec::new();
        let mut prefix_bytes = 0usize;
        let mut prefix_res: Option<MemoryReservation> = None;
        let mut hit_threshold = false;
        let mut prefix_err: Option<Error> = None;
        for row_res in &mut wire_iter {
            match row_res {
                Ok(row) => {
                    prefix_bytes = prefix_bytes.saturating_add(estimate_row_bytes(&row));
                    if let Some(pool) = query_pool {
                        let r = match prefix_res.as_mut() {
                            Some(res) => res.resize(prefix_bytes),
                            None => pool.reserve(prefix_bytes).map(|res| {
                                prefix_res = Some(res);
                            }),
                        };
                        if let Err(err) = r {
                            prefix_err = Some(err);
                            break;
                        }
                    }
                    prefix.push(row);
                    if prefix.len() >= DIRECT_BULK_MIN_ROWS || prefix_bytes >= DIRECT_BULK_MIN_BYTES
                    {
                        hit_threshold = true;
                        break;
                    }
                }
                Err(err) => {
                    prefix_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = prefix_err {
            Err(err)
        } else if !hit_threshold {
            if prefix.is_empty() {
                Ok(0)
            } else {
                let mut tx = session.begin()?;
                let stmt_res = {
                    let _stmt_guard = tx.enter_statement(statement.shared());
                    if !tx.table_schema_unchanged_since(target.table_id, target.catalog_version) {
                        Err(Error::SchemaChanged {
                            table: target.table_id,
                        })
                    } else {
                        let count = prefix.len();
                        let mut insert_err = None;
                        for row in prefix {
                            if let Err(err) = tx.insert(target.table_id, row) {
                                insert_err = Some(err);
                                break;
                            }
                        }
                        match insert_err {
                            Some(err) => Err(err),
                            None => Ok(count),
                        }
                    }
                };
                drop(prefix_res);
                match stmt_res {
                    Err(err) => {
                        drop(tx);
                        Err(err)
                    }
                    Ok(count) => {
                        tx.commit()?;
                        Ok(count)
                    }
                }
            }
        } else {
            // Meter the bounded primary-key sort buffer under QueryMemoryPool and pass a
            // cooperative cancel/timeout hook into external key sorting and merging.
            let (key_buf_cap, key_buf_res) = match query_pool {
                Some(pool) => {
                    let cap = (pool.limit() / 4).clamp(256 * 1024, 16 * 1024 * 1024);
                    match pool.reserve(cap) {
                        Ok(res) => (Some(cap), Ok(Some(res))),
                        Err(err) => (None, Err(err)),
                    }
                }
                None => (None, Ok(None)),
            };
            let res = match key_buf_res {
                Err(err) => Err(err),
                Ok(_key_buf_guard) => {
                    let check_cancel = || -> Result<()> {
                        if shutdown.load(Ordering::Acquire) {
                            return Err(Error::QueryCancelled {
                                reason: "server shutting down".to_owned(),
                            });
                        }
                        if cancel_flag.load(Ordering::Acquire) {
                            return Err(Error::QueryCancelled {
                                reason: "canceling statement due to user request".to_owned(),
                            });
                        }
                        if let Some(dl) = deadline
                            && Instant::now() >= dl
                        {
                            return Err(Error::QueryCancelled {
                                reason: "canceling statement due to statement timeout".to_owned(),
                            });
                        }
                        Ok(())
                    };
                    let chained = prefix.into_iter().map(Ok).chain(&mut wire_iter);
                    engine
                        .bulk_load_try_with_mode_bounded(
                            target.table_id,
                            Some(target.catalog_version),
                            key_buf_cap,
                            Some(&check_cancel),
                            chained,
                            BulkLoadMode::Atomic,
                        )
                        .map(|r| r.rows)
                }
            };
            drop(prefix_res);
            res
        }
    } else {
        match session.begin() {
            Err(err) => Err(err),
            Ok(mut tx) => {
                let stmt_res = {
                    let _stmt_guard = tx.enter_statement(statement.shared());
                    if !tx.table_schema_unchanged_since(target.table_id, target.catalog_version) {
                        Err(Error::SchemaChanged {
                            table: target.table_id,
                        })
                    } else {
                        insert_with_fks(&mut tx, &mut wire_iter)
                    }
                };
                match stmt_res {
                    Ok(count) => {
                        tx.commit()?;
                        Ok(count)
                    }
                    Err(err) => {
                        drop(tx);
                        Err(err)
                    }
                }
            }
        }
    };

    // Keep the PostgreSQL v3.0 connection synchronized by releasing parser buffers and draining
    // any remaining CopyData frames until CopyDone ('c') or CopyFail ('f') before ErrorResponse.
    // If the wire stream could not be cleanly synchronized (timeout, cancellation, framing error),
    // return a connection-fatal `copy_desync` I/O error so the caller closes the socket.
    if let Err(err) = result {
        if !wire_iter.drain_until_done() {
            return Err(crate::io_err(
                "copy_desync",
                std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()),
            ));
        }
        return Err(err);
    }

    let count = result?;
    write_command_complete(stream, &format!("COPY {count}"))
        .map_err(|e| crate::io_err("pgwire_write", e))
}

struct CopyWireIter<'a> {
    stream: &'a mut ClientStream,
    shutdown: &'a AtomicBool,
    frame_timeout: Duration,
    parser: CopyRecordParser,
    target: &'a ResolvedCopyTarget,
    query_pool: Option<&'a Arc<QueryMemoryPool>>,
    deadline: Option<Instant>,
    cancel_flag: &'a AtomicBool,
    done_on_wire: bool,
    emitted_error: bool,
}

impl<'a> CopyWireIter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        stream: &'a mut ClientStream,
        shutdown: &'a AtomicBool,
        frame_timeout: Duration,
        spec: &CopySpec,
        target: &'a ResolvedCopyTarget,
        query_pool: Option<&'a Arc<QueryMemoryPool>>,
        deadline: Option<Instant>,
        cancel_flag: &'a AtomicBool,
    ) -> Self {
        Self {
            stream,
            shutdown,
            frame_timeout,
            parser: CopyRecordParser::new(spec, query_pool),
            target,
            query_pool,
            deadline,
            cancel_flag,
            done_on_wire: false,
            emitted_error: false,
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn check_cancelled(&self) -> Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(Error::QueryCancelled {
                reason: "server shutting down during COPY".to_owned(),
            });
        }
        if self.cancel_flag.load(Ordering::Acquire) {
            return Err(Error::QueryCancelled {
                reason: "statement cancelled".to_owned(),
            });
        }
        if let Some(deadline) = self.deadline
            && Instant::now() >= deadline
        {
            return Err(Error::QueryCancelled {
                reason: "statement timeout exceeded".to_owned(),
            });
        }
        Ok(())
    }

    /// Releases parser buffers and drains remaining COPY frames until `CopyDone` (`'c'`) or
    /// `CopyFail` (`'f'`). Returns `true` only if the wire stream reached a clean COPY terminator.
    #[allow(clippy::disallowed_methods)]
    fn drain_until_done(&mut self) -> bool {
        self.parser.clear();
        if self.done_on_wire {
            return true;
        }
        // Do not block a cancelled or already timed-out session waiting for a peer that stopped
        // sending `CopyDone`; let the caller close the connection immediately.
        if self.shutdown.load(Ordering::Acquire)
            || self.cancel_flag.load(Ordering::Acquire)
            || self.deadline.is_some_and(|d| Instant::now() >= d)
        {
            return false;
        }
        let max_drain = self.frame_timeout.min(Duration::from_secs(5));
        let now = Instant::now();
        let drain_deadline = match self.deadline {
            Some(d) => d.min(now + max_drain),
            None => now + max_drain,
        };
        while !self.done_on_wire {
            if self.shutdown.load(Ordering::Acquire)
                || self.cancel_flag.load(Ordering::Acquire)
                || Instant::now() >= drain_deadline
            {
                return false;
            }
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            match try_drain_message_poll(
                self.stream,
                self.shutdown,
                None,
                Some(drain_deadline),
                MAX_MESSAGE_LEN,
                rem.max(Duration::from_millis(1)),
            ) {
                Ok(Some(b'd' | b'H' | b'S')) => continue,
                Ok(Some(b'c' | b'f')) => {
                    self.done_on_wire = true;
                    return true;
                }
                Ok(None) => continue,
                _ => return false,
            }
        }
        true
    }
}

impl Iterator for CopyWireIter<'_> {
    type Item = Result<Row>;

    #[allow(clippy::disallowed_methods)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.emitted_error {
            return None;
        }
        if let Err(e) = self.check_cancelled() {
            self.emitted_error = true;
            return Some(Err(e));
        }
        loop {
            match self.parser.next_row(self.target, self.done_on_wire) {
                Ok(Some(row)) => {
                    self.parser.reconcile_memory();
                    return Some(Ok(row));
                }
                Err(e) => {
                    self.emitted_error = true;
                    return Some(Err(e));
                }
                Ok(None) => {
                    self.parser.reconcile_memory();
                    if self.done_on_wire {
                        return None;
                    }
                }
            }
            let wait_start = Instant::now();
            loop {
                if let Err(e) = self.check_cancelled() {
                    self.emitted_error = true;
                    return Some(Err(e));
                }
                let read_timeout = match self.deadline {
                    Some(d) => self.frame_timeout.min(
                        d.saturating_duration_since(Instant::now())
                            .max(Duration::from_millis(1)),
                    ),
                    None => self.frame_timeout,
                };
                let poll_deadline = Some(
                    (wait_start + self.frame_timeout)
                        .min(Instant::now() + read_timeout.min(Duration::from_millis(250))),
                );
                match try_read_message_metered(
                    self.stream,
                    self.shutdown,
                    None,
                    poll_deadline,
                    MAX_MESSAGE_LEN,
                    read_timeout,
                    self.query_pool,
                ) {
                    Ok(Some(frame)) => {
                        if let Some(oom) = frame.oom {
                            self.emitted_error = true;
                            return Some(Err(oom));
                        }
                        match frame.tag {
                            b'd' => {
                                let res = self.parser.push_chunk(&frame.body);
                                drop(frame);
                                if let Err(e) = res {
                                    self.emitted_error = true;
                                    return Some(Err(e));
                                }
                                break;
                            }
                            b'c' => {
                                self.done_on_wire = true;
                                break;
                            }
                            b'f' => {
                                self.done_on_wire = true;
                                self.emitted_error = true;
                                let body = frame.body;
                                let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                                let reason = match std::str::from_utf8(&body[..end]) {
                                    Ok(s) => s.to_owned(),
                                    Err(_) => {
                                        return Some(Err(Error::InvalidEncoding {
                                            message:
                                                "invalid byte sequence for encoding \"UTF8\" in CopyFail"
                                                    .to_owned(),
                                        }));
                                    }
                                };
                                return Some(Err(Error::QueryCancelled {
                                    reason: if reason.is_empty() {
                                        "COPY from stdin failed".to_owned()
                                    } else {
                                        format!("COPY from stdin failed: {reason}")
                                    },
                                }));
                            }
                            b'H' | b'S' => continue,
                            tag => {
                                self.emitted_error = true;
                                return Some(Err(Error::InvalidQuery {
                                    message: format!(
                                        "unexpected wire message {} during COPY FROM STDIN",
                                        crate::wire::format_wire_tag(tag)
                                    ),
                                }));
                            }
                        }
                    }
                    Ok(None) => {
                        if let Err(e) = self.check_cancelled() {
                            self.emitted_error = true;
                            return Some(Err(e));
                        }
                        if wait_start.elapsed() >= self.frame_timeout {
                            self.emitted_error = true;
                            return Some(Err(Error::QueryCancelled {
                                reason: "COPY FROM STDIN read timeout".to_owned(),
                            }));
                        }
                        continue;
                    }
                    Err(e) => {
                        self.emitted_error = true;
                        return Some(Err(crate::io_err("copy_read", e)));
                    }
                }
            }
        }
    }
}

pub(crate) fn estimate_value_bytes(val: &Value) -> usize {
    std::mem::size_of::<Value>().saturating_add(val.heap_bytes())
}

fn estimate_row_bytes(row: &Row) -> usize {
    std::mem::size_of::<Row>() + row.values().iter().map(estimate_value_bytes).sum::<usize>()
}

// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct CopyRecordParser {
    format: CopyFormat,
    delimiter: u8,
    null_bytes: Vec<u8>,
    header_pending: bool,
    quote: u8,
    escape: u8,
    buf: rizzdb_core::TrackedBuf,
    pos: usize,
    /// Bytes past `pos` already scanned without finding a complete record terminator.
    scan_offset: usize,
    /// Persisted CSV quote state at `pos + scan_offset` so multi-chunk records parse in O(N).
    csv_in_quotes: bool,
    /// Whether `pos + scan_offset` is at the start of a CSV field (only field-start quotes open
    /// a quoted field; embedded unquoted quotes are rejected).
    csv_at_field_start: bool,
    saw_eof_marker: bool,
    scratch: rizzdb_core::TrackedBuf,
    line_num: usize,
}

impl CopyRecordParser {
    fn new(spec: &CopySpec, pool: Option<&Arc<QueryMemoryPool>>) -> Self {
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

    fn clear(&mut self) {
        self.buf.clear();
        self.buf.shrink_to(0);
        self.scratch.clear();
        self.scratch.shrink_to(0);
        self.pos = 0;
        self.scan_offset = 0;
        self.csv_in_quotes = false;
        self.csv_at_field_start = true;
    }

    fn reconcile_memory(&mut self) {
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

    fn push_chunk(&mut self, chunk: &[u8]) -> Result<()> {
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

    fn next_row(&mut self, target: &ResolvedCopyTarget, eof: bool) -> Result<Option<Row>> {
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
                    parse_copy_value(dt, s, self.line_num)?
                } else {
                    let s = decode_copy_utf8(raw_field, self.line_num, "COPY")?;
                    parse_copy_value(dt, s, self.line_num)?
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
                    &*target.statement,
                    target.default_ctx.as_ref(),
                )?;
            }
            return Ok(Some(target.compiled.finalize_insert_row(
                &target.def,
                full,
                &*target.statement,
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
            // Locate complete CSV record respecting quotes and escapes, resuming from
            // `scan_offset` / `csv_in_quotes` / `csv_at_field_start` across chunks for strictly
            // O(N) scanning while rejecting unquoted embedded quotes.
            let rec_start = self.pos;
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
                                    continue;
                                }
                                in_quotes = false;
                                at_field_start = false;
                                i += 1;
                                continue;
                            } else {
                                i += 2;
                                continue;
                            }
                        } else if !eof {
                            // Need next chunk to see whether escape/quote continues.
                            break;
                        } else if self.escape == self.quote {
                            in_quotes = false;
                            at_field_start = false;
                            i += 1;
                            continue;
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

            let (end, next_pos) = match rec_end {
                Some(pair) => {
                    self.scan_offset = 0;
                    self.csv_in_quotes = false;
                    self.csv_at_field_start = true;
                    pair
                }
                None => {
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
                    (end, self.buf.len())
                }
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
                    cur += 1;
                    self.scratch.clear();
                    self.scratch.try_reserve_exact(end - cur)?;
                    let mut closed = false;
                    while cur < end {
                        let b = self.buf[cur];
                        if b == self.escape {
                            if self.escape == self.quote {
                                if cur + 1 < end && self.buf[cur + 1] == self.quote {
                                    self.scratch.try_push(self.quote)?;
                                    cur += 2;
                                } else {
                                    cur += 1;
                                    closed = true;
                                    break;
                                }
                            } else if cur + 1 < end {
                                self.scratch.try_push(self.buf[cur + 1])?;
                                cur += 2;
                            } else {
                                return Err(Error::InvalidValue {
                                    message: format!(
                                        "COPY CSV line {}: trailing escape in quoted field",
                                        self.line_num
                                    ),
                                });
                            }
                        } else if b == self.quote {
                            cur += 1;
                            closed = true;
                            break;
                        } else {
                            self.scratch.try_push(b)?;
                            cur += 1;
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
                    if cur < end && self.buf[cur] != self.delimiter {
                        return Err(Error::InvalidValue {
                            message: format!(
                                "COPY CSV line {}: unexpected character after closing quote",
                                self.line_num
                            ),
                        });
                    }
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
                    parse_copy_value(dt, s, self.line_num)?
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
                    &*target.statement,
                    target.default_ctx.as_ref(),
                )?;
            }
            return Ok(Some(target.compiled.finalize_insert_row(
                &target.def,
                full,
                &*target.statement,
            )?));
        }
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

fn unescape_pg_text(raw: &[u8], out: &mut rizzdb_core::TrackedBuf) -> Result<()> {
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

fn parse_copy_value(dt: DataType, text: &str, line_num: usize) -> Result<Value> {
    match dt {
        DataType::Bool => {
            DataType::parse_pg_bool(text)
                .map(Value::Bool)
                .map_err(|_| Error::InvalidValue {
                    message: format!("COPY line {line_num}: {text:?} is not a valid Bool"),
                })
        }
        other => other.parse_assignment_value(text).map_err(|e| match e {
            Error::InvalidValue { message } => Error::InvalidValue {
                message: format!("COPY line {line_num}: {message}"),
            },
            Error::InvalidJson { message } => Error::InvalidJson {
                message: format!("COPY line {line_num}: {message}"),
            },
            other_err => other_err,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_copy_spec() -> CopySpec {
        parse_copy_command("COPY t FROM STDIN").unwrap()
    }

    #[test]
    fn copy_record_parser_tracks_live_capacity_and_releases_on_shrink_and_drop() {
        let mgr = rizzdb_core::MemoryManager::new(16 << 20);
        let pool = QueryMemoryPool::with_manager(2 << 20, Arc::clone(&mgr));
        {
            let mut parser = CopyRecordParser::new(&test_copy_spec(), Some(&pool));
            assert_eq!(pool.used(), 0);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);

            // Push a >1 MiB chunk so `buf` exceeds the 1 MiB shrink threshold.
            let big = vec![b'a'; 1_200_000];
            parser.push_chunk(&big).unwrap();
            let cap = parser.buf.capacity();
            assert!(cap >= 1_200_000);
            assert_eq!(pool.used(), cap);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), cap as u64);

            // Reject a chunk that exceeds the remaining 2 MiB query pool cleanly without aborting.
            let huge = vec![b'b'; 1_500_000];
            let err = parser.push_chunk(&huge).unwrap_err();
            assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");

            // Simulate consuming all bytes and reconciling: capacity shrinks to <= 64 KiB and
            // pool/manager usage tracks exact retained capacity (no untracked slack).
            parser.pos = parser.buf.len();
            parser.reconcile_memory();
            assert!(parser.buf.capacity() <= 64 * 1024);
            assert_eq!(
                pool.used(),
                parser.buf.capacity() + parser.scratch.capacity()
            );

            // Explicit `clear()` shrinks both `buf` and `scratch` to 0 bytes.
            parser.clear();
            assert_eq!(pool.used(), 0);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);

            // Also verify `unescape_pg_text` charges `scratch` against the pool and rejects OOM.
            let escaped = vec![b'x'; 2_200_000];
            let err = unescape_pg_text(&escaped, &mut parser.scratch).unwrap_err();
            assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
        }
        assert_eq!(pool.used(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);
    }

    #[test]
    fn copy_csv_quotes_backslash_dot_for_lossless_round_trip() {
        let mgr = rizzdb_core::MemoryManager::new(4 << 20);
        let pool = QueryMemoryPool::with_manager(1 << 20, Arc::clone(&mgr));
        let mut exported =
            rizzdb_core::TrackedBuf::new(Arc::clone(&mgr), rizzdb_core::MemoryClass::Query);
        write_copy_csv_field(b"\\.", b',', b'"', b'"', "", false, &mut exported).unwrap();
        exported.try_push(b'\n').unwrap();
        write_copy_csv_field(b"after", b',', b'"', b'"', "", false, &mut exported).unwrap();
        exported.try_push(b'\n').unwrap();
        assert_eq!(exported.as_slice(), b"\"\\.\"\nafter\n");

        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
        let engine = rizzdb_txn::Engine::create(vfs, rizzdb_txn::EngineConfig::default()).unwrap();
        rizzdb_query::execute_sql(&engine, "CREATE TABLE t (s TEXT)").unwrap();
        let spec = parse_copy_command("COPY t FROM STDIN (FORMAT csv)").unwrap();
        let stmt = Arc::new(rizzdb_query::Statement::new());
        let target = resolve_copy_target(&engine, None, &spec, &stmt).unwrap();
        let mut parser = CopyRecordParser::new(&spec, Some(&pool));
        parser.push_chunk(exported.as_slice()).unwrap();
        let r1 = parser.next_row(&target, false).unwrap().expect("row 1");
        assert_eq!(r1.values(), &[Value::text("\\.")]);
        let r2 = parser.next_row(&target, false).unwrap().expect("row 2");
        assert_eq!(r2.values(), &[Value::text("after")]);
        assert!(parser.next_row(&target, true).unwrap().is_none());
    }
}
