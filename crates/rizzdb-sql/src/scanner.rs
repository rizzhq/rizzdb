//! Shared lightweight SQL scanner for statement splitting, comment stripping, leading-keyword
//! inspection, and parenthesized query extraction (`docs/internals/server-and-security.md`).
//!
//! Single source of truth used by `rizzdb-sql`, `rizzdb`, and `rizzdb-server` so `'...'`,
//! `E'...'`/`e'...'` backslash escapes, `"..."` quoted identifiers, `$tag$...$tag$` dollar-quoted
//! strings, `--` line comments, and nested `/* ... */` block comments are handled identically
//! everywhere.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{Error, Result};

fn scan_err(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

/// If `bytes[pos..]` starts with a valid PostgreSQL dollar-quote delimiter (`$$` or
/// `$[A-Za-z_][A-Za-z0-9_]*$`), returns the byte index immediately after the closing `$`.
#[must_use]
pub(crate) fn match_dollar_tag(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'$') {
        return None;
    }
    let mut i = pos + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' {
            return Some(i + 1);
        }
        if i == pos + 1 {
            if !(b.is_ascii_alphabetic() || b == b'_') {
                return None;
            }
        } else if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

/// Returns `true` when `bytes[pos]` is `E`/`e` starting a PostgreSQL `E'...'` escape string
/// (immediately followed by `'` and not preceded by an identifier character).
#[inline]
fn is_escape_string_start(bytes: &[u8], pos: usize) -> bool {
    matches!(bytes.get(pos), Some(b'e' | b'E'))
        && bytes.get(pos + 1) == Some(&b'\'')
        && (pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_'))
}

/// Scans a nested `/* ... */` block comment starting at `pos` (pointing at `'/'`). Returns the
/// index immediately after the matching `*/`, or `Err` if unterminated.
fn skip_block_comment(bytes: &[u8], pos: usize) -> Result<usize> {
    let mut i = pos + 2;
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
    if depth > 0 {
        return Err(scan_err("unterminated block comment"));
    }
    Ok(i)
}

/// Scans a standard `'...'` single-quoted string starting at `pos` (pointing at `'`). Returns the
/// index immediately after the closing `'`, or `Err` if unterminated.
fn skip_single_quoted(bytes: &[u8], pos: usize) -> Result<usize> {
    let mut i = pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
            } else {
                return Ok(i + 1);
            }
        } else {
            i += 1;
        }
    }
    Err(scan_err("unterminated string literal"))
}

/// Scans a PostgreSQL `E'...'` escape string starting at `pos` (pointing at `'e'`/`'E'`).
/// Handles both backslash escapes (`\'`, `\\`, etc.) and doubled single quotes (`''`).
fn skip_escape_string(bytes: &[u8], pos: usize) -> Result<usize> {
    let mut i = pos + 2; // past E'
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 >= bytes.len() {
                return Err(scan_err("unterminated escape string literal"));
            }
            i += 2;
        } else if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
            } else {
                return Ok(i + 1);
            }
        } else {
            i += 1;
        }
    }
    Err(scan_err("unterminated escape string literal"))
}

/// Scans a `"..."` double-quoted identifier starting at `pos` (pointing at `"`).
fn skip_double_quoted(bytes: &[u8], pos: usize) -> Result<usize> {
    let mut i = pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                i += 2;
            } else {
                return Ok(i + 1);
            }
        } else {
            i += 1;
        }
    }
    Err(scan_err("unterminated quoted identifier"))
}

/// Scans a `$tag$...$tag$` dollar-quoted string starting at `pos` (`tag_end` is the end of the
/// opening delimiter). Returns the index immediately after the closing delimiter.
fn skip_dollar_quoted(bytes: &[u8], pos: usize, tag_end: usize) -> Result<usize> {
    let tag_name_len = tag_end - pos - 2;
    crate::Limit::IdentBytes.check(tag_name_len, || "dollar-quote tag".into())?;
    let tag = &bytes[pos..tag_end];
    let mut i = tag_end;
    while i + tag.len() <= bytes.len() {
        if &bytes[i..i + tag.len()] == tag {
            return Ok(i + tag.len());
        }
        i += 1;
    }
    Err(scan_err("unterminated dollar-quoted string"))
}

