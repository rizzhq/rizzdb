//! `CHECK` expression token scanning, column-reference analysis, renaming, and payload size caps.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::types::DataType;
use crate::value::Value;

use super::{MAX_CONSTRAINT_EXPR_BYTES, MAX_TABLE_CONSTRAINT_EXPR_BYTES, TableDef};

#[derive(Debug, PartialEq, Eq)]
enum CheckTokKind {
    Ident(String),
    QuotedIdent(String),
    StringLit,
    LParen,
    Dot,
    DoubleColon,
    Other,
}

struct CheckTok {
    kind: CheckTokKind,
    start: usize,
    end: usize,
}

fn scan_check_tokens(sql: &str) -> Vec<CheckTok> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // `--` line comment
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // `/* ... */` nested block comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        let kind = match b {
            b'(' => {
                i += 1;
                CheckTokKind::LParen
            }
            b'.' => {
                i += 1;
                CheckTokKind::Dot
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                i += 2;
                CheckTokKind::DoubleColon
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += sql[i..].chars().next().map_or(1, char::len_utf8);
                    }
                }
                CheckTokKind::StringLit
            }
            b'"' => {
                i += 1;
                let mut name = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            name.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().expect("valid utf8");
                        name.push(ch);
                        i += ch.len_utf8();
                    }
                }
                CheckTokKind::QuotedIdent(name)
            }
            b'0'..=b'9' => {
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    i += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                CheckTokKind::Other
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                CheckTokKind::Ident(sql[start..i].to_owned())
            }
            _ => {
                i += sql[i..].chars().next().map_or(1, char::len_utf8);
                CheckTokKind::Other
            }
        };
        out.push(CheckTok {
            kind,
            start,
            end: i,
        });
    }
    out
}

fn is_check_sql_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "ALTER"
            | "ANALYZE"
            | "AND"
            | "ANTI"
            | "ANY"
            | "ARRAY"
            | "AS"
            | "ASC"
            | "ASYMMETRIC"
            | "BEGIN"
            | "BETWEEN"
            | "BIGINT"
            | "BOOL"
            | "BOOLEAN"
            | "BOTH"
            | "BY"
            | "BYTEA"
            | "CASE"
            | "CAST"
            | "CHAR"
            | "CHECK"
            | "COALESCE"
            | "COLLATE"
            | "COMMIT"
            | "CONFLICT"
            | "CONSTRAINT"
            | "COPY"
            | "CREATE"
            | "CROSS"
            | "CURRENT_DATE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DATE"
            | "DECIMAL"
            | "DEFAULT"
            | "DELETE"
            | "DESC"
            | "DISTINCT"
            | "DO"
            | "DOUBLE"
            | "DROP"
            | "ELSE"
            | "END"
            | "ESCAPE"
            | "EXCEPT"
            | "EXCLUDED"
            | "EXISTS"
            | "EXPLAIN"
            | "EXTRACT"
            | "FALSE"
            | "FETCH"
            | "FILTER"
            | "FIRST"
            | "FLOAT"
            | "FOR"
            | "FOREIGN"
            | "FROM"
            | "FULL"
            | "GRANT"
            | "GREATEST"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INDEX"
            | "INNER"
            | "INSERT"
            | "INT"
            | "INTEGER"
            | "INTERSECT"
            | "INTERVAL"
            | "INTO"
            | "IS"
            | "JOIN"
            | "JSON"
            | "JSONB"
            | "KEY"
            | "LAST"
            | "LATERAL"
            | "LEADING"
            | "LEAST"
            | "LEFT"
            | "LIKE"
            | "LIMIT"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "NATURAL"
            | "NEXT"
            | "NOT"
            | "NOTHING"
            | "NULL"
            | "NULLIF"
            | "NULLS"
            | "NUMERIC"
            | "OF"
            | "OFFSET"
            | "ON"
            | "ONLY"
            | "OPERATOR"
            | "OR"
            | "ORDER"
            | "OUTER"
            | "OVER"
            | "OVERLAY"
            | "PARTITION"
            | "POSITION"
            | "PRIMARY"
            | "REAL"
            | "REFERENCES"
            | "RELEASE"
            | "RETURNING"
            | "REVOKE"
            | "RIGHT"
            | "ROLLBACK"
            | "ROW"
            | "ROWS"
            | "SAVEPOINT"
            | "SELECT"
            | "SEMI"
            | "SESSION_USER"
            | "SET"
            | "SIMILAR"
            | "SMALLINT"
            | "SOME"
            | "SUBSTRING"
            | "SYMMETRIC"
            | "TABLE"
            | "TEXT"
            | "THEN"
            | "TIME"
            | "TIMESTAMP"
            | "TO"
            | "TRAILING"
            | "TRIM"
            | "TRUE"
            | "TRUNCATE"
            | "UNION"
            | "UNIQUE"
            | "UNKNOWN"
            | "UPDATE"
            | "USER"
            | "USING"
            | "UUID"
            | "VALUES"
            | "VARCHAR"
            | "VARIADIC"
            | "WHEN"
            | "WHERE"
            | "WINDOW"
            | "WITH"
    )
}

