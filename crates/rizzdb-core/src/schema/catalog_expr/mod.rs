//! Unified `#![no_std]` ID-bound expression IR for ordered expression/partial indexes,
//! `CHECK` constraints, and column `DEFAULT` expressions
//! (`docs/internals/indexes-and-segments.md`, `docs/internals/mvcc-and-transactions.md`).
//!
//! Kept `#![no_std]` + `alloc` in `rizzdb-core` so catalog metadata, WAL codecs, pure and
//! catalog-aware evaluators (`rizzdb-funcs::{index_eval, catalog_eval}`), the SQL binder, and
//! the planner share one canonical ID-bound representation without persisting raw SQL strings or
//! leaking SQL parsing into Layer 0 (`ADR-0058`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

mod format;

use alloc::collections::BTreeSet;

use crate::ast::CmpOp;
use crate::error::{Error, Result, SchemaErrorKind};
use crate::ids::{ColumnId, EnumTypeId, SequenceId};
use crate::scalar_op::BuiltinScalarOp;
use crate::semantics::CastTarget;
use crate::types::{DataType, NumericOp};
use crate::value::Value;

pub use format::CatalogDeparseCtx;

use super::TableDef;

/// Maximum nesting depth of a persisted [`CatalogExpr`].
pub const MAX_CATALOG_EXPR_DEPTH: usize = 64;

/// Maximum node count of a single persisted [`CatalogExpr`].
pub const MAX_CATALOG_EXPR_NODES: usize = 256;

/// Alias for [`MAX_CATALOG_EXPR_DEPTH`] preserved for index-expression callers.
pub const MAX_INDEX_EXPR_DEPTH: usize = MAX_CATALOG_EXPR_DEPTH;

/// Alias for [`MAX_CATALOG_EXPR_NODES`] preserved for index-expression callers.
pub const MAX_INDEX_EXPR_NODES: usize = MAX_CATALOG_EXPR_NODES;

/// Compatibility alias for [`CatalogExpr`] used by ordered expression and partial indexes.
pub type IndexExpr = CatalogExpr;

/// Validation context governing which [`CatalogExpr`] nodes and function volatilities are legal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExprContext {
    /// Ordered expression index key or partial-index `WHERE` predicate: allows `Column`,
    /// requires `IMMUTABLE` (rejects volatile/catalog functions, `RowCompare`, `RowInList`,
    /// `SequenceRef`).
    Index,
    /// Table `CHECK (...)` constraint: allows `Column`, `STABLE`/`VOLATILE` scalar functions,
    /// `RowCompare`, `RowInList`, catalog functions, and `SequenceRef`.
    Check,
    /// Column `DEFAULT <expr>`: forbids `Column`, allows `STABLE`/`VOLATILE` scalar functions,
    /// `RowCompare`, `RowInList`, catalog functions, and `SequenceRef`.
    Default,
}

impl ExprContext {
    #[inline]
    const fn label(self) -> &'static str {
        match self {
            Self::Index => "index expression",
            Self::Check => "CHECK constraint expression",
            Self::Default => "column DEFAULT expression",
        }
    }
}

/// Binary arithmetic operator inside a [`CatalogExpr`] (`docs/internals/indexes-and-segments.md`).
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

