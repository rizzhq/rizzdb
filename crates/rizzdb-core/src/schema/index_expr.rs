//! Typed, `ColumnId`-bound expression and predicate IR for partial and expression ordered indexes
//! (`docs/internals/indexes-and-segments.md`).
//!
//! Kept `#![no_std]` + `alloc` in `rizzdb-core` so catalog metadata, WAL codecs, the pure
//! evaluator (`rizzdb-funcs::index_eval`), the SQL binder, and the planner share one canonical
//! representation without leaking SQL parsing into Layer 0 (`ADR-0058`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::collections::BTreeSet;
use core::fmt::Write as _;

use crate::ast::CmpOp;
use crate::error::{Error, Result, SchemaErrorKind};
use crate::ids::ColumnId;
use crate::semantics::CastTarget;
use crate::sql_ident::quote_sql_ident_if_needed;
use crate::types::{DataType, NumericOp};
use crate::value::Value;

use super::TableDef;

/// Maximum nesting depth of a persisted [`IndexExpr`].
pub const MAX_INDEX_EXPR_DEPTH: usize = 64;

/// Maximum node count of a single persisted [`IndexExpr`].
pub const MAX_INDEX_EXPR_NODES: usize = 256;

/// Binary arithmetic operator inside an [`IndexExpr`] (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexArithOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
}

impl IndexArithOp {
    /// SQL infix spelling.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
        }
    }

    /// Corresponding core [`NumericOp`] for evaluation.
    #[must_use]
    pub const fn numeric_op(self) -> NumericOp {
        match self {
            Self::Add => NumericOp::Add,
            Self::Sub => NumericOp::Sub,
            Self::Mul => NumericOp::Mul,
            Self::Div => NumericOp::Div,
            Self::Mod => NumericOp::Rem,
        }
    }

    /// Stable WAL/checkpoint tag byte.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Add => 0,
            Self::Sub => 1,
            Self::Mul => 2,
            Self::Div => 3,
            Self::Mod => 4,
        }
    }

    /// Decodes a WAL/checkpoint tag byte.
    #[must_use]
    pub const fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Add),
            1 => Some(Self::Sub),
            2 => Some(Self::Mul),
            3 => Some(Self::Div),
            4 => Some(Self::Mod),
            _ => None,
        }
    }
}

