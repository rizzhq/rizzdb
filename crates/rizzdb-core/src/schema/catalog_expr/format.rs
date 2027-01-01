//! Canonical on-demand SQL deparser for [`CatalogExpr`]
//! (`pg_get_indexdef`, `pg_get_constraintdef`, `pg_attrdef.adbin`, `information_schema`,
//! and `ALTER COLUMN TYPE` re-binding).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt::Write as _;

use crate::ctx::{EnumLookup, SequenceLookup};
use crate::scalar_op::BuiltinScalarOp;
use crate::semantics::CastTarget;
use crate::sql_ident::quote_sql_ident_if_needed;
use crate::value::Value;

use super::super::TableDef;
use super::CatalogExpr;

static NO_ENUMS: fn(crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> = |_| None;
static NO_SEQUENCES: fn(crate::SequenceId) -> Option<alloc::sync::Arc<crate::SequenceDef>> =
    |_| None;

/// Live catalog lookup context used by [`CatalogExpr::format_sql_with_ctx`] to render enum
/// labels/type names and sequence `regclass` names on demand without persisted SQL strings.
#[derive(Clone, Copy)]
pub struct CatalogDeparseCtx<'a> {
    /// Resolver for [`crate::EnumTypeId`] -> live [`crate::EnumDef`].
    pub enums: EnumLookup<'a>,
    /// Resolver for [`crate::SequenceId`] -> live [`crate::SequenceDef`].
    pub sequences: SequenceLookup<'a>,
}

impl<'a> CatalogDeparseCtx<'a> {
    /// Empty lookup context (no enum or sequence lookups).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            enums: &NO_ENUMS,
            sequences: &NO_SEQUENCES,
        }
    }

    /// Context with live enum lookups only.
    #[must_use]
    pub fn with_enums(enums: EnumLookup<'a>) -> Self {
        Self {
            enums,
            sequences: &NO_SEQUENCES,
        }
    }

    /// Context with both live enum and sequence lookups.
    #[must_use]
    pub fn new(enums: EnumLookup<'a>, sequences: SequenceLookup<'a>) -> Self {
        Self { enums, sequences }
    }
}

impl CatalogExpr {
    /// Whether `self` formats as a bare function call (`lower(email)`), which PostgreSQL
    /// `pg_get_indexdef` emits without an extra surrounding pair of parentheses.
    #[must_use]
    pub fn is_bare_func_call(&self) -> bool {
        let Self::Func { op, .. } = self else {
            return false;
        };
        !matches!(
            op.as_str(),
            "CONCAT_OP"
                | "IS_DISTINCT_FROM"
                | "IS_NOT_DISTINCT_FROM"
                | "PG_IS_TRUE"
                | "PG_IS_NOT_TRUE"
                | "PG_IS_FALSE"
                | "PG_IS_NOT_FALSE"
                | "PG_IS_UNKNOWN"
                | "PG_IS_NOT_UNKNOWN"
                | "PG_BETWEEN"
                | "PG_BETWEEN_SYMMETRIC"
                | "PG_IN_LIST"
                | "PG_AT_TIME_ZONE"
                | "PG_LIKE_ESCAPE"
                | "PG_ILIKE_ESCAPE"
                | "PG_REGEX_MATCH"
                | "PG_REGEX_IMATCH"
                | "PG_ARRAY"
                | "PG_ARRAY_INDEX"
                | "PG_ANY_EQ"
                | "PG_CMP_ANY_ARRAY"
                | "PG_CMP_ALL_ARRAY"
                | "PG_CMP_ANY_LIST"
                | "PG_CMP_ALL_LIST"
                | "PG_REGCLASS"
                | "PG_REGTYPE"
                | "JSON_FIELD"
                | "JSON_FIELD_TEXT"
                | "JSON_EXTRACT"
                | "JSON_TEXT"
                | "JSONB_PATH_EXTRACT"
                | "JSONB_PATH_EXTRACT_TEXT"
                | "JSONB_CONTAINS"
                | "JSONB_CONTAINED"
                | "JSONB_EXISTS"
                | "JSONB_EXISTS_ANY"
                | "JSONB_EXISTS_ALL"
                | "JSONB_CONCAT"
                | "JSONB_DELETE"
                | "JSONB_DELETE_IDX"
                | "JSONB_DELETE_ARRAY"
                | "JSONB_DELETE_PATH"
                | "ARRAY_CONTAINS"
                | "ARRAY_CONTAINED"
                | "BIT_AND"
                | "BIT_OR"
                | "BIT_XOR"
                | "BIT_NOT"
                | "BIT_SHL"
                | "BIT_SHR"
                | "CURRENT_TIMESTAMP"
                | "CURRENT_DATE"
                | "CURRENT_USER"
                | "SESSION_USER"
        )
    }