/// ID-bound scalar expression IR persisted in catalog metadata for ordered index keys/predicates,
/// table `CHECK` constraints, and column `DEFAULT` expressions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogExpr {
    /// Reference to a table column by durable [`ColumnId`] (tag `0`).
    Column(ColumnId),
    /// Constant literal value (tag `1`; enum literals bind `EnumTypeId` + `sort_order`).
    Literal(Value),
    /// Explicit or implicit SQL `CAST(expr AS target)` (tag `2`).
    Cast {
        /// Inner expression.
        expr: Box<CatalogExpr>,
        /// Target type (and optional bound).
        target: CastTarget,
    },
    /// Unary numeric negation (`-expr`, tag `3`).
    Neg(Box<CatalogExpr>),
    /// Binary arithmetic (`+`, `-`, `*`, `/`, `%`, tag `4`).
    BinOp {
        /// Arithmetic operator.
        op: IndexArithOp,
        /// Left operand.
        lhs: Box<CatalogExpr>,
        /// Right operand.
        rhs: Box<CatalogExpr>,
        /// Optional resolved result type (preserves exact decimal division scale).
        result_type: Option<DataType>,
    },
    /// Binary comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`, tag `5`).
    Cmp {
        /// Comparison operator.
        op: CmpOp,
        /// Left operand.
        lhs: Box<CatalogExpr>,
        /// Right operand.
        rhs: Box<CatalogExpr>,
    },
    /// Logical conjunction (`AND`, tag `6`).
    And(Box<CatalogExpr>, Box<CatalogExpr>),
    /// Logical disjunction (`OR`, tag `7`).
    Or(Box<CatalogExpr>, Box<CatalogExpr>),
    /// Logical negation (`NOT`, tag `8`).
    Not(Box<CatalogExpr>),
    /// `expr IS NULL` (tag `9`).
    IsNull(Box<CatalogExpr>),
    /// `expr [NOT] LIKE pattern` (tag `10`).
    Like {
        /// Subject expression.
        expr: Box<CatalogExpr>,
        /// Pattern expression.
        pattern: Box<CatalogExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// `expr [NOT] IN (v1, v2, ...)` (tag `11`).
    InList {
        /// Subject expression.
        expr: Box<CatalogExpr>,
        /// Constant list items.
        values: Vec<Value>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Searched or simple `CASE ... WHEN ... THEN ... [ELSE ...] END` (tag `12`).
    Case {
        /// Simple `CASE operand` expression, or `None` for searched `CASE`.
        operand: Option<Box<CatalogExpr>>,
        /// `(when, then)` pairs.
        branches: Vec<(CatalogExpr, CatalogExpr)>,
        /// Optional `ELSE` expression.
        else_expr: Option<Box<CatalogExpr>>,
    },
    /// Call to a built-in scalar or catalog function ([`BuiltinScalarOp`], tag `13`).
    Func {
        /// Typed built-in scalar operation.
        op: BuiltinScalarOp,
        /// Argument expressions.
        args: Vec<CatalogExpr>,
        /// Optional resolved result type (used for array constructors/subscripts).
        result_type: Option<DataType>,
    },
    /// Tuple/row comparison `(a, b) op (c, d)` (tag `14`).
    RowCompare {
        /// Comparison operator.
        op: CmpOp,
        /// Left tuple elements.
        lhs: Vec<CatalogExpr>,
        /// Right tuple elements.
        rhs: Vec<CatalogExpr>,
    },
    /// Tuple/row membership `(a, b) [NOT] IN ((c, d), ...)` (tag `15`).
    RowInList {
        /// Left tuple elements.
        lhs: Vec<CatalogExpr>,
        /// Candidate tuple rows.
        rows: Vec<Vec<CatalogExpr>>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// ID-bound reference to a persisted sequence (`regclass`, tag `16`).
    SequenceRef(SequenceId),
}

/// Drops [`CatalogExpr`] iteratively to avoid thread-stack overflow on deep expression trees.
impl Drop for CatalogExpr {
    fn drop(&mut self) {
        fn push_children(e: &mut CatalogExpr, stack: &mut Vec<CatalogExpr>) {
            let take = |slot: &mut CatalogExpr| {
                core::mem::replace(slot, CatalogExpr::Literal(Value::Null))
            };
            match e {
                CatalogExpr::Column(_) | CatalogExpr::Literal(_) | CatalogExpr::SequenceRef(_) => {}
                CatalogExpr::Cast { expr, .. }
                | CatalogExpr::Neg(expr)
                | CatalogExpr::Not(expr)
                | CatalogExpr::IsNull(expr)
                | CatalogExpr::InList { expr, .. } => {
                    stack.push(take(expr));
                }
                CatalogExpr::BinOp { lhs, rhs, .. }
                | CatalogExpr::Cmp { lhs, rhs, .. }
                | CatalogExpr::And(lhs, rhs)
                | CatalogExpr::Or(lhs, rhs) => {
                    stack.push(take(lhs));
                    stack.push(take(rhs));
                }
                CatalogExpr::Like { expr, pattern, .. } => {
                    stack.push(take(expr));
                    stack.push(take(pattern));
                }
                CatalogExpr::Case {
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
                CatalogExpr::Func { args, .. } => {
                    stack.extend(core::mem::take(args));
                }
                CatalogExpr::RowCompare { lhs, rhs, .. } => {
                    stack.extend(core::mem::take(lhs));
                    stack.extend(core::mem::take(rhs));
                }
                CatalogExpr::RowInList { lhs, rows, .. } => {
                    stack.extend(core::mem::take(lhs));
                    for row in core::mem::take(rows) {
                        stack.extend(row);
                    }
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

/// One key element of an ordered index (`docs/internals/indexes-and-segments.md`): either a plain
/// column reference (including normalized `(col)`) or a compiled immutable expression with its
/// resolved ordered-index [`DataType`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexKey {
    /// Plain column reference.
    Column(ColumnId),
    /// Expression key with its resolved result type.
    Expr {
        /// Compiled expression.
        expr: CatalogExpr,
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

    /// Appends every [`EnumTypeId`] referenced by this key into `out`.
    pub fn collect_enum_ids(&self, out: &mut BTreeSet<EnumTypeId>) {
        match self {
            Self::Column(_) => {}
            Self::Expr { expr, data_type } => {
                if let Some(id) = data_type.enum_type_id() {
                    out.insert(id);
                }
                expr.collect_enum_ids(out);
            }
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
                .map(|col| crate::sql_ident::quote_sql_ident_if_needed(&col.name))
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
    /// resolving user-defined `ENUM` literals via `enums`.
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
                .map(|col| crate::sql_ident::quote_sql_ident_if_needed(&col.name))
                .unwrap_or_else(|| format!("col_{}", c.get())),
            Self::Expr { expr, .. } => expr.format_sql_with_enums(table, enums),
        }
    }
}

fn collect_value_enums(v: &Value, out: &mut BTreeSet<EnumTypeId>) {
    match v {
        Value::Enum(ev) => {
            out.insert(ev.type_id);
        }
        Value::Array(arr) => {
            if let Some(id) = arr.enum_type_id() {
                out.insert(id);
            }
        }
        _ => {}
    }
}

fn collect_cast_target_enums(target: &CastTarget, out: &mut BTreeSet<EnumTypeId>) {
    match target {
        CastTarget::Scalar { data_type, .. } => {
            if let Some(id) = data_type.enum_type_id() {
                out.insert(id);
            }
        }
        CastTarget::UnboundedNumeric => {}
        CastTarget::Array(inner) => collect_cast_target_enums(inner, out),
    }
}

impl CatalogExpr {
    /// Appends every [`ColumnId`] referenced by `self` into `out`.
    pub fn collect_columns(&self, out: &mut BTreeSet<ColumnId>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::Column(c) => {
                    out.insert(*c);
                }
                Self::Literal(_) | Self::SequenceRef(_) => {}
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
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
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

    /// Whether `self` references column `col`.
    #[must_use]
    pub fn references_column(&self, col: ColumnId) -> bool {
        let mut cols = BTreeSet::new();
        self.collect_columns(&mut cols);
        cols.contains(&col)
    }

    /// Appends every [`SequenceId`] referenced by `self` into `out`.
    pub fn collect_sequences(&self, out: &mut BTreeSet<SequenceId>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::SequenceRef(id) => {
                    out.insert(*id);
                }
                Self::Column(_) | Self::Literal(_) => {}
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
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
            }
        }
    }

    /// Whether `self` references sequence `seq_id`.
    #[must_use]
    pub fn references_sequence(&self, seq_id: SequenceId) -> bool {
        let mut seqs = BTreeSet::new();
        self.collect_sequences(&mut seqs);
        seqs.contains(&seq_id)
    }

    /// Appends every [`EnumTypeId`] referenced anywhere inside `self` (enum literals, enum arrays,
    /// cast targets, `IN` lists, and resolved result types) into `out`.
    pub fn collect_enum_ids(&self, out: &mut BTreeSet<EnumTypeId>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::Column(_) | Self::SequenceRef(_) => {}
                Self::Literal(v) => collect_value_enums(v, out),
                Self::Cast { expr, target } => {
                    collect_cast_target_enums(target, out);
                    stack.push(expr);
                }
                Self::Neg(expr) | Self::Not(expr) | Self::IsNull(expr) => stack.push(expr),
                Self::BinOp {
                    lhs,
                    rhs,
                    result_type,
                    ..
                } => {
                    if let Some(id) = result_type.and_then(DataType::enum_type_id) {
                        out.insert(id);
                    }
                    stack.push(rhs);
                    stack.push(lhs);
                }
                Self::Cmp { lhs, rhs, .. } | Self::And(lhs, rhs) | Self::Or(lhs, rhs) => {
                    stack.push(rhs);
                    stack.push(lhs);
                }
                Self::Like { expr, pattern, .. } => {
                    stack.push(pattern);
                    stack.push(expr);
                }
                Self::InList { expr, values, .. } => {
                    for v in values {
                        collect_value_enums(v, out);
                    }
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
                Self::Func {
                    args, result_type, ..
                } => {
                    if let Some(id) = result_type.and_then(DataType::enum_type_id) {
                        out.insert(id);
                    }
                    for a in args.iter().rev() {
                        stack.push(a);
                    }
                }
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
            }
        }
    }

    /// Whether `self` calls any `VOLATILE` or catalog function (e.g. `nextval`, `random`,
    /// `gen_random_uuid`, `pg_regclass`).
    #[must_use]
    pub fn has_volatile_or_catalog_func(&self) -> bool {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::SequenceRef(_) => return true,
                Self::Column(_) | Self::Literal(_) => {}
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
                Self::Func { op, args, .. } => {
                    if op.is_volatile() || op.is_catalog_func() {
                        return true;
                    }
                    for a in args.iter().rev() {
                        stack.push(a);
                    }
                }
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
            }
        }
        false
    }

    /// Remaps every staged [`SequenceId`] embedded inside `self` to its dense committed ID.
    pub fn remap_staged_ids(&mut self, base_sequence_count: u32) -> Option<()> {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::SequenceRef(id) => {
                    *id = id.remap_staged(base_sequence_count)?;
                }
                Self::Column(_) | Self::Literal(_) => {}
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
                    if let Some(el) = else_expr.as_deref_mut() {
                        stack.push(el);
                    }
                    for (w, t) in branches.iter_mut().rev() {
                        stack.push(t);
                        stack.push(w);
                    }
                    if let Some(op) = operand.as_deref_mut() {
                        stack.push(op);
                    }
                }
                Self::Func { args, .. } => {
                    for a in args.iter_mut().rev() {
                        stack.push(a);
                    }
                }
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter_mut().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter_mut().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter_mut().rev() {
                        for e in row.iter_mut().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter_mut().rev() {
                        stack.push(e);
                    }
                }
            }
        }
        Some(())
    }

    /// Remaps every referenced [`ColumnId`] through `map`; returns `None` if any referenced
    /// column maps to `None`.
    #[must_use]
    pub fn remap_columns(&self, map: &[Option<ColumnId>]) -> Option<Self> {
        match self {
            Self::Column(c) => map.get(c.index()).copied().flatten().map(Self::Column),
            Self::Literal(v) => Some(Self::Literal(v.clone())),
            Self::SequenceRef(id) => Some(Self::SequenceRef(*id)),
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
                op,
                args,
                result_type,
            } => {
                let mut new_args = Vec::with_capacity(args.len());
                for a in args {
                    new_args.push(a.remap_columns(map)?);
                }
                Some(Self::Func {
                    op: *op,
                    args: new_args,
                    result_type: *result_type,
                })
            }
            Self::RowCompare { op, lhs, rhs } => {
                let mut nl = Vec::with_capacity(lhs.len());
                for e in lhs {
                    nl.push(e.remap_columns(map)?);
                }
                let mut nr = Vec::with_capacity(rhs.len());
                for e in rhs {
                    nr.push(e.remap_columns(map)?);
                }
                Some(Self::RowCompare {
                    op: *op,
                    lhs: nl,
                    rhs: nr,
                })
            }
            Self::RowInList { lhs, rows, negated } => {
                let mut nl = Vec::with_capacity(lhs.len());
                for e in lhs {
                    nl.push(e.remap_columns(map)?);
                }
                let mut nrows = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut nr = Vec::with_capacity(row.len());
                    for e in row {
                        nr.push(e.remap_columns(map)?);
                    }
                    nrows.push(nr);
                }
                Some(Self::RowInList {
                    lhs: nl,
                    rows: nrows,
                    negated: *negated,
                })
            }
        }
    }

    /// Best-effort static [`DataType`] of `self` given table column types indexed by
    /// `ColumnId::index()` (used by scalar array evaluation for static `has_array_arg` parity).
    #[must_use]
    pub fn static_data_type(&self, col_types: &[DataType]) -> Option<DataType> {
        match self {
            Self::Column(c) => col_types.get(c.index()).copied(),
            Self::Literal(v) => DataType::of_literal(v),
            Self::SequenceRef(_) => Some(DataType::Int64),
            Self::Cast { target, .. } => match target {
                CastTarget::UnboundedNumeric => None,
                other => Some(other.output_data_type()),
            },
            Self::Neg(inner) => inner.static_data_type(col_types),
            Self::BinOp { result_type, .. } => *result_type,
            Self::Cmp { .. }
            | Self::And(_, _)
            | Self::Or(_, _)
            | Self::Not(_)
            | Self::IsNull(_)
            | Self::Like { .. }
            | Self::InList { .. }
            | Self::RowCompare { .. }
            | Self::RowInList { .. } => Some(DataType::Bool),
            Self::Case {
                branches,
                else_expr,
                ..
            } => branches
                .iter()
                .find_map(|(_, t)| t.static_data_type(col_types))
                .or_else(|| {
                    else_expr
                        .as_deref()
                        .and_then(|e| e.static_data_type(col_types))
                }),
            Self::Func { result_type, .. } => *result_type,
        }
    }

    /// Conservative serialized-size estimate in bytes used to enforce
    /// [`crate::MAX_CONSTRAINT_EXPR_BYTES`] and [`crate::MAX_TABLE_CONSTRAINT_EXPR_BYTES`].
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let mut total = 0usize;
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            total = total.saturating_add(4);
            match node {
                Self::Column(_) | Self::SequenceRef(_) => {}
                Self::Literal(v) => {
                    total = total.saturating_add(v.evolved_default_bytes());
                }
                Self::Cast { expr, .. }
                | Self::Neg(expr)
                | Self::Not(expr)
                | Self::IsNull(expr) => stack.push(expr),
                Self::InList { expr, values, .. } => {
                    for v in values {
                        total = total.saturating_add(1 + v.evolved_default_bytes());
                    }
                    stack.push(expr);
                }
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
                Self::Func { op, args, .. } => {
                    total = total.saturating_add(op.as_str().len());
                    for a in args.iter().rev() {
                        stack.push(a);
                    }
                }
                Self::RowCompare { lhs, rhs, .. } => {
                    for e in rhs.iter().rev() {
                        stack.push(e);
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push(e);
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push(e);
                    }
                }
            }
        }
        total
    }

    /// Validates depth, node count, and index-expression invariants against `table`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` if depth/node limits are exceeded, a function is volatile or disallowed in
    /// indexes, or a column is out of range or dropped.
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        self.validate_in_context(ExprContext::Index, Some(table))
    }

    /// Validates depth, node count, and context-specific invariants (`Index`, `Check`, `Default`).
    ///
    /// # Errors
    ///
    /// `InvalidSchema` if depth/node limits are exceeded, a disallowed node appears for `ctx`, or
    /// a referenced column is out of range or dropped.
    pub fn validate_in_context(&self, ctx: ExprContext, table: Option<&TableDef>) -> Result<()> {
        let label = ctx.label();
        let mut nodes = 0usize;
        let mut stack = vec![(self, 1usize)];
        while let Some((node, depth)) = stack.pop() {
            nodes += 1;
            if depth > MAX_CATALOG_EXPR_DEPTH {
                return Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!("{label} exceeds maximum depth {MAX_CATALOG_EXPR_DEPTH}"),
                });
            }
            if nodes > MAX_CATALOG_EXPR_NODES {
                return Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!("{label} exceeds maximum node count {MAX_CATALOG_EXPR_NODES}"),
                });
            }
            match node {
                Self::Column(c) => {
                    if ctx == ExprContext::Default {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidDefinition,
                            message: "column references are not allowed in DEFAULT expressions"
                                .to_owned(),
                        });
                    }
                    if let Some(t) = table {
                        if c.index() >= t.columns.len() {
                            return Err(Error::InvalidSchema {
                                kind: SchemaErrorKind::InvalidDefinition,
                                message: format!("{label} column out of range"),
                            });
                        }
                        if t.is_dropped(*c) {
                            return Err(Error::InvalidSchema {
                                kind: SchemaErrorKind::InvalidDefinition,
                                message: format!("{label} column is dropped"),
                            });
                        }
                    }
                }
                Self::Literal(_) => {}
                Self::SequenceRef(_) => {
                    if ctx == ExprContext::Index {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidObjectDefinition,
                            message: "sequence references are not allowed in index expression"
                                .to_owned(),
                        });
                    }
                }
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
                Self::Func { op, args, .. } => {
                    if ctx == ExprContext::Index && (op.is_volatile() || op.is_catalog_func()) {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidObjectDefinition,
                            message: format!(
                                "volatile function {} is not allowed in index expression",
                                op.as_str()
                            ),
                        });
                    }
                    for a in args.iter().rev() {
                        stack.push((a, depth + 1));
                    }
                }
                Self::RowCompare { lhs, rhs, .. } => {
                    if ctx == ExprContext::Index {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidObjectDefinition,
                            message: "row expressions are not supported in index expression"
                                .to_owned(),
                        });
                    }
                    if lhs.is_empty() || lhs.len() != rhs.len() {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidDefinition,
                            message: format!("{label} row comparison arity mismatch"),
                        });
                    }
                    for e in rhs.iter().rev() {
                        stack.push((e, depth + 1));
                    }
                    for e in lhs.iter().rev() {
                        stack.push((e, depth + 1));
                    }
                }
                Self::RowInList { lhs, rows, .. } => {
                    if ctx == ExprContext::Index {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidObjectDefinition,
                            message: "row expressions are not supported in index expression"
                                .to_owned(),
                        });
                    }
                    if lhs.is_empty() || rows.iter().any(|r| r.len() != lhs.len()) {
                        return Err(Error::InvalidSchema {
                            kind: SchemaErrorKind::InvalidDefinition,
                            message: format!("{label} row IN list arity mismatch"),
                        });
                    }
                    for row in rows.iter().rev() {
                        for e in row.iter().rev() {
                            stack.push((e, depth + 1));
                        }
                    }
                    for e in lhs.iter().rev() {
                        stack.push((e, depth + 1));
                    }
                }
            }
        }
        Ok(())
    }
}
