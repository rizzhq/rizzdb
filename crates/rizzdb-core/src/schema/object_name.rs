//! Structured catalog object identity (`ObjectName`) and unresolved SQL object references
//! (`ParsedObjectName`) (`docs/internals/mvcc-and-transactions.md`, `docs/internals/sql-and-types.md`).
//!
//! Replacing flat dot-joined keys (`"{schema}.{name}"`) with explicit `(schema, name)` fields
//! eliminates dot-splitting collisions so `public."a.b"` and `"a"."b"` (or `"a.b"."c.d"`) are
//! always distinct across catalog maps, WAL records, views, sequences, enums, and `pg_catalog`.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt;

use crate::sql_ident::{
    quote_qualified_ident, quote_qualified_ident_if_needed, quote_sql_ident_if_needed,
};

/// Canonical resolved catalog object identity (`schema`, `name`).
///
/// `schema` is always non-empty (defaulting to `"public"`), and `name` is always the exact bare
/// local identifier (which may contain `.`, spaces, quotes, or mixed case).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectName {
    /// Non-empty schema name (`"public"` or a user schema).
    pub schema: String,
    /// Bare local object identifier (never prefixed with `{schema}.`).
    pub name: String,
}

impl ObjectName {
    /// Constructs a canonical [`ObjectName`], normalizing an empty schema to `"public"`.
    #[must_use]
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        let s = schema.into();
        let schema = if s.is_empty() { "public".to_owned() } else { s };
        Self {
            schema,
            name: name.into(),
        }
    }

    /// Constructs a canonical [`ObjectName`] in the default `"public"` schema.
    #[must_use]
    pub fn in_public(name: impl Into<String>) -> Self {
        Self {
            schema: "public".to_owned(),
            name: name.into(),
        }
    }

    /// Schema component (`"public"` or a user schema).
    #[inline]
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Bare local object name component.
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this object resides in the default `"public"` schema.
    #[inline]
    #[must_use]
    pub fn is_public(&self) -> bool {
        self.schema == "public"
    }

    /// Whether either `schema` or `name` is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.schema.is_empty() || self.name.is_empty()
    }

    /// Exact component equality against `(schema, name)`.
    #[inline]
    #[must_use]
    pub fn matches_parts(&self, schema: &str, name: &str) -> bool {
        self.schema == schema && self.name == name
    }

    /// ASCII case-insensitive component equality against `other`.
    #[inline]
    #[must_use]
    pub fn eq_ignore_ascii_case(&self, other: &Self) -> bool {
        self.schema.eq_ignore_ascii_case(&other.schema)
            && self.name.eq_ignore_ascii_case(&other.name)
    }

    /// Lowercased `(schema, name)` tuple for case-insensitive normalization where required.
    #[must_use]
    pub fn key_lower(&self) -> (String, String) {
        (
            self.schema.to_ascii_lowercase(),
            self.name.to_ascii_lowercase(),
        )
    }

    /// Unconditionally double-quoted `schema.name` SQL reference (`"schema"."name"`), unambiguous
    /// regardless of dots, spaces, quotes, keywords, or `search_path`.
    #[must_use]
    pub fn quoted_sql(&self) -> String {
        quote_qualified_ident(&self.schema, &self.name)
    }

    /// Schema-qualified SQL reference quoting each component only when required by PostgreSQL
    /// `quote_identifier` rules (e.g. `public.mood`, `"a.b"."c.d"`).
    #[must_use]
    pub fn qualified_sql(&self) -> String {
        quote_qualified_ident_if_needed(&self.schema, &self.name)
    }

    /// Human-readable SQL display name: omits `public.` when in the default schema, quoting
    /// components as needed.
    #[must_use]
    pub fn display_sql(&self) -> String {
        if self.is_public() {
            quote_sql_ident_if_needed(&self.name)
        } else {
            self.qualified_sql()
        }
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_sql())
    }
}

/// Unresolved SQL object reference parsed from SQL syntax or a SQL identifier string literal
/// (`[schema.]name`).
///
/// Distinct from [`ObjectName`] at the type level so callers cannot pass an unresolved SQL
/// reference directly to catalog lookup tables without resolving `search_path` first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParsedObjectName {
    /// Optional explicit schema qualifier written in SQL.
    pub schema: Option<String>,
    /// Bare local object identifier (already unquoted; may contain `.`, spaces, or mixed case).
    pub name: String,
}

impl ParsedObjectName {
    /// Constructs an unqualified reference (`schema = None`).
    #[must_use]
    pub fn unqualified(name: impl Into<String>) -> Self {
        Self {
            schema: None,
            name: name.into(),
        }
    }