/// Strips leading ASCII whitespace, `-- ...` line comments, and nested `/* ... */` block comments
/// from `sql`. If an unterminated block comment is encountered at the start, returns the slice
/// starting at that comment so downstream parsing/splitting reports the syntax error.
#[must_use]
pub fn strip_leading_sql_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            match rest.find('\n') {
                Some(idx) => sql = &rest[idx + 1..],
                None => return "",
            }
        } else if sql.starts_with("/*") {
            match skip_block_comment(sql.as_bytes(), 0) {
                Ok(end) => sql = &sql[end..],
                Err(_) => return sql,
            }
        } else {
            return sql;
        }
    }
}

/// Returns the first ASCII keyword/identifier token of `sql` after skipping leading whitespace and
/// comments. Unlike whitespace splitting, handles comments or punctuation immediately glued to
/// the keyword (e.g. `BEGIN/*c*/`, `COMMIT;`, `COPY(SELECT 1)`).
#[must_use]
pub fn peek_leading_sql_keyword(sql: &str) -> &str {
    let rest = strip_leading_sql_comments(sql);
    let bytes = rest.as_bytes();
    if bytes
        .first()
        .is_none_or(|b| !(b.is_ascii_alphabetic() || *b == b'_'))
    {
        return "";
    }
    let mut end = 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    &rest[..end]
}

/// Strips `--` line comments and nested `/* ... */` block comments outside `'...'`, `E'...'`,
/// `"..."`, and `$tag$...$tag$` literals, replacing each comment with a single space so adjacent
/// tokens stay separated (e.g. `BEGIN/*c*/TRANSACTION` -> `BEGIN TRANSACTION`).
pub fn strip_sql_comments(sql: &str) -> Result<String> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i)?;
            out.push(' ');
        } else if is_escape_string_start(bytes, i) {
            let end = skip_escape_string(bytes, i)?;
            out.push_str(&sql[i..end]);
            i = end;
        } else if b == b'\'' {
            let end = skip_single_quoted(bytes, i)?;
            out.push_str(&sql[i..end]);
            i = end;
        } else if b == b'"' {
            let end = skip_double_quoted(bytes, i)?;
            out.push_str(&sql[i..end]);
            i = end;
        } else if b == b'$'
            && let Some(tag_end) = match_dollar_tag(bytes, i)
        {
            let end = skip_dollar_quoted(bytes, i, tag_end)?;
            out.push_str(&sql[i..end]);
            i = end;
        } else {
            let ch = sql[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn scan_sql_statements<'a>(
    sql: &'a str,
    mut on_stmt: impl FnMut(&'a str) -> Result<()>,
) -> Result<()> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut stmt_start = 0;
    let mut has_code = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i)?;
        } else if is_escape_string_start(bytes, i) {
            has_code = true;
            i = skip_escape_string(bytes, i)?;
        } else if b == b'\'' {
            has_code = true;
            i = skip_single_quoted(bytes, i)?;
        } else if b == b'"' {
            has_code = true;
            i = skip_double_quoted(bytes, i)?;
        } else if b == b'$'
            && let Some(tag_end) = match_dollar_tag(bytes, i)
        {
            has_code = true;
            i = skip_dollar_quoted(bytes, i, tag_end)?;
        } else if b == b';' {
            if has_code {
                let trimmed = sql[stmt_start..i].trim();
                if !trimmed.is_empty() {
                    on_stmt(trimmed)?;
                }
            }
            stmt_start = i + 1;
            has_code = false;
            i += 1;
        } else {
            if !b.is_ascii_whitespace() {
                has_code = true;
            }
            let ch = sql[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
        }
    }

    if has_code {
        let trimmed = sql[stmt_start..].trim();
        if !trimmed.is_empty() {
            on_stmt(trimmed)?;
        }
    }
    Ok(())
}

/// Splits `sql` on top-level `;` terminators into borrowed non-empty statement slices, respecting
/// `'...'`, `E'...'`, `"..."`, `$tag$...$tag$`, `--`, and nested `/* ... */` comments. Rejects
/// unterminated comments/dollar-quotes and inputs exceeding `max_statements`.
pub fn split_sql_statements(sql: &str, max_statements: usize) -> Result<Vec<&str>> {
    let mut out = Vec::new();
    scan_sql_statements(sql, |trimmed| {
        if out.len() >= max_statements {
            return Err(scan_err(format!(
                "simple query exceeds maximum statement count ({max_statements})"
            )));
        }
        out.push(trimmed);
        Ok(())
    })?;
    Ok(out)
}