/// Deterministic, `ColumnId`-bound row expression stored in an ordered index's expression keys
/// or partial predicate (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexExpr {
    /// Reference to a table column by durable [`ColumnId`].
    Column(ColumnId),
    /// Constant literal value.
    Literal(Value),
    /// Explicit or implicit SQL `CAST(expr AS target)`.
    Cast {
        /// Inner expression.
        expr: Box<IndexExpr>,
        /// Target type (and optional bound).
        target: CastTarget,
    },
    /// Unary numeric negation (`-expr`).
    Neg(Box<IndexExpr>),
    /// Binary arithmetic (`+`, `-`, `*`, `/`, `%`).
    BinOp {
        /// Arithmetic operator.
        op: IndexArithOp,
        /// Left operand.
        lhs: Box<IndexExpr>,
        /// Right operand.
        rhs: Box<IndexExpr>,
        /// Optional resolved result type (preserves exact decimal division scale).
        result_type: Option<DataType>,
    },
    /// Binary comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`).
    Cmp {
        /// Comparison operator.
        op: CmpOp,
        /// Left operand.
        lhs: Box<IndexExpr>,
        /// Right operand.
        rhs: Box<IndexExpr>,
    },
    /// Logical conjunction (`AND`).
    And(Box<IndexExpr>, Box<IndexExpr>),
    /// Logical disjunction (`OR`).
    Or(Box<IndexExpr>, Box<IndexExpr>),
    /// Logical negation (`NOT`).
    Not(Box<IndexExpr>),
    /// `expr IS NULL`.
    IsNull(Box<IndexExpr>),
    /// `expr [NOT] LIKE pattern`.
    Like {
        /// Subject expression.
        expr: Box<IndexExpr>,
        /// Pattern expression.
        pattern: Box<IndexExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// `expr [NOT] IN (v1, v2, ...)`.
    InList {
        /// Subject expression.
        expr: Box<IndexExpr>,
        /// Constant list items.
        values: Vec<Value>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Searched or simple `CASE ... WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Simple `CASE operand` expression, or `None` for searched `CASE`.
        operand: Option<Box<IndexExpr>>,
        /// `(when, then)` pairs.
        branches: Vec<(IndexExpr, IndexExpr)>,
        /// Optional `ELSE` expression.
        else_expr: Option<Box<IndexExpr>>,
    },
    /// Call to an `IMMUTABLE` scalar function (`COALESCE` or entry in [`IMMUTABLE_INDEX_FUNCS`]).
    Func {
        /// Uppercase canonical scalar function name.
        name: String,
        /// Argument expressions.
        args: Vec<IndexExpr>,
        /// Optional resolved result type (used for array constructors/subscripts).
        result_type: Option<DataType>,
    },
}

/// Drops [`IndexExpr`] iteratively to avoid thread-stack overflow on deep expression trees.
impl Drop for IndexExpr {
    fn drop(&mut self) {
        fn push_children(e: &mut IndexExpr, stack: &mut Vec<IndexExpr>) {
            let take =
                |slot: &mut IndexExpr| core::mem::replace(slot, IndexExpr::Literal(Value::Null));
            match e {
                IndexExpr::Column(_) | IndexExpr::Literal(_) => {}
                IndexExpr::Cast { expr, .. }
                | IndexExpr::Neg(expr)
                | IndexExpr::Not(expr)
                | IndexExpr::IsNull(expr)
                | IndexExpr::InList { expr, .. } => {
                    stack.push(take(expr));
                }
                IndexExpr::BinOp { lhs, rhs, .. }
                | IndexExpr::Cmp { lhs, rhs, .. }
                | IndexExpr::And(lhs, rhs)
                | IndexExpr::Or(lhs, rhs) => {
                    stack.push(take(lhs));
                    stack.push(take(rhs));
                }
                IndexExpr::Like { expr, pattern, .. } => {
                    stack.push(take(expr));
                    stack.push(take(pattern));
                }
                IndexExpr::Case {
                    operand,
                    branches,
                    else_expr,
                } => {
                    if let Some(op) = operand.as_mut() {
                        stack.push(take(op));
                    }
                    for (w, t) in core::mem::take(branches) {
                        stack.push(w);
                        stack.push(t);
                    }
                    if let Some(el) = else_expr.as_mut() {
                        stack.push(take(el));
                    }
                }
                IndexExpr::Func { args, .. } => {
                    stack.extend(core::mem::take(args));
                }
            }
        }
        let mut stack = Vec::new();
        push_children(self, &mut stack);
        while let Some(mut cur) = stack.pop() {
            push_children(&mut cur, &mut stack);
        }
    }
}

/// One key element of an ordered index (`docs/internals/indexes-and-segments.md`): either a plain column reference (including
/// normalized `(col)`) or a compiled immutable expression with its resolved ordered-index
/// [`DataType`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexKey {
    /// Plain column reference.
    Column(ColumnId),
    /// Expression key with its resolved result type.
    Expr {
        /// Compiled expression.
        expr: IndexExpr,
        /// Resolved result [`DataType`] (must satisfy [`DataType::is_ordered_index_type`]).
        data_type: DataType,
    },
}

impl IndexKey {
    /// Returns the plain [`ColumnId`] if this key is `IndexKey::Column`.
    #[must_use]
    pub const fn as_column(&self) -> Option<ColumnId> {
        match self {
            Self::Column(c) => Some(*c),
            Self::Expr { .. } => None,
        }
    }

    /// Whether this key element is an expression rather than a plain column reference.
    #[must_use]
    pub const fn is_expr(&self) -> bool {
        matches!(self, Self::Expr { .. })
    }

    /// Resolved [`DataType`] of this key element against `table`.
    ///
    /// # Panics
    ///
    /// Panics if `self` is `Column(c)` with `c` out of range for `table`.
    #[must_use]
    pub fn data_type(&self, table: &TableDef) -> DataType {
        match self {
            Self::Column(c) => table.columns[c.index()].data_type,
            Self::Expr { data_type, .. } => *data_type,
        }
    }

    /// Whether the encoded index component for this key carries a NULL marker.
    /// Expression keys are always encoded nullable (`docs/internals/indexes-and-segments.md`).
    ///
    /// # Panics
    ///
    /// Panics if `self` is `Column(c)` with `c` out of range for `table`.
    #[must_use]
    pub fn nullable(&self, table: &TableDef) -> bool {
        match self {
            Self::Column(c) => table.columns[c.index()].nullable,
            Self::Expr { .. } => true,
        }
    }

    /// Appends every [`ColumnId`] referenced by this key into `out`.
    pub fn collect_columns(&self, out: &mut BTreeSet<ColumnId>) {
        match self {
            Self::Column(c) => {
                out.insert(*c);
            }
            Self::Expr { expr, .. } => expr.collect_columns(out),
        }
    }

    /// Remaps every referenced [`ColumnId`] through `map`; returns `None` if any referenced
    /// column maps to `None`.
    #[must_use]
    pub fn remap_columns(&self, map: &[Option<ColumnId>]) -> Option<Self> {
        match self {
            Self::Column(c) => map.get(c.index()).copied().flatten().map(Self::Column),
            Self::Expr { expr, data_type } => Some(Self::Expr {
                expr: expr.remap_columns(map)?,
                data_type: *data_type,
            }),
        }
    }

    /// Formats this key item for `pg_get_indexdef` (without or with `DESC`).
    #[must_use]
    pub fn format_sql_key_item(&self, table: &TableDef, desc: bool) -> String {
        self.format_sql_key_item_with_enums(table, desc, &|_| None)
    }

    /// Formats this key item for `pg_get_indexdef` (without or with `DESC`), resolving user-defined
    /// `ENUM` literals via `enums` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn format_sql_key_item_with_enums(
        &self,
        table: &TableDef,
        desc: bool,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> String {
        let mut s = match self {
            Self::Column(c) => table
                .columns
                .get(c.index())
                .map(|col| quote_sql_ident_if_needed(&col.name))
                .unwrap_or_else(|| format!("col_{}", c.get())),
            Self::Expr { expr, .. } => {
                let inner = expr.format_sql_with_enums(table, enums);
                if expr.is_bare_func_call() || expr.has_outer_parens() {
                    inner
                } else {
                    format!("({inner})")
                }
            }
        };
        if desc {
            s.push_str(" DESC");
        }
        s
    }

    /// Formats this key item for single-column `pg_get_indexdef(oid, colno, pretty)` (no `DESC`).
    #[must_use]
    pub fn format_sql_col(&self, table: &TableDef) -> String {
        self.format_sql_col_with_enums(table, &|_| None)
    }

    /// Formats this key item for single-column `pg_get_indexdef(oid, colno, pretty)` (no `DESC`),
    /// resolving user-defined `ENUM` literals via `enums` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn format_sql_col_with_enums(
        &self,
        table: &TableDef,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> String {
        match self {
            Self::Column(c) => table
                .columns
                .get(c.index())
                .map(|col| quote_sql_ident_if_needed(&col.name))
                .unwrap_or_else(|| format!("col_{}", c.get())),
            Self::Expr { expr, .. } => expr.format_sql_with_enums(table, enums),
        }
    }
}

impl IndexExpr {
    /// Appends every [`ColumnId`] referenced by `self` into `out`.
    pub fn collect_columns(&self, out: &mut BTreeSet<ColumnId>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::Column(c) => {
                    out.insert(*c);
                }
                Self::Literal(_) => {}
                Self::Cast { expr, .. }
                | Self::Neg(expr)
                | Self::Not(expr)
                | Self::IsNull(expr)
                | Self::InList { expr, .. } => stack.push(expr),
                Self::BinOp { lhs, rhs, .. }
                | Self::Cmp { lhs, rhs, .. }
                | Self::And(lhs, rhs)
                | Self::Or(lhs, rhs) => {
                    stack.push(rhs);
                    stack.push(lhs);
                }
                Self::Like { expr, pattern, .. } => {
                    stack.push(pattern);
                    stack.push(expr);
                }
                Self::Case {
                    operand,
                    branches,
                    else_expr,
                } => {
                    if let Some(el) = else_expr {
                        stack.push(el);
                    }
                    for (w, t) in branches.iter().rev() {
                        stack.push(t);
                        stack.push(w);
                    }
                    if let Some(op) = operand {
                        stack.push(op);
                    }
                }
                Self::Func { args, .. } => {
                    for a in args.iter().rev() {
                        stack.push(a);
                    }
                }
            }
        }
    }

    /// Unique sorted list of all [`ColumnId`]s referenced by `self`.
    #[must_use]
    pub fn referenced_columns(&self) -> Vec<ColumnId> {
        let mut set = BTreeSet::new();
        self.collect_columns(&mut set);
        set.into_iter().collect()
    }

    /// Remaps every referenced [`ColumnId`] through `map`; returns `None` if any referenced
    /// column maps to `None`.
    #[must_use]
    pub fn remap_columns(&self, map: &[Option<ColumnId>]) -> Option<Self> {
        match self {
            Self::Column(c) => map.get(c.index()).copied().flatten().map(Self::Column),
            Self::Literal(v) => Some(Self::Literal(v.clone())),
            Self::Cast { expr, target } => Some(Self::Cast {
                expr: Box::new(expr.remap_columns(map)?),
                target: target.clone(),
            }),
            Self::Neg(e) => Some(Self::Neg(Box::new(e.remap_columns(map)?))),
            Self::BinOp {
                op,
                lhs,
                rhs,
                result_type,
            } => Some(Self::BinOp {
                op: *op,
                lhs: Box::new(lhs.remap_columns(map)?),
                rhs: Box::new(rhs.remap_columns(map)?),
                result_type: *result_type,
            }),
            Self::Cmp { op, lhs, rhs } => Some(Self::Cmp {
                op: *op,
                lhs: Box::new(lhs.remap_columns(map)?),
                rhs: Box::new(rhs.remap_columns(map)?),
            }),
            Self::And(a, b) => Some(Self::And(
                Box::new(a.remap_columns(map)?),
                Box::new(b.remap_columns(map)?),
            )),
            Self::Or(a, b) => Some(Self::Or(
                Box::new(a.remap_columns(map)?),
                Box::new(b.remap_columns(map)?),
            )),
            Self::Not(a) => Some(Self::Not(Box::new(a.remap_columns(map)?))),
            Self::IsNull(a) => Some(Self::IsNull(Box::new(a.remap_columns(map)?))),
            Self::Like {
                expr,
                pattern,
                negated,
            } => Some(Self::Like {
                expr: Box::new(expr.remap_columns(map)?),
                pattern: Box::new(pattern.remap_columns(map)?),
                negated: *negated,
            }),
            Self::InList {
                expr,
                values,
                negated,
            } => Some(Self::InList {
                expr: Box::new(expr.remap_columns(map)?),
                values: values.clone(),
                negated: *negated,
            }),
            Self::Case {
                operand,
                branches,
                else_expr,
            } => {
                let operand = match operand {
                    Some(op) => Some(Box::new(op.remap_columns(map)?)),
                    None => None,
                };
                let mut new_branches = Vec::with_capacity(branches.len());
                for (w, t) in branches {
                    new_branches.push((w.remap_columns(map)?, t.remap_columns(map)?));
                }
                let else_expr = match else_expr {
                    Some(el) => Some(Box::new(el.remap_columns(map)?)),
                    None => None,
                };
                Some(Self::Case {
                    operand,
                    branches: new_branches,
                    else_expr,
                })
            }
            Self::Func {
                name,
                args,
                result_type,
            } => {
                let mut new_args = Vec::with_capacity(args.len());
                for a in args {
                    new_args.push(a.remap_columns(map)?);
                }
                Some(Self::Func {
                    name: name.clone(),
                    args: new_args,
                    result_type: *result_type,
                })
            }
        }
    }

    /// Validates depth, node count, and that every referenced column exists and is live in `table`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` if depth/node limits are exceeded or a column is out of range or dropped.
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        let mut nodes = 0usize;
        let mut stack = vec![(self, 1usize)];
        while let Some((node, depth)) = stack.pop() {
            nodes += 1;
            if depth > MAX_INDEX_EXPR_DEPTH {
                return Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "index expression exceeds maximum depth {MAX_INDEX_EXPR_DEPTH}"
                    ),
                });
            }
            if nodes > MAX_INDEX_EXPR_NODES {
                return Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "index expression exceeds maximum node count {MAX_INDEX_EXPR_NODES}"
                    ),
                });
            }
            match node {
                Self::Column(c) => {
                    if c.index() >= table.columns.len() {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidDefinition,
                            message: "index expression column out of range".to_owned(),
                        });
                    }
                    if table.is_dropped(*c) {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidDefinition,
                            message: "index expression column is dropped".to_owned(),
                        });
                    }
                }
                Self::Literal(_) => {}
                Self::Cast { expr, .. }
                | Self::Neg(expr)
                | Self::Not(expr)
                | Self::IsNull(expr)
                | Self::InList { expr, .. } => stack.push((expr, depth + 1)),
                Self::BinOp { lhs, rhs, .. }
                | Self::Cmp { lhs, rhs, .. }
                | Self::And(lhs, rhs)
                | Self::Or(lhs, rhs) => {
                    stack.push((rhs, depth + 1));
                    stack.push((lhs, depth + 1));
                }
                Self::Like { expr, pattern, .. } => {
                    stack.push((pattern, depth + 1));
                    stack.push((expr, depth + 1));
                }
                Self::Case {
                    operand,
                    branches,
                    else_expr,
                } => {
                    if let Some(el) = else_expr {
                        stack.push((el, depth + 1));
                    }
                    for (w, t) in branches.iter().rev() {
                        stack.push((t, depth + 1));
                        stack.push((w, depth + 1));
                    }
                    if let Some(op) = operand {
                        stack.push((op, depth + 1));
                    }
                }
                Self::Func { args, .. } => {
                    for a in args.iter().rev() {
                        stack.push((a, depth + 1));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `self` formats as a bare function call (`lower(email)`), which PostgreSQL
    /// `pg_get_indexdef` emits without an extra surrounding pair of parentheses.
    #[must_use]
    pub fn is_bare_func_call(&self) -> bool {
        let Self::Func { name, .. } = self else {
            return false;
        };
        !matches!(
            name.as_str(),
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
            | Self::InList { .. } => true,
            Self::Func { name, args, .. } => match (name.as_str(), args.as_slice()) {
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
                    | "PG_IS_UNKNOWN" | "PG_IS_NOT_UNKNOWN" | "BIT_NOT",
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
            Self::Column(_) | Self::Literal(_) | Self::Cast { .. } | Self::Case { .. } => false,
        }
    }

    /// Deparses this expression to valid, re-bindable SQL referencing live column names of
    /// `table` (`pg_get_indexdef`, `pg_index.indexprs`, `pg_index.indpred`, `ALTER COLUMN TYPE`).
    #[must_use]
    pub fn format_sql(&self, table: &TableDef) -> String {
        self.format_sql_with_enums(table, &|_| None)
    }

    /// Deparses this expression to valid, re-bindable SQL referencing live column names of
    /// `table`, resolving user-defined `ENUM` literals via `enums` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn format_sql_with_enums(
        &self,
        table: &TableDef,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> String {
        let mut out = String::new();
        self.write_sql(table, enums, &mut out);
        out
    }

    fn write_sql(&self, table: &TableDef, enums: crate::ctx::EnumLookup<'_>, out: &mut String) {
        match self {
            Self::Column(c) => {
                if let Some(col) = table.columns.get(c.index()) {
                    out.push_str(&quote_sql_ident_if_needed(&col.name));
                } else {
                    let _ = write!(out, "col_{}", c.get());
                }
            }
            Self::Literal(v) => v.write_sql_literal_with_enums(out, enums),
            Self::Cast { expr, target } => {
                out.push_str("CAST(");
                expr.write_sql(table, enums, out);
                out.push_str(" AS ");
                write_cast_target_sql_with_enums(target, enums, out);
                out.push(')');
            }
            Self::Neg(e) => {
                out.push_str("(- ");
                e.write_sql(table, enums, out);
                out.push(')');
            }
            Self::BinOp { op, lhs, rhs, .. } => {
                out.push('(');
                lhs.write_sql(table, enums, out);
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                rhs.write_sql(table, enums, out);
                out.push(')');
            }
            Self::Cmp { op, lhs, rhs } => {
                out.push('(');
                lhs.write_sql(table, enums, out);
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                rhs.write_sql(table, enums, out);
                out.push(')');
            }
            Self::And(a, b) => {
                out.push('(');
                a.write_sql(table, enums, out);
                out.push_str(" AND ");
                b.write_sql(table, enums, out);
                out.push(')');
            }
            Self::Or(a, b) => {
                out.push('(');
                a.write_sql(table, enums, out);
                out.push_str(" OR ");
                b.write_sql(table, enums, out);
                out.push(')');
            }
            Self::Not(inner) => match inner.as_ref() {
                Self::IsNull(e) => {
                    out.push('(');
                    e.write_sql(table, enums, out);
                    out.push_str(" IS NOT NULL)");
                }
                _ => {
                    out.push_str("(NOT ");
                    inner.write_sql(table, enums, out);
                    out.push(')');
                }
            },
            Self::IsNull(e) => {
                out.push('(');
                e.write_sql(table, enums, out);
                out.push_str(" IS NULL)");
            }
            Self::Like {
                expr,
                pattern,
                negated,
            } => {
                out.push('(');
                expr.write_sql(table, enums, out);
                out.push_str(if *negated { " NOT LIKE " } else { " LIKE " });
                pattern.write_sql(table, enums, out);
                out.push(')');
            }
            Self::InList {
                expr,
                values,
                negated,
            } => {
                out.push('(');
                expr.write_sql(table, enums, out);
                out.push_str(if *negated { " NOT IN (" } else { " IN (" });
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.write_sql_literal_with_enums(out, enums);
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
                    op.write_sql(table, enums, out);
                }
                for (w, t) in branches {
                    out.push_str(" WHEN ");
                    w.write_sql(table, enums, out);
                    out.push_str(" THEN ");
                    t.write_sql(table, enums, out);
                }
                if let Some(el) = else_expr {
                    out.push_str(" ELSE ");
                    el.write_sql(table, enums, out);
                }
                out.push_str(" END");
            }
            Self::Func { name, args, .. } => write_func_sql(name, args, table, enums, out),
        }
    }
}

/// Splits a `JSON_TEXT`/`JSON_EXTRACT` key argument into PostgreSQL `->`/`->>` steps when safe.
enum JsonPathStep<'a> {
    Keys(Vec<&'a str>),
    Expr(&'a IndexExpr),
}

fn json_path_segments(key: &IndexExpr) -> Option<JsonPathStep<'_>> {
    match key {
        IndexExpr::Literal(Value::Text(s)) => {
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
        IndexExpr::Literal(Value::Int16(_) | Value::Int32(_) | Value::Int64(_)) => {
            Some(JsonPathStep::Expr(key))
        }
        _ => None,
    }
}

fn write_json_path_ops(
    target: &IndexExpr,
    step: JsonPathStep<'_>,
    is_text: bool,
    table: &TableDef,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) {
    let final_op = if is_text { " ->> " } else { " -> " };
    match step {
        JsonPathStep::Expr(idx_expr) => {
            out.push('(');
            target.write_sql(table, enums, out);
            out.push_str(final_op);
            idx_expr.write_sql(table, enums, out);
            out.push(')');
        }
        JsonPathStep::Keys(segs) => {
            for _ in 0..segs.len() {
                out.push('(');
            }
            target.write_sql(table, enums, out);
            for (i, seg) in segs.iter().enumerate() {
                out.push_str(if i + 1 == segs.len() {
                    final_op
                } else {
                    " -> "
                });
                Value::text(seg).write_sql_literal_with_enums(out, enums);
                out.push(')');
            }
        }
    }
}

fn write_func_sql(
    name: &str,
    args: &[IndexExpr],
    table: &TableDef,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) {
    match (name, args) {
        ("CONCAT_OP", [a, b]) => write_infix_op(a, " || ", b, table, enums, out),
        ("IS_DISTINCT_FROM", [a, b]) => {
            write_infix_op(a, " IS DISTINCT FROM ", b, table, enums, out);
        }
        ("IS_NOT_DISTINCT_FROM", [a, b]) => {
            write_infix_op(a, " IS NOT DISTINCT FROM ", b, table, enums, out);
        }
        ("PG_IS_TRUE", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS TRUE)");
        }
        ("PG_IS_NOT_TRUE", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS NOT TRUE)");
        }
        ("PG_IS_FALSE", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS FALSE)");
        }
        ("PG_IS_NOT_FALSE", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS NOT FALSE)");
        }
        ("PG_IS_UNKNOWN", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS UNKNOWN)");
        }
        ("PG_IS_NOT_UNKNOWN", [a]) => {
            out.push('(');
            a.write_sql(table, enums, out);
            out.push_str(" IS NOT UNKNOWN)");
        }
        ("PG_BETWEEN", [e, lo, hi]) => {
            out.push('(');
            e.write_sql(table, enums, out);
            out.push_str(" BETWEEN ");
            lo.write_sql(table, enums, out);
            out.push_str(" AND ");
            hi.write_sql(table, enums, out);
            out.push(')');
        }
        ("PG_BETWEEN_SYMMETRIC", [e, lo, hi]) => {
            out.push('(');
            e.write_sql(table, enums, out);
            out.push_str(" BETWEEN SYMMETRIC ");
            lo.write_sql(table, enums, out);
            out.push_str(" AND ");
            hi.write_sql(table, enums, out);
            out.push(')');
        }
        ("PG_LIKE_ESCAPE", [subj, pat, esc]) => {
            out.push('(');
            subj.write_sql(table, enums, out);
            out.push_str(" LIKE ");
            pat.write_sql(table, enums, out);
            out.push_str(" ESCAPE ");
            esc.write_sql(table, enums, out);
            out.push(')');
        }
        ("PG_ILIKE_ESCAPE", [subj, pat, esc]) => {
            out.push('(');
            subj.write_sql(table, enums, out);
            out.push_str(" ILIKE ");
            pat.write_sql(table, enums, out);
            out.push_str(" ESCAPE ");
            esc.write_sql(table, enums, out);
            out.push(')');
        }
        ("PG_AT_TIME_ZONE", [v, tz]) => write_infix_op(v, " AT TIME ZONE ", tz, table, enums, out),
        ("JSON_FIELD", [a, b]) => write_infix_op(a, " -> ", b, table, enums, out),
        ("JSON_FIELD_TEXT", [a, b]) => write_infix_op(a, " ->> ", b, table, enums, out),
        ("JSON_EXTRACT", [a, b]) if json_path_segments(b).is_some() => {
            if let Some(step) = json_path_segments(b) {
                write_json_path_ops(a, step, false, table, enums, out);
            }
        }
        ("JSON_TEXT", [a, b]) if json_path_segments(b).is_some() => {
            if let Some(step) = json_path_segments(b) {
                write_json_path_ops(a, step, true, table, enums, out);
            }
        }
        ("JSONB_PATH_EXTRACT", [a, b]) => write_infix_op(a, " #> ", b, table, enums, out),
        ("JSONB_PATH_EXTRACT_TEXT", [a, b]) => write_infix_op(a, " #>> ", b, table, enums, out),
        ("JSONB_CONTAINS" | "ARRAY_CONTAINS", [a, b]) => {
            write_infix_op(a, " @> ", b, table, enums, out);
        }
        ("JSONB_CONTAINED" | "ARRAY_CONTAINED", [a, b]) => {
            write_infix_op(a, " <@ ", b, table, enums, out);
        }
        ("JSONB_EXISTS", [a, b]) => write_infix_op(a, " ? ", b, table, enums, out),
        ("JSONB_EXISTS_ANY", [a, b]) => write_infix_op(a, " ?| ", b, table, enums, out),
        ("JSONB_EXISTS_ALL", [a, b]) => write_infix_op(a, " ?& ", b, table, enums, out),
        ("JSONB_CONCAT", [a, b]) => write_infix_op(a, " || ", b, table, enums, out),
        ("JSONB_DELETE" | "JSONB_DELETE_IDX" | "JSONB_DELETE_ARRAY", [a, b]) => {
            write_infix_op(a, " - ", b, table, enums, out);
        }
        ("JSONB_DELETE_PATH", [a, b]) => write_infix_op(a, " #- ", b, table, enums, out),
        ("PG_REGEX_MATCH", [a, b]) => write_infix_op(a, " ~ ", b, table, enums, out),
        ("PG_REGEX_IMATCH", [a, b]) => write_infix_op(a, " ~* ", b, table, enums, out),
        ("PG_ARRAY", _) => {
            out.push_str("ARRAY[");
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                a.write_sql(table, enums, out);
            }
            out.push(']');
        }
        ("PG_ARRAY_INDEX", [arr, idx]) => {
            let needs_parens = !matches!(arr, IndexExpr::Column(_))
                && !matches!(arr, IndexExpr::Func { name, .. } if name == "PG_ARRAY_INDEX")
                && !arr.has_outer_parens();
            if needs_parens {
                out.push('(');
            }
            arr.write_sql(table, enums, out);
            if needs_parens {
                out.push(')');
            }
            out.push('[');
            idx.write_sql(table, enums, out);
            out.push(']');
        }
        ("BIT_AND", [a, b]) => write_infix_op(a, " & ", b, table, enums, out),
        ("BIT_OR", [a, b]) => write_infix_op(a, " | ", b, table, enums, out),
        ("BIT_XOR", [a, b]) => write_infix_op(a, " # ", b, table, enums, out),
        ("BIT_SHL", [a, b]) => write_infix_op(a, " << ", b, table, enums, out),
        ("BIT_SHR", [a, b]) => write_infix_op(a, " >> ", b, table, enums, out),
        ("BIT_NOT", [a]) => {
            out.push_str("(~ ");
            a.write_sql(table, enums, out);
            out.push(')');
        }
        ("EXTRACT", [field_expr @ IndexExpr::Literal(Value::Text(field)), src]) => {
            if is_simple_sql_ident(field) {
                out.push_str("EXTRACT(");
                out.push_str(field);
                out.push_str(" FROM ");
                src.write_sql(table, enums, out);
                out.push(')');
            } else {
                out.push_str("date_part(");
                field_expr.write_sql(table, enums, out);
                out.push_str(", ");
                src.write_sql(table, enums, out);
                out.push(')');
            }
        }
        ("POSITION", [needle, haystack]) => {
            out.push_str("POSITION(");
            needle.write_sql(table, enums, out);
            out.push_str(" IN ");
            haystack.write_sql(table, enums, out);
            out.push(')');
        }
        ("PG_ANY_EQ", [lhs, rhs]) => {
            out.push('(');
            lhs.write_sql(table, enums, out);
            out.push_str(" = ANY (");
            rhs.write_sql(table, enums, out);
            out.push_str("))");
        }
        (
            "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY",
            [IndexExpr::Literal(Value::Text(op)), lhs, rhs],
        ) => {
            let quant = if name == "PG_CMP_ALL_ARRAY" {
                "ALL"
            } else {
                "ANY"
            };
            out.push('(');
            lhs.write_sql(table, enums, out);
            out.push(' ');
            out.push_str(op);
            out.push(' ');
            out.push_str(quant);
            out.push_str(" (");
            rhs.write_sql(table, enums, out);
            out.push_str("))");
        }
        (
            "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST",
            [IndexExpr::Literal(Value::Text(op)), lhs, rest @ ..],
        ) if !rest.is_empty() => {
            let quant = if name == "PG_CMP_ALL_LIST" {
                "ALL"
            } else {
                "ANY"
            };
            out.push('(');
            lhs.write_sql(table, enums, out);
            out.push(' ');
            out.push_str(op);
            out.push(' ');
            out.push_str(quant);
            out.push_str(" (ARRAY[");
            for (i, item) in rest.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                item.write_sql(table, enums, out);
            }
            out.push_str("]))");
        }
        ("PG_IN_LIST", [subj, rest @ ..]) if !rest.is_empty() => {
            out.push('(');
            subj.write_sql(table, enums, out);
            out.push_str(" IN (");
            for (i, item) in rest.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                item.write_sql(table, enums, out);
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
                a.write_sql(table, enums, out);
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
    a: &IndexExpr,
    op: &str,
    b: &IndexExpr,
    table: &TableDef,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) {
    out.push('(');
    a.write_sql(table, enums, out);
    out.push_str(op);
    b.write_sql(table, enums, out);
    out.push(')');
}