fn format_check_ident(name: &str) -> String {
    let simple = !name.is_empty()
        && matches!(name.as_bytes()[0], b'a'..=b'z' | b'_')
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
        && !is_check_sql_keyword(name);
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Keywords that `rizzdb-sql` cannot parse as a bare (unqualified, unquoted) column identifier
/// inside a `CHECK` expression. Non-reserved SQL keywords like `key`, `date`, `time`, `text`,
/// `json`, `position`, `user`, `row`, `filter`, `first`, `last`, etc. ARE valid bare column names
/// and must be rewritten/detected when they match a live column of the table.
fn is_reserved_non_column_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "AND"
            | "ANY"
            | "AS"
            | "ASC"
            | "BETWEEN"
            | "BOTH"
            | "BY"
            | "CASE"
            | "CAST"
            | "COLLATE"
            | "CURRENT_DATE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DESC"
            | "DISTINCT"
            | "ELSE"
            | "END"
            | "ESCAPE"
            | "EXCEPT"
            | "EXISTS"
            | "FALSE"
            | "FOR"
            | "FROM"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INTERSECT"
            | "IS"
            | "LEADING"
            | "LIKE"
            | "LIMIT"
            | "NOT"
            | "NULL"
            | "NULLS"
            | "OFFSET"
            | "OR"
            | "ORDER"
            | "SELECT"
            | "SESSION_USER"
            | "SIMILAR"
            | "SOME"
            | "THEN"
            | "TO"
            | "TRAILING"
            | "TRUE"
            | "UNION"
            | "UNKNOWN"
            | "WHEN"
            | "WHERE"
    )
}

fn check_tok_ident(tok: &CheckTok) -> Option<(&str, bool)> {
    match &tok.kind {
        CheckTokKind::Ident(s) => Some((s.as_str(), false)),
        CheckTokKind::QuotedIdent(s) => Some((s.as_str(), true)),
        _ => None,
    }
}

fn check_tok_matches_name(tok: &CheckTok, name: &str) -> bool {
    match check_tok_ident(tok) {
        Some((s, true)) => s == name,
        Some((s, false)) => s.to_ascii_lowercase() == name,
        None => false,
    }
}