/// Validates without heap allocation that `sql` contains at most one top-level SQL command
/// (PostgreSQL Extended Query `exec_parse_message`: SQLSTATE `42601`), returning `Ok(Some(stmt))`
/// for a single command or `Ok(None)` for empty / comment-only inputs.
pub fn split_single_sql_statement(sql: &str) -> Result<Option<&str>> {
    let mut single = None;
    scan_sql_statements(sql, |trimmed| {
        if single.is_some() {
            return Err(scan_err(
                "cannot insert multiple commands into a prepared statement",
            ));
        }
        single = Some(trimmed);
        Ok(())
    })?;
    Ok(single)
}

/// Extracts the inner SQL from a balanced `(...)` span starting at `open_paren_pos` (which must
/// point to `'('`), respecting `'...'`, `E'...'`, `"..."`, `$tag$...$tag$`, `--`, and nested
/// `/* ... */` comments. Returns `(trimmed_inner_sql, next_pos_after_closing_paren)`.
pub fn scan_parenthesized_sql(src: &str, open_paren_pos: usize) -> Result<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(open_paren_pos) != Some(&b'(') {
        return Err(scan_err("expected '(' starting parenthesized SQL query"));
    }
    let inner_start = open_paren_pos + 1;
    let mut i = inner_start;
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i)?;
        } else if is_escape_string_start(bytes, i) {
            i = skip_escape_string(bytes, i)?;
        } else if b == b'\'' {
            i = skip_single_quoted(bytes, i)?;
        } else if b == b'"' {
            i = skip_double_quoted(bytes, i)?;
        } else if b == b'$'
            && let Some(tag_end) = match_dollar_tag(bytes, i)
        {
            i = skip_dollar_quoted(bytes, i, tag_end)?;
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                let inner = src[inner_start..i].trim().to_owned();
                if inner.is_empty() {
                    return Err(scan_err("parenthesized SQL query cannot be empty"));
                }
                return Ok((inner, i + 1));
            }
            i += 1;
        } else {
            let ch = src[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
        }
    }
    Err(scan_err("unterminated '(' in SQL query"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_handles_escape_strings_dollar_quotes_and_nested_comments() {
        let stmts = split_sql_statements(
            r"INSERT INTO t VALUES (1, E'it\'s; ok'); SELECT $$a;b$$, $tag$c;d$tag$; /* outer /* ; */ still comment */ SELECT 1",
            64,
        )
        .expect("valid split");
        assert_eq!(stmts.len(), 3);
        assert_eq!(stmts[0], r"INSERT INTO t VALUES (1, E'it\'s; ok')");
        assert_eq!(stmts[1], "SELECT $$a;b$$, $tag$c;d$tag$");
        assert_eq!(stmts[2], "/* outer /* ; */ still comment */ SELECT 1");
    }

    #[test]
    fn split_rejects_unterminated_comments_and_dollar_quotes() {
        assert!(split_sql_statements("SELECT 1 /* outer /* inner */", 16).is_err());
        assert!(split_sql_statements("SELECT $$unterminated", 16).is_err());
        assert!(split_sql_statements(r"SELECT E'unterminated\'", 16).is_err());
    }

    #[test]
    fn peek_keyword_and_strip_comments_handle_glued_comments() {
        assert_eq!(peek_leading_sql_keyword("BEGIN/*c*/"), "BEGIN");
        assert_eq!(
            peek_leading_sql_keyword("/* a /* b */ */ COMMIT;"),
            "COMMIT"
        );
        assert_eq!(
            strip_sql_comments("BEGIN/*c*/TRANSACTION").expect("strip"),
            "BEGIN TRANSACTION"
        );
        assert_eq!(
            strip_sql_comments(r"SET x = E'a /* not comment */ \' b'").expect("strip"),
            r"SET x = E'a /* not comment */ \' b'"
        );
    }

    #[test]
    fn scan_parenthesized_sql_handles_escape_quotes_and_dollar_parens() {
        let src = r"(SELECT E'a)b\'c', $$d)e$$, (1 + 2)) TO STDOUT";
        let (inner, next) = scan_parenthesized_sql(src, 0).expect("paren");
        assert_eq!(inner, r"SELECT E'a)b\'c', $$d)e$$, (1 + 2)");
        assert_eq!(&src[next..], " TO STDOUT");
        assert!(scan_parenthesized_sql("(SELECT /* open)", 0).is_err());
    }
}