fn write_cast_target_sql_with_enums(
    target: &CastTarget,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) {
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

/// Sorted list of unconditionally `IMMUTABLE` scalar functions permitted in index expressions
/// and partial predicates (`docs/internals/indexes-and-segments.md`, matching PostgreSQL 19 `pg_proc.dat`).
///
/// Conditionally immutable temporal functions (`DATE_BIN`, `DATE_TRUNC`, `DATE_PART`, `EXTRACT`,
/// `PG_AT_TIME_ZONE`, `TO_TIMESTAMP`) are checked with their argument types by
/// [`is_immutable_index_func`].
pub const IMMUTABLE_INDEX_FUNCS: [&str; 124] = [
    "ABS",
    "ARRAY_APPEND",
    "ARRAY_CAT",
    "ARRAY_CONTAINED",
    "ARRAY_CONTAINS",
    "ARRAY_LENGTH",
    "ARRAY_LOWER",
    "ARRAY_NDIMS",
    "ARRAY_POSITION",
    "ARRAY_PREPEND",
    "ARRAY_UPPER",
    "ASCII",
    "BIT_AND",
    "BIT_NOT",
    "BIT_OR",
    "BIT_SHL",
    "BIT_SHR",
    "BIT_XOR",
    "BTRIM",
    "CARDINALITY",
    "CEIL",
    "CEILING",
    "CHARACTER_LENGTH",
    "CHAR_LENGTH",
    "CHR",
    "COALESCE",
    "CONCAT_OP",
    "DECODE",
    "ENCODE",
    "EXP",
    "FLOOR",
    "GREATEST",
    "INITCAP",
    "IS_DISTINCT_FROM",
    "IS_NOT_DISTINCT_FROM",
    "JSONB_ARRAY_LENGTH",
    "JSONB_CONCAT",
    "JSONB_CONTAINED",
    "JSONB_CONTAINS",
    "JSONB_DELETE",
    "JSONB_DELETE_ARRAY",
    "JSONB_DELETE_IDX",
    "JSONB_DELETE_PATH",
    "JSONB_EXISTS",
    "JSONB_EXISTS_ALL",
    "JSONB_EXISTS_ANY",
    "JSONB_EXTRACT_PATH",
    "JSONB_EXTRACT_PATH_TEXT",
    "JSONB_PATH_EXTRACT",
    "JSONB_PATH_EXTRACT_TEXT",
    "JSONB_SET",
    "JSONB_STRIP_NULLS",
    "JSONB_TYPEOF",
    "JSON_ARRAY_LENGTH",
    "JSON_BOOL",
    "JSON_EXTRACT",
    "JSON_EXTRACT_PATH",
    "JSON_EXTRACT_PATH_TEXT",
    "JSON_FIELD",
    "JSON_FIELD_TEXT",
    "JSON_FLOAT",
    "JSON_INT",
    "JSON_STRIP_NULLS",
    "JSON_TEXT",
    "JSON_TYPEOF",
    "JUSTIFY_DAYS",
    "JUSTIFY_HOURS",
    "JUSTIFY_INTERVAL",
    "LEAST",
    "LEFT",
    "LENGTH",
    "LN",
    "LOWER",
    "LPAD",
    "LTRIM",
    "MAKE_DATE",
    "MAKE_INTERVAL",
    "MAKE_TIME",
    "MD5",
    "MOD",
    "NULLIF",
    "OCTET_LENGTH",
    "PG_ANY_EQ",
    "PG_ARRAY",
    "PG_ARRAY_INDEX",
    "PG_BETWEEN",
    "PG_BETWEEN_SYMMETRIC",
    "PG_CMP_ALL_ARRAY",
    "PG_CMP_ALL_LIST",
    "PG_CMP_ANY_ARRAY",
    "PG_CMP_ANY_LIST",
    "PG_ILIKE_ESCAPE",
    "PG_IN_LIST",
    "PG_IS_FALSE",
    "PG_IS_NOT_FALSE",
    "PG_IS_NOT_TRUE",
    "PG_IS_NOT_UNKNOWN",
    "PG_IS_TRUE",
    "PG_IS_UNKNOWN",
    "PG_LIKE_ESCAPE",
    "PG_REGEX_IMATCH",
    "PG_REGEX_MATCH",
    "POSITION",
    "POW",
    "POWER",
    "QUOTE_IDENT",
    "REGEXP_MATCH",
    "REGEXP_REPLACE",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "ROUND",
    "RPAD",
    "RTRIM",
    "SPLIT_PART",
    "SQRT",
    "STRING_TO_ARRAY",
    "STRPOS",
    "SUBSTR",
    "SUBSTRING",
    "TRANSLATE",
    "TRIM",
    "UPPER",
];

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for scalar functions inside index expressions
/// and partial predicates (`docs/internals/indexes-and-segments.md`).
#[must_use]
pub fn is_immutable_index_func(name: &str, arg_types: &[Option<DataType>]) -> bool {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "DATE_BIN" => matches!(
            arg_types,
            [_, Some(src), Some(origin)] if src.is_immutable_date_bin_pair(*origin)
        ),
        "DATE_TRUNC" => match arg_types {
            [_, Some(dt)] => dt.is_immutable_date_trunc_arg(),
            [_, Some(DataType::Timestamptz), _] => true,
            _ => false,
        },
        "DATE_PART" | "EXTRACT" => matches!(
            arg_types,
            [_, Some(dt)] if dt.is_immutable_extract_arg()
        ),
        "PG_AT_TIME_ZONE" => matches!(
            arg_types,
            [Some(dt), _] if dt.is_immutable_at_time_zone_arg()
        ),
        "TO_TIMESTAMP" => matches!(
            arg_types,
            [Some(dt)] if dt.is_numeric()
        ),
        _ => IMMUTABLE_INDEX_FUNCS.binary_search(&upper.as_str()).is_ok(),
    }
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for `CAST` inside index expressions and
/// partial predicates (`docs/internals/indexes-and-segments.md`).
///
/// Rejects casts that depend on session `TimeZone` (converting to/from `TIMESTAMPTZ`), `DateStyle`
/// (temporal <-> `TEXT`), or mutable `EnumDef` labels (`ENUM` <-> `TEXT`).
#[must_use]
pub fn is_immutable_index_cast(from: Option<DataType>, target: &CastTarget) -> bool {
    if matches!(target, CastTarget::UnboundedNumeric) {
        return from.is_none_or(DataType::is_immutable_numeric_cast_source);
    }
    let target_dt = target.output_data_type();
    let Some(src) = from else {
        return !matches!(target_dt, DataType::Enum(_));
    };
    src.is_immutable_cast_to(target_dt)
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for binary comparisons inside index
/// expressions and partial predicates (`docs/internals/indexes-and-segments.md`).
#[must_use]
pub const fn is_immutable_index_cmp(lhs: Option<DataType>, rhs: Option<DataType>) -> bool {
    match (lhs, rhs) {
        (Some(a), Some(b)) => !a.is_tz_dependent_cmp_with(b),
        _ => true,
    }
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for binary arithmetic inside index
/// expressions and partial predicates (`docs/internals/indexes-and-segments.md`).
#[must_use]
pub const fn is_immutable_index_arith(lhs: Option<DataType>, rhs: Option<DataType>) -> bool {
    match (lhs, rhs) {
        (Some(a), Some(b)) => !a.is_tz_dependent_arith_with(b),
        _ => true,
    }
}