    /// Whether `write_sql` already wraps this entire expression in a balanced outer `(...)` pair
    /// (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn has_outer_parens(&self) -> bool {
        match self {
            Self::Neg(_)
            | Self::BinOp { .. }
            | Self::Cmp { .. }
            | Self::And(_, _)
            | Self::Or(_, _)
            | Self::Not(_)
            | Self::IsNull(_)
            | Self::Like { .. }
            | Self::InList { .. }
            | Self::RowCompare { .. }
            | Self::RowInList { .. } => true,
            Self::Func { op, args, .. } => match (op.as_str(), args.as_slice()) {
                (
                    "CONCAT_OP"
                    | "IS_DISTINCT_FROM"
                    | "IS_NOT_DISTINCT_FROM"
                    | "PG_AT_TIME_ZONE"
                    | "JSON_FIELD"
                    | "JSON_FIELD_TEXT"
                    | "JSONB_PATH_EXTRACT"
                    | "JSONB_PATH_EXTRACT_TEXT"
                    | "JSONB_CONTAINS"
                    | "ARRAY_CONTAINS"
                    | "JSONB_CONTAINED"
                    | "ARRAY_CONTAINED"
                    | "JSONB_EXISTS"
                    | "JSONB_EXISTS_ANY"
                    | "JSONB_EXISTS_ALL"
                    | "JSONB_CONCAT"
                    | "JSONB_DELETE"
                    | "JSONB_DELETE_IDX"
                    | "JSONB_DELETE_ARRAY"
                    | "JSONB_DELETE_PATH"
                    | "PG_REGEX_MATCH"
                    | "PG_REGEX_IMATCH"
                    | "BIT_AND"
                    | "BIT_OR"
                    | "BIT_XOR"
                    | "BIT_SHL"
                    | "BIT_SHR"
                    | "PG_ANY_EQ",
                    [_, _],
                )
                | (
                    "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE"
                    | "PG_IS_UNKNOWN" | "PG_IS_NOT_UNKNOWN" | "BIT_NOT" | "PG_REGCLASS"
                    | "PG_REGTYPE",
                    [_],
                )
                | (
                    "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC" | "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE",
                    [_, _, _],
                )
                | (
                    "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY",
                    [Self::Literal(Value::Text(_)), _, _],
                )
                | (
                    "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST",
                    [Self::Literal(Value::Text(_)), _, _, ..],
                )
                | ("PG_IN_LIST", [_, _, ..]) => true,
                ("JSON_TEXT" | "JSON_EXTRACT", [_, key]) => json_path_segments(key).is_some(),
                _ => false,
            },
            Self::Column(_)
            | Self::Literal(_)
            | Self::SequenceRef(_)
            | Self::Cast { .. }
            | Self::Case { .. } => false,
        }
    }

    /// Deparses this expression to valid, re-bindable SQL referencing live column names of
    /// `table` (no enum or sequence lookups).
    #[must_use]
    pub fn format_sql(&self, table: &TableDef) -> String {
        self.format_sql_with_ctx(Some(table), CatalogDeparseCtx::empty())
    }

    /// Deparses this expression to valid, re-bindable SQL referencing live column names of
    /// `table`, resolving user-defined `ENUM` literals via `enums`.
    #[must_use]
    pub fn format_sql_with_enums(&self, table: &TableDef, enums: EnumLookup<'_>) -> String {
        self.format_sql_with_ctx(Some(table), CatalogDeparseCtx::with_enums(enums))
    }

    /// Deparses this expression to valid, re-bindable SQL using optional `table` (for column
    /// names) and live `ctx` (for enum types/labels and sequence names).
    #[must_use]
    pub fn format_sql_with_ctx(
        &self,
        table: Option<&TableDef>,
        ctx: CatalogDeparseCtx<'_>,
    ) -> String {
        let mut out = String::new();
        self.write_sql(table, ctx, &mut out);
        out
    }

    fn write_sql(&self, table: Option<&TableDef>, ctx: CatalogDeparseCtx<'_>, out: &mut String) {
        match self {
            Self::Column(c) => {
                if let Some(col) = table.and_then(|t| t.columns.get(c.index())) {
                    out.push_str(&quote_sql_ident_if_needed(&col.name));
                } else {
                    let _ = write!(out, "col_{}", c.get());
                }
            }
            Self::Literal(v) => v.write_sql_literal_with_enums(out, ctx.enums),
            Self::SequenceRef(id) => {
                if let Some(seq) = (ctx.sequences)(*id) {
                    let qual = seq.name.qualified_sql();
                    out.push('\'');
                    for ch in qual.chars() {
                        if ch == '\'' {
                            out.push_str("''");
                        } else {
                            out.push(ch);
                        }
                    }
                    out.push_str("'::regclass");
                } else {
                    let _ = write!(out, "'seq_{}'::regclass", id.get());
                }
            }
            Self::Cast { expr, target } => {
                out.push_str("CAST(");
                expr.write_sql(table, ctx, out);
                out.push_str(" AS ");
                write_cast_target_sql_with_enums(target, ctx.enums, out);
                out.push(')');
            }
            Self::Neg(e) => {
                out.push_str("(- ");
                e.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::BinOp { op, lhs, rhs, .. } => {
                out.push('(');
                lhs.write_sql(table, ctx, out);
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                rhs.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::Cmp { op, lhs, rhs } => {
                out.push('(');
                lhs.write_sql(table, ctx, out);
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                rhs.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::And(a, b) => {
                out.push('(');
                a.write_sql(table, ctx, out);
                out.push_str(" AND ");
                b.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::Or(a, b) => {
                out.push('(');
                a.write_sql(table, ctx, out);
                out.push_str(" OR ");
                b.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::Not(inner) => match inner.as_ref() {
                Self::IsNull(e) => {
                    out.push('(');
                    e.write_sql(table, ctx, out);
                    out.push_str(" IS NOT NULL)");
                }
                _ => {
                    out.push_str("(NOT ");
                    inner.write_sql(table, ctx, out);
                    out.push(')');
                }
            },
            Self::IsNull(e) => {
                out.push('(');
                e.write_sql(table, ctx, out);
                out.push_str(" IS NULL)");
            }
            Self::Like {
                expr,
                pattern,
                negated,
            } => {
                out.push('(');
                expr.write_sql(table, ctx, out);
                out.push_str(if *negated { " NOT LIKE " } else { " LIKE " });
                pattern.write_sql(table, ctx, out);
                out.push(')');
            }
            Self::InList {
                expr,
                values,
                negated,
            } => {
                out.push('(');
                expr.write_sql(table, ctx, out);
                out.push_str(if *negated { " NOT IN (" } else { " IN (" });
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.write_sql_literal_with_enums(out, ctx.enums);
                }
                out.push_str("))");
            }
            Self::Case {
                operand,
                branches,
                else_expr,
            } => {
                out.push_str("CASE");
                if let Some(op) = operand {
                    out.push(' ');
                    op.write_sql(table, ctx, out);
                }
                for (w, t) in branches {
                    out.push_str(" WHEN ");
                    w.write_sql(table, ctx, out);
                    out.push_str(" THEN ");
                    t.write_sql(table, ctx, out);
                }
                if let Some(el) = else_expr {
                    out.push_str(" ELSE ");
                    el.write_sql(table, ctx, out);
                }
                out.push_str(" END");
            }
            Self::Func { op, args, .. } => write_func_sql(op.as_str(), args, table, ctx, out),
            Self::RowCompare { op, lhs, rhs } => {
                out.push('(');
                write_row_tuple(lhs, table, ctx, out);
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                write_row_tuple(rhs, table, ctx, out);
                out.push(')');
            }
            Self::RowInList { lhs, rows, negated } => {
                out.push('(');
                write_row_tuple(lhs, table, ctx, out);
                out.push_str(if *negated { " NOT IN (" } else { " IN (" });
                for (i, row) in rows.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_row_tuple(row, table, ctx, out);
                }
                out.push_str("))");
            }
        }
    }
}

fn write_row_tuple(
    items: &[CatalogExpr],
    table: Option<&TableDef>,
    ctx: CatalogDeparseCtx<'_>,
    out: &mut String,
) {
    out.push('(');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        item.write_sql(table, ctx, out);
    }
    out.push(')');
}

/// Splits a `JSON_TEXT`/`JSON_EXTRACT` key argument into PostgreSQL `->`/`->>` steps when safe.
enum JsonPathStep<'a> {
    Keys(Vec<&'a str>),
    Expr(&'a CatalogExpr),
}

fn json_path_segments(key: &CatalogExpr) -> Option<JsonPathStep<'_>> {
    match key {
        CatalogExpr::Literal(Value::Text(s)) => {
            let trimmed = s.strip_prefix("$.").unwrap_or(s.as_ref());
            if trimmed.is_empty() || trimmed.starts_with('$') {
                return None;
            }
            let segs: Vec<&str> = trimmed.split('.').collect();
            if segs.iter().any(|seg| seg.is_empty() || *seg == "$") {
                return None;
            }
            Some(JsonPathStep::Keys(segs))
        }
        CatalogExpr::Literal(Value::Int16(_) | Value::Int32(_) | Value::Int64(_)) => {
            Some(JsonPathStep::Expr(key))
        }
        _ => None,
    }
}

fn write_json_path_ops(
    target: &CatalogExpr,
    step: JsonPathStep<'_>,
    is_text: bool,
    table: Option<&TableDef>,
    ctx: CatalogDeparseCtx<'_>,
    out: &mut String,
) {
    let final_op = if is_text { " ->> " } else { " -> " };
    match step {
        JsonPathStep::Expr(idx_expr) => {
            out.push('(');
            target.write_sql(table, ctx, out);
            out.push_str(final_op);
            idx_expr.write_sql(table, ctx, out);
            out.push(')');
        }
        JsonPathStep::Keys(segs) => {
            for _ in 0..segs.len() {
                out.push('(');
            }
            target.write_sql(table, ctx, out);
            for (i, seg) in segs.iter().enumerate() {
                out.push_str(if i + 1 == segs.len() {
                    final_op
                } else {
                    " -> "
                });
                Value::text(seg).write_sql_literal_with_enums(out, ctx.enums);
                out.push(')');
            }
        }
    }
}

fn write_func_sql(
    name: &str,
    args: &[CatalogExpr],
    table: Option<&TableDef>,
    ctx: CatalogDeparseCtx<'_>,
    out: &mut String,
) {
    match (name, args) {
        ("CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_USER" | "SESSION_USER", []) => {
            out.push_str(name);
        }
        ("PG_REGCLASS", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str("::regclass)");
        }
        ("PG_REGTYPE", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str("::regtype)");
        }
        ("CONCAT_OP", [a, b]) => write_infix_op(a, " || ", b, table, ctx, out),
        ("IS_DISTINCT_FROM", [a, b]) => {
            write_infix_op(a, " IS DISTINCT FROM ", b, table, ctx, out);
        }
        ("IS_NOT_DISTINCT_FROM", [a, b]) => {
            write_infix_op(a, " IS NOT DISTINCT FROM ", b, table, ctx, out);
        }
        ("PG_IS_TRUE", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS TRUE)");
        }
        ("PG_IS_NOT_TRUE", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS NOT TRUE)");
        }
        ("PG_IS_FALSE", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS FALSE)");
        }
        ("PG_IS_NOT_FALSE", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS NOT FALSE)");
        }
        ("PG_IS_UNKNOWN", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS UNKNOWN)");
        }
        ("PG_IS_NOT_UNKNOWN", [a]) => {
            out.push('(');
            a.write_sql(table, ctx, out);
            out.push_str(" IS NOT UNKNOWN)");
        }
        ("PG_BETWEEN", [e, lo, hi]) => {
            out.push('(');
            e.write_sql(table, ctx, out);
            out.push_str(" BETWEEN ");
            lo.write_sql(table, ctx, out);
            out.push_str(" AND ");
            hi.write_sql(table, ctx, out);
            out.push(')');
        }
        ("PG_BETWEEN_SYMMETRIC", [e, lo, hi]) => {
            out.push('(');
            e.write_sql(table, ctx, out);
            out.push_str(" BETWEEN SYMMETRIC ");
            lo.write_sql(table, ctx, out);
            out.push_str(" AND ");
            hi.write_sql(table, ctx, out);
            out.push(')');
        }
        ("PG_LIKE_ESCAPE", [subj, pat, esc]) => {
            out.push('(');
            subj.write_sql(table, ctx, out);
            out.push_str(" LIKE ");
            pat.write_sql(table, ctx, out);
            out.push_str(" ESCAPE ");
            esc.write_sql(table, ctx, out);
            out.push(')');
        }
        ("PG_ILIKE_ESCAPE", [subj, pat, esc]) => {
            out.push('(');
            subj.write_sql(table, ctx, out);
            out.push_str(" ILIKE ");
            pat.write_sql(table, ctx, out);
            out.push_str(" ESCAPE ");
            esc.write_sql(table, ctx, out);
            out.push(')');
        }
        ("PG_AT_TIME_ZONE", [v, tz]) => write_infix_op(v, " AT TIME ZONE ", tz, table, ctx, out),
        ("JSON_FIELD", [a, b]) => write_infix_op(a, " -> ", b, table, ctx, out),
        ("JSON_FIELD_TEXT", [a, b]) => write_infix_op(a, " ->> ", b, table, ctx, out),
        ("JSON_EXTRACT", [a, b]) if json_path_segments(b).is_some() => {
            if let Some(step) = json_path_segments(b) {
                write_json_path_ops(a, step, false, table, ctx, out);
            }
        }
        ("JSON_TEXT", [a, b]) if json_path_segments(b).is_some() => {
            if let Some(step) = json_path_segments(b) {
                write_json_path_ops(a, step, true, table, ctx, out);
            }
        }
        ("JSONB_PATH_EXTRACT", [a, b]) => write_infix_op(a, " #> ", b, table, ctx, out),
        ("JSONB_PATH_EXTRACT_TEXT", [a, b]) => write_infix_op(a, " #>> ", b, table, ctx, out),
        ("JSONB_CONTAINS" | "ARRAY_CONTAINS", [a, b]) => {
            write_infix_op(a, " @> ", b, table, ctx, out);
        }
        ("JSONB_CONTAINED" | "ARRAY_CONTAINED", [a, b]) => {
            write_infix_op(a, " <@ ", b, table, ctx, out);
        }
        ("JSONB_EXISTS", [a, b]) => write_infix_op(a, " ? ", b, table, ctx, out),
        ("JSONB_EXISTS_ANY", [a, b]) => write_infix_op(a, " ?| ", b, table, ctx, out),
        ("JSONB_EXISTS_ALL", [a, b]) => write_infix_op(a, " ?& ", b, table, ctx, out),
        ("JSONB_CONCAT", [a, b]) => write_infix_op(a, " || ", b, table, ctx, out),
        ("JSONB_DELETE" | "JSONB_DELETE_IDX" | "JSONB_DELETE_ARRAY", [a, b]) => {
            write_infix_op(a, " - ", b, table, ctx, out);
        }
        ("JSONB_DELETE_PATH", [a, b]) => write_infix_op(a, " #- ", b, table, ctx, out),
        ("PG_REGEX_MATCH", [a, b]) => write_infix_op(a, " ~ ", b, table, ctx, out),
        ("PG_REGEX_IMATCH", [a, b]) => write_infix_op(a, " ~* ", b, table, ctx, out),
        ("PG_ARRAY", _) => {
            out.push_str("ARRAY[");
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                a.write_sql(table, ctx, out);
            }
            out.push(']');
        }
        ("PG_ARRAY_INDEX", [arr, idx]) => {
            let needs_parens = !matches!(arr, CatalogExpr::Column(_))
                && !matches!(
                    arr,
                    CatalogExpr::Func {
                        op: BuiltinScalarOp::PgArrayIndex,
                        ..
                    }
                )
                && !arr.has_outer_parens();
            if needs_parens {
                out.push('(');
            }
            arr.write_sql(table, ctx, out);
            if needs_parens {
                out.push(')');
            }
            out.push('[');
            idx.write_sql(table, ctx, out);
            out.push(']');
        }
        ("BIT_AND", [a, b]) => write_infix_op(a, " & ", b, table, ctx, out),
        ("BIT_OR", [a, b]) => write_infix_op(a, " | ", b, table, ctx, out),
        ("BIT_XOR", [a, b]) => write_infix_op(a, " # ", b, table, ctx, out),
        ("BIT_SHL", [a, b]) => write_infix_op(a, " << ", b, table, ctx, out),
        ("BIT_SHR", [a, b]) => write_infix_op(a, " >> ", b, table, ctx, out),
        ("BIT_NOT", [a]) => {
            out.push_str("(~ ");
            a.write_sql(table, ctx, out);
            out.push(')');
        }
        ("EXTRACT", [field_expr @ CatalogExpr::Literal(Value::Text(field)), src]) => {
            if is_simple_sql_ident(field) {
                out.push_str("EXTRACT(");
                out.push_str(field);
                out.push_str(" FROM ");
                src.write_sql(table, ctx, out);
                out.push(')');
            } else {
                out.push_str("date_part(");
                field_expr.write_sql(table, ctx, out);
                out.push_str(", ");
                src.write_sql(table, ctx, out);
                out.push(')');
            }
        }
        ("POSITION", [needle, haystack]) => {
            out.push_str("POSITION(");
            needle.write_sql(table, ctx, out);
            out.push_str(" IN ");
            haystack.write_sql(table, ctx, out);
            out.push(')');
        }
        ("PG_ANY_EQ", [lhs, rhs]) => {
            out.push('(');
            lhs.write_sql(table, ctx, out);
            out.push_str(" = ANY (");
            rhs.write_sql(table, ctx, out);
            out.push_str("))");
        }
        (
            "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY",
            [CatalogExpr::Literal(Value::Text(op)), lhs, rhs],
        ) => {
            let quant = if name == "PG_CMP_ALL_ARRAY" {
                "ALL"
            } else {
                "ANY"
            };
            out.push('(');
            lhs.write_sql(table, ctx, out);
            out.push(' ');
            out.push_str(op);
            out.push(' ');
            out.push_str(quant);
            out.push_str(" (");
            rhs.write_sql(table, ctx, out);
            out.push_str("))");
        }
        (
            "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST",
            [CatalogExpr::Literal(Value::Text(op)), lhs, rest @ ..],
        ) if !rest.is_empty() => {
            let quant = if name == "PG_CMP_ALL_LIST" {
                "ALL"
            } else {
                "ANY"
            };
            out.push('(');
            lhs.write_sql(table, ctx, out);
            out.push(' ');
            out.push_str(op);
            out.push(' ');
            out.push_str(quant);
            out.push_str(" (ARRAY[");
            for (i, item) in rest.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                item.write_sql(table, ctx, out);
            }
            out.push_str("]))");
        }
        ("PG_IN_LIST", [subj, rest @ ..]) if !rest.is_empty() => {
            out.push('(');
            subj.write_sql(table, ctx, out);
            out.push_str(" IN (");
            for (i, item) in rest.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                item.write_sql(table, ctx, out);
            }
            out.push_str("))");
        }
        _ => {
            out.push_str(&name.to_ascii_lowercase());
            out.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                a.write_sql(table, ctx, out);
            }
            out.push(')');
        }
    }
}

fn is_simple_sql_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn write_infix_op(
    a: &CatalogExpr,
    op: &str,
    b: &CatalogExpr,
    table: Option<&TableDef>,
    ctx: CatalogDeparseCtx<'_>,
    out: &mut String,
) {
    out.push('(');
    a.write_sql(table, ctx, out);
    out.push_str(op);
    b.write_sql(table, ctx, out);
    out.push(')');
}

fn write_cast_target_sql_with_enums(target: &CastTarget, enums: EnumLookup<'_>, out: &mut String) {
    match target {
        CastTarget::Scalar { data_type, bound } => match bound {
            Some(crate::ColumnTypeBound::Varchar(n)) => {
                let _ = write!(out, "VARCHAR({n})");
            }
            Some(crate::ColumnTypeBound::Char(n)) => {
                let _ = write!(out, "CHAR({n})");
            }
            None => data_type.write_sql_type_with_enums(enums, out),
        },
        CastTarget::UnboundedNumeric => out.push_str("NUMERIC"),
        CastTarget::Array(inner) => {
            write_cast_target_sql_with_enums(inner, enums, out);
            out.push_str("[]");
        }
    }
}