    /// Constructs an explicitly schema-qualified reference (`schema = Some(...)`).
    #[must_use]
    pub fn qualified(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: Some(schema.into()),
            name: name.into(),
        }
    }

    /// Constructs a [`ParsedObjectName`] from `(Option<String>, String)`.
    #[must_use]
    pub fn from_parts(schema: Option<String>, name: impl Into<String>) -> Self {
        Self {
            schema,
            name: name.into(),
        }
    }

    /// Converts a resolved [`ObjectName`] into an explicitly schema-qualified [`ParsedObjectName`].
    #[must_use]
    pub fn from_object_name(obj: &ObjectName) -> Self {
        Self {
            schema: Some(obj.schema.clone()),
            name: obj.name.clone(),
        }
    }

    /// Parses a SQL identifier string literal (such as arguments to `nextval(...)`, `'...'::regclass`,
    /// `'...'::regtype`, or `pg_get_viewdef(...)`) into `(Option<schema>, name)`.
    ///
    /// Follows PostgreSQL `textToQualifiedNameList` rules: splits on unquoted `.` only, unescapes
    /// `""` inside double quotes preserving exact case, and folds unquoted segments to ASCII
    /// lowercase.
    #[must_use]
    pub fn parse_sql_ident(raw: &str) -> Self {
        let trimmed = raw.trim();
        let bytes = trimmed.as_bytes();
        let mut in_quotes = false;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                if in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_quotes = !in_quotes;
            } else if bytes[i] == b'.' && !in_quotes {
                let sch = unquote_sql_ident_part(&trimmed[..i]);
                let obj = unquote_sql_ident_part(&trimmed[i + 1..]);
                if !sch.is_empty() && !obj.is_empty() {
                    return Self {
                        schema: Some(sch),
                        name: obj,
                    };
                }
            }
            i += 1;
        }
        Self {
            schema: None,
            name: unquote_sql_ident_part(trimmed),
        }
    }

    /// Formats this reference as SQL for diagnostics and `EXPLAIN`.
    #[must_use]
    pub fn display_sql(&self) -> String {
        match &self.schema {
            Some(s) => quote_qualified_ident_if_needed(s, &self.name),
            None => quote_sql_ident_if_needed(&self.name),
        }
    }
}

impl fmt::Display for ParsedObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_sql())
    }
}

/// Unquotes a single SQL identifier segment, preserving exact case when double-quoted and folding
/// unquoted segments to ASCII lowercase (PostgreSQL identifier folding).
fn unquote_sql_ident_part(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].replace("\"\"", "\"")
    } else {
        t.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_name_preserves_dots_and_never_collides() {
        let a = ObjectName::in_public("a.b");
        let b = ObjectName::new("a", "b");
        assert_ne!(a, b);
        assert_eq!(a.schema(), "public");
        assert_eq!(a.name(), "a.b");
        assert_eq!(a.quoted_sql(), "\"public\".\"a.b\"");
        assert_eq!(a.display_sql(), "\"a.b\"");
        assert_eq!(b.schema(), "a");
        assert_eq!(b.name(), "b");
        assert_eq!(b.quoted_sql(), "\"a\".\"b\"");
        assert_eq!(b.display_sql(), "a.b");

        let dotted_schema = ObjectName::new("a.b", "c.d");
        assert_eq!(dotted_schema.quoted_sql(), "\"a.b\".\"c.d\"");
        assert_eq!(dotted_schema.qualified_sql(), "\"a.b\".\"c.d\"");
    }

    #[test]
    fn parsed_object_name_parse_sql_ident_handles_quoted_dots_and_case_folding() {
        assert_eq!(
            ParsedObjectName::parse_sql_ident("Users"),
            ParsedObjectName::unqualified("users")
        );
        assert_eq!(
            ParsedObjectName::parse_sql_ident("\"Users\""),
            ParsedObjectName::unqualified("Users")
        );
        assert_eq!(
            ParsedObjectName::parse_sql_ident("\"a.b\""),
            ParsedObjectName::unqualified("a.b")
        );
        assert_eq!(
            ParsedObjectName::parse_sql_ident("public.\"a.b\""),
            ParsedObjectName::qualified("public", "a.b")
        );
        assert_eq!(
            ParsedObjectName::parse_sql_ident("\"a.b\".\"c.d\""),
            ParsedObjectName::qualified("a.b", "c.d")
        );
        assert_eq!(
            ParsedObjectName::parse_sql_ident("\"a\"\"b\".C"),
            ParsedObjectName::qualified("a\"b", "c")
        );
    }
}
