//! Canonical `#![no_std]` SQL identifier quoting and reserved-keyword authority (`ADR-0105`,
//! `docs/internals/mvcc-and-transactions.md`).
//!
//! Higher crates (`rizzdb-funcs`, `rizzdb-sql`, `rizzdb-query`, `rizzdb-server`) consume this
//! module instead of maintaining local identifier quoting helpers or reserved-keyword tables.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

/// Core keywords disallowed as both bare table aliases and bare column aliases (`docs/internals/mvcc-and-transactions.md`).
const RESERVED_ALIAS_COMMON: &[&str] = &[
    "ALL",
    "ANALYSE",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASYMMETRIC",
    "BETWEEN",
    "BOTH",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DEFERRABLE",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INITIALLY",
    "INNER",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "LATERAL",
    "LEADING",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NOTNULL",
    "NULL",
    "OFFSET",
    "ON",
    "ONLY",
    "OPERATOR",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PLACING",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SEMI",
    "SET",
    "SOME",
    "SYMMETRIC",
    "TABLE",
    "THEN",
    "TO",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNIQUE",
    "USING",
    "VALUES",
    "VARIADIC",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Additional keywords disallowed only as bare table aliases.
const RESERVED_TABLE_ALIAS_EXTRA: &[&str] = &[
    "ANTI",
    "CONFLICT",
    "DELETE",
    "DROP",
    "INSERT",
    "TABLESAMPLE",
    "UPDATE",
];

/// Additional keywords disallowed only as bare column aliases.
const RESERVED_COLUMN_ALIAS_EXTRA: &[&str] = &["FILTER", "PRECISION", "WITHIN"];

/// Additional reserved/niladic SQL keywords that must be double-quoted when emitted as
/// identifiers, without changing bare alias parsing rules (`ADR-0105`).
const QUOTE_ONLY_RESERVED: &[&str] = &[
    "COLUMN",
    "CURRENT_CATALOG",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "SESSION_USER",
    "SYSTEM_USER",
    "USER",
];

/// Keywords that cannot be used as bare (unquoted, `AS`-less) table aliases (PG / `sqlparser-rs`,
/// `docs/internals/mvcc-and-transactions.md`): prevents clause starters like `FOR` (`SELECT * FROM t FOR UPDATE`), `USING`
/// (`JOIN (...) USING (id)`), `FETCH`, `INTO`, `LATERAL`, `TABLESAMPLE`, `ISNULL`/`NOTNULL`, and
/// core reserved keywords from being swallowed as table aliases.
#[must_use]
pub fn is_reserved_table_alias(s: &str) -> bool {
    RESERVED_ALIAS_COMMON
        .iter()
        .chain(RESERVED_TABLE_ALIAS_EXTRA.iter())
        .any(|kw| s.eq_ignore_ascii_case(kw))
}

/// Keywords that cannot be used as bare (unquoted, `AS`-less) column aliases (PG `AS_LABEL`,
/// `docs/internals/mvcc-and-transactions.md`): permits common unquoted labels like `SELECT 1 key`, `SELECT 1 value`, `SELECT 1
/// count`, while rejecting clause starters and operators (`FROM`, `WHERE`, `FOR`, `FETCH`,
/// `ISNULL`, `NOTNULL`, `UNION`, `RETURNING`, `USING`, etc.).
#[must_use]
pub fn is_reserved_column_alias(s: &str) -> bool {
    RESERVED_ALIAS_COMMON
        .iter()
        .chain(RESERVED_COLUMN_ALIAS_EXTRA.iter())
        .any(|kw| s.eq_ignore_ascii_case(kw))
}

/// Returns `true` if `ident` matches any SQL keyword that requires double-quoting when emitted as
/// an identifier (`ADR-0105`).
#[must_use]
pub fn is_reserved_sql_ident(ident: &str) -> bool {
    RESERVED_ALIAS_COMMON
        .iter()
        .chain(RESERVED_TABLE_ALIAS_EXTRA.iter())
        .chain(QUOTE_ONLY_RESERVED.iter())
        .any(|kw| ident.eq_ignore_ascii_case(kw))
}

/// Returns `true` if `ident` requires double-quoting under PostgreSQL `quote_identifier` rules
/// (empty, contains bytes outside `[a-z_][a-z0-9_]*`, or matches a reserved SQL keyword).
#[must_use]
pub fn sql_ident_needs_quoting(ident: &str) -> bool {
    let bytes = ident.as_bytes();
    let simple = bytes
        .first()
        .is_some_and(|&b| b.is_ascii_lowercase() || b == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !is_reserved_sql_ident(ident);
    !simple
}

/// Returns the exact UTF-8 byte length of `ident` after formatting with
/// [`quote_sql_ident_if_needed`], allowing callers to reserve memory before allocating.
#[must_use]
pub fn quoted_sql_ident_len(ident: &str) -> usize {
    if !sql_ident_needs_quoting(ident) {
        ident.len()
    } else {
        let quotes = ident.bytes().filter(|&b| b == b'"').count();
        ident.len().saturating_add(quotes).saturating_add(2)
    }
}

/// Unconditionally double-quotes a SQL identifier, escaping embedded `"` as `""` (`ADR-0105`).
#[must_use]
pub fn quote_sql_ident(ident: &str) -> String {
    let quotes = ident.bytes().filter(|&b| b == b'"').count();
    let mut out = String::with_capacity(ident.len().saturating_add(quotes).saturating_add(2));
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Formats a SQL identifier using PostgreSQL `quote_identifier` rules: unquoted when non-empty,
/// matching `[a-z_][a-z0-9_]*`, and not a reserved SQL keyword; otherwise double-quoted via
/// [`quote_sql_ident`] (`ADR-0105`).
#[must_use]
pub fn quote_sql_ident_if_needed(ident: &str) -> String {
    if !sql_ident_needs_quoting(ident) {
        ident.to_owned()
    } else {
        quote_sql_ident(ident)
    }
}

/// Formats an unconditionally double-quoted `schema.name` reference (`ADR-0105`).
#[must_use]
pub fn quote_qualified_ident(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_sql_ident(schema), quote_sql_ident(name))
}

/// Formats a `schema.name` reference quoting each component only when needed per PostgreSQL
/// `quote_identifier` rules (`ADR-0105`).
#[must_use]
pub fn quote_qualified_ident_if_needed(schema: &str, name: &str) -> String {
    format!(
        "{}.{}",
        quote_sql_ident_if_needed(schema),
        quote_sql_ident_if_needed(name)
    )
}

/// Formats a canonical table name (`"tbl"` or `"schema.tbl"`) as unconditionally double-quoted SQL
/// (`ADR-0105`).
#[must_use]
pub fn quote_sql_table_ref(raw: &str) -> String {
    if let Some((schema, table)) = raw.split_once('.') {
        quote_qualified_ident(schema, table)
    } else {
        quote_sql_ident(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_helpers_handle_simple_reserved_mixed_and_embedded_quotes() {
        assert_eq!(quote_sql_ident("users"), "\"users\"");
        assert_eq!(quote_sql_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_sql_ident_if_needed("users"), "users");
        assert_eq!(quote_sql_ident_if_needed("user_id_1"), "user_id_1");
        assert_eq!(quote_sql_ident_if_needed("MixedCase"), "\"MixedCase\"");
        assert_eq!(quote_sql_ident_if_needed("select"), "\"select\"");
        assert_eq!(quote_sql_ident_if_needed("column"), "\"column\"");
        assert_eq!(quote_sql_ident_if_needed("system_user"), "\"system_user\"");
        assert_eq!(
            quote_sql_ident_if_needed("current_timestamp"),
            "\"current_timestamp\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_date"),
            "\"current_date\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_user"),
            "\"current_user\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("session_user"),
            "\"session_user\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_schema"),
            "\"current_schema\""
        );
        assert_eq!(quote_sql_ident_if_needed("has space"), "\"has space\"");
        assert_eq!(quote_sql_ident_if_needed("a\"b"), "\"a\"\"b\"");
        assert_eq!(
            quote_qualified_ident_if_needed("public", "users"),
            "public.users"
        );
        assert_eq!(
            quote_qualified_ident_if_needed("My Schema", "order"),
            "\"My Schema\".\"order\""
        );
        assert_eq!(quote_sql_table_ref("public.users"), "\"public\".\"users\"");
        assert_eq!(quote_sql_table_ref("plain"), "\"plain\"");
    }

    #[test]
    fn quote_helpers_handle_hostile_and_unicode_inputs_and_len_matches() {
        for (input, expected) in [
            ("", "\"\""),
            ("a.b", "\"a.b\""),
            ("a\nb", "\"a\nb\""),
            ("a\rb", "\"a\rb\""),
            ("a\0b", "\"a\0b\""),
            ("a\"\"b", "\"a\"\"\"\"b\""),
            ("x--comment", "\"x--comment\""),
            ("café", "\"café\""),
            ("1abc", "\"1abc\""),
            ("SELECT", "\"SELECT\""),
            ("column", "\"column\""),
            ("system_user", "\"system_user\""),
            ("filter", "filter"),
            ("key", "key"),
        ] {
            let quoted = quote_sql_ident_if_needed(input);
            assert_eq!(quoted, expected, "input={input:?}");
            assert_eq!(quoted_sql_ident_len(input), quoted.len(), "input={input:?}");
        }
        assert!(is_reserved_sql_ident("COLUMN"));
        assert!(is_reserved_sql_ident("system_user"));
        assert!(!is_reserved_table_alias("column"));
        assert!(!is_reserved_column_alias("system_user"));
    }
}