fn check_column_token_spans(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    target_col: &str,
) -> Vec<(usize, usize)> {
    let toks = scan_check_tokens(expr);
    let mut spans = Vec::new();
    let mut in_type_spec = false;
    let mut idx = 0usize;

    while idx < toks.len() {
        let tok = &toks[idx];
        let prev = idx.checked_sub(1).map(|p| &toks[p].kind);
        let prev2 = idx.checked_sub(2).map(|p| &toks[p].kind);

        // Track type names immediately following `::` or `CAST(... AS <type>)` (including
        // multi-word SQL types such as `DOUBLE PRECISION`, `CHARACTER VARYING`,
        // `TIMESTAMP WITHOUT TIME ZONE`, and schema-qualified `pg_catalog.<type>`).
        if matches!(prev, Some(CheckTokKind::DoubleColon))
            || matches!(prev, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("AS"))
        {
            in_type_spec = true;
        } else if in_type_spec {
            let is_type_cont = matches!(tok.kind, CheckTokKind::Dot)
                || matches!(prev, Some(CheckTokKind::Dot))
                || matches!(
                    &tok.kind,
                    CheckTokKind::Ident(w)
                        if matches!(
                            w.to_ascii_uppercase().as_str(),
                            "PRECISION" | "VARYING" | "WITH" | "WITHOUT" | "TIME" | "ZONE"
                        )
                );
            if !is_type_cont {
                in_type_spec = false;
            }
        }
        if in_type_spec {
            idx += 1;
            continue;
        }

        if check_tok_ident(tok).is_none() {
            idx += 1;
            continue;
        }

        // Consume a full dot-separated identifier chain: `seg[0] . seg[1] . ... . seg[k-1]`.
        let mut chain_indices = vec![idx];
        let mut cur = idx;
        while matches!(toks.get(cur + 1).map(|t| &t.kind), Some(CheckTokKind::Dot))
            && toks.get(cur + 2).and_then(check_tok_ident).is_some()
        {
            cur += 2;
            chain_indices.push(cur);
        }
        let next_after_chain = toks.get(cur + 1).map(|n| &n.kind);

        match chain_indices.as_slice() {
            &[t0_idx] => {
                let t0 = &toks[t0_idx];
                let (ident, quoted) = check_tok_ident(t0).expect("ident");
                let is_call = matches!(next_after_chain, Some(CheckTokKind::LParen));
                let is_typed_lit =
                    !quoted && matches!(next_after_chain, Some(CheckTokKind::StringLit));
                let is_extract_field = matches!(prev2, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("EXTRACT"))
                    && matches!(prev, Some(CheckTokKind::LParen))
                    && matches!(next_after_chain, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("FROM"));
                let is_reserved = !quoted && is_reserved_non_column_keyword(ident);
                if !is_call
                    && !is_typed_lit
                    && !is_extract_field
                    && !is_reserved
                    && check_tok_matches_name(t0, target_col)
                {
                    spans.push((t0.start, t0.end));
                }
            }
            &[t0_idx, t1_idx] => {
                // Skip schema-qualified function calls (`pg_catalog.foo(...)`).
                if !matches!(next_after_chain, Some(CheckTokKind::LParen)) {
                    let t0 = &toks[t0_idx];
                    let t1 = &toks[t1_idx];
                    let t0_is_table = check_tok_matches_name(t0, table_name);
                    let t1_is_live_col = live_cols
                        .iter()
                        .any(|(name, _)| check_tok_matches_name(t1, name));
                    let t0_is_json_col = live_cols.iter().any(|(name, dt)| {
                        *dt == DataType::Json && check_tok_matches_name(t0, name)
                    });
                    // Table-qualified `t.col` takes precedence when `t == table_name` and `col`
                    // is a live column; otherwise a JSON column `doc.field` resolves `doc` as the
                    // column and `field` as the JSON key.
                    let col_tok = if t0_is_table && t1_is_live_col {
                        Some(t1)
                    } else if t0_is_json_col {
                        Some(t0)
                    } else if t0_is_table {
                        Some(t1)
                    } else {
                        None
                    };
                    if let Some(ct) = col_tok
                        && check_tok_matches_name(ct, target_col)
                    {
                        spans.push((ct.start, ct.end));
                    }
                }
            }
            chain
                if chain.len() >= 3 && !matches!(next_after_chain, Some(CheckTokKind::LParen)) =>
            {
                // 3+-part dot-path matching `rizzdb-sql`:
                // - `schema.table.col[.json_key...]` (t0 in public/pg_catalog/information_schema
                //   and t1 == table_name -> t2 is column)
                // - `table.json_col.field...` (t0 == table_name -> t1 is column)
                // - `json_col.a.b...` (t0 is JSON column -> t0 is column)
                // Trailing segments are JSON field keys and never table column references.
                let t0 = &toks[chain[0]];
                let t1 = &toks[chain[1]];
                let t2 = &toks[chain[2]];
                let t0_is_schema = check_tok_ident(t0).is_some_and(|(s, _)| {
                    s.eq_ignore_ascii_case("public")
                        || s.eq_ignore_ascii_case("pg_catalog")
                        || s.eq_ignore_ascii_case("information_schema")
                });
                let col_tok = if t0_is_schema && check_tok_matches_name(t1, table_name) {
                    Some(t2)
                } else if check_tok_matches_name(t0, table_name) {
                    Some(t1)
                } else if live_cols
                    .iter()
                    .any(|(name, dt)| *dt == DataType::Json && check_tok_matches_name(t0, name))
                {
                    Some(t0)
                } else {
                    None
                };
                if let Some(ct) = col_tok
                    && check_tok_matches_name(ct, target_col)
                {
                    spans.push((ct.start, ct.end));
                }
            }
            _ => {}
        }

        idx = cur + 1;
    }
    spans
}

pub(super) fn check_expr_references_column(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    col_name: &str,
) -> bool {
    !check_column_token_spans(expr, table_name, live_cols, col_name).is_empty()
}

pub(super) fn evolved_default_bytes(value: &Value) -> usize {
    value.evolved_default_bytes()
}

fn total_constraint_expr_bytes(def: &TableDef) -> usize {
    let mut total = 0usize;
    for expr in def.constraints.default_exprs.values() {
        total = total.saturating_add(expr.len());
    }
    for default in def.evolution.defaults.values() {
        total = total.saturating_add(evolved_default_bytes(default));
    }
    for ck in &def.constraints.checks {
        total = total.saturating_add(ck.expr.len());
    }
    total
}

pub(super) fn check_total_constraint_expr_bytes(def: &TableDef) -> Result<()> {
    if total_constraint_expr_bytes(def) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn check_evolved_default_len(def: &TableDef, default: &Value) -> Result<()> {
    let len = evolved_default_bytes(default);
    if len > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "column default value exceeds maximum length (16 KiB)".to_owned(),
        });
    }
    if total_constraint_expr_bytes(def).saturating_add(len) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn rewrite_check_column_ident(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    old_name: &str,
    new_name: &str,
) -> Result<String> {
    let spans = check_column_token_spans(expr, table_name, live_cols, old_name);
    if spans.is_empty() {
        if expr.len() > MAX_CONSTRAINT_EXPR_BYTES {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
            });
        }
        return Ok(expr.to_owned());
    }
    let replacement = format_check_ident(new_name);
    let removed: usize = spans.iter().map(|&(start, end)| end - start).sum();
    let Some(new_len) = spans
        .len()
        .checked_mul(replacement.len())
        .and_then(|added| (expr.len() - removed).checked_add(added))
    else {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
        });
    };
    if new_len > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
        });
    }
    let mut out = String::with_capacity(new_len);
    let mut cursor = 0usize;
    for (start, end) in spans {
        out.push_str(&expr[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&expr[cursor..]);
    Ok(out)
}
