//! Unified typed SQL intermediate representation (`BoundSelect`, `TypedExpr`) and scope-aware
//! [`SqlBinder`] (`ADR-0062`).
//!
//! Replaces ad-hoc string column resolution and duplicated type-inference passes across `describe`,
//! `binder`, `expr_eval`, `vec_expr`, and `subquery` with one integer-indexed (`ScopeId`,
//! `SlotId`, `ColumnBinding`) frontend representation.

use std::collections::HashMap;
use std::sync::Arc;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::{
    BinaryTypeCoercer, CastTarget, ColumnId, DataType, Error, Result, TableDef, TableId, Value,
    ViewDep,
};

use crate::CatalogLookup;
use crate::parser::{
    ColRef, InValueSet, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlArithOp, SqlExpr,
    SqlWindowFrame, SqlWindowFrameBound, SqlWindowOver, SqlWindowSpec, TableRef,
};

/// Join semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// Inner equijoin / theta-join.
    Inner,
    /// Left outer join.
    Left,
    /// Right outer join.
    Right,
    /// Full outer join.
    Full,
    /// Left semi-join (left rows that match at least one right row).
    Semi,
    /// Left anti-join (left rows that match no right row).
    Anti,
}

impl std::fmt::Display for JoinKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inner => f.write_str("Inner"),
            Self::Left => f.write_str("Left"),
            Self::Right => f.write_str("Right"),
            Self::Full => f.write_str("Full"),
            Self::Semi => f.write_str("Semi"),
            Self::Anti => f.write_str("Anti"),
        }
    }
}

/// Set-operation kind combining two `SELECT` branches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOp {
    /// `UNION [ALL]`.
    Union,
    /// `INTERSECT [ALL]`.
    Intersect,
    /// `EXCEPT [ALL]`.
    Except,
}

impl std::fmt::Display for SetOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Union => f.write_str("UNION"),
            Self::Intersect => f.write_str("INTERSECT"),
            Self::Except => f.write_str("EXCEPT"),
        }
    }
}

/// Logical scope identifier allocated monotonically by [`SqlBinder`] within a bound query tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u32);

/// Positional column slot within a scope or materialized row tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotId(pub usize);

/// Bound column coordinate resolving a [`ColRef`] to an integer `(scope, slot, depth, data_type)`.
///
/// `depth == 0` references the active query scope; `depth > 0` references an enclosing outer scope
/// for correlated subqueries without synthetic string aliases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColumnBinding {
    /// Scope that owns this column slot.
    pub scope: ScopeId,
    /// Positional slot within `scope`'s input schema.
    pub slot: SlotId,
    /// Lexical nesting depth (`0` = local scope, `1` = immediate parent query, ...).
    pub depth: u16,
    /// Static SQL [`DataType`] of the column.
    pub data_type: DataType,
}

/// Tri-state static SQL expression type tracked on every [`TypedExpr`] node.
///
/// Distinguishing untyped `NULL` from genuinely `Unknown` (e.g. an unconstrained `$N` parameter or
/// opaque function) prevents `TypeCoercion` from inserting speculative casts over unknown branches
/// while allowing `NULL` literals to unify cleanly with typed sibling branches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExprType {
    /// Statically known concrete SQL type.
    Known(DataType),
    /// Untyped SQL `NULL` literal.
    Null,
    /// Statically unknown type (unconstrained parameter, opaque function, or unresolved node).
    Unknown,
}

impl ExprType {
    /// Returns the concrete [`DataType`] when [`Self::Known`], or `None` for `Null`/`Unknown`.
    #[inline]
    #[must_use]
    pub const fn as_data_type(self) -> Option<DataType> {
        match self {
            Self::Known(dt) => Some(dt),
            Self::Null | Self::Unknown => None,
        }
    }

    /// Infers the [`ExprType`] of a constant [`Value`].
    #[inline]
    #[must_use]
    pub fn of_value(v: &Value) -> Self {
        if *v == Value::Null {
            return Self::Null;
        }
        DataType::of_literal(v).map_or(Self::Unknown, Self::Known)
    }

    /// Strict tri-state common-type fold for `TypeCoercion`: ignores `Null`, aborts to `Unknown`
    /// on any `Unknown` or incompatible pair, and widens concrete types via
    /// [`BinaryTypeCoercer::common_type`].
    #[must_use]
    pub fn fold_common(iter: impl IntoIterator<Item = Self>) -> Self {
        let mut acc: Option<DataType> = None;
        for item in iter {
            match item {
                Self::Null => {}
                Self::Unknown => return Self::Unknown,
                Self::Known(dt) => match acc {
                    None => acc = Some(dt),
                    Some(prev) => match BinaryTypeCoercer::common_type(prev, dt) {
                        Some(common) => acc = Some(common),
                        None => return Self::Unknown,
                    },
                },
            }
        }
        acc.map_or(Self::Null, Self::Known)
    }

    /// Permissive common-type fold for metadata description (`DESCRIBE`): ignores `Null` and
    /// `Unknown` items so `CASE WHEN cond THEN 1.5 ELSE $1 END` still reports `Float64`.
    #[must_use]
    pub fn fold_known_only(iter: impl IntoIterator<Item = Self>) -> Option<DataType> {
        rizzdb_core::select_common_type_opt(iter.into_iter().map(Self::as_data_type))
    }
}

/// Output [`DataType`] of an aggregate function `func` over an optional input expression type.
#[must_use]
pub fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => input
            .and_then(DataType::avg_type)
            .unwrap_or(DataType::Float64),
        AggFunc::Sum | AggFunc::SumDistinct => input
            .and_then(DataType::sum_type)
            .unwrap_or(DataType::Int64),
        AggFunc::Min | AggFunc::Max => input.unwrap_or(DataType::Int64),
        AggFunc::BoolAnd | AggFunc::BoolOr => DataType::Bool,
        AggFunc::ArrayAgg | AggFunc::ArrayAggDistinct => input
            .and_then(DataType::array_of)
            .unwrap_or(DataType::Array(rizzdb_core::ArrayElemType::Text)),
        AggFunc::StringAgg | AggFunc::StringAggDistinct => DataType::Text,
    }
}

/// One column entry inside a [`BindScope`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeEntry {
    /// Table name or alias qualifying this column (`None` for unqualified synthetic scopes).
    pub qualifier: Option<String>,
    /// Column name.
    pub name: String,
    /// Integer slot coordinate and static type.
    pub binding: ColumnBinding,
    /// `true` for the shadowed side of a `NATURAL JOIN` common column, hidden from `SELECT *` and
    /// unqualified column lookups (still reachable when table-qualified).
    pub natural_shadow: bool,
    /// Extra common-column bindings merged via `COALESCE` for unqualified and `*` references to a
    /// `NATURAL FULL JOIN` common column.
    pub coalesce_with: Vec<ColumnBinding>,
    /// Base catalog `(TableId, ColumnId)` when this slot originates directly from a base table
    /// (`ADR-0099`).
    pub origin: Option<(TableId, ColumnId)>,
    /// Base catalog origins of merged `NATURAL FULL JOIN` partner columns (`ADR-0099`).
    pub coalesce_origins: Vec<(TableId, ColumnId)>,
}

impl ScopeEntry {
    /// Iterates all base catalog `(TableId, ColumnId)` origins referenced by this entry.
    pub(crate) fn origins(&self) -> impl Iterator<Item = (TableId, ColumnId)> + '_ {
        self.origin
            .into_iter()
            .chain(self.coalesce_origins.iter().copied())
    }

    /// Builds the typed expression for this entry at lexical `depth` (`COALESCE` when merged by a
    /// `NATURAL FULL JOIN`, otherwise a direct column reference).
    #[must_use]
    pub fn to_expr(&self, depth: u16) -> TypedExpr {
        let mut first = self.binding;
        first.depth = depth;
        if self.coalesce_with.is_empty() {
            return TypedExpr::Column(first);
        }
        let mut args = Vec::with_capacity(1 + self.coalesce_with.len());
        args.push(TypedExpr::Column(first));
        for &b in &self.coalesce_with {
            let mut b = b;
            b.depth = depth;
            args.push(TypedExpr::Column(b));
        }
        let ty = ExprType::Known(self.binding.data_type);
        TypedExpr::Func {
            name: "COALESCE".to_owned(),
            args,
            ty,
        }
    }
}

/// Lexical scope frame mapping `[table.]column` names to [`ColumnBinding`] slots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindScope {
    /// Identifier of this scope frame.
    pub scope_id: ScopeId,
    /// Columns in positional slot order (`slot == SlotId(index)`).
    pub entries: Vec<ScopeEntry>,
    /// Visible column slot indices in PostgreSQL `*` expansion order (`NATURAL JOIN` places
    /// common columns first, followed by remaining left columns, then remaining right columns).
    star_order: Vec<usize>,
}

impl BindScope {
    /// Creates an empty scope with `scope_id`.
    #[must_use]
    pub fn new(scope_id: ScopeId) -> Self {
        Self {
            scope_id,
            entries: Vec::new(),
            star_order: Vec::new(),
        }
    }

    /// Builds a single-scope [`BindScope`] from positional `(name, DataType)` metadata and
    /// matching qualifier strings (empty string means unqualified).
    #[must_use]
    pub fn from_meta(scope_id: ScopeId, cols: &[(String, DataType)], quals: &[String]) -> Self {
        let entries: Vec<ScopeEntry> = cols
            .iter()
            .enumerate()
            .map(|(slot, (name, dt))| ScopeEntry {
                qualifier: quals.get(slot).filter(|q| !q.is_empty()).cloned(),
                name: name.clone(),
                binding: ColumnBinding {
                    scope: scope_id,
                    slot: SlotId(slot),
                    depth: 0,
                    data_type: *dt,
                },
                natural_shadow: false,
                coalesce_with: Vec::new(),
                origin: None,
                coalesce_origins: Vec::new(),
            })
            .collect();
        let star_order = (0..entries.len()).collect();
        Self {
            scope_id,
            entries,
            star_order,
        }
    }

    /// Builds a [`BindScope`] from a catalog [`TableDef`].
    #[must_use]
    pub fn from_table_def(scope_id: ScopeId, qualifier: String, def: &TableDef) -> Self {
        let entries: Vec<ScopeEntry> = def
            .live_columns()
            .enumerate()
            .map(|(slot, (cid, col))| ScopeEntry {
                qualifier: Some(qualifier.clone()),
                name: col.name.clone(),
                binding: ColumnBinding {
                    scope: scope_id,
                    slot: SlotId(slot),
                    depth: 0,
                    data_type: col.data_type,
                },
                natural_shadow: false,
                coalesce_with: Vec::new(),
                origin: Some((def.id, cid)),
                coalesce_origins: Vec::new(),
            })
            .collect();
        let star_order = (0..entries.len()).collect();
        Self {
            scope_id,
            entries,
            star_order,
        }
    }

    /// Resolves `r` within this single scope frame (no parent lookup).
    ///
    /// Returns `Ok(Some(binding))` on an unambiguous match, `Ok(None)` when absent, and
    /// `Err(Error::InvalidQuery)` when multiple columns match.
    pub fn resolve_local(&self, r: &ColRef) -> Result<Option<ColumnBinding>> {
        Ok(self.resolve_local_entry(r)?.map(|e| e.binding))
    }

    /// Resolves `r` within this single scope frame and returns the matched [`ScopeEntry`].
    pub fn resolve_local_entry(&self, r: &ColRef) -> Result<Option<&ScopeEntry>> {
        let found = resolve_in(
            self.entries
                .iter()
                .map(|e| (e.name.as_str(), e.qualifier.as_deref(), e.natural_shadow)),
            r,
        )?;
        Ok(found.map(|i| &self.entries[i]))
    }

    /// Returns the `(name, DataType)` output schema for all slots in this scope.
    #[must_use]
    pub fn schema(&self) -> Vec<(String, DataType)> {
        self.entries
            .iter()
            .map(|e| (e.name.clone(), e.binding.data_type))
            .collect()
    }

    /// Reconstructs a [`ColRef`] for a local `SlotId`.
    #[must_use]
    pub fn col_ref_for_slot(&self, slot: SlotId) -> Option<ColRef> {
        self.entries.get(slot.0).map(|e| ColRef {
            table: e.qualifier.clone(),
            column: e.name.clone(),
        })
    }

    // --- The namespace of a query's FROM clause: the one implementation of its scoping rules
    // (cf. PostgreSQL's `ParseNamespaceItem`), used by every binder, describer and evaluator.

    /// Appends the columns of a `FROM` item qualified by `qualifier`; returns their slots.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` past the query's column limit.
    pub fn push_item(
        &mut self,
        qualifier: Option<String>,
        cols: Vec<(String, DataType)>,
    ) -> Result<std::ops::Range<usize>> {
        let slots = self.push_cols(qualifier, cols, |_| false)?;
        self.star_order.extend(slots.clone());
        Ok(slots)
    }

    /// Appends the right-hand item of a join. For `NATURAL`, each column whose name is also a
    /// visible column on the left is a common column: the pair is returned and the right one is
    /// shadowed (reachable only qualified, left out of `*`).
    ///
    /// # Errors
    ///
    /// `InvalidQuery` past the column limit, for a common name that appears more than once
    /// on either side, or for a common pair whose types do not compare.
    pub fn push_join(
        &mut self,
        qualifier: Option<String>,
        cols: Vec<(String, DataType)>,
        natural: bool,
    ) -> Result<JoinedItem> {
        let mut pairs = Vec::new();
        if natural {
            for (r_idx, (name, dt)) in cols.iter().enumerate() {
                let mut left = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| !e.natural_shadow && e.name == *name);
                let Some((l_slot, l)) = left.next() else {
                    continue;
                };
                if left.next().is_some() {
                    return Err(invalid(format!(
                        "NATURAL JOIN column {name:?} is ambiguous on left side"
                    )));
                }
                if cols.iter().filter(|(n, _)| n == name).count() > 1 {
                    return Err(invalid(format!(
                        "NATURAL JOIN column {name:?} is ambiguous on right side"
                    )));
                }
                if !DataType::comparable(l.binding.data_type, *dt)
                    && !DataType::is_mixed_comparable(l.binding.data_type, *dt)
                {
                    return Err(invalid(format!(
                        "NATURAL JOIN column {name:?} has incompatible types {:?} and {dt:?}",
                        l.binding.data_type
                    )));
                }
                pairs.push((l_slot, self.entries.len() + r_idx));
            }
        }
        let start = self.entries.len();
        let slots = self.push_cols(qualifier, cols, |i| {
            pairs.iter().any(|&(_, r)| r == start + i)
        })?;
        if natural {
            let mut next_star = Vec::with_capacity(self.star_order.len() + slots.len());
            // PostgreSQL rule: common columns first (in left-hand order), then non-common left
            // columns, then non-common right columns.
            for &s in &self.star_order {
                if pairs.iter().any(|&(l, _)| l == s) {
                    next_star.push(s);
                }
            }
            for &s in &self.star_order {
                if !pairs.iter().any(|&(l, _)| l == s) {
                    next_star.push(s);
                }
            }
            for s in slots.clone() {
                if !self.entries[s].natural_shadow {
                    next_star.push(s);
                }
            }
            self.star_order = next_star;
        } else {
            self.star_order.extend(slots.clone());
        }
        Ok(JoinedItem {
            slots,
            natural_pairs: pairs,
        })
    }

    /// Ends a join after its `ON` condition was bound (the right-hand columns are visible to
    /// `ON`): a `SEMI` or `ANTI` join keeps only the left columns; a `NATURAL RIGHT JOIN` exposes
    /// the right common column; a `NATURAL FULL JOIN` merges common columns via `COALESCE`.
    pub fn close_join(&mut self, kind: crate::JoinKind, item: &JoinedItem) {
        if matches!(kind, crate::JoinKind::Semi | crate::JoinKind::Anti) {
            self.entries.truncate(item.slots.start);
            self.star_order.retain(|&s| s < item.slots.start);
        } else if kind == crate::JoinKind::Right && !item.natural_pairs.is_empty() {
            for &(l, r) in &item.natural_pairs {
                self.entries[l].natural_shadow = true;
                self.entries[r].natural_shadow = false;
                if let Some(pos) = self.star_order.iter().position(|&s| s == l) {
                    self.star_order[pos] = r;
                }
            }
        } else if kind == crate::JoinKind::Full && !item.natural_pairs.is_empty() {
            for &(l, r) in &item.natural_pairs {
                let rb = self.entries[r].binding;
                let r_origin = self.entries[r].origin;
                self.entries[l].coalesce_with.push(rb);
                if let Some(orig) = r_origin {
                    self.entries[l].coalesce_origins.push(orig);
                }
            }
        }
    }

    /// Stamps base catalog `(TableId, ColumnId)` origins onto `slots` from `def`'s live columns.
    pub(crate) fn stamp_origins(
        &mut self,
        slots: std::ops::Range<usize>,
        table_id: TableId,
        def: &TableDef,
    ) {
        for (slot, (cid, _)) in slots.zip(def.live_columns()) {
            if let Some(entry) = self.entries.get_mut(slot) {
                entry.origin = Some((table_id, cid));
            }
        }
    }

    /// The columns of `*`: every column but the shadowed `NATURAL` ones, in PostgreSQL expansion
    /// order.
    pub fn star(&self) -> impl Iterator<Item = &ScopeEntry> {
        self.star_order.iter().map(|&i| &self.entries[i])
    }

    /// The columns of `qualifier.*`, shadowed ones included.
    pub fn qualified_star<'s>(
        &'s self,
        qualifier: &'s str,
    ) -> impl Iterator<Item = &'s ScopeEntry> {
        self.entries
            .iter()
            .filter(move |e| e.qualifier.as_deref() == Some(qualifier))
    }

    fn push_cols(
        &mut self,
        qualifier: Option<String>,
        cols: Vec<(String, DataType)>,
        shadow: impl Fn(usize) -> bool,
    ) -> Result<std::ops::Range<usize>> {
        let start = self.entries.len();
        crate::Limit::Columns.check(start.saturating_add(cols.len()), || "query".into())?;
        self.entries.reserve(cols.len());
        for (i, (name, dt)) in cols.into_iter().enumerate() {
            self.entries.push(ScopeEntry {
                qualifier: qualifier.clone(),
                name,
                binding: ColumnBinding {
                    scope: self.scope_id,
                    slot: SlotId(start + i),
                    depth: 0,
                    data_type: dt,
                },
                natural_shadow: shadow(i),
                coalesce_with: Vec::new(),
                origin: None,
                coalesce_origins: Vec::new(),
            });
        }
        Ok(start..self.entries.len())
    }
}

/// The position of the column `r` names among `cols` (`(name, qualifier, natural_shadow)`):
/// the scoping rule of a column reference, shared by [`BindScope::resolve_local`] and
/// [`resolve_flat`]. A qualified reference matches its qualifier's column (shadowed ones
/// included); an unqualified one any column but the shadowed `NATURAL` ones.
///
/// # Errors
///
/// `InvalidQuery` when more than one column matches.
fn resolve_in<'a>(
    cols: impl Iterator<Item = (&'a str, Option<&'a str>, bool)>,
    r: &ColRef,
) -> Result<Option<usize>> {
    let mut found = None;
    for (i, (name, qualifier, shadow)) in cols.enumerate() {
        if name != r.column {
            continue;
        }
        let matched = match &r.table {
            Some(t) => qualifier == Some(t.as_str()),
            None => !shadow,
        };
        if matched {
            if found.is_some() {
                return Err(invalid(format!("ambiguous column {:?}", r.column)));
            }
            found = Some(i);
        }
    }
    Ok(found)
}

/// The output slots an `ORDER BY` name refers to before the `FROM` columns: PostgreSQL resolves
/// an unqualified name against the select list's output names first. Empty for a qualified name
/// or one no output carries.
pub(crate) fn order_output_hits<'a>(
    col: &ColRef,
    outputs: impl Iterator<Item = &'a str>,
) -> Vec<usize> {
    if col.table.is_some() {
        return Vec::new();
    }
    outputs
        .enumerate()
        .filter(|(_, n)| *n == col.column)
        .map(|(i, _)| i)
        .collect()
}

/// [`BindScope::resolve_local`] over `(name, qualifier)` pairs with no shadowed column.
///
/// # Errors
///
/// `InvalidQuery` when more than one column matches.
pub fn resolve_named<'a>(
    r: &ColRef,
    cols: impl Iterator<Item = (&'a str, Option<&'a str>)>,
) -> Result<Option<usize>> {
    resolve_in(cols.map(|(n, q)| (n, q, false)), r)
}

/// [`BindScope::resolve_local`] over a flat schema: `cols` with their `quals` (an empty
/// qualifier is none), without building a scope.
///
/// # Errors
///
/// `InvalidQuery` when more than one column matches.
pub fn resolve_flat(
    r: &ColRef,
    cols: &[(String, DataType)],
    quals: &[String],
) -> Result<Option<usize>> {
    resolve_in(
        cols.iter().enumerate().map(|(i, (name, _))| {
            (
                name.as_str(),
                quals.get(i).map(String::as_str).filter(|q| !q.is_empty()),
                false,
            )
        }),
        r,
    )
}

/// A join's right-hand item in a [`BindScope`] ([`BindScope::push_join`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinedItem {
    /// The item's slots.
    pub slots: std::ops::Range<usize>,
    /// For `NATURAL`, the `(left slot, right slot)` of each common column.
    pub natural_pairs: Vec<(usize, usize)>,
}

/// Typed SQL expression IR where every bound column is an integer [`ColumnBinding`] and every node
/// carries its inferred [`ExprType`].
#[derive(Clone, Debug, PartialEq)]
pub enum TypedExpr {
    /// Bound column reference resolved to `(scope, slot, depth, data_type)`.
    Column(ColumnBinding),
    /// Unresolved column reference retained only in [`BindMode::Permissive`] metadata binding
    /// (never emitted in [`BindMode::Strict`]).
    UnresolvedColumn(ColRef),
    /// Constant literal with its inferred [`ExprType`].
    Literal(Value, ExprType),
    /// Positional parameter (`$1`, `$2`, ...; 1-based) with its inferred [`ExprType`].
    Param {
        /// 1-based parameter index.
        index: usize,
        /// Inferred or hinted parameter type.
        ty: ExprType,
    },
    /// Explicit type cast `CAST(expr AS target)`.
    Cast {
        /// Inner expression.
        expr: Box<TypedExpr>,
        /// Canonical cast target from `rizzdb_core`.
        target: CastTarget,
    },
    /// Unary negation `-expr`.
    Neg {
        /// Inner expression.
        expr: Box<TypedExpr>,
        /// Result expression type.
        ty: ExprType,
    },
    /// Binary arithmetic `+`, `-`, `*`, `/`, `%`.
    BinOp {
        /// Arithmetic operator.
        op: SqlArithOp,
        /// Left operand.
        lhs: Box<TypedExpr>,
        /// Right operand.
        rhs: Box<TypedExpr>,
        /// Result expression type.
        ty: ExprType,
    },
    /// Comparison producing `Bool`.
    Cmp {
        /// Comparison operator.
        op: CmpOp,
        /// Left operand.
        lhs: Box<TypedExpr>,
        /// Right operand.
        rhs: Box<TypedExpr>,
    },
    /// Three-valued `AND`.
    And(Box<TypedExpr>, Box<TypedExpr>),
    /// Three-valued `OR`.
    Or(Box<TypedExpr>, Box<TypedExpr>),
    /// Three-valued `NOT`.
    Not(Box<TypedExpr>),
    /// `IS NULL`.
    IsNull(Box<TypedExpr>),
    /// `[NOT] LIKE`.
    Like {
        /// Subject expression.
        expr: Box<TypedExpr>,
        /// Pattern expression.
        pattern: Box<TypedExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// Materialized `expr [NOT] IN (<hashed value set>)`.
    InSet {
        /// Left-hand expression.
        expr: Box<TypedExpr>,
        /// Hashed set of subquery values.
        values: Arc<InValueSet>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Optional simple-CASE operand.
        operand: Option<Box<TypedExpr>>,
        /// `(when, then)` branches in order.
        branches: Vec<(TypedExpr, TypedExpr)>,
        /// Optional `ELSE` branch.
        else_expr: Option<Box<TypedExpr>>,
        /// Unified result type (strict tri-state).
        ty: ExprType,
    },
    /// Scalar function call `FUNC(args...)`.
    Func {
        /// Uppercase function name.
        name: String,
        /// Bound argument expressions.
        args: Vec<TypedExpr>,
        /// Inferred return type.
        ty: ExprType,
    },
    /// Aggregate call (`SUM`, `COUNT`, `AVG`, `MIN`, `MAX`).
    /// Aggregate call (`COUNT(*)`, `SUM(expr)`, ...), optionally filtered by `FILTER (WHERE ...)`.
    Agg {
        /// Aggregate function.
        func: AggFunc,
        /// Bound input expression (`None` for `COUNT(*)`).
        arg: Option<Box<TypedExpr>>,
        /// Optional second argument (`STRING_AGG` delimiter).
        delim: Option<Box<TypedExpr>>,
        /// Optional `FILTER (WHERE ...)` boolean predicate.
        filter: Option<Box<TypedExpr>>,
        /// Optional intra-aggregate `ORDER BY` clauses.
        #[allow(clippy::box_collection)]
        order_by: Option<Box<Vec<BoundWindowOrder>>>,
        /// Concrete output [`DataType`].
        ty: DataType,
    },
    /// Window function call (`ROW_NUMBER() OVER (...)`, `SUM(x) OVER (...)`, ...).
    Window {
        /// Window function kind.
        func: WindowFunc,
        /// Bound function arguments (`[]` for `ROW_NUMBER()` / `COUNT(*)`).
        args: Vec<TypedExpr>,
        /// Optional `FILTER (WHERE ...)` boolean predicate (valid for windowed aggregates).
        filter: Option<Box<TypedExpr>>,
        /// Resolved window specification (`PARTITION BY`, `ORDER BY`, frame).
        over: Box<BoundWindowSpec>,
        /// Inferred result expression type.
        ty: ExprType,
    },
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        /// Bound subquery.
        subquery: Box<BoundSelect>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        /// Left-hand expression.
        expr: Box<TypedExpr>,
        /// Bound subquery.
        subquery: Box<BoundSelect>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Scalar subquery `(SELECT ...)`.
    ScalarSubquery {
        /// Bound subquery.
        subquery: Box<BoundSelect>,
        /// Output column type of the scalar subquery.
        ty: ExprType,
    },
    /// Array constructor subquery `ARRAY(SELECT ...)`.
    ArraySubquery {
        /// Bound subquery.
        subquery: Box<BoundSelect>,
        /// Typed array output type (`DataType::Array(elem)`).
        ty: DataType,
    },
}

/// Window function kind in [`TypedExpr::Window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFunc {
    /// `ROW_NUMBER()`.
    RowNumber,
    /// `RANK()`.
    Rank,
    /// `DENSE_RANK()`.
    DenseRank,
    /// `PERCENT_RANK()`.
    PercentRank,
    /// `CUME_DIST()`.
    CumeDist,
    /// `NTILE(n)`.
    Ntile,
    /// `LAG(expr [, offset [, default]])`.
    Lag,
    /// `LEAD(expr [, offset [, default]])`.
    Lead,
    /// `FIRST_VALUE(expr)`.
    FirstValue,
    /// `LAST_VALUE(expr)`.
    LastValue,
    /// `NTH_VALUE(expr, n)`.
    NthValue,
    /// Windowed aggregate (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, and their `DISTINCT` forms).
    Agg(AggFunc),
}

impl WindowFunc {
    /// Canonical lowercase SQL display name (matching PostgreSQL's default output column name).
    #[must_use]
    pub fn display_name(self) -> &'static str {
        match self {
            Self::RowNumber => "row_number",
            Self::Rank => "rank",
            Self::DenseRank => "dense_rank",
            Self::PercentRank => "percent_rank",
            Self::CumeDist => "cume_dist",
            Self::Ntile => "ntile",
            Self::Lag => "lag",
            Self::Lead => "lead",
            Self::FirstValue => "first_value",
            Self::LastValue => "last_value",
            Self::NthValue => "nth_value",
            Self::Agg(a) => a.name(),
        }
    }
}

/// Frame units (`ROWS`, `RANGE`, or `GROUPS`) of a [`WindowFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFrameUnits {
    /// Row-offset frame (`ROWS`).
    Rows,
    /// Value/peer-offset frame (`RANGE`).
    Range,
    /// Peer-group-offset frame (`GROUPS`).
    Groups,
}

/// One bound of a [`WindowFrame`].
#[derive(Clone, Debug, PartialEq)]
pub enum WindowFrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `<expr> PRECEDING`.
    Preceding(Box<TypedExpr>),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<expr> FOLLOWING`.
    Following(Box<TypedExpr>),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// Window frame clause (`ROWS | RANGE | GROUPS BETWEEN start AND end`).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFrame {
    /// Frame units.
    pub units: WindowFrameUnits,
    /// Lower frame bound.
    pub start: WindowFrameBound,
    /// Upper frame bound.
    pub end: WindowFrameBound,
}

/// One `ORDER BY` key inside a window specification (`OVER (... ORDER BY ...)`).
#[derive(Clone, Debug, PartialEq)]
pub struct BoundWindowOrder {
    /// Ordering expression.
    pub expr: TypedExpr,
    /// Direction and null ordering.
    pub order: rizzdb_core::ast::Order,
}

/// Resolved window specification attached to [`TypedExpr::Window`].
#[derive(Clone, Debug, PartialEq)]
pub struct BoundWindowSpec {
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<TypedExpr>,
    /// `ORDER BY` expressions and directions.
    pub order_by: Vec<BoundWindowOrder>,
    /// Explicit frame clause, if written (`None` uses the SQL/PG default frame).
    pub frame: Option<WindowFrame>,
}

/// Whether `e` contains any [`TypedExpr::Window`] outside nested subqueries.
#[must_use]
pub fn contains_window(e: &TypedExpr) -> bool {
    if matches!(e, TypedExpr::Window { .. }) {
        return true;
    }
    let mut hit = false;
    e.for_each_child(|c| hit |= contains_window(c));
    hit
}

impl TypedExpr {
    /// `expr [NOT] IN (values)` over the values of a subquery's one column of type
    /// `data_type` (its `NULL`s included).
    #[must_use]
    pub fn in_values(
        expr: TypedExpr,
        values: impl IntoIterator<Item = Value>,
        data_type: DataType,
        negated: bool,
    ) -> Self {
        let mut values = values.into_iter().peekable();
        let mut set = crate::parser::InValueSet::new(values.peek().is_some().then_some(data_type));
        for v in values {
            set.insert(v);
        }
        Self::InSet {
            expr: Box::new(expr),
            values: Arc::new(set),
            negated,
        }
    }

    /// Calls `f` on each direct child expression, subquery bodies aside.
    pub fn for_each_child_mut(&mut self, mut f: impl FnMut(&mut TypedExpr)) {
        match self {
            Self::Column(_)
            | Self::UnresolvedColumn(_)
            | Self::Literal(..)
            | Self::Param { .. }
            | Self::Exists { .. }
            | Self::ScalarSubquery { .. }
            | Self::ArraySubquery { .. } => {}
            Self::Cast { expr: a, .. }
            | Self::Neg { expr: a, .. }
            | Self::Not(a)
            | Self::IsNull(a)
            | Self::InSet { expr: a, .. }
            | Self::InSubquery { expr: a, .. } => f(a),
            Self::BinOp { lhs, rhs, .. } | Self::Cmp { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::And(a, b)
            | Self::Or(a, b)
            | Self::Like {
                expr: a,
                pattern: b,
                ..
            } => {
                f(a);
                f(b);
            }
            Self::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.iter_mut().for_each(|a| f(a));
                for (w, t) in branches {
                    f(w);
                    f(t);
                }
                else_expr.iter_mut().for_each(|a| f(a));
            }
            Self::Func { args, .. } => args.iter_mut().for_each(f),
            Self::Agg {
                arg,
                delim,
                filter,
                order_by,
                ..
            } => {
                arg.iter_mut().for_each(|a| f(a));
                delim.iter_mut().for_each(|d| f(d));
                filter.iter_mut().for_each(|flt| f(flt));
                if let Some(obs) = order_by {
                    for o in obs.iter_mut() {
                        f(&mut o.expr);
                    }
                }
            }
            Self::Window {
                args, filter, over, ..
            } => {
                args.iter_mut().for_each(&mut f);
                filter.iter_mut().for_each(|flt| f(flt));
                over.partition_by.iter_mut().for_each(&mut f);
                for o in &mut over.order_by {
                    f(&mut o.expr);
                }
                if let Some(frame) = &mut over.frame {
                    for b in [&mut frame.start, &mut frame.end] {
                        match b {
                            WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => f(e),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// Calls `f` on each direct child expression, subquery bodies aside.
    pub fn for_each_child<'e>(&'e self, mut f: impl FnMut(&'e TypedExpr)) {
        match self {
            Self::Column(_)
            | Self::UnresolvedColumn(_)
            | Self::Literal(..)
            | Self::Param { .. }
            | Self::Exists { .. }
            | Self::ScalarSubquery { .. }
            | Self::ArraySubquery { .. } => {}
            Self::Cast { expr: a, .. }
            | Self::Neg { expr: a, .. }
            | Self::Not(a)
            | Self::IsNull(a)
            | Self::InSet { expr: a, .. }
            | Self::InSubquery { expr: a, .. } => f(a),
            Self::BinOp { lhs, rhs, .. } | Self::Cmp { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::And(a, b)
            | Self::Or(a, b)
            | Self::Like {
                expr: a,
                pattern: b,
                ..
            } => {
                f(a);
                f(b);
            }
            Self::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.iter().for_each(|a| f(a));
                for (w, t) in branches {
                    f(w);
                    f(t);
                }
                else_expr.iter().for_each(|a| f(a));
            }
            Self::Func { args, .. } => args.iter().for_each(f),
            Self::Agg {
                arg,
                delim,
                filter,
                order_by,
                ..
            } => {
                arg.iter().for_each(|a| f(a));
                delim.iter().for_each(|d| f(d));
                filter.iter().for_each(|flt| f(flt));
                if let Some(obs) = order_by {
                    for o in obs.iter() {
                        f(&o.expr);
                    }
                }
            }
            Self::Window {
                args, filter, over, ..
            } => {
                args.iter().for_each(&mut f);
                filter.iter().for_each(|flt| f(flt));
                over.partition_by.iter().for_each(&mut f);
                for o in &over.order_by {
                    f(&o.expr);
                }
                if let Some(frame) = &over.frame {
                    for b in [&frame.start, &frame.end] {
                        match b {
                            WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => f(e),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// Returns the tri-state [`ExprType`] of this expression node.
    #[must_use]
    pub fn expr_type(&self) -> ExprType {
        match self {
            Self::Column(b) => ExprType::Known(b.data_type),
            Self::UnresolvedColumn(_) => ExprType::Unknown,
            Self::Literal(_, ty)
            | Self::Param { ty, .. }
            | Self::Neg { ty, .. }
            | Self::BinOp { ty, .. }
            | Self::Case { ty, .. }
            | Self::Func { ty, .. }
            | Self::Window { ty, .. }
            | Self::ScalarSubquery { ty, .. } => *ty,
            Self::Cast { target, .. } => ExprType::Known(target.output_data_type()),
            Self::Agg { ty, .. } | Self::ArraySubquery { ty, .. } => ExprType::Known(*ty),
            Self::Cmp { .. }
            | Self::And(..)
            | Self::Or(..)
            | Self::Not(_)
            | Self::IsNull(_)
            | Self::Like { .. }
            | Self::InSet { .. }
            | Self::Exists { .. }
            | Self::InSubquery { .. } => ExprType::Known(DataType::Bool),
        }
    }

    /// Returns the concrete [`DataType`] of this node if statically known (`ExprType::Known`).
    #[inline]
    #[must_use]
    pub fn data_type(&self) -> Option<DataType> {
        self.expr_type().as_data_type()
    }

    /// Permissive metadata [`DataType`] inference for `DESCRIBE` / empty-result metadata: when a
    /// `CASE` or `COALESCE`/`GREATEST`/`LEAST`/`MOD` has an `Unknown` branch alongside a typed
    /// branch, falls back to folding the known branches rather than returning `None`.
    #[must_use]
    pub fn describe_data_type(&self) -> Option<DataType> {
        if let Some(dt) = self.data_type() {
            return Some(dt);
        }
        match self {
            Self::Case {
                branches,
                else_expr,
                ..
            } => rizzdb_core::select_common_type_opt(
                branches
                    .iter()
                    .map(|(_, t)| t.describe_data_type())
                    .chain(else_expr.as_deref().map(Self::describe_data_type)),
            ),
            Self::Func { name, args, .. }
                if matches!(
                    name.as_str(),
                    "COALESCE" | "NULLIF" | "MOD" | "GREATEST" | "LEAST"
                ) =>
            {
                rizzdb_core::select_common_type_opt(args.iter().map(Self::describe_data_type))
            }
            Self::Neg { expr, .. } => expr.describe_data_type(),
            Self::BinOp { op, lhs, rhs, .. } => {
                match (lhs.describe_data_type(), rhs.describe_data_type()) {
                    (Some(a), Some(b)) => a.arith_result(b, op.numeric_op()),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            }
            _ => None,
        }
    }

    /// Canonical scalar-function return type inference shared by `DESCRIBE`, `TypeCoercion`,
    /// planning, and expression evaluation.
    #[must_use]
    pub fn infer_func_type(name: &str, args: &[TypedExpr]) -> ExprType {
        match name {
            "LENGTH"
            | "CHAR_LENGTH"
            | "CHARACTER_LENGTH"
            | "OCTET_LENGTH"
            | "POSITION"
            | "STRPOS"
            | "JSON_INT"
            | "PG_BACKEND_PID"
            | "PG_PARTITION_ANCESTORS"
            | "PG_PARTITION_ROOT"
            | "TO_REGTYPE"
            | "TO_REGCLASS"
            | "TO_REGNAMESPACE"
            | "NEXTVAL"
            | "CURRVAL"
            | "SETVAL"
            | "LASTVAL" => ExprType::Known(DataType::Int64),
            "JSON_FLOAT" | "BM25" | "EXTRACT" | "DATE_PART" | "SQRT" | "POWER" | "POW" | "EXP"
            | "LN" => ExprType::Known(DataType::Float64),
            "JSON_BOOL"
            | "IS_DISTINCT_FROM"
            | "IS_NOT_DISTINCT_FROM"
            | "PG_IS_TRUE"
            | "PG_IS_NOT_TRUE"
            | "PG_IS_FALSE"
            | "PG_IS_NOT_FALSE"
            | "PG_BETWEEN"
            | "PG_IN_LIST"
            | "PG_CMP_ANY_LIST"
            | "PG_CMP_ALL_LIST"
            | "PG_CMP_ANY_ARRAY"
            | "PG_CMP_ALL_ARRAY"
            | "FTS_MATCH"
            | "FTS_MATCH_COLS"
            | "PG_TABLE_IS_VISIBLE"
            | "PG_TYPE_IS_VISIBLE"
            | "PG_REGEX_MATCH"
            | "PG_REGEX_IMATCH"
            | "PG_ANY_EQ"
            | "PG_RELATION_IS_PUBLISHABLE"
            | "PG_LIKE_ESCAPE"
            | "PG_ILIKE_ESCAPE"
            | "PG_COLLATION_IS_VISIBLE" => ExprType::Known(DataType::Bool),
            "JSON_EXTRACT" | "JSON_FIELD" | "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
                ExprType::Known(DataType::Json)
            }
            "PG_REGCLASS" => {
                if args.first().and_then(Self::data_type) == Some(DataType::Text) {
                    ExprType::Known(DataType::Int64)
                } else {
                    ExprType::Known(DataType::Text)
                }
            }
            "LOWER"
            | "UPPER"
            | "TRIM"
            | "LTRIM"
            | "RTRIM"
            | "BTRIM"
            | "SUBSTR"
            | "SUBSTRING"
            | "REPEAT"
            | "LEFT"
            | "RIGHT"
            | "LPAD"
            | "RPAD"
            | "REVERSE"
            | "REPLACE"
            | "CONCAT_WS"
            | "JSON_TEXT"
            | "JSON_FIELD_TEXT"
            | "CONCAT_OP"
            | "CONCAT"
            | "VERSION"
            | "CURRENT_DATABASE"
            | "CURRENT_SCHEMA"
            | "CURRENT_USER"
            | "SESSION_USER"
            | "PG_GET_USERBYID"
            | "FORMAT_TYPE"
            | "PG_GET_EXPR"
            | "PG_GET_CONSTRAINTDEF"
            | "PG_GET_INDEXDEF"
            | "PG_GET_TRIGGERDEF"
            | "OBJ_DESCRIPTION"
            | "COL_DESCRIPTION"
            | "PG_GET_SERIAL_SEQUENCE"
            | "PG_ENCODING_TO_CHAR"
            | "CURRENT_SETTING"
            | "QUOTE_IDENT"
            | "ARRAY_TO_STRING"
            | "PG_GET_STATISTICSOBJDEF_COLUMNS"
            | "PG_TYPEOF"
            | "STRING_AGG"
            | "STRING_AGG_DISTINCT" => ExprType::Known(DataType::Text),
            "CURRENT_SCHEMAS" => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
            "PG_ARRAY" => {
                if args.is_empty() {
                    ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text))
                } else {
                    match ExprType::fold_known_only(args.iter().map(Self::expr_type)) {
                        Some(dt) => DataType::array_of(dt).map_or(
                            ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                            ExprType::Known,
                        ),
                        None => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                    }
                }
            }
            "PG_ARRAY_SUBQUERY" => match args.first().and_then(Self::describe_data_type) {
                Some(dt) => DataType::array_of(dt).map_or(
                    ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                    ExprType::Known,
                ),
                None => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
            },
            "PG_ARRAY_INDEX" | "UNNEST" => match args
                .first()
                .and_then(Self::describe_data_type)
                .and_then(DataType::array_elem)
            {
                Some(elem) => ExprType::Known(elem),
                None => ExprType::Known(DataType::Text),
            },
            "GENERATE_SERIES" => {
                let arg_types: Vec<Option<DataType>> =
                    args.iter().map(Self::describe_data_type).collect();
                ExprType::Known(DataType::generate_series_type(&arg_types))
            }
            "GENERATE_SUBSCRIPTS"
            | "ARRAY_LENGTH"
            | "ARRAY_LOWER"
            | "ARRAY_UPPER"
            | "ARRAY_NDIMS"
            | "CARDINALITY"
            | "ARRAY_POSITION" => ExprType::Known(DataType::Int32),
            "STRING_TO_ARRAY" => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
            "ARRAY_APPEND" => {
                let arr_elem = args
                    .first()
                    .and_then(Self::describe_data_type)
                    .and_then(DataType::array_elem);
                let elem = args.get(1).and_then(Self::describe_data_type);
                match (arr_elem, elem) {
                    (Some(a), Some(b)) => a
                        .common_type(b)
                        .and_then(DataType::array_of)
                        .or_else(|| DataType::array_of(a))
                        .map_or(
                            ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                            ExprType::Known,
                        ),
                    (Some(a), None) => DataType::array_of(a).map_or(
                        ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                        ExprType::Known,
                    ),
                    _ => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                }
            }
            "ARRAY_CAT" => {
                let a = args
                    .first()
                    .and_then(Self::describe_data_type)
                    .and_then(DataType::array_elem);
                let b = args
                    .get(1)
                    .and_then(Self::describe_data_type)
                    .and_then(DataType::array_elem);
                match (a, b) {
                    (Some(e1), Some(e2)) => e1
                        .common_type(e2)
                        .and_then(DataType::array_of)
                        .or_else(|| DataType::array_of(e1))
                        .map_or(
                            ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                            ExprType::Known,
                        ),
                    (Some(e), None) | (None, Some(e)) => DataType::array_of(e).map_or(
                        ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                        ExprType::Known,
                    ),
                    _ => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                }
            }
            "ARRAY_PREPEND" => {
                let elem = args.first().and_then(Self::describe_data_type);
                let arr_elem = args
                    .get(1)
                    .and_then(Self::describe_data_type)
                    .and_then(DataType::array_elem);
                match (arr_elem, elem) {
                    (Some(a), Some(b)) => a
                        .common_type(b)
                        .and_then(DataType::array_of)
                        .or_else(|| DataType::array_of(a))
                        .map_or(
                            ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                            ExprType::Known,
                        ),
                    (Some(a), None) => DataType::array_of(a).map_or(
                        ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                        ExprType::Known,
                    ),
                    _ => ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text)),
                }
            }
            "GEN_RANDOM_UUID" => ExprType::Known(DataType::Uuid),
            "CURRENT_TIMESTAMP" | "NOW" => {
                DataType::from_sql_name("TIMESTAMP").map_or(ExprType::Unknown, ExprType::Known)
            }
            "DATE_TRUNC" => match args.get(1).and_then(Self::describe_data_type) {
                Some(DataType::Timestamptz) => ExprType::Known(DataType::Timestamptz),
                _ => {
                    DataType::from_sql_name("TIMESTAMP").map_or(ExprType::Unknown, ExprType::Known)
                }
            },
            "CURRENT_DATE" => {
                DataType::from_sql_name("DATE").map_or(ExprType::Unknown, ExprType::Known)
            }
            "COALESCE" | "MOD" | "GREATEST" | "LEAST" => {
                ExprType::fold_common(args.iter().map(Self::expr_type))
            }
            "ROUND" => {
                let digits = match args.get(1) {
                    None => None,
                    Some(Self::Literal(v, _)) if v.as_i64().is_some() => v.as_i64(),
                    Some(_) => Some(18),
                };
                match args.first().map(Self::expr_type) {
                    Some(ExprType::Known(dt)) => dt
                        .round_result(digits)
                        .map_or(ExprType::Unknown, ExprType::Known),
                    Some(ExprType::Null) => ExprType::Null,
                    _ => ExprType::Unknown,
                }
            }
            "FLOOR" | "CEIL" | "CEILING" => match args.first().map(Self::expr_type) {
                Some(ExprType::Known(dt)) => dt
                    .round_result(None)
                    .map_or(ExprType::Unknown, ExprType::Known),
                Some(ExprType::Null) => ExprType::Null,
                _ => ExprType::Unknown,
            },
            "ABS" => args.first().map_or(ExprType::Unknown, Self::expr_type),
            "NULLIF" => match (args.first(), args.get(1)) {
                (Some(a), Some(b)) => match (a.expr_type(), b.expr_type()) {
                    (ExprType::Known(ta), ExprType::Known(tb)) => {
                        BinaryTypeCoercer::nullif_type(Some(ta), Some(tb))
                            .map_or(ExprType::Known(ta), ExprType::Known)
                    }
                    (ExprType::Null, ExprType::Known(tb)) => ExprType::Known(tb),
                    (ty, _) => ty,
                },
                (Some(a), None) => a.expr_type(),
                _ => ExprType::Unknown,
            },
            _ => ExprType::Unknown,
        }
    }

    /// Infers the binary arithmetic result [`ExprType`] of `lhs op rhs`.
    #[must_use]
    pub fn infer_binop_type(op: SqlArithOp, lhs: ExprType, rhs: ExprType) -> ExprType {
        match (lhs, rhs) {
            (ExprType::Known(a), ExprType::Known(b)) => a
                .arith_result(b, op.numeric_op())
                .map_or(ExprType::Unknown, ExprType::Known),
            (ExprType::Null, ExprType::Known(a)) | (ExprType::Known(a), ExprType::Null) => {
                ExprType::Known(a)
            }
            (ExprType::Null, ExprType::Null) => ExprType::Null,
            _ => ExprType::Unknown,
        }
    }
}

/// A bound relation source in `FROM` or `JOIN`.
#[derive(Clone, Debug, PartialEq)]
pub enum BoundFrom {
    /// Base catalog table.
    Table {
        /// Catalog table identifier.
        table_id: TableId,
        /// Snapshot table definition.
        def: std::sync::Arc<TableDef>,
        /// Effective table qualifier (alias or bare table name).
        qualifier: String,
    },
    /// Derived table `(SELECT ...) AS alias`.
    Subquery {
        /// Bound inner query.
        query: Box<BoundSelect>,
        /// Effective table qualifier.
        qualifier: String,
        /// The columns it exposes: the query's output columns, renamed by the item's column
        /// alias list.
        columns: Vec<(String, DataType)>,
    },
    /// Reference to an in-scope `WITH` CTE.
    CteRef {
        /// CTE name.
        cte_name: String,
        /// Effective table qualifier.
        qualifier: String,
        /// Output columns of the CTE (after optional column-alias renaming).
        columns: Vec<(String, DataType)>,
    },
    /// Table-valued function (`generate_series`, `unnest`, ...).
    TableFunc {
        /// Uppercase function name.
        name: String,
        /// Bound function arguments.
        args: Vec<TypedExpr>,
        /// Effective table qualifier.
        qualifier: String,
        /// Output columns.
        columns: Vec<(String, DataType)>,
        /// Whether `WITH ORDINALITY` was specified.
        with_ordinality: bool,
    },
    /// Virtual or catalog relation (`pg_catalog.*`, `information_schema.*`) whose schema was
    /// resolved outside the base user catalog.
    Virtual {
        /// Relation name.
        name: String,
        /// Effective qualifier.
        qualifier: String,
        /// Output columns (empty if opaque in permissive mode).
        columns: Vec<(String, DataType)>,
    },
}

/// A bound `JOIN` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundJoin {
    /// Join kind (`Inner`, `Left`, `Semi`, `Anti`).
    pub kind: JoinKind,
    /// Whether `NATURAL` was specified.
    pub natural: bool,
    /// Right-hand relation source.
    pub right: BoundFrom,
    /// Bound `ON` predicate (with `SlotId` coordinates into the combined join scope).
    pub on: Option<TypedExpr>,
}

/// One projected output column of a [`BoundSelect`].
#[derive(Clone, Debug, PartialEq)]
pub struct BoundProjection {
    /// Output column name (explicit alias or derived default name).
    pub name: String,
    /// Bound expression producing this output column.
    pub expr: TypedExpr,
    /// Concrete output [`DataType`] (resolved via [`TypedExpr::describe_data_type`] defaulting to
    /// `Int64` for completely unconstrained `NULL` / untyped items).
    pub data_type: DataType,
}

/// Target of a bound `ORDER BY` item.
#[derive(Clone, Debug, PartialEq)]
pub enum BoundOrderTarget {
    /// 0-based index into [`BoundSelect::projections`].
    OutputSlot(SlotId),
    /// General bound expression over the scan/aggregate scope.
    Expr(TypedExpr),
}

/// One bound `ORDER BY` sort key.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundOrderItem {
    /// Sort target.
    pub target: BoundOrderTarget,
    /// Sort direction.
    pub order: Order,
}

/// One bound `UNION | INTERSECT | EXCEPT [ALL]` branch.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundUnionBranch {
    /// Set operator (`Union`, `Intersect`, or `Except`).
    pub op: SetOp,
    /// `true` for `ALL`, `false` for `DISTINCT`.
    pub all: bool,
    /// Bound branch query.
    pub select: BoundSelect,
}

/// PostgreSQL CTE materialization hint (`AS [NOT] MATERIALIZED`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CteMaterialized {
    /// No explicit hint; planner chooses inline vs. shared spool by reference count and volatility.
    #[default]
    Default,
    /// Explicit `AS MATERIALIZED` — always evaluate once into a shared spool.
    Materialized,
    /// Explicit `AS NOT MATERIALIZED` — inline up to the planner's node-expansion cap unless
    /// recursive or volatile.
    NotMaterialized,
}

/// One bound `WITH [RECURSIVE]` Common Table Expression.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCte {
    /// CTE name in scope.
    pub name: String,
    /// `true` when this CTE is self-referencing under `WITH RECURSIVE`.
    pub recursive: bool,
    /// For recursive CTEs: `true` for `UNION ALL`, `false` for `UNION`.
    pub union_all: bool,
    /// Explicit `[NOT] MATERIALIZED` hint, if specified.
    pub materialized: CteMaterialized,
    /// CTE query (or non-recursive anchor term when `recursive == true`).
    pub query: BoundSelect,
    /// Recursive step term (present iff `recursive == true`).
    pub recursive_term: Option<BoundSelect>,
}

/// Returns `true` if `name` (case-insensitive) is a PostgreSQL-compatible volatile function whose
/// value may change across evaluations within the same query (`NEXTVAL`, `SETVAL`, `CURRVAL`,
/// `LASTVAL`, `RANDOM`, `GEN_RANDOM_UUID`, `CLOCK_TIMESTAMP`, `TIMEOFDAY`).
#[must_use]
pub fn is_volatile_func(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "NEXTVAL"
            | "SETVAL"
            | "CURRVAL"
            | "LASTVAL"
            | "RANDOM"
            | "GEN_RANDOM_UUID"
            | "CLOCK_TIMESTAMP"
            | "TIMEOFDAY"
    )
}

impl WindowFrameBound {
    /// Returns `true` if this frame bound contains a volatile expression.
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        match self {
            Self::UnboundedPreceding | Self::CurrentRow | Self::UnboundedFollowing => false,
            Self::Preceding(e) | Self::Following(e) => e.is_volatile(),
        }
    }
}

impl TypedExpr {
    /// Recursively checks whether this expression (or any nested subquery, aggregate, or window
    /// specification) invokes a volatile function or side-effecting query (`FOR UPDATE`/`SHARE`).
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        match self {
            Self::Column(_)
            | Self::UnresolvedColumn(_)
            | Self::Literal(_, _)
            | Self::Param { .. } => false,
            Self::Cast { expr, .. }
            | Self::Neg { expr, .. }
            | Self::Not(expr)
            | Self::IsNull(expr)
            | Self::InSet { expr, .. } => expr.is_volatile(),
            Self::BinOp { lhs, rhs, .. }
            | Self::Cmp { lhs, rhs, .. }
            | Self::And(lhs, rhs)
            | Self::Or(lhs, rhs) => lhs.is_volatile() || rhs.is_volatile(),
            Self::Like { expr, pattern, .. } => expr.is_volatile() || pattern.is_volatile(),
            Self::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.as_deref().is_some_and(Self::is_volatile)
                    || branches
                        .iter()
                        .any(|(w, t)| w.is_volatile() || t.is_volatile())
                    || else_expr.as_deref().is_some_and(Self::is_volatile)
            }
            Self::Func { name, args, .. } => {
                is_volatile_func(name) || args.iter().any(Self::is_volatile)
            }
            Self::Agg {
                arg,
                delim,
                filter,
                order_by,
                ..
            } => {
                arg.as_deref().is_some_and(Self::is_volatile)
                    || delim.as_deref().is_some_and(Self::is_volatile)
                    || filter.as_deref().is_some_and(Self::is_volatile)
                    || order_by
                        .as_deref()
                        .is_some_and(|obs| obs.iter().any(|o| o.expr.is_volatile()))
            }
            Self::Window {
                args, filter, over, ..
            } => {
                args.iter().any(Self::is_volatile)
                    || filter.as_deref().is_some_and(Self::is_volatile)
                    || over.partition_by.iter().any(Self::is_volatile)
                    || over.order_by.iter().any(|o| o.expr.is_volatile())
                    || over
                        .frame
                        .as_ref()
                        .is_some_and(|f| f.start.is_volatile() || f.end.is_volatile())
            }
            Self::Exists { subquery, .. }
            | Self::ScalarSubquery { subquery, .. }
            | Self::ArraySubquery { subquery, .. } => subquery.is_volatile(),
            Self::InSubquery { expr, subquery, .. } => expr.is_volatile() || subquery.is_volatile(),
        }
    }
}

impl BoundFrom {
    /// Recursively checks whether this `FROM` item contains a volatile function or subquery.
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        match self {
            Self::Table { .. } | Self::CteRef { .. } | Self::Virtual { .. } => false,
            Self::Subquery { query, .. } => query.is_volatile(),
            Self::TableFunc { name, args, .. } => {
                is_volatile_func(name) || args.iter().any(TypedExpr::is_volatile)
            }
        }
    }
}

impl BoundCte {
    /// Recursively checks whether this CTE's body (or recursive term) is volatile.
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        self.query.is_volatile()
            || self
                .recursive_term
                .as_ref()
                .is_some_and(BoundSelect::is_volatile)
    }
}

impl BoundSelect {
    /// Recursively checks whether this query contains any volatile expression, volatile CTE,
    /// volatile `FROM`/join/subquery/union arm, or row-locking clause (`FOR UPDATE`/`FOR SHARE`).
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        !self.locking.is_empty()
            || self.ctes.iter().any(BoundCte::is_volatile)
            || self.from.as_ref().is_some_and(BoundFrom::is_volatile)
            || self
                .joins
                .iter()
                .any(|j| j.right.is_volatile() || j.on.as_ref().is_some_and(TypedExpr::is_volatile))
            || self.filter.as_ref().is_some_and(TypedExpr::is_volatile)
            || self.group_by.iter().any(TypedExpr::is_volatile)
            || self.having.as_ref().is_some_and(TypedExpr::is_volatile)
            || self.projections.iter().any(|p| p.expr.is_volatile())
            || self.order_by.iter().any(|o| match &o.target {
                BoundOrderTarget::OutputSlot(_) => false,
                BoundOrderTarget::Expr(e) => e.is_volatile(),
            })
            || self.limit_expr.as_ref().is_some_and(TypedExpr::is_volatile)
            || self
                .offset_expr
                .as_ref()
                .is_some_and(TypedExpr::is_volatile)
            || self.unions.iter().any(|u| u.select.is_volatile())
    }
}

/// A bound row-locking target on a [`BoundSelect`] (`ADR-0082`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundRowLock {
    /// Base table to lock.
    pub table: TableId,
    /// `0` for `FROM`, `1 + join_idx` for `joins[join_idx]`.
    pub relation_index: usize,
    /// Lock mode (`Shared` or `Exclusive`).
    pub mode: rizzdb_core::LockMode,
    /// Wait policy (`Wait`, `NoWait`, or `SkipLocked`).
    pub wait: rizzdb_core::LockWait,
}

/// A bound and typed `SELECT` query produced by [`SqlBinder`] and refined by
/// [`crate::coercion::TypeCoercer`].
#[derive(Clone, Debug, PartialEq)]
pub struct BoundSelect {
    /// Scope frame for this query's `FROM` / `JOIN` input columns (`SlotId(0..N)`).
    pub input_scope: BindScope,
    /// Bound `WITH` CTEs in definition order.
    pub ctes: Vec<BoundCte>,
    /// `SELECT DISTINCT`.
    pub distinct: bool,
    /// Optional base `FROM` relation (`None` for `SELECT` without `FROM`).
    pub from: Option<BoundFrom>,
    /// Bound `JOIN` clauses.
    pub joins: Vec<BoundJoin>,
    /// Bound `WHERE` predicate.
    pub filter: Option<TypedExpr>,
    /// Bound `GROUP BY` expressions.
    pub group_by: Vec<TypedExpr>,
    /// Bound `HAVING` predicate.
    pub having: Option<TypedExpr>,
    /// Bound `SELECT` projection list (wildcards expanded to explicit [`TypedExpr::Column`]).
    pub projections: Vec<BoundProjection>,
    /// Bound `ORDER BY` items.
    pub order_by: Vec<BoundOrderItem>,
    /// Optional `LIMIT`.
    pub limit: Option<usize>,
    /// Optional `OFFSET`.
    pub offset: Option<usize>,
    /// Bound `LIMIT` expression (`Int64`), when it is not a constant.
    pub limit_expr: Option<TypedExpr>,
    /// Bound `OFFSET` expression (`Int64`), when it is not a constant.
    pub offset_expr: Option<TypedExpr>,
    /// Bound `UNION [ALL]` branches.
    pub unions: Vec<BoundUnionBranch>,
    /// Bound row-locking targets (`FOR UPDATE | FOR SHARE ...`; ADR-0082).
    pub locking: Vec<BoundRowLock>,
    /// Unified output schema `(name, data_type)` shared by `DESCRIBE`, planning, and execution.
    pub output_schema: Vec<(String, DataType)>,
    /// Correlated outer [`ColumnBinding`]s referenced anywhere inside this query (`depth > 0`).
    pub outer_refs: Vec<ColumnBinding>,
    /// The select list holds `*` or `t.*`.
    pub wildcard: bool,
}

/// Binding strictness mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindMode {
    /// Reject unknown tables and unknown columns with errors (used by planning & execution).
    Strict,
    /// Retain unresolved columns / opaque virtual tables as [`ExprType::Unknown`] without failing
    /// (used by metadata `DESCRIBE` on virtual catalog views and forward-reference heuristics).
    Permissive,
}

type BoundTableRef = (BoundFrom, Vec<(String, DataType)>, String);

/// Maximum total view expansions permitted while binding a single statement (bounds exponential
/// view-DAG fanout even below the 16-level nesting depth cap).
const MAX_VIEW_EXPANSIONS: usize = 64;
/// Maximum total bound select/expression nodes visited while binding a single statement
/// (`2 * Limit::AstNodes`, preserving the documented ~20,000-item `IN`/`OR` list contract while
/// bounding view-expansion fanout).
const MAX_BOUND_NODES: usize = 262_144;

/// Unified SQL binder translating the parsed statement into [`BoundSelect`] and
/// [`TypedExpr`] with integer [`ColumnBinding`] / [`SlotId`] coordinates (`ADR-0062`).
pub struct SqlBinder<'a, C: CatalogLookup> {
    catalog: &'a C,
    mode: BindMode,
    resources: Option<&'a dyn rizzdb_core::ctx::Resources>,
    next_scope_id: u32,
    scope_stack: Vec<BindScope>,
    cte_schemas: HashMap<String, std::sync::Arc<[(String, DataType)]>>,
    outer_ref_stack: Vec<Vec<ColumnBinding>>,
    view_stack: Vec<String>,
    view_expansions: usize,
    bound_nodes: usize,
    window_defs: HashMap<String, SqlWindowSpec>,
    in_window: bool,
    /// When enabled for `CREATE VIEW` (`ADR-0099`), collects direct catalog dependencies of the
    /// view definition (entries inside nested views are excluded via `view_stack.is_empty()`).
    dep_sink: Option<Vec<ViewDep>>,
    /// When enabled for `CREATE VIEW` (`ADR-0099`), collects `(start, end, expanded_sql)` byte
    /// spans replacing `*` / `qual.*` with explicit qualified column references.
    star_expansions: Option<Vec<(usize, usize, String)>>,
}

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    /// Creates a new [`SqlBinder`] over `catalog` with the given [`BindMode`].
    #[must_use]
    pub fn new(catalog: &'a C, mode: BindMode) -> Self {
        Self {
            catalog,
            mode,
            resources: None,
            next_scope_id: 0,
            scope_stack: Vec::new(),
            cte_schemas: HashMap::new(),
            outer_ref_stack: Vec::new(),
            view_stack: Vec::new(),
            view_expansions: 0,
            bound_nodes: 0,
            window_defs: HashMap::new(),
            in_window: false,
            dep_sink: None,
            star_expansions: None,
        }
    }

    /// Attaches a cooperative cancellation [`rizzdb_core::ctx::Resources`] hook to this binder.
    #[must_use]
    pub fn with_resources(mut self, resources: &'a dyn rizzdb_core::ctx::Resources) -> Self {
        self.resources = Some(resources);
        self
    }

    fn check_bind_budget(&mut self) -> Result<()> {
        self.bound_nodes += 1;
        if self.bound_nodes > MAX_BOUND_NODES {
            return Err(invalid("query binder node limit exceeded"));
        }
        if self.bound_nodes == 1 || self.bound_nodes.is_multiple_of(64) {
            if let Some(res) = self.resources {
                res.check_cancel()?;
            }
            self.catalog.check_cancel()?;
        }
        Ok(())
    }

    /// Enables capturing direct [`ViewDep`]s and wildcard expansions for `CREATE VIEW`
    /// (`ADR-0099`).
    pub(crate) fn enable_view_capture(&mut self) {
        self.dep_sink = Some(Vec::new());
        self.star_expansions = Some(Vec::new());
    }

    /// Consumes captured `(deps, star_expansions)` after binding a view definition.
    pub(crate) fn take_view_capture(&mut self) -> (Vec<ViewDep>, Vec<(usize, usize, String)>) {
        (
            self.dep_sink.take().unwrap_or_default(),
            self.star_expansions.take().unwrap_or_default(),
        )
    }

    fn capturing_view(&self) -> bool {
        self.dep_sink.is_some() && self.view_stack.is_empty()
    }

    fn record_dep(&mut self, dep: ViewDep) {
        if self.view_stack.is_empty()
            && let Some(sink) = &mut self.dep_sink
            && !sink.contains(&dep)
        {
            sink.push(dep);
        }
    }

    fn record_origins(&mut self, origins: impl IntoIterator<Item = (TableId, ColumnId)>) {
        if !self.capturing_view() {
            return;
        }
        for (table_id, column_id) in origins {
            self.record_dep(ViewDep::Table {
                table_id,
                column_id: Some(column_id),
            });
        }
    }

    fn record_star_expansion(&mut self, span: Option<(usize, usize)>, expanded: String) {
        if self.view_stack.is_empty()
            && let Some((start, end)) = span
            && let Some(exps) = &mut self.star_expansions
        {
            exps.push((start, end, expanded));
        }
    }

    fn alloc_scope_id(&mut self) -> ScopeId {
        let id = ScopeId(self.next_scope_id);
        self.next_scope_id = self.next_scope_id.wrapping_add(1);
        id
    }

    /// `json_col.key` read as `JSON_TEXT(json_col, 'key')` (ADR-0049): when no item in scope is
    /// named `json_col` and it names one `Json` column in scope.
    fn json_dot_path(&mut self, r: &ColRef) -> Result<Option<SqlExpr>> {
        let Some(prefix) = &r.table else {
            return Ok(None);
        };
        let is_item = self.scope_stack.iter().any(|s| {
            s.entries
                .iter()
                .any(|e| e.qualifier.as_deref() == Some(prefix.as_str()))
        });
        if is_item {
            return Ok(None);
        }
        let col = ColRef {
            table: None,
            column: prefix.clone(),
        };
        let json = matches!(
            self.resolve_col(&col),
            Ok(Some(b)) if b.data_type == DataType::Json
        );
        Ok(json.then(|| SqlExpr::Func {
            name: "JSON_TEXT".to_owned(),
            args: vec![
                SqlExpr::Column(col),
                SqlExpr::Literal(Value::text(&r.column)),
            ],
        }))
    }

    /// A column reference; `json_col.key` where no item is named `json_col` is the key's text.
    #[inline(never)]
    fn bind_column(&mut self, col: &ColRef, params: &mut [Option<DataType>]) -> Result<TypedExpr> {
        match self.resolve_col_expr(col) {
            Ok(Some(e)) => Ok(e),
            Ok(None) | Err(Error::UnknownColumnName { .. }) => match self.json_dot_path(col)? {
                Some(call) => self.bind_expr_inner(&call, params),
                None => Ok(match self.resolve_col_expr(col)? {
                    Some(e) => e,
                    None => TypedExpr::UnresolvedColumn(col.clone()),
                }),
            },
            Err(e) => Err(e),
        }
    }

    /// A function call, or a multi-key JSON dot path (see [`Self::json_dot_path_call`]).
    #[inline(never)]
    fn bind_func_or_dot_path(
        &mut self,
        name: &str,
        args: &[SqlExpr],
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        match self.json_dot_path_call(name, args)? {
            Some(call) => self.bind_expr_inner(&call, params),
            None => self.bind_func_expr(name, args, params),
        }
    }

    /// `json_col.key1.key2...` or `schema.table.col`, which the parser reads as
    /// `JSON_TEXT(first.second, 'rest')`.
    fn json_dot_path_call(&mut self, name: &str, args: &[SqlExpr]) -> Result<Option<SqlExpr>> {
        let [SqlExpr::Column(c), SqlExpr::Literal(Value::Text(rest))] = args else {
            return Ok(None);
        };
        if name != "JSON_TEXT" || c.table.is_none() || matches!(self.resolve_col(c), Ok(Some(_))) {
            return Ok(None);
        }
        // Check `schema.table.col` against in-scope relations (whose default qualifier is the
        // bare table name) before falling back to JSON dot-path extraction.
        if !rest.contains('.') {
            let schema_qualified = ColRef {
                table: Some(c.column.clone()),
                column: rest.to_string(),
            };
            if matches!(self.resolve_col(&schema_qualified), Ok(Some(_))) {
                return Ok(Some(SqlExpr::Column(schema_qualified)));
            }
        }
        Ok(self.json_dot_path(c)?.map(|_| SqlExpr::Func {
            name: name.to_owned(),
            args: vec![
                SqlExpr::Column(ColRef {
                    table: None,
                    column: c.table.clone().unwrap_or_default(),
                }),
                SqlExpr::Literal(Value::text(&format!("{}.{rest}", c.column))),
            ],
        }))
    }

    /// Resolves `r` across the lexical scope stack (`depth == 0` is active scope, `depth > 0`
    /// walks outer scopes and records correlated references in `outer_ref_stack`).
    fn resolve_col(&mut self, r: &ColRef) -> Result<Option<ColumnBinding>> {
        let capture = self.capturing_view();
        let mut matched: Option<(ColumnBinding, Vec<(TableId, ColumnId)>)> = None;
        for (rev_idx, scope) in self.scope_stack.iter().rev().enumerate() {
            if let Some(entry) = scope.resolve_local_entry(r)? {
                let mut binding = entry.binding;
                let depth = u16::try_from(rev_idx).unwrap_or(u16::MAX);
                binding.depth = depth;
                let origins = if capture {
                    entry.origins().collect()
                } else {
                    Vec::new()
                };
                matched = Some((binding, origins));
                break;
            }
        }
        if let Some((binding, origins)) = matched {
            if binding.depth > 0
                && let Some(outer_refs) = self.outer_ref_stack.last_mut()
                && !outer_refs.contains(&binding)
            {
                outer_refs.push(binding);
            }
            if !origins.is_empty() {
                self.record_origins(origins);
            }
            return Ok(Some(binding));
        }
        if self.mode == BindMode::Permissive {
            return Ok(None);
        }
        Err(Error::UnknownColumnName {
            name: match &r.table {
                Some(t) => format!("{t}.{}", r.column),
                None => r.column.clone(),
            },
        })
    }

    /// Like [`Self::resolve_col`], returning a `COALESCE` expression for unqualified references
    /// to common columns merged by a `NATURAL FULL JOIN`.
    fn resolve_col_expr(&mut self, r: &ColRef) -> Result<Option<TypedExpr>> {
        let capture = self.capturing_view();
        type ResolvedColMatch = (TypedExpr, Vec<ColumnBinding>, Vec<(TableId, ColumnId)>);
        let mut matched: Option<ResolvedColMatch> = None;
        for (rev_idx, scope) in self.scope_stack.iter().rev().enumerate() {
            if let Some(entry) = scope.resolve_local_entry(r)? {
                let depth = u16::try_from(rev_idx).unwrap_or(u16::MAX);
                let origins = if capture {
                    entry.origins().collect()
                } else {
                    Vec::new()
                };
                if r.table.is_none() && !entry.coalesce_with.is_empty() {
                    let expr = entry.to_expr(depth);
                    let outer = if depth > 0 {
                        std::iter::once(entry.binding)
                            .chain(entry.coalesce_with.iter().copied())
                            .map(|mut b| {
                                b.depth = depth;
                                b
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    matched = Some((expr, outer, origins));
                } else {
                    let mut binding = entry.binding;
                    binding.depth = depth;
                    let outer = if depth > 0 { vec![binding] } else { Vec::new() };
                    matched = Some((TypedExpr::Column(binding), outer, origins));
                }
                break;
            }
        }
        if let Some((expr, outer, origins)) = matched {
            if !outer.is_empty()
                && let Some(outer_refs) = self.outer_ref_stack.last_mut()
            {
                for b in outer {
                    if !outer_refs.contains(&b) {
                        outer_refs.push(b);
                    }
                }
            }
            if !origins.is_empty() {
                self.record_origins(origins);
            }
            return Ok(Some(expr));
        }
        if self.mode == BindMode::Permissive {
            return Ok(None);
        }
        Err(Error::UnknownColumnName {
            name: match &r.table {
                Some(t) => format!("{t}.{}", r.column),
                None => r.column.clone(),
            },
        })
    }

    /// Binds a [`SelectStmt`] into a typed [`BoundSelect`], also inferring any positional parameter
    /// types in `params`.
    pub(crate) fn bind_select(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<BoundSelect> {
        self.bind_select_boxed(select, params).map(|b| *b)
    }

    #[inline(never)]
    fn bind_select_boxed(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<Box<BoundSelect>> {
        self.check_bind_budget()?;
        let saved_ctes = self.cte_schemas.clone();
        let saved_in_window = std::mem::replace(&mut self.in_window, false);
        let scope_id = self.alloc_scope_id();

        // Push this query's scope (initially empty so CTEs, FROM table functions, and derived
        // tables cannot see peer FROM tables yet while outer refs resolve at `depth >= 1`) and
        // its outer-ref collector before binding CTEs/FROM/JOINs.
        self.scope_stack.push(BindScope::new(scope_id));
        self.outer_ref_stack.push(Vec::new());

        let result = self.bind_select_body(select, params, scope_id);

        let my_outer_refs = self.outer_ref_stack.pop().unwrap_or_default();
        self.scope_stack.pop();
        self.in_window = saved_in_window;
        self.cte_schemas = saved_ctes;

        // Propagate any outer refs targeting grandparents (`depth > 1`) up to the enclosing query.
        if let Some(parent_outer) = self.outer_ref_stack.last_mut() {
            for b in my_outer_refs {
                if b.depth > 1 {
                    let lifted = ColumnBinding {
                        depth: b.depth - 1,
                        ..b
                    };
                    if !parent_outer.contains(&lifted) {
                        parent_outer.push(lifted);
                    }
                }
            }
        }

        result
    }

    #[inline(never)]
    fn bind_select_body(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
        scope_id: ScopeId,
    ) -> Result<Box<BoundSelect>> {
        let bound_ctes = if select.ctes.is_empty() {
            Vec::new()
        } else {
            self.bind_select_ctes(select, params)?
        };
        let mut scope = BindScope::new(scope_id);

        // Bind FROM relation (with empty inner scope on top of stack).
        let mut seen_quals: Vec<String> = Vec::new();
        let bound_from = match &select.from {
            Some(tr) => {
                let (bf, cols, qual) = self.bind_table_ref(tr, params)?;
                seen_quals.push(qual.clone());
                let slots = scope.push_item(Some(qual), cols)?;
                if let BoundFrom::Table { table_id, def, .. } = &bf {
                    scope.stamp_origins(slots, *table_id, def);
                }
                Some(bf)
            }
            None => None,
        };

        // Bind JOINs incrementally so each ON predicate sees the left+right tables joined so
        // far, while right-hand derived tables/table functions still see an empty inner scope.
        let mut bound_joins = Vec::with_capacity(select.joins.len());
        for join in &select.joins {
            if let Some(top) = self.scope_stack.last_mut() {
                *top = BindScope::new(scope_id);
            }
            let (right, cols, qual) = self.bind_table_ref(&join.table, params)?;
            if !matches!(join.kind, JoinKind::Semi | JoinKind::Anti) {
                if self.mode == BindMode::Strict && seen_quals.contains(&qual) {
                    return Err(invalid(format!(
                        "table name {qual:?} specified more than once"
                    )));
                }
                seen_quals.push(qual.clone());
            }
            let joined = scope.push_join(Some(qual), cols, join.natural)?;
            if let BoundFrom::Table { table_id, def, .. } = &right {
                scope.stamp_origins(joined.slots.clone(), *table_id, def);
            }
            if join.natural && self.capturing_view() {
                let nat_origins: Vec<(TableId, ColumnId)> = joined
                    .natural_pairs
                    .iter()
                    .flat_map(|&(l, r)| {
                        scope.entries[l].origins().chain(scope.entries[r].origins())
                    })
                    .collect();
                self.record_origins(nat_origins);
            }
            let bound_on = match &join.on {
                Some(on_expr) => {
                    if let Some(top) = self.scope_stack.last_mut() {
                        *top = scope.clone();
                    }
                    let b = self.bind_condition(on_expr, "JOIN ON", params)?;
                    if self.mode == BindMode::Strict && contains_window(&b) {
                        return Err(invalid("window functions are not allowed in JOIN ON"));
                    }
                    Some(b)
                }
                None => None,
            };
            scope.close_join(join.kind, &joined);
            bound_joins.push(BoundJoin {
                kind: join.kind,
                natural: join.natural,
                right,
                on: bound_on,
            });
        }

        // The scope moves onto the stack while the clauses bind and is taken back after.
        if let Some(top) = self.scope_stack.last_mut() {
            *top = scope;
        }
        self.bind_select_after_from(
            select,
            params,
            scope_id,
            bound_ctes,
            bound_from,
            bound_joins,
        )
    }

    #[inline(never)]
    fn bind_select_ctes(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<Vec<BoundCte>> {
        let mut bound_ctes = Vec::with_capacity(select.ctes.len());
        for cte in &select.ctes {
            if select.recursive && select_references_table(&cte.query, &cte.name) {
                let Some(rec_idx) = cte
                    .query
                    .unions
                    .iter()
                    .position(|(_, _, b)| select_references_table(b, &cte.name))
                else {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                            cte.name
                        ),
                    });
                };
                let (rec_op, union_all, _) = &cte.query.unions[rec_idx];
                if *rec_op != SetOp::Union {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                            cte.name
                        ),
                    });
                }
                if !cte.query.order_by.is_empty() {
                    return Err(Error::Unsupported {
                        message: "ORDER BY in a recursive query is not implemented".into(),
                    });
                }
                if cte.query.offset.is_some() || cte.query.offset_expr.is_some() {
                    return Err(Error::Unsupported {
                        message: "OFFSET in a recursive query is not implemented".into(),
                    });
                }
                if cte.query.limit.is_some() || cte.query.limit_expr.is_some() {
                    return Err(Error::Unsupported {
                        message: "LIMIT in a recursive query is not implemented".into(),
                    });
                }
                if !cte.query.locking.is_empty() {
                    return Err(Error::Unsupported {
                        message: "FOR UPDATE/SHARE in a recursive query is not implemented".into(),
                    });
                }
                let mut anchor = cte.query.clone();
                let mut tail = anchor.unions.split_off(rec_idx);
                if select_references_table(&anchor, &cte.name) {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "recursive reference to query \"{}\" must not appear within its non-recursive term",
                            cte.name
                        ),
                    });
                }
                let (_, _, mut rec_step) = tail.remove(0);
                if !tail.is_empty() {
                    if tail.iter().any(|(op, _, _)| *op != SetOp::Union) {
                        return Err(Error::InvalidQuery {
                            message: format!(
                                "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                                cte.name
                            ),
                        });
                    }
                    rec_step.unions.extend(tail);
                }
                let mut bound_anchor =
                    crate::coercion::TypeCoercer::coerce_select(self.bind_select(&anchor, params)?);
                let mut cols = bound_anchor.output_schema.clone();
                if let Some(rename) = &cte.columns {
                    check_alias_count(&cte.name, cols.len(), rename.len())?;
                    for (dst, new_name) in cols.iter_mut().zip(rename.iter()) {
                        dst.0 = new_name.clone();
                    }
                }
                self.cte_schemas
                    .insert(cte.name.clone(), std::sync::Arc::from(cols.clone()));
                let mut bound_step = crate::coercion::TypeCoercer::coerce_select(
                    self.bind_select(&rec_step, params)?,
                );
                if bound_step.output_schema.len() != cols.len() {
                    return Err(Error::InvalidQuery {
                        message: "each UNION query must have the same number of columns".into(),
                    });
                }
                let mut widened = false;
                for (col_idx, (_, col_dt)) in cols.iter_mut().enumerate() {
                    let a_dt = bound_select_typed_col_type(&bound_anchor, col_idx);
                    let r_dt = bound_select_typed_col_type(&bound_step, col_idx);
                    let common = match (a_dt, r_dt) {
                        (Some(a), Some(r)) => {
                            Some(a.common_type(r).ok_or_else(|| Error::InvalidQuery {
                                message: format!(
                                    "recursive query \"{}\" column {} types {a:?} and {r:?} cannot be matched",
                                    cte.name,
                                    col_idx + 1
                                ),
                            })?)
                        }
                        (Some(a), None) => Some(a),
                        (None, Some(r)) => Some(r),
                        (None, None) => None,
                    };
                    if let Some(common) = common {
                        if *col_dt != common {
                            *col_dt = common;
                            widened = true;
                        }
                        propagate_union_col_type(&mut bound_anchor, col_idx, common, params)?;
                        propagate_union_col_type(&mut bound_step, col_idx, common, params)?;
                    }
                }
                if widened {
                    self.cte_schemas
                        .insert(cte.name.clone(), std::sync::Arc::from(cols.clone()));
                    bound_step = crate::coercion::TypeCoercer::coerce_select(
                        self.bind_select(&rec_step, params)?,
                    );
                    for (col_idx, (_, col_dt)) in cols.iter_mut().enumerate() {
                        propagate_union_col_type(&mut bound_step, col_idx, *col_dt, params)?;
                    }
                }
                bound_anchor.output_schema = cols.clone();
                bound_step.output_schema = cols;
                bound_ctes.push(BoundCte {
                    name: cte.name.clone(),
                    recursive: true,
                    union_all: *union_all,
                    materialized: cte.materialized,
                    query: bound_anchor,
                    recursive_term: Some(bound_step),
                });
            } else {
                let bound_cte = crate::coercion::TypeCoercer::coerce_select(
                    self.bind_select(&cte.query, params)?,
                );
                let mut cols = bound_cte.output_schema.clone();
                if let Some(rename) = &cte.columns {
                    check_alias_count(&cte.name, cols.len(), rename.len())?;
                    for (dst, new_name) in cols.iter_mut().zip(rename.iter()) {
                        dst.0 = new_name.clone();
                    }
                }
                self.cte_schemas
                    .insert(cte.name.clone(), std::sync::Arc::from(cols));
                bound_ctes.push(BoundCte {
                    name: cte.name.clone(),
                    recursive: false,
                    union_all: false,
                    materialized: cte.materialized,
                    query: bound_cte,
                    recursive_term: None,
                });
            }
        }
        Ok(bound_ctes)
    }

    #[inline(never)]
    fn bind_select_after_from(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
        scope_id: ScopeId,
        bound_ctes: Vec<BoundCte>,
        bound_from: Option<BoundFrom>,
        bound_joins: Vec<BoundJoin>,
    ) -> Result<Box<BoundSelect>> {
        let check_col_limit = |count: usize| -> Result<()> {
            crate::Limit::Columns.check(count, || "query".into())?;
            Ok(())
        };
        let filter = select
            .filter
            .as_ref()
            .map(|f| self.bind_condition(f, "WHERE", params))
            .transpose()?;
        if self.mode == BindMode::Strict && filter.as_ref().is_some_and(contains_window) {
            return Err(invalid("window functions are not allowed in WHERE"));
        }
        let group_by_sql = match self.scope_stack.last() {
            Some(top) => crate::grouping::expand_group_by_aliases(select, top)?,
            None => select.group_by.clone(),
        };
        let group_by: Vec<TypedExpr> = group_by_sql
            .iter()
            .map(|g| self.bind_expr_inner(g, params))
            .collect::<Result<_>>()?;
        if self.mode == BindMode::Strict && group_by.iter().any(contains_window) {
            return Err(invalid("window functions are not allowed in GROUP BY"));
        }
        let having = select
            .having
            .as_ref()
            .map(|h| {
                let h = crate::grouping::resolve_having_aliases(
                    h,
                    select,
                    &group_by_sql,
                    self.scope_stack.last(),
                );
                self.bind_condition(&h, "HAVING", params)
            })
            .transpose()?;
        if self.mode == BindMode::Strict && having.as_ref().is_some_and(contains_window) {
            return Err(invalid("window functions are not allowed in HAVING"));
        }

        if select.from.is_none()
            && self.mode == BindMode::Strict
            && crate::grouping::select_is_aggregate(select)
        {
            return Err(invalid("aggregates and GROUP BY require a FROM clause"));
        }

        // Register named WINDOW clauses for this SELECT (restored unconditionally below).
        let saved_windows = if select.windows.is_empty() && self.window_defs.is_empty() {
            None
        } else {
            let prev = std::mem::take(&mut self.window_defs);
            for (wname, wspec) in &select.windows {
                if self.window_defs.contains_key(wname) {
                    self.window_defs = prev;
                    return Err(invalid(format!("window {wname:?} is already defined")));
                }
                self.window_defs.insert(wname.clone(), wspec.clone());
            }
            Some(prev)
        };
        // Bind SELECT projections (expanding `*` and `table.*`).
        let mut projections = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Wildcard(span) => {
                    if select.from.is_none() && self.mode == BindMode::Strict {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(invalid("SELECT * with no tables specified is not valid"));
                    }
                    let capture = self.capturing_view();
                    let mut star_origins = Vec::new();
                    let mut star_sql = Vec::new();
                    let mut star_expandable = span.is_some();
                    {
                        let Some(scope) = self.scope_stack.last() else {
                            continue;
                        };
                        for entry in scope.star() {
                            if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                                if let Some(prev) = saved_windows {
                                    self.window_defs = prev;
                                }
                                return Err(e);
                            }
                            if capture {
                                star_origins.extend(entry.origins());
                                if star_expandable {
                                    if let Some(rendered) = format_expanded_entry(scope, entry) {
                                        star_sql.push(rendered);
                                    } else {
                                        star_expandable = false;
                                    }
                                }
                            }
                            projections.push(BoundProjection {
                                name: entry.name.clone(),
                                expr: entry.to_expr(0),
                                data_type: entry.binding.data_type,
                            });
                        }
                    }
                    if !star_origins.is_empty() {
                        self.record_origins(star_origins);
                    }
                    if star_expandable && !star_sql.is_empty() {
                        self.record_star_expansion(*span, star_sql.join(", "));
                    }
                }
                SelectItem::QualifiedWildcard(qual, span) => {
                    let mut matched = false;
                    let capture = self.capturing_view();
                    let mut star_origins = Vec::new();
                    let mut star_sql = Vec::new();
                    let mut star_expandable = span.is_some();
                    {
                        let Some(scope) = self.scope_stack.last() else {
                            continue;
                        };
                        for entry in scope.qualified_star(qual) {
                            matched = true;
                            if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                                if let Some(prev) = saved_windows {
                                    self.window_defs = prev;
                                }
                                return Err(e);
                            }
                            if capture {
                                star_origins.extend(entry.origins());
                                if star_expandable {
                                    if entry_ref_is_unambiguous(scope, entry) {
                                        star_sql.push(format_qualified_entry(entry));
                                    } else {
                                        star_expandable = false;
                                    }
                                }
                            }
                            projections.push(BoundProjection {
                                name: entry.name.clone(),
                                expr: TypedExpr::Column(entry.binding),
                                data_type: entry.binding.data_type,
                            });
                        }
                    }
                    if !matched && self.mode == BindMode::Strict {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(Error::UnknownTableName { name: qual.clone() });
                    }
                    if !star_origins.is_empty() {
                        self.record_origins(star_origins);
                    }
                    if star_expandable && !star_sql.is_empty() {
                        self.record_star_expansion(*span, star_sql.join(", "));
                    }
                }
                SelectItem::Column { col, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let expr = match self.bind_expr_inner(&SqlExpr::Column(col.clone()), params) {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    let dt = expr.describe_data_type().unwrap_or(DataType::Int64);
                    let name = alias.clone().unwrap_or_else(|| col.column.clone());
                    projections.push(BoundProjection {
                        name,
                        expr,
                        data_type: dt,
                    });
                }
                SelectItem::Agg { func, col, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let arg_expr = match col
                        .as_ref()
                        .map(|c| self.bind_expr_inner(&SqlExpr::Column(c.clone()), params))
                        .transpose()
                    {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    let out_ty = agg_output_type(
                        *func,
                        arg_expr.as_ref().and_then(TypedExpr::describe_data_type),
                    );
                    let name = alias.clone().unwrap_or_else(|| func.name().to_owned());
                    projections.push(BoundProjection {
                        name,
                        expr: TypedExpr::Agg {
                            func: *func,
                            arg: arg_expr.map(Box::new),
                            delim: None,
                            filter: None,
                            order_by: None,
                            ty: out_ty,
                        },
                        data_type: out_ty,
                    });
                }
                SelectItem::Expr { expr, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let bound_expr = match self.bind_expr_inner(expr, params) {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    // PostgreSQL resolves all-unknown / all-NULL projection expressions
                    // (e.g. `COALESCE(NULL, NULL)`, `GREATEST(NULL, NULL)`, `SELECT NULL`)
                    // to `TEXT` (OID 25), not `INT8` (OID 20).
                    let dt = bound_expr.describe_data_type().unwrap_or(DataType::Text);
                    let name = alias
                        .clone()
                        .unwrap_or_else(|| figure_col_name(expr, Some(&bound_expr)));
                    projections.push(BoundProjection {
                        name,
                        expr: bound_expr,
                        data_type: dt,
                    });
                }
            }
        }

        // Bind non-set-op ORDER BY against projections + FROM scope; set-operation ORDER BY is
        // bound after `unions` strictly against the unified `output_schema`.
        let mut order_by = Vec::with_capacity(select.order_by.len());
        if select.unions.is_empty() {
            let bind_order_res: Result<()> = (|| {
                for OrderItem { target, order } in &select.order_by {
                    let bound_target = match target {
                        OrderTarget::Ordinal(ord) => {
                            if *ord == 0 || *ord > projections.len() {
                                if self.mode == BindMode::Strict {
                                    return Err(invalid(format!(
                                        "ORDER BY position {ord} is out of range (1..={})",
                                        projections.len()
                                    )));
                                }
                                BoundOrderTarget::OutputSlot(SlotId(0))
                            } else {
                                BoundOrderTarget::OutputSlot(SlotId(*ord - 1))
                            }
                        }
                        OrderTarget::Col(col) => {
                            let alias_hits =
                                order_output_hits(col, projections.iter().map(|p| p.name.as_str()));
                            if let [pos, rest @ ..] = alias_hits.as_slice() {
                                if self.mode == BindMode::Strict
                                    && rest
                                        .iter()
                                        .any(|&i| projections[i].expr != projections[*pos].expr)
                                {
                                    return Err(invalid(format!(
                                        "ambiguous ORDER BY column {:?}",
                                        col.column
                                    )));
                                }
                                order_by.push(BoundOrderItem {
                                    target: BoundOrderTarget::OutputSlot(SlotId(*pos)),
                                    order: *order,
                                });
                                continue;
                            }
                            match self.resolve_col_expr(col) {
                                Ok(Some(e)) => BoundOrderTarget::Expr(e),
                                Ok(None) | Err(Error::UnknownColumnName { .. })
                                    if let Some(call) = self.json_dot_path(col)? =>
                                {
                                    BoundOrderTarget::Expr(self.bind_expr_inner(&call, params)?)
                                }
                                Ok(None) | Err(Error::UnknownColumnName { .. }) => {
                                    if self.mode == BindMode::Permissive {
                                        BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(
                                            col.clone(),
                                        ))
                                    } else {
                                        return Err(Error::UnknownColumnName {
                                            name: col.column.clone(),
                                        });
                                    }
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        OrderTarget::Agg { func, col } => {
                            let arg_expr = col
                                .as_ref()
                                .map(|c| self.bind_expr_inner(&SqlExpr::Column(c.clone()), params))
                                .transpose()?;
                            let out_ty = agg_output_type(
                                *func,
                                arg_expr.as_ref().and_then(TypedExpr::describe_data_type),
                            );
                            BoundOrderTarget::Expr(TypedExpr::Agg {
                                func: *func,
                                arg: arg_expr.map(Box::new),
                                delim: None,
                                filter: None,
                                order_by: None,
                                ty: out_ty,
                            })
                        }
                        OrderTarget::Expr(e) => {
                            BoundOrderTarget::Expr(self.bind_expr_inner(e, params)?)
                        }
                    };
                    order_by.push(BoundOrderItem {
                        target: bound_target,
                        order: *order,
                    });
                }
                Ok(())
            })();
            if let Some(prev) = saved_windows {
                self.window_defs = prev;
            }
            bind_order_res?;
        } else if let Some(prev) = saved_windows {
            self.window_defs = prev;
        }

        if select.unions.is_empty() && self.mode == BindMode::Strict {
            for item in &order_by {
                let dt = match &item.target {
                    BoundOrderTarget::OutputSlot(s) => projections.get(s.0).map(|p| p.data_type),
                    BoundOrderTarget::Expr(e) => e.describe_data_type(),
                };
                if dt.is_some_and(|dt| !dt.is_orderable()) {
                    return Err(invalid("ORDER BY on Json"));
                }
            }
        }
        // PostgreSQL rule (`42P10`): under `SELECT DISTINCT`, each sort key is an output.
        if select.unions.is_empty() && select.distinct && self.mode == BindMode::Strict {
            for item in &order_by {
                if let BoundOrderTarget::Expr(e) = &item.target
                    && !matches!(e, TypedExpr::Literal(..))
                    && !projections.iter().any(|p| p.expr == *e)
                {
                    return Err(invalid(
                        "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                    ));
                }
            }
        }

        let mut bind_count = |e: &Option<Box<SqlExpr>>| -> Result<Option<TypedExpr>> {
            e.as_ref()
                .map(|e| {
                    let mut bound = self.bind_expr_inner(e, params)?;
                    param_as(&mut bound, DataType::Int64, params);
                    check_count_expr(&bound)?;
                    Ok(bound)
                })
                .transpose()
        };
        let limit_expr = bind_count(&select.limit_expr)?;
        let offset_expr = bind_count(&select.offset_expr)?;

        // Bind UNION / INTERSECT / EXCEPT [ALL] branches outside the left arm's FROM scope
        // (but with same CTEs).
        let mut unions = Vec::with_capacity(select.unions.len());
        if !select.unions.is_empty() {
            let saved_scope = self.scope_stack.pop();
            let saved_outer = self.outer_ref_stack.pop();
            let mut branch_res: Result<()> = Ok(());
            for (op, all, branch) in &select.unions {
                match self.bind_select(branch, params) {
                    Ok(bound_branch) => {
                        if bound_branch.output_schema.len() != projections.len() {
                            let op_name = match op {
                                SetOp::Union => "UNION",
                                SetOp::Intersect => "INTERSECT",
                                SetOp::Except => "EXCEPT",
                            };
                            branch_res = Err(invalid(format!(
                                "each {op_name} query must have the same number of columns (left has {}, right has {})",
                                projections.len(),
                                bound_branch.output_schema.len()
                            )));
                            break;
                        }
                        unions.push(BoundUnionBranch {
                            op: *op,
                            all: *all,
                            select: bound_branch,
                        });
                    }
                    Err(e) => {
                        branch_res = Err(e);
                        break;
                    }
                }
            }
            if let Some(s) = saved_scope {
                self.scope_stack.push(s);
            }
            if let Some(mut o) = saved_outer {
                for ub in &unions {
                    for b in &ub.select.outer_refs {
                        if !o.contains(b) {
                            o.push(*b);
                        }
                    }
                }
                self.outer_ref_stack.push(o);
            }
            branch_res?;
        }

        // Compute unified output schema (folding UNION branch column types so untyped NULLs,
        // `$n` parameters, and untyped string literals adopt their sibling branches' type).
        let mut output_schema: Vec<(String, DataType)> = projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        if !unions.is_empty() {
            for (col_idx, (_, col_dt)) in output_schema.iter_mut().enumerate() {
                let first_dt = projections
                    .get(col_idx)
                    .filter(|p| !is_untyped_text_literal(&p.expr))
                    .and_then(|p| p.expr.expr_type().as_data_type());
                let branch_dts = std::iter::once(first_dt).chain(
                    unions
                        .iter()
                        .map(|ub| bound_select_typed_col_type(&ub.select, col_idx)),
                );
                // Untyped `NULL`, `$n`, and string literals take their peers' type; typed arms
                // must share one.
                let mut common: Option<DataType> = None;
                for dt in branch_dts.flatten() {
                    common = Some(match common {
                        None => dt,
                        Some(prev) => prev.common_type(dt).ok_or_else(|| Error::InvalidQuery {
                            message: format!("UNION types {prev:?} and {dt:?} cannot be matched"),
                        })?,
                    });
                }
                let common = common.or_else(|| {
                    let any_text_lit = projections
                        .get(col_idx)
                        .is_some_and(|p| is_untyped_text_literal(&p.expr))
                        || unions
                            .iter()
                            .any(|ub| bound_select_has_text_lit(&ub.select, col_idx));
                    any_text_lit.then_some(DataType::Text)
                });
                if let Some(common) = common {
                    *col_dt = common;
                    if let Some(proj) = projections.get_mut(col_idx) {
                        param_as(&mut proj.expr, common, params);
                        coerce_untyped_literal_to(&mut proj.expr, common)?;
                        proj.data_type = common;
                    }
                    for ub in &mut unions {
                        propagate_union_col_type(&mut ub.select, col_idx, common, params)?;
                    }
                }
            }

            // PostgreSQL rule (`transformSetOperationStmt`): trailing set-operation `ORDER BY`
            // resolves strictly against the unified output schema (unqualified result column names
            // or ordinals only — never the first arm's `FROM` scope, qualified names, or arbitrary
            // expressions).
            for OrderItem { target, order } in &select.order_by {
                let bound_target = match target {
                    OrderTarget::Ordinal(ord) => {
                        if *ord == 0 || *ord > output_schema.len() {
                            if self.mode == BindMode::Strict {
                                return Err(invalid(format!(
                                    "ORDER BY position {ord} is out of range (1..={})",
                                    output_schema.len()
                                )));
                            }
                            BoundOrderTarget::OutputSlot(SlotId(0))
                        } else {
                            BoundOrderTarget::OutputSlot(SlotId(*ord - 1))
                        }
                    }
                    OrderTarget::Col(col) => {
                        if col.table.is_some() {
                            if self.mode == BindMode::Permissive {
                                BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(col.clone()))
                            } else {
                                return Err(invalid(
                                    "invalid UNION/INTERSECT/EXCEPT ORDER BY clause: only result column names or positions can be used",
                                ));
                            }
                        } else {
                            let alias_hits = order_output_hits(
                                col,
                                output_schema.iter().map(|(name, _)| name.as_str()),
                            );
                            match alias_hits.as_slice() {
                                [pos] => BoundOrderTarget::OutputSlot(SlotId(*pos)),
                                [pos, ..] => {
                                    if self.mode == BindMode::Strict {
                                        return Err(invalid(format!(
                                            "ambiguous ORDER BY column {:?}",
                                            col.column
                                        )));
                                    }
                                    BoundOrderTarget::OutputSlot(SlotId(*pos))
                                }
                                [] => {
                                    if self.mode == BindMode::Permissive {
                                        BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(
                                            col.clone(),
                                        ))
                                    } else {
                                        return Err(Error::UnknownColumnName {
                                            name: col.column.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    OrderTarget::Agg { .. } | OrderTarget::Expr(_) => {
                        if self.mode == BindMode::Strict {
                            return Err(invalid(
                                "invalid UNION/INTERSECT/EXCEPT ORDER BY clause: only result column names or positions can be used",
                            ));
                        }
                        BoundOrderTarget::OutputSlot(SlotId(0))
                    }
                };
                if self.mode == BindMode::Strict
                    && let BoundOrderTarget::OutputSlot(slot) = &bound_target
                    && output_schema
                        .get(slot.0)
                        .is_some_and(|(_, dt)| !dt.is_orderable())
                {
                    return Err(invalid("ORDER BY on Json"));
                }
                order_by.push(BoundOrderItem {
                    target: bound_target,
                    order: *order,
                });
            }
        }

        let mut locking: Vec<BoundRowLock> = Vec::new();
        if !select.locking.is_empty() {
            if select.distinct {
                return Err(Error::InvalidQuery {
                    message: "FOR UPDATE/SHARE is not allowed with DISTINCT clause".into(),
                });
            }
            if !group_by.is_empty() {
                return Err(Error::InvalidQuery {
                    message: "FOR UPDATE/SHARE is not allowed with GROUP BY clause".into(),
                });
            }
            if having.is_some() {
                return Err(Error::InvalidQuery {
                    message: "FOR UPDATE/SHARE is not allowed with HAVING clause".into(),
                });
            }
            if !unions.is_empty() {
                return Err(Error::InvalidQuery {
                    message: "FOR UPDATE/SHARE is not allowed with UNION".into(),
                });
            }
            if crate::grouping::select_is_aggregate(select) {
                return Err(Error::InvalidQuery {
                    message: "FOR UPDATE/SHARE is not allowed with aggregate functions".into(),
                });
            }

            // Collect base tables in FROM/JOIN order: `(relation_index, table_id, qualifier)`.
            let mut base_tables: Vec<(usize, TableId, String)> = Vec::new();
            if let Some(BoundFrom::Table { def, qualifier, .. }) = &bound_from {
                base_tables.push((0, def.id, qualifier.clone()));
            }
            for (i, j) in bound_joins.iter().enumerate() {
                if let BoundFrom::Table { def, qualifier, .. } = &j.right {
                    base_tables.push((i + 1, def.id, qualifier.clone()));
                }
            }

            let mut push_lock = |entry: BoundRowLock| {
                if let Some(existing) = locking
                    .iter_mut()
                    .find(|l| l.relation_index == entry.relation_index)
                {
                    existing.mode = existing.mode.max_mode(entry.mode);
                    existing.wait = entry.wait;
                } else {
                    locking.push(entry);
                }
            };

            for clause in &select.locking {
                if clause.of_tables.is_empty() {
                    for &(relation_index, table, _) in &base_tables {
                        push_lock(BoundRowLock {
                            table,
                            relation_index,
                            mode: clause.mode,
                            wait: clause.wait,
                        });
                    }
                } else {
                    for target_name in &clause.of_tables {
                        let found = base_tables
                            .iter()
                            .find(|(_, _, q)| q.eq_ignore_ascii_case(target_name));
                        let Some(&(relation_index, table, _)) = found else {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "FOR UPDATE/SHARE OF table \"{target_name}\" not found in FROM clause"
                                ),
                            });
                        };
                        push_lock(BoundRowLock {
                            table,
                            relation_index,
                            mode: clause.mode,
                            wait: clause.wait,
                        });
                    }
                }
            }
        }

        let outer_refs = self.outer_ref_stack.last().cloned().unwrap_or_default();
        let scope = if let Some(top) = self.scope_stack.last_mut() {
            std::mem::replace(top, BindScope::new(scope_id))
        } else {
            BindScope::new(scope_id)
        };

        Ok(Box::new(BoundSelect {
            input_scope: scope,
            ctes: bound_ctes,
            distinct: select.distinct,
            from: bound_from,
            joins: bound_joins,
            filter,
            group_by,
            having,
            projections,
            order_by,
            limit: select.limit,
            offset: select.offset,
            limit_expr,
            offset_expr,
            unions,
            locking,
            output_schema,
            outer_refs,
            wildcard: select.items.iter().any(|it| {
                matches!(
                    it,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
                )
            }),
        }))
    }

    fn bind_table_ref(
        &mut self,
        tr: &TableRef,
        params: &mut [Option<DataType>],
    ) -> Result<BoundTableRef> {
        let qualifier = tr.qualifier();
        if let Some(sub) = &tr.subquery {
            let bound = Box::new(crate::coercion::TypeCoercer::coerce_select(
                *self.bind_select_boxed(sub, params)?,
            ));
            let mut cols = bound.output_schema.clone();
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok((
                BoundFrom::Subquery {
                    query: bound,
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                },
                cols,
                qualifier,
            ));
        }
        if let Some((func_name, args)) = &tr.table_func {
            let bound_args: Vec<TypedExpr> = args
                .iter()
                .map(|a| self.bind_expr_inner(a, params))
                .collect::<Result<_>>()?;
            let mut cols = table_func_columns(func_name, &bound_args, tr.with_ordinality);
            // A single-column table function's column takes the item's name (its alias), as in
            // PostgreSQL: `generate_series(1, 3) s` yields column `s`.
            cols[0].0.clone_from(&tr.name);
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok((
                BoundFrom::TableFunc {
                    name: func_name.clone(),
                    args: bound_args,
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                    with_ordinality: tr.with_ordinality,
                },
                cols,
                qualifier,
            ));
        }
        if let Some(cte_cols) = self.cte_schemas.get(&tr.name) {
            let mut cols = cte_cols.to_vec();
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok((
                BoundFrom::CteRef {
                    cte_name: tr.name.clone(),
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                },
                cols,
                qualifier,
            ));
        }
        match self.catalog.resolve_relation(&tr.name) {
            Ok(crate::ResolvedRelation::Table { id: tid, schema }) => {
                let def = self.catalog.table_def(tid)?;
                self.record_dep(ViewDep::Table {
                    table_id: tid,
                    column_id: None,
                });
                if !tr.name.contains('.') {
                    let (_, bare) = rizzdb_core::split_schema_name(&def.name);
                    let qualified = crate::quote_qualified_ident(&schema, bare);
                    self.record_star_expansion(tr.name_span, qualified);
                }
                let mut cols: Vec<(String, DataType)> = def
                    .live_columns()
                    .map(|(_, c)| (c.name.clone(), c.data_type))
                    .collect();
                apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
                Ok((
                    BoundFrom::Table {
                        table_id: tid,
                        def,
                        qualifier: qualifier.clone(),
                    },
                    cols,
                    qualifier,
                ))
            }
            Ok(crate::ResolvedRelation::View { def: view, schema }) => {
                self.check_bind_budget()?;
                let key = view.name.to_ascii_lowercase();
                if self.view_stack.contains(&key) {
                    return Err(invalid(format!(
                        "infinite recursion detected in rules for relation {:?}",
                        view.name
                    )));
                }
                if self.view_stack.len() >= 16 {
                    return Err(invalid("view nesting depth limit exceeded"));
                }
                self.view_expansions += 1;
                if self.view_expansions > MAX_VIEW_EXPANSIONS {
                    return Err(invalid("view expansion limit exceeded"));
                }
                self.record_dep(ViewDep::View {
                    name: view.name.clone(),
                });
                if !tr.name.contains('.') {
                    let (_, bare) = rizzdb_core::split_schema_name(&view.name);
                    let qualified = crate::quote_qualified_ident(&schema, bare);
                    self.record_star_expansion(tr.name_span, qualified);
                }
                let view_stmt = crate::parser::parse_select_only(&view.sql)?;
                // Views bind in an isolated lexical scope: outer CTEs and outer query
                // columns must never leak into a persisted view definition.
                let saved_ctes = std::mem::take(&mut self.cte_schemas);
                let saved_scopes = std::mem::take(&mut self.scope_stack);
                self.view_stack.push(key);
                let bound_res = self.bind_select(&view_stmt, &mut []);
                self.view_stack.pop();
                self.scope_stack = saved_scopes;
                self.cte_schemas = saved_ctes;
                let mut bound = bound_res?;
                let mut cols = bound.output_schema.clone();
                if !view.columns.is_empty() && view.columns.len() == cols.len() {
                    for (dst, (vname, _)) in cols.iter_mut().zip(&view.columns) {
                        dst.0.clone_from(vname);
                    }
                    bound.output_schema = cols.clone();
                    for (proj, (vname, _)) in bound.projections.iter_mut().zip(&view.columns) {
                        proj.name.clone_from(vname);
                    }
                }
                apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
                Ok((
                    BoundFrom::Subquery {
                        query: Box::new(bound),
                        qualifier: qualifier.clone(),
                        columns: cols.clone(),
                    },
                    cols,
                    qualifier,
                ))
            }
            Err(_e) if self.mode == BindMode::Permissive => Ok((
                BoundFrom::Virtual {
                    name: tr.name.clone(),
                    qualifier: qualifier.clone(),
                    columns: Vec::new(),
                },
                Vec::new(),
                qualifier,
            )),
            Err(e) => Err(e),
        }
    }

    /// Binds `expr` against `scope` with optional parameter type inference.
    pub(crate) fn bind_expr(
        &mut self,
        expr: &SqlExpr,
        scope: &BindScope,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        self.scope_stack.push(scope.clone());
        let res = self.bind_expr_inner(expr, params);
        self.scope_stack.pop();
        res
    }

    /// [`Self::bind_expr`] against a scope lent for the call instead of copied.
    pub(crate) fn bind_expr_lent(
        &mut self,
        expr: &SqlExpr,
        scope: &mut BindScope,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let id = scope.scope_id;
        self.next_scope_id = self.next_scope_id.max(id.0.wrapping_add(1));
        self.scope_stack
            .push(std::mem::replace(scope, BindScope::new(id)));
        let res = self.bind_expr_inner(expr, params);
        *scope = self.scope_stack.pop().expect("the lent scope is on top");
        res
    }

    fn bind_expr_inner(
        &mut self,
        expr: &SqlExpr,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        self.check_bind_budget()?;
        Ok(match expr {
            SqlExpr::Column(col) => self.bind_column(col, params)?,
            SqlExpr::Literal(v) => TypedExpr::Literal(v.clone(), ExprType::of_value(v)),
            SqlExpr::Param(idx) => {
                let ty = idx
                    .checked_sub(1)
                    .and_then(|i| params.get(i).copied().flatten())
                    .map_or(ExprType::Unknown, ExprType::Known);
                TypedExpr::Param { index: *idx, ty }
            }
            SqlExpr::Cast { expr, target } => self.bind_cast_expr(expr, target, params)?,
            SqlExpr::Neg(inner) => {
                let bound = self.bind_expr_inner(inner, params)?;
                let ty = bound.expr_type();
                TypedExpr::Neg {
                    expr: Box::new(bound),
                    ty,
                }
            }
            SqlExpr::BinOp(op, a, b) => {
                let mut lhs = self.bind_expr_inner(a, params)?;
                let mut rhs = self.bind_expr_inner(b, params)?;
                propagate_binary_param_types(&mut lhs, &mut rhs, params);
                let ty = TypedExpr::infer_binop_type(*op, lhs.expr_type(), rhs.expr_type());
                TypedExpr::BinOp {
                    op: *op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    ty,
                }
            }
            SqlExpr::Cmp(op, a, b) => {
                let mut lhs = self.bind_expr_inner(a, params)?;
                let mut rhs = self.bind_expr_inner(b, params)?;
                propagate_binary_param_types(&mut lhs, &mut rhs, params);
                coerce_untyped_cmp_pair(&mut lhs, &mut rhs)?;
                check_comparable_pair(&lhs, &rhs, &format!("{op:?}"))?;
                TypedExpr::Cmp {
                    op: *op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                }
            }
            SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
                let mut lhs = self.bind_expr_inner(a, params)?;
                let mut rhs = self.bind_expr_inner(b, params)?;
                param_as(&mut lhs, DataType::Bool, params);
                param_as(&mut rhs, DataType::Bool, params);
                if matches!(expr, SqlExpr::And(..)) {
                    TypedExpr::And(Box::new(lhs), Box::new(rhs))
                } else {
                    TypedExpr::Or(Box::new(lhs), Box::new(rhs))
                }
            }
            SqlExpr::Not(a) => {
                let mut inner = self.bind_expr_inner(a, params)?;
                param_as(&mut inner, DataType::Bool, params);
                TypedExpr::Not(Box::new(inner))
            }
            SqlExpr::IsNull(a) => TypedExpr::IsNull(Box::new(self.bind_expr_inner(a, params)?)),
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => self.bind_like_expr(expr, pattern, *negated, params)?,
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => self.bind_case_expr(operand.as_deref(), branches, else_expr.as_deref(), params)?,
            SqlExpr::Func { name, args } => self.bind_func_or_dot_path(name, args, params)?,
            SqlExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
            } => self.bind_agg_expr(
                *func,
                arg.as_deref(),
                delim.as_deref(),
                filter.as_deref(),
                order_by.as_deref().map(Vec::as_slice),
                params,
            )?,
            SqlExpr::Window(w) => self.bind_window_expr(
                &w.func_name,
                w.distinct,
                &w.args,
                w.filter.as_deref(),
                &w.over,
                params,
            )?,
            SqlExpr::Exists { subquery, negated } => {
                self.bind_exists_expr(subquery, *negated, params)?
            }
            SqlExpr::InSubquery {
                expr,
                subquery,
                negated,
            } => self.bind_in_subquery_expr(expr, subquery, *negated, params)?,
            SqlExpr::ScalarSubquery(subquery) => {
                self.bind_scalar_subquery_expr(subquery, params)?
            }
            SqlExpr::ArraySubquery(subquery) => self.bind_array_subquery_expr(subquery, params)?,
        })
    }

    #[inline(never)]
    fn bind_cast_expr(
        &mut self,
        expr: &SqlExpr,
        target: &CastTarget,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let inner = self.bind_expr_inner(expr, params)?;
        if let TypedExpr::Param { index, .. } = &inner {
            set_param(params, *index, target.output_data_type());
        }
        if !matches!(inner, TypedExpr::Literal(Value::Null, _))
            && let Some(from) = inner.data_type()
            && !DataType::can_cast_to(from, target)
        {
            return Err(invalid(format!(
                "cannot cast type {} to {}",
                from.pg_type_name(),
                target.display_sql()
            )));
        }
        Ok(TypedExpr::Cast {
            expr: Box::new(inner),
            target: target.clone(),
        })
    }

    #[inline(never)]
    fn bind_like_expr(
        &mut self,
        expr: &SqlExpr,
        pattern: &SqlExpr,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut lhs = self.bind_expr_inner(expr, params)?;
        let mut pat = self.bind_expr_inner(pattern, params)?;
        param_as(&mut lhs, DataType::Text, params);
        param_as(&mut pat, DataType::Text, params);
        check_text_operand(&lhs, "LIKE")?;
        check_text_operand(&pat, "LIKE")?;
        Ok(TypedExpr::Like {
            expr: Box::new(lhs),
            pattern: Box::new(pat),
            negated,
        })
    }

    #[inline(never)]
    fn bind_case_expr(
        &mut self,
        operand: Option<&SqlExpr>,
        branches: &[(SqlExpr, SqlExpr)],
        else_expr: Option<&SqlExpr>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound_op = operand
            .map(|e| self.bind_expr_inner(e, params))
            .transpose()?;
        let mut bound_branches = Vec::with_capacity(branches.len());
        for (w, t) in branches {
            let mut bw = self.bind_expr_inner(w, params)?;
            match &mut bound_op {
                Some(op) => {
                    propagate_binary_param_types(op, &mut bw, params);
                    coerce_untyped_cmp_pair(op, &mut bw)?;
                }
                None => {
                    param_as(&mut bw, DataType::Bool, params);
                    if self.mode == BindMode::Strict
                        && let ExprType::Known(dt) = bw.expr_type()
                        && dt != DataType::Bool
                    {
                        return Err(invalid(format!(
                            "CASE WHEN condition must be boolean, found {:?}",
                            Some(dt)
                        )));
                    }
                }
            }
            let bt = self.bind_expr_inner(t, params)?;
            bound_branches.push((bw, bt));
        }
        let mut bound_else = else_expr
            .map(|e| self.bind_expr_inner(e, params))
            .transpose()?;
        params_as_common(
            bound_branches
                .iter_mut()
                .map(|(_, t)| t)
                .chain(bound_else.as_mut())
                .collect(),
            params,
        );
        check_branch_types(
            "CASE",
            bound_branches
                .iter()
                .map(|(_, t)| t)
                .chain(bound_else.as_ref()),
        )?;
        let ty = ExprType::fold_common(
            bound_branches
                .iter()
                .map(|(_, t)| t.expr_type())
                .chain(bound_else.as_ref().map(TypedExpr::expr_type)),
        );
        Ok(TypedExpr::Case {
            operand: bound_op.map(Box::new),
            branches: bound_branches,
            else_expr: bound_else.map(Box::new),
            ty,
        })
    }

    #[inline(never)]
    fn bind_func_expr(
        &mut self,
        name: &str,
        args: &[SqlExpr],
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound_args: Vec<TypedExpr> = args
            .iter()
            .map(|a| self.bind_expr_inner(a, params))
            .collect::<Result<_>>()?;
        infer_func_params(name, &mut bound_args, params);
        coerce_untyped_func_cmp_literals(name, &mut bound_args)?;
        if matches!(name, "NEXTVAL" | "CURRVAL" | "SETVAL")
            && self.capturing_view()
            && let Some(seq_name) = extract_sequence_arg_name(bound_args.first())
        {
            self.record_dep(ViewDep::Sequence { name: seq_name });
        }
        if matches!(name, "COALESCE" | "GREATEST" | "LEAST") {
            check_branch_types(name, &bound_args)?;
        }
        if matches!(name, "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM") && bound_args.len() == 2 {
            check_comparable_pair(&bound_args[0], &bound_args[1], name)?;
        }
        if matches!(name, "PG_IN_LIST" | "PG_BETWEEN") && bound_args.len() >= 2 {
            for rhs in &bound_args[1..] {
                check_comparable_pair(&bound_args[0], rhs, name)?;
            }
        }
        if matches!(
            name,
            "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE" | "PG_REGEX_MATCH" | "PG_REGEX_IMATCH"
        ) && bound_args.len() >= 2
        {
            check_text_operand(&bound_args[0], name)?;
            check_text_operand(&bound_args[1], name)?;
        }
        if matches!(name, "LOWER" | "UPPER") && bound_args.len() == 1 {
            check_text_operand(&bound_args[0], name)?;
        }
        if name == "PG_ARRAY" && !bound_args.is_empty() {
            params_as_common(bound_args.iter_mut().collect(), params);
            check_branch_types("ARRAY", &bound_args)?;
            let common = rizzdb_core::select_common_type_opt(
                bound_args
                    .iter()
                    .filter(|e| !is_untyped_text_literal(e))
                    .filter_map(TypedExpr::data_type)
                    .map(Some),
            );
            if let Some(dt) = common
                && dt != DataType::Text
            {
                for a in &mut bound_args {
                    coerce_untyped_literal_to(a, dt)?;
                }
            }
        }
        if name == "CONCAT_OP" && bound_args.len() == 2 {
            let ldt = bound_args[0].data_type();
            let rdt = bound_args[1].data_type();
            let l_arr = ldt.and_then(DataType::array_elem);
            let r_arr = rdt.and_then(DataType::array_elem);
            if l_arr.is_some() || r_arr.is_some() {
                let effective = match (l_arr, r_arr) {
                    (Some(e1), Some(e2)) => {
                        if e1.common_type(e2).is_none() {
                            return Err(invalid(format!(
                                "operator does not exist: {} || {}",
                                ldt.expect("arr").pg_type_name(),
                                rdt.expect("arr").pg_type_name()
                            )));
                        }
                        "ARRAY_CAT"
                    }
                    (Some(e), None) => {
                        if is_untyped_text_literal(&bound_args[1]) {
                            coerce_untyped_literal_to(&mut bound_args[1], e)?;
                        } else if matches!(bound_args[1], TypedExpr::Param { .. }) {
                            param_as(&mut bound_args[1], e, params);
                        } else if !matches!(bound_args[1], TypedExpr::Literal(Value::Null, _))
                            && let Some(s) = bound_args[1].data_type()
                        {
                            if e.common_type(s).is_none() {
                                return Err(invalid(format!(
                                    "operator does not exist: {} || {}",
                                    ldt.expect("arr").pg_type_name(),
                                    s.pg_type_name()
                                )));
                            }
                            narrow_int_literal_to_elem(&mut bound_args[1], e);
                        }
                        "ARRAY_APPEND"
                    }
                    (None, Some(e)) => {
                        if is_untyped_text_literal(&bound_args[0]) {
                            coerce_untyped_literal_to(&mut bound_args[0], e)?;
                        } else if matches!(bound_args[0], TypedExpr::Param { .. }) {
                            param_as(&mut bound_args[0], e, params);
                        } else if !matches!(bound_args[0], TypedExpr::Literal(Value::Null, _))
                            && let Some(s) = bound_args[0].data_type()
                        {
                            if e.common_type(s).is_none() {
                                return Err(invalid(format!(
                                    "operator does not exist: {} || {}",
                                    s.pg_type_name(),
                                    rdt.expect("arr").pg_type_name()
                                )));
                            }
                            narrow_int_literal_to_elem(&mut bound_args[0], e);
                        }
                        "ARRAY_PREPEND"
                    }
                    (None, None) => unreachable!(),
                };
                let ty = TypedExpr::infer_func_type(effective, &bound_args);
                return Ok(TypedExpr::Func {
                    name: effective.to_owned(),
                    args: bound_args,
                    ty,
                });
            }
        }
        if name == "ARRAY_APPEND" && bound_args.len() == 2 {
            if let Some(e) = bound_args[0].data_type().and_then(DataType::array_elem) {
                if is_untyped_text_literal(&bound_args[1]) {
                    coerce_untyped_literal_to(&mut bound_args[1], e)?;
                } else if !matches!(bound_args[1], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[1].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(invalid(format!(
                            "ARRAY_APPEND types {} and {} cannot be matched",
                            e.pg_type_name(),
                            s.pg_type_name()
                        )));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[1], e);
                }
            }
        } else if name == "ARRAY_PREPEND" && bound_args.len() == 2 {
            if let Some(e) = bound_args[1].data_type().and_then(DataType::array_elem) {
                if is_untyped_text_literal(&bound_args[0]) {
                    coerce_untyped_literal_to(&mut bound_args[0], e)?;
                } else if !matches!(bound_args[0], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[0].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(invalid(format!(
                            "ARRAY_PREPEND types {} and {} cannot be matched",
                            s.pg_type_name(),
                            e.pg_type_name()
                        )));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[0], e);
                }
            }
        } else if name == "ARRAY_CAT"
            && bound_args.len() == 2
            && let (Some(e1), Some(e2)) = (
                bound_args[0].data_type().and_then(DataType::array_elem),
                bound_args[1].data_type().and_then(DataType::array_elem),
            )
            && e1.common_type(e2).is_none()
        {
            return Err(invalid(format!(
                "ARRAY_CAT types {} and {} cannot be matched",
                e1.pg_type_name(),
                e2.pg_type_name()
            )));
        }
        let ty = TypedExpr::infer_func_type(name, &bound_args);
        Ok(TypedExpr::Func {
            name: name.to_owned(),
            args: bound_args,
            ty,
        })
    }

    /// Binds a `WHERE` / `HAVING` / `JOIN ON` condition, which must be boolean (or `NULL`).
    fn bind_condition(
        &mut self,
        expr: &SqlExpr,
        clause: &str,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound = self.bind_expr_inner(expr, params)?;
        if self.mode == BindMode::Strict
            && let ExprType::Known(dt) = bound.expr_type()
            && dt != DataType::Bool
        {
            return Err(invalid(format!(
                "{clause} condition must be boolean, found {:?}",
                Some(dt)
            )));
        }
        Ok(bound)
    }

    #[inline(never)]
    fn bind_agg_expr(
        &mut self,
        func: AggFunc,
        arg: Option<&SqlExpr>,
        delim: Option<&SqlExpr>,
        filter: Option<&SqlExpr>,
        order_by: Option<&[(SqlExpr, Order)]>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound_arg = arg.map(|a| self.bind_expr_inner(a, params)).transpose()?;
        if matches!(func, AggFunc::BoolAnd | AggFunc::BoolOr)
            && let Some(ref mut a) = bound_arg
        {
            param_as(a, DataType::Bool, params);
            if self.mode == BindMode::Strict
                && let ExprType::Known(dt) = a.expr_type()
                && dt != DataType::Bool
            {
                return Err(invalid(format!(
                    "{} requires boolean argument, found {dt:?}",
                    func.name()
                )));
            }
        }
        let bound_delim = delim
            .map(|d| {
                let mut bd = self.bind_expr_inner(d, params)?;
                param_as(&mut bd, DataType::Text, params);
                Ok::<_, Error>(bd)
            })
            .transpose()?;
        let bound_filter = filter
            .map(|f| self.bind_condition(f, "FILTER", params))
            .transpose()?;
        let bound_order = match order_by {
            Some(obs) if !obs.is_empty() => {
                let mut out = Vec::with_capacity(obs.len());
                for (oe, ord) in obs {
                    let be = self.bind_expr_inner(oe, params)?;
                    out.push(BoundWindowOrder {
                        expr: be,
                        order: *ord,
                    });
                }
                Some(Box::new(out))
            }
            _ => None,
        };
        let ty = agg_output_type(
            func,
            bound_arg.as_ref().and_then(TypedExpr::describe_data_type),
        );
        Ok(TypedExpr::Agg {
            func,
            arg: bound_arg.map(Box::new),
            delim: bound_delim.map(Box::new),
            filter: bound_filter.map(Box::new),
            order_by: bound_order,
            ty,
        })
    }

    #[inline(never)]
    fn bind_window_expr(
        &mut self,
        func_name: &str,
        distinct: bool,
        args: &[SqlExpr],
        filter: Option<&SqlExpr>,
        over: &SqlWindowOver,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        if self.in_window && self.mode == BindMode::Strict {
            return Err(invalid("window function calls cannot be nested"));
        }
        let win_func = match func_name {
            "ROW_NUMBER" => WindowFunc::RowNumber,
            "RANK" => WindowFunc::Rank,
            "DENSE_RANK" => WindowFunc::DenseRank,
            "PERCENT_RANK" => WindowFunc::PercentRank,
            "CUME_DIST" => WindowFunc::CumeDist,
            "NTILE" => WindowFunc::Ntile,
            "LAG" => WindowFunc::Lag,
            "LEAD" => WindowFunc::Lead,
            "FIRST_VALUE" => WindowFunc::FirstValue,
            "LAST_VALUE" => WindowFunc::LastValue,
            "NTH_VALUE" => WindowFunc::NthValue,
            "COUNT" => WindowFunc::Agg(if distinct {
                AggFunc::CountDistinct
            } else {
                AggFunc::Count
            }),
            "SUM" => WindowFunc::Agg(if distinct {
                AggFunc::SumDistinct
            } else {
                AggFunc::Sum
            }),
            "AVG" => WindowFunc::Agg(if distinct {
                AggFunc::AvgDistinct
            } else {
                AggFunc::Avg
            }),
            "MIN" => WindowFunc::Agg(if distinct {
                AggFunc::Min.distinct()
            } else {
                AggFunc::Min
            }),
            "MAX" => WindowFunc::Agg(if distinct {
                AggFunc::Max.distinct()
            } else {
                AggFunc::Max
            }),
            other => {
                return Err(invalid(format!(
                    "function {other} cannot be used as a window function"
                )));
            }
        };
        if !matches!(win_func, WindowFunc::Agg(_)) {
            if distinct {
                return Err(invalid(format!(
                    "DISTINCT is not supported on window function {func_name}"
                )));
            }
            if filter.is_some() {
                return Err(invalid(format!(
                    "FILTER is not implemented for non-aggregate window function {func_name}"
                )));
            }
        }
        match win_func {
            WindowFunc::RowNumber
            | WindowFunc::Rank
            | WindowFunc::DenseRank
            | WindowFunc::PercentRank
            | WindowFunc::CumeDist => {
                if !args.is_empty() {
                    return Err(invalid(format!("{func_name}() takes 0 arguments")));
                }
            }
            WindowFunc::Ntile | WindowFunc::FirstValue | WindowFunc::LastValue => {
                if args.len() != 1 {
                    return Err(invalid(format!("{func_name}() takes 1 argument")));
                }
            }
            WindowFunc::NthValue => {
                if args.len() != 2 {
                    return Err(invalid("NTH_VALUE() takes 2 arguments"));
                }
            }
            WindowFunc::Lag | WindowFunc::Lead => {
                if args.is_empty() || args.len() > 3 {
                    return Err(invalid(format!("{func_name}() takes 1 to 3 arguments")));
                }
            }
            WindowFunc::Agg(AggFunc::Count) => {
                if args.len() > 1 {
                    return Err(invalid("COUNT() takes 0 or 1 arguments"));
                }
            }
            WindowFunc::Agg(_) => {
                if args.len() != 1 {
                    return Err(invalid(format!("{func_name}() takes 1 argument")));
                }
            }
        }

        let prev_in_window = self.in_window;
        self.in_window = true;
        let bound_res = (|| -> Result<TypedExpr> {
            let mut bound_args = Vec::with_capacity(args.len());
            for a in args {
                bound_args.push(self.bind_expr_inner(a, params)?);
            }
            if matches!(win_func, WindowFunc::Ntile)
                && let Some(a0) = bound_args.first_mut()
            {
                param_as(a0, DataType::Int64, params);
            }
            if matches!(win_func, WindowFunc::NthValue)
                && let Some(a1) = bound_args.get_mut(1)
            {
                param_as(a1, DataType::Int64, params);
            }
            if matches!(win_func, WindowFunc::Lag | WindowFunc::Lead) {
                if let Some(a1) = bound_args.get_mut(1) {
                    param_as(a1, DataType::Int64, params);
                }
                if bound_args.len() == 3 {
                    let (left, right) = bound_args.split_at_mut(2);
                    propagate_binary_param_types(&mut left[0], &mut right[0], params);
                }
            }
            let bound_filter = filter
                .map(|f| self.bind_condition(f, "FILTER", params))
                .transpose()?;
            let resolved = self.resolve_window_over(over)?;
            let mut partition_by = Vec::with_capacity(resolved.partition_by.len());
            for p in &resolved.partition_by {
                partition_by.push(self.bind_expr_inner(p, params)?);
            }
            let mut order_by = Vec::with_capacity(resolved.order_by.len());
            for (oe, ord) in &resolved.order_by {
                let be = self.bind_expr_inner(oe, params)?;
                if self.mode == BindMode::Strict
                    && be.describe_data_type().is_some_and(|dt| !dt.is_orderable())
                {
                    return Err(invalid("ORDER BY on Json"));
                }
                order_by.push(BoundWindowOrder {
                    expr: be,
                    order: *ord,
                });
            }
            let frame = resolved
                .frame
                .as_ref()
                .map(|f| self.bind_window_frame(f, &order_by, params))
                .transpose()?;
            let ty = match win_func {
                WindowFunc::RowNumber
                | WindowFunc::Rank
                | WindowFunc::DenseRank
                | WindowFunc::Ntile => ExprType::Known(DataType::Int64),
                WindowFunc::PercentRank | WindowFunc::CumeDist => {
                    ExprType::Known(DataType::Float64)
                }
                WindowFunc::FirstValue | WindowFunc::LastValue | WindowFunc::NthValue => {
                    bound_args[0].expr_type()
                }
                WindowFunc::Lag | WindowFunc::Lead => {
                    if let Some(def) = bound_args.get(2) {
                        rizzdb_core::select_common_type_opt([
                            bound_args[0].describe_data_type(),
                            def.describe_data_type(),
                        ])
                        .map_or(bound_args[0].expr_type(), ExprType::Known)
                    } else {
                        bound_args[0].expr_type()
                    }
                }
                WindowFunc::Agg(f) => ExprType::Known(agg_output_type(
                    f,
                    bound_args.first().and_then(TypedExpr::describe_data_type),
                )),
            };
            Ok(TypedExpr::Window {
                func: win_func,
                args: bound_args,
                filter: bound_filter.map(Box::new),
                over: Box::new(BoundWindowSpec {
                    partition_by,
                    order_by,
                    frame,
                }),
                ty,
            })
        })();
        self.in_window = prev_in_window;
        bound_res
    }

    fn resolve_window_over(&self, over: &SqlWindowOver) -> Result<SqlWindowSpec> {
        let mut visiting = std::collections::HashSet::new();
        match over {
            SqlWindowOver::Named(name) => self.resolve_named_window(name, &mut visiting),
            SqlWindowOver::Inline(spec) => self.merge_window_spec(spec, &mut visiting),
        }
    }

    fn resolve_named_window<'b>(
        &'b self,
        name: &'b str,
        visiting: &mut std::collections::HashSet<&'b str>,
    ) -> Result<SqlWindowSpec> {
        if !visiting.insert(name) {
            return Err(invalid(format!(
                "circular reference in WINDOW definition {name:?}"
            )));
        }
        crate::Limit::Windows.check(visiting.len(), || "WINDOW inheritance".into())?;
        let Some(spec) = self.window_defs.get(name) else {
            visiting.remove(name);
            return Err(invalid(format!("window {name:?} does not exist")));
        };
        let res = self.merge_window_spec(spec, visiting);
        visiting.remove(name);
        res
    }

    fn merge_window_spec<'b>(
        &'b self,
        spec: &'b SqlWindowSpec,
        visiting: &mut std::collections::HashSet<&'b str>,
    ) -> Result<SqlWindowSpec> {
        let Some(base_name) = &spec.base_window else {
            return Ok(spec.clone());
        };
        let base = self.resolve_named_window(base_name, visiting)?;
        if base.frame.is_some() {
            return Err(invalid(format!(
                "cannot copy window {base_name:?} because it has a frame clause"
            )));
        }
        if !spec.partition_by.is_empty() {
            return Err(invalid(format!(
                "cannot override PARTITION BY clause of window {base_name:?}"
            )));
        }
        if !base.order_by.is_empty() && !spec.order_by.is_empty() {
            return Err(invalid(format!(
                "cannot override ORDER BY clause of window {base_name:?}"
            )));
        }
        Ok(SqlWindowSpec {
            base_window: None,
            partition_by: base.partition_by,
            order_by: if spec.order_by.is_empty() {
                base.order_by
            } else {
                spec.order_by.clone()
            },
            frame: spec.frame.clone(),
        })
    }

    fn bind_window_frame(
        &mut self,
        frame: &SqlWindowFrame,
        order_by: &[BoundWindowOrder],
        params: &mut [Option<DataType>],
    ) -> Result<WindowFrame> {
        let mut bind_bound = |b: &SqlWindowFrameBound| -> Result<WindowFrameBound> {
            Ok(match b {
                SqlWindowFrameBound::UnboundedPreceding => WindowFrameBound::UnboundedPreceding,
                SqlWindowFrameBound::CurrentRow => WindowFrameBound::CurrentRow,
                SqlWindowFrameBound::UnboundedFollowing => WindowFrameBound::UnboundedFollowing,
                SqlWindowFrameBound::Preceding(e) => {
                    let mut be = self.bind_expr_inner(e, params)?;
                    if matches!(
                        frame.units,
                        WindowFrameUnits::Rows | WindowFrameUnits::Groups
                    ) {
                        param_as(&mut be, DataType::Int64, params);
                    } else if order_by
                        .first()
                        .and_then(|o| o.expr.describe_data_type())
                        .is_some_and(DataType::is_temporal)
                    {
                        param_as(&mut be, DataType::Text, params);
                    } else if let Some(ord_dt) =
                        order_by.first().and_then(|o| o.expr.describe_data_type())
                    {
                        param_as(&mut be, ord_dt, params);
                    }
                    WindowFrameBound::Preceding(Box::new(be))
                }
                SqlWindowFrameBound::Following(e) => {
                    let mut be = self.bind_expr_inner(e, params)?;
                    if matches!(
                        frame.units,
                        WindowFrameUnits::Rows | WindowFrameUnits::Groups
                    ) {
                        param_as(&mut be, DataType::Int64, params);
                    } else if order_by
                        .first()
                        .and_then(|o| o.expr.describe_data_type())
                        .is_some_and(DataType::is_temporal)
                    {
                        param_as(&mut be, DataType::Text, params);
                    } else if let Some(ord_dt) =
                        order_by.first().and_then(|o| o.expr.describe_data_type())
                    {
                        param_as(&mut be, ord_dt, params);
                    }
                    WindowFrameBound::Following(Box::new(be))
                }
            })
        };
        let start = bind_bound(&frame.start)?;
        let end = bind_bound(&frame.end)?;
        if matches!(start, WindowFrameBound::UnboundedFollowing) {
            return Err(invalid("frame start cannot be UNBOUNDED FOLLOWING"));
        }
        if matches!(end, WindowFrameBound::UnboundedPreceding) {
            return Err(invalid("frame end cannot be UNBOUNDED PRECEDING"));
        }
        if matches!(
            (&start, &end),
            (WindowFrameBound::CurrentRow, WindowFrameBound::Preceding(_))
                | (
                    WindowFrameBound::Following(_),
                    WindowFrameBound::Preceding(_) | WindowFrameBound::CurrentRow
                )
        ) {
            return Err(invalid(
                "frame starting from FOLLOWING or CURRENT ROW cannot end before start",
            ));
        }
        let has_offset = matches!(
            start,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        ) || matches!(
            end,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        );
        if has_offset && frame.units == WindowFrameUnits::Range && order_by.len() != 1 {
            return Err(invalid(
                "RANGE with offset PRECEDING/FOLLOWING requires precisely one ORDER BY column",
            ));
        }
        if frame.units == WindowFrameUnits::Groups && order_by.is_empty() {
            return Err(invalid("GROUPS mode requires an ORDER BY clause"));
        }
        Ok(WindowFrame {
            units: frame.units,
            start,
            end,
        })
    }

    #[inline(never)]
    fn bind_exists_expr(
        &mut self,
        subquery: &SelectStmt,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(self.bind_select(subquery, params)?);
        Ok(TypedExpr::Exists {
            subquery: bound_sub,
            negated,
        })
    }

    #[inline(never)]
    fn bind_in_subquery_expr(
        &mut self,
        expr: &SqlExpr,
        subquery: &SelectStmt,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut lhs = self.bind_expr_inner(expr, params)?;
        let mut bound_sub = Box::new(crate::coercion::TypeCoercer::coerce_select(
            self.bind_select(subquery, params)?,
        ));
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        if bound_select_col_type(&bound_sub, 0).is_none()
            && let Some(ldt) = lhs.data_type()
        {
            propagate_union_col_type(&mut bound_sub, 0, ldt, params)?;
            if let Some((_, dt)) = bound_sub.output_schema.first_mut() {
                *dt = ldt;
            }
        }
        if let Some((_, sub_dt)) = bound_sub.output_schema.first() {
            if let TypedExpr::Param { index, ty } = &mut lhs {
                set_param(params, *index, *sub_dt);
                if *ty == ExprType::Unknown {
                    *ty = ExprType::Known(*sub_dt);
                }
            } else {
                coerce_untyped_literal_to(&mut lhs, *sub_dt)?;
            }
            if !matches!(lhs, TypedExpr::Literal(Value::Null, _))
                && let (Some(ldt), Some(rdt)) =
                    (lhs.data_type(), bound_select_col_type(&bound_sub, 0))
                && rizzdb_core::BinaryTypeCoercer::comparison_type(ldt, rdt).is_none()
            {
                return Err(invalid(format!(
                    "operator does not exist: {} IN {}",
                    ldt.pg_type_name(),
                    rdt.pg_type_name()
                )));
            }
        }
        Ok(TypedExpr::InSubquery {
            expr: Box::new(lhs),
            subquery: bound_sub,
            negated,
        })
    }

    #[inline(never)]
    fn bind_scalar_subquery_expr(
        &mut self,
        subquery: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(crate::coercion::TypeCoercer::coerce_select(
            self.bind_select(subquery, params)?,
        ));
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        let ty = bound_sub
            .output_schema
            .first()
            .map_or(ExprType::Unknown, |(_, dt)| ExprType::Known(*dt));
        Ok(TypedExpr::ScalarSubquery {
            subquery: bound_sub,
            ty,
        })
    }

    #[inline(never)]
    fn bind_array_subquery_expr(
        &mut self,
        subquery: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(crate::coercion::TypeCoercer::coerce_select(
            self.bind_select(subquery, params)?,
        ));
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        let ty = bound_sub
            .output_schema
            .first()
            .and_then(|(_, dt)| DataType::array_of(*dt))
            .unwrap_or(DataType::Array(rizzdb_core::ArrayElemType::Text));
        Ok(TypedExpr::ArraySubquery {
            subquery: bound_sub,
            ty,
        })
    }
}

/// Empty catalog stub for binding expressions against an already materialized
/// `(name, DataType)` schema without catalog table lookups.
pub struct EmptyCatalog;

impl CatalogLookup for EmptyCatalog {
    fn table_id(&self, name: &str) -> Result<TableId> {
        Err(Error::UnknownTableName {
            name: name.to_owned(),
        })
    }

    fn table_def(&self, table: TableId) -> Result<std::sync::Arc<TableDef>> {
        Err(Error::UnknownTable { table })
    }
}

/// Binds `expr` in [`BindMode::Permissive`] against a query's namespace `scope`, with
/// `catalog` (if any) for the tables its subqueries read, so a scalar subquery takes the static
/// type of its output column.
#[must_use]
pub(crate) fn bind_expr_in_scope_permissive<C: CatalogLookup>(
    catalog: Option<&C>,
    expr: &SqlExpr,
    scope: &BindScope,
    params: &mut [Option<DataType>],
) -> TypedExpr {
    match catalog {
        Some(c) => bind_permissive(c, expr, scope, params),
        None => bind_permissive(&EmptyCatalog, expr, scope, params),
    }
}

fn bind_permissive<C: CatalogLookup>(
    catalog: &C,
    expr: &SqlExpr,
    scope: &BindScope,
    params: &mut [Option<DataType>],
) -> TypedExpr {
    let mut binder = SqlBinder::new(catalog, BindMode::Permissive);
    binder
        .bind_expr(expr, scope, params)
        .unwrap_or_else(|_| TypedExpr::Literal(Value::Null, ExprType::Unknown))
}

/// Renames the leading columns of a `FROM` item; as in PostgreSQL, the list may be shorter than
/// the item's columns but not longer.
fn apply_col_aliases(
    name: &str,
    cols: &mut [(String, DataType)],
    aliases: &[String],
) -> Result<()> {
    check_alias_count(name, cols.len(), aliases.len())?;
    for (dst, alias) in cols.iter_mut().zip(aliases.iter()) {
        dst.0 = alias.clone();
    }
    Ok(())
}

fn check_alias_count(name: &str, available: usize, specified: usize) -> Result<()> {
    if specified > available {
        return Err(invalid(format!(
            "table {name:?} has {available} columns available but {specified} columns specified"
        )));
    }
    Ok(())
}

/// `LIMIT` / `OFFSET` may read parameters, outer columns and subqueries, but no column or
/// aggregate of its own query level, as in PostgreSQL.
fn check_count_expr(e: &TypedExpr) -> Result<()> {
    match e {
        TypedExpr::Column(c) if c.depth == 0 => {
            return Err(invalid(
                "argument of LIMIT/OFFSET must not contain variables",
            ));
        }
        TypedExpr::UnresolvedColumn(_) => {
            return Err(invalid(
                "argument of LIMIT/OFFSET must not contain variables",
            ));
        }
        TypedExpr::Agg { .. } => {
            return Err(invalid(
                "aggregate functions are not allowed in LIMIT/OFFSET",
            ));
        }
        _ => {}
    }
    let mut res = Ok(());
    e.for_each_child(|c| {
        if res.is_ok() {
            res = check_count_expr(c);
        }
    });
    res
}

/// Whether `name` (uppercase) is a target-list set-returning function (`UNNEST`,
/// `GENERATE_SUBSCRIPTS`, `GENERATE_SERIES`).
#[must_use]
pub fn is_srf_func(name: &str) -> bool {
    matches!(name, "UNNEST" | "GENERATE_SUBSCRIPTS" | "GENERATE_SERIES")
}

/// Whether `e` contains any target-list set-returning function outside nested subqueries.
#[must_use]
pub fn contains_srf(e: &TypedExpr) -> bool {
    if let TypedExpr::Func { name, .. } = e
        && is_srf_func(name)
    {
        return true;
    }
    let mut found = false;
    e.for_each_child(|c| found |= contains_srf(c));
    found
}

fn table_func_columns(
    name: &str,
    args: &[TypedExpr],
    with_ordinality: bool,
) -> Vec<(String, DataType)> {
    let mut cols = match name {
        "GENERATE_SERIES" => {
            let arg_types: Vec<Option<DataType>> = args.iter().map(TypedExpr::data_type).collect();
            vec![(
                "generate_series".to_owned(),
                DataType::generate_series_type(&arg_types),
            )]
        }
        "UNNEST" => {
            let elem_ty = args
                .first()
                .and_then(TypedExpr::describe_data_type)
                .and_then(DataType::array_elem)
                .unwrap_or(DataType::Text);
            vec![("unnest".to_owned(), elem_ty)]
        }
        "GENERATE_SUBSCRIPTS" => vec![("generate_subscripts".to_owned(), DataType::Int32)],
        "PG_PARTITION_ANCESTORS" => vec![("relid".to_owned(), DataType::Int64)],
        _ => vec![(name.to_ascii_lowercase(), DataType::Text)],
    };
    if with_ordinality {
        cols.push(("ordinality".to_owned(), DataType::Int64));
    }
    cols
}

fn set_param(params: &mut [Option<DataType>], idx: usize, ty: DataType) {
    if idx > 0
        && let Some(slot) = params.get_mut(idx - 1)
        && slot.is_none()
    {
        *slot = Some(ty);
    }
}

/// Types a bare parameter `expr` as `dt` (first assignment wins, as in [`set_param`]).
fn param_as(expr: &mut TypedExpr, dt: DataType, params: &mut [Option<DataType>]) {
    if let TypedExpr::Param { index, ty } = expr {
        set_param(params, *index, dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(dt);
        }
    }
}

/// The parameter types a scalar function's signature implies for its bare `$n` arguments.
fn infer_func_params(name: &str, args: &mut [TypedExpr], params: &mut [Option<DataType>]) {
    let first_known = |args: &[TypedExpr]| {
        args.iter()
            .filter(|a| !is_untyped_text_literal(a))
            .find_map(TypedExpr::data_type)
            .or_else(|| args.iter().find_map(TypedExpr::data_type))
    };
    match name {
        "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "BTRIM" | "LENGTH" | "CHAR_LENGTH"
        | "POSITION" | "FTS_MATCH" | "BM25" => {
            for a in args.iter_mut() {
                param_as(a, DataType::Text, params);
            }
        }
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" if args.len() == 2 => {
            let (l, r) = args.split_at_mut(1);
            propagate_binary_param_types(&mut l[0], &mut r[0], params);
        }
        "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE" => {
            if let Some(a) = args.first_mut() {
                param_as(a, DataType::Bool, params);
            }
        }
        "PG_BETWEEN" | "PG_IN_LIST" if args.len() >= 2 => {
            if let Some(dt) = first_known(args) {
                for a in args.iter_mut() {
                    param_as(a, dt, params);
                }
            }
        }
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" if args.len() >= 3 => {
            if let Some(dt) = first_known(&args[1..]) {
                for a in &mut args[1..] {
                    param_as(a, dt, params);
                }
            }
        }
        "GENERATE_SUBSCRIPTS" | "ARRAY_LENGTH" | "ARRAY_LOWER" | "ARRAY_UPPER" => {
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Int32, params);
            }
            if let Some(a) = args.get_mut(2) {
                param_as(a, DataType::Bool, params);
            }
        }
        "PG_ARRAY_INDEX" => {
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Int32, params);
            }
        }
        "PG_GET_INDEXDEF" => {
            if let Some(a) = args.get_mut(0) {
                param_as(a, DataType::Int64, params);
            }
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Int32, params);
            }
            if let Some(a) = args.get_mut(2) {
                param_as(a, DataType::Bool, params);
            }
        }
        "JSON_EXTRACT" | "JSON_TEXT" | "JSON_FIELD" | "JSON_FIELD_TEXT" | "JSON_INT"
        | "JSON_FLOAT" | "JSON_BOOL" => {
            if let Some(a) = args.get_mut(0) {
                param_as(a, DataType::Json, params);
            }
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Text, params);
            }
        }
        "FTS_MATCH_COLS" => {
            if let Some(a) = args.last_mut() {
                param_as(a, DataType::Text, params);
            }
        }
        "DATE_TRUNC" | "EXTRACT" | "DATE_PART" => {
            if let Some(a) = args.get_mut(0) {
                param_as(a, DataType::Text, params);
            }
            if let Some(a) = args.get_mut(1)
                && let Some(ts) = DataType::from_sql_name("TIMESTAMP")
            {
                param_as(a, ts, params);
            }
        }
        "PG_REGCLASS" | "TO_REGCLASS" | "TO_REGNAMESPACE" | "TO_REGTYPE" | "NEXTVAL"
        | "CURRVAL" => {
            if let Some(a) = args.first_mut() {
                param_as(a, DataType::Text, params);
            }
        }
        "SETVAL" => {
            if let Some(a) = args.get_mut(0) {
                param_as(a, DataType::Text, params);
            }
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Int64, params);
            }
            if let Some(a) = args.get_mut(2) {
                param_as(a, DataType::Bool, params);
            }
        }
        // A `$n` among the values takes their common type, as in PostgreSQL.
        "COALESCE" | "GREATEST" | "LEAST" | "NULLIF" | "MOD" => {
            params_as_common(args.iter_mut().collect(), params);
        }
        _ => {}
    }
}

/// Whether `e` is an untyped SQL string literal (`'...'`, PostgreSQL `unknown`), as distinct from
/// a typed `TEXT` column, parameter, or explicit `::text` / `TEXT '...'` cast.
fn is_untyped_text_literal(e: &TypedExpr) -> bool {
    matches!(e, TypedExpr::Literal(Value::Text(_), _))
}

/// Parses an untyped string literal `lit` into `target` for a comparison (`ADR-0058`, `ADR-0062`),
/// raising PostgreSQL-matching input syntax (`22P02`) or range (`22003`) errors at bind time.
fn coerce_untyped_literal_to(lit: &mut TypedExpr, target: DataType) -> Result<()> {
    if target == DataType::Text {
        return Ok(());
    }
    let TypedExpr::Literal(Value::Text(s), _) = lit else {
        return Ok(());
    };
    let parsed = target.parse_untyped_cmp_literal(s)?;
    let ty = if target.is_array() || target == DataType::Timestamptz {
        ExprType::Known(target)
    } else {
        ExprType::of_value(&parsed)
    };
    *lit = TypedExpr::Literal(parsed, ty);
    Ok(())
}

/// Checks that two non-NULL typed operands are comparable under [`BinaryTypeCoercer::comparison_type`].
fn check_comparable_pair(lhs: &TypedExpr, rhs: &TypedExpr, op: &str) -> Result<()> {
    if matches!(lhs, TypedExpr::Literal(Value::Null, _))
        || matches!(rhs, TypedExpr::Literal(Value::Null, _))
    {
        return Ok(());
    }
    if let (Some(ldt), Some(rdt)) = (lhs.data_type(), rhs.data_type())
        && rizzdb_core::BinaryTypeCoercer::comparison_type(ldt, rdt).is_none()
    {
        return Err(invalid(format!(
            "operator does not exist: {} {op} {}",
            ldt.pg_type_name(),
            rdt.pg_type_name()
        )));
    }
    Ok(())
}

/// Checks that a pattern-matching (`LIKE` / `ILIKE` / regex) operand is `Text` (or `NULL`/unknown).
fn check_text_operand(expr: &TypedExpr, op: &str) -> Result<()> {
    if matches!(expr, TypedExpr::Literal(Value::Null, _)) {
        return Ok(());
    }
    if let Some(dt) = expr.data_type()
        && dt != DataType::Text
    {
        return Err(invalid(format!(
            "operator {op} requires text operand, found {}",
            dt.pg_type_name()
        )));
    }
    Ok(())
}

/// Narrows an integer literal (`Int64`) to a narrower integer array element type (`Int16`/`Int32`)
/// when it fits in range, matching PostgreSQL's `int4` literal typing for `int[] || 4`.
fn narrow_int_literal_to_elem(expr: &mut TypedExpr, elem_dt: DataType) {
    if let TypedExpr::Literal(v, ty) = expr
        && let Some(n) = v.as_i64()
    {
        match elem_dt {
            DataType::Int16 => {
                if let Ok(narrow) = i16::try_from(n) {
                    *v = Value::Int16(narrow);
                    *ty = ExprType::Known(DataType::Int16);
                }
            }
            DataType::Int32 => {
                if let Ok(narrow) = i32::try_from(n) {
                    *v = Value::Int32(narrow);
                    *ty = ExprType::Known(DataType::Int32);
                }
            }
            _ => {}
        }
    }
}

/// When one side of a binary comparison is an untyped string literal and the other has a concrete
/// non-text type, parses the literal into that type.
fn coerce_untyped_cmp_pair(lhs: &mut TypedExpr, rhs: &mut TypedExpr) -> Result<()> {
    if is_untyped_text_literal(lhs)
        && !is_untyped_text_literal(rhs)
        && let Some(dt) = rhs.data_type()
    {
        coerce_untyped_literal_to(lhs, dt)?;
    } else if is_untyped_text_literal(rhs)
        && !is_untyped_text_literal(lhs)
        && let Some(dt) = lhs.data_type()
    {
        coerce_untyped_literal_to(rhs, dt)?;
    }
    Ok(())
}

/// Parses untyped string literals in a multi-operand comparison (`IN`, `BETWEEN`, `ANY`/`ALL`)
/// into the common type of the typed operands.
fn coerce_untyped_cmp_list(exprs: &mut [TypedExpr]) -> Result<()> {
    let common = rizzdb_core::select_common_type_opt(
        exprs
            .iter()
            .filter(|e| !is_untyped_text_literal(e))
            .filter_map(TypedExpr::data_type)
            .map(Some),
    );
    if let Some(dt) = common
        && dt != DataType::Text
    {
        for e in exprs {
            coerce_untyped_literal_to(e, dt)?;
        }
    }
    Ok(())
}

/// Applies untyped string literal coercion to comparison-shaped scalar functions.
fn coerce_untyped_func_cmp_literals(name: &str, args: &mut [TypedExpr]) -> Result<()> {
    match name {
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" | "NULLIF" if args.len() == 2 => {
            let (l, r) = args.split_at_mut(1);
            coerce_untyped_cmp_pair(&mut l[0], &mut r[0])?;
        }
        "PG_BETWEEN" | "PG_IN_LIST" if args.len() >= 2 => {
            coerce_untyped_cmp_list(args)?;
        }
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" if args.len() >= 3 => {
            coerce_untyped_cmp_list(&mut args[1..])?;
        }
        _ => {}
    }
    Ok(())
}

/// Fails, as PostgreSQL does, when two typed result branches of `CASE`, `COALESCE`, `GREATEST`
/// or `LEAST` have no common type (untyped string literals take their siblings' type, ADR-0062):
/// a value of the expression must have the type its description states.
fn check_branch_types<'a>(
    context: &str,
    branches: impl IntoIterator<Item = &'a TypedExpr>,
) -> Result<()> {
    let mut acc: Option<DataType> = None;
    for e in branches {
        if matches!(e, TypedExpr::Literal(Value::Text(_), _)) {
            continue;
        }
        let Some(dt) = e.data_type() else {
            continue;
        };
        acc = Some(match acc {
            None => dt,
            Some(prev) => prev.common_type(dt).ok_or_else(|| {
                invalid(format!(
                    "{context} types {} and {} cannot be matched",
                    prev.pg_type_name(),
                    dt.pg_type_name()
                ))
            })?,
        });
    }
    Ok(())
}

/// Types each bare untyped `$n` in `exprs` as the common type of the typed ones (preferring
/// non-untyped-string-literal siblings, falling back to `Text` if all known siblings are untyped
/// string literals).
fn params_as_common(mut exprs: Vec<&mut TypedExpr>, params: &mut [Option<DataType>]) {
    let common = rizzdb_core::select_common_type_opt(
        exprs
            .iter()
            .filter(|e| !is_untyped_text_literal(e))
            .filter_map(|e| e.data_type())
            .map(Some),
    )
    .or_else(|| {
        exprs
            .iter()
            .any(|e| is_untyped_text_literal(e))
            .then_some(DataType::Text)
    });
    if let Some(dt) = common {
        for e in &mut exprs {
            param_as(e, dt, params);
        }
    }
}

fn propagate_binary_param_types(
    lhs: &mut TypedExpr,
    rhs: &mut TypedExpr,
    params: &mut [Option<DataType>],
) {
    if let (TypedExpr::Param { index, ty }, Some(other_dt)) = (&mut *lhs, rhs.data_type()) {
        set_param(params, *index, other_dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(other_dt);
        }
    } else if let (Some(other_dt), TypedExpr::Param { index, ty }) = (lhs.data_type(), &mut *rhs) {
        set_param(params, *index, other_dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(other_dt);
        }
    }
}

/// Recursively resolves column `col_idx`'s unified [`DataType`] across a [`BoundSelect`] and any
/// nested `UNION`/`VALUES` branches, ignoring untyped string literals so they can adopt a sibling
/// branch's type.
fn bound_select_typed_col_type(bs: &BoundSelect, col_idx: usize) -> Option<DataType> {
    let first = bs
        .projections
        .get(col_idx)
        .filter(|p| !is_untyped_text_literal(&p.expr))
        .and_then(|p| p.expr.expr_type().as_data_type());
    if bs.unions.is_empty() {
        return first;
    }
    let dts = std::iter::once(first).chain(
        bs.unions
            .iter()
            .map(|ub| bound_select_typed_col_type(&ub.select, col_idx)),
    );
    rizzdb_core::select_common_type_opt(dts)
}

/// Whether column `col_idx` in `bs` or any nested `UNION` branch is an untyped string literal.
fn bound_select_has_text_lit(bs: &BoundSelect, col_idx: usize) -> bool {
    bs.projections
        .get(col_idx)
        .is_some_and(|p| is_untyped_text_literal(&p.expr))
        || bs
            .unions
            .iter()
            .any(|ub| bound_select_has_text_lit(&ub.select, col_idx))
}

/// Propagates the unified `UNION` column type `target` down into a branch's bare `$n` parameters,
/// untyped string literals, projection metadata, and `output_schema`.
fn propagate_union_col_type(
    bs: &mut BoundSelect,
    col_idx: usize,
    target: DataType,
    params: &mut [Option<DataType>],
) -> Result<()> {
    if let Some(proj) = bs.projections.get_mut(col_idx) {
        param_as(&mut proj.expr, target, params);
        coerce_untyped_literal_to(&mut proj.expr, target)?;
        proj.data_type = target;
    }
    if let Some((_, dt)) = bs.output_schema.get_mut(col_idx) {
        *dt = target;
    }
    for ub in &mut bs.unions {
        propagate_union_col_type(&mut ub.select, col_idx, target, params)?;
    }
    Ok(())
}

/// Recursively resolves column `col_idx`'s unified [`DataType`] across a [`BoundSelect`] and any
/// nested `UNION`/`VALUES` branches, returning `None` only when every branch yields untyped `NULL`.
pub(crate) fn bound_select_col_type(bs: &BoundSelect, col_idx: usize) -> Option<DataType> {
    let first = bs
        .projections
        .get(col_idx)
        .and_then(|p| p.expr.expr_type().as_data_type());
    if bs.unions.is_empty() {
        return first;
    }
    let dts = std::iter::once(first).chain(
        bs.unions
            .iter()
            .map(|ub| bound_select_col_type(&ub.select, col_idx)),
    );
    rizzdb_core::select_common_type_opt(dts)
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Strength of a PostgreSQL-style derived output column name (`FigureColnameInternal`).
enum ColName {
    /// No intrinsic name; becomes `"?column?"` at the top level.
    None,
    /// Weak fallback (`"case"`, target type short name of a `CAST`, `"regclass"`).
    Weak(String),
    /// Explicit identifier (column, function, aggregate, `EXISTS`, `ARRAY`, or subquery output).
    Strong(String),
}

/// Derives the default unaliased output column name for an expression following PostgreSQL's
/// `FigureColname` rules (`ADR-0058`).
pub(crate) fn figure_col_name(expr: &SqlExpr, bound: Option<&TypedExpr>) -> String {
    match figure_col_name_inner(expr, bound) {
        ColName::Strong(name) | ColName::Weak(name) => name,
        ColName::None => "?column?".to_owned(),
    }
}

fn unwrap_implicit_cast<'a>(expr: &SqlExpr, bound: Option<&'a TypedExpr>) -> Option<&'a TypedExpr> {
    let mut cur = bound?;
    if !matches!(expr, SqlExpr::Cast { .. }) {
        while let TypedExpr::Cast { expr: inner, .. } = cur {
            cur = inner.as_ref();
        }
    }
    Some(cur)
}

fn figure_col_name_inner(expr: &SqlExpr, bound: Option<&TypedExpr>) -> ColName {
    let bound = unwrap_implicit_cast(expr, bound);
    match expr {
        SqlExpr::Column(c) => ColName::Strong(c.column.clone()),
        SqlExpr::Agg { func, .. } => ColName::Strong(func.name().to_owned()),
        SqlExpr::Window(w) => ColName::Strong(w.func_name.to_ascii_lowercase()),
        SqlExpr::Exists { negated: false, .. } => ColName::Strong("exists".to_owned()),
        SqlExpr::ArraySubquery(_) => ColName::Strong("array".to_owned()),
        SqlExpr::ScalarSubquery(sub) => {
            if let Some(TypedExpr::ScalarSubquery { subquery, .. }) = bound {
                return match subquery.projections.first() {
                    Some(first) if first.name != "?column?" => ColName::Strong(first.name.clone()),
                    _ => ColName::None,
                };
            }
            match sub.items.first() {
                Some(SelectItem::Column { col, alias }) => {
                    ColName::Strong(alias.clone().unwrap_or_else(|| col.column.clone()))
                }
                Some(SelectItem::Agg { func, alias, .. }) => {
                    ColName::Strong(alias.clone().unwrap_or_else(|| func.name().to_owned()))
                }
                Some(SelectItem::Expr {
                    alias: Some(alias), ..
                }) => ColName::Strong(alias.clone()),
                Some(SelectItem::Expr { expr, alias: None }) => figure_col_name_inner(expr, None),
                _ => ColName::None,
            }
        }
        SqlExpr::Case { else_expr, .. } => {
            if let Some(else_e) = else_expr {
                let bound_else = match bound {
                    Some(TypedExpr::Case { else_expr, .. }) => else_expr.as_deref(),
                    _ => None,
                };
                if let ColName::Strong(name) = figure_col_name_inner(else_e, bound_else) {
                    return ColName::Strong(name);
                }
            }
            ColName::Weak("case".to_owned())
        }
        SqlExpr::Cast {
            expr: inner,
            target,
        } => {
            let bound_inner = match bound {
                Some(TypedExpr::Cast { expr, .. }) => Some(expr.as_ref()),
                _ => None,
            };
            if let ColName::Strong(name) = figure_col_name_inner(inner, bound_inner) {
                return ColName::Strong(name);
            }
            ColName::Weak(cast_target_col_name(target).to_owned())
        }
        SqlExpr::Func { name, args } => {
            let bound_arg0 = match bound {
                Some(TypedExpr::Func { args, .. }) => args.first(),
                _ => None,
            };
            match name.as_str() {
                "PG_ARRAY" => ColName::Strong("array".to_owned()),
                "PG_ARRAY_INDEX" => args
                    .first()
                    .map_or(ColName::None, |a| figure_col_name_inner(a, bound_arg0)),
                "PG_REGCLASS" => {
                    if let Some(a) = args.first()
                        && let ColName::Strong(s) = figure_col_name_inner(a, bound_arg0)
                    {
                        return ColName::Strong(s);
                    }
                    ColName::Weak("regclass".to_owned())
                }
                "STRING_AGG_DISTINCT" => ColName::Strong("string_agg".to_owned()),
                "TRIM" => ColName::Strong("btrim".to_owned()),
                "PG_IS_TRUE"
                | "PG_IS_NOT_TRUE"
                | "PG_IS_FALSE"
                | "PG_IS_NOT_FALSE"
                | "IS_DISTINCT_FROM"
                | "IS_NOT_DISTINCT_FROM"
                | "PG_LIKE_ESCAPE"
                | "PG_ILIKE_ESCAPE"
                | "PG_REGEX_MATCH"
                | "PG_REGEX_IMATCH"
                | "PG_CMP_ANY_ARRAY"
                | "PG_CMP_ALL_ARRAY"
                | "PG_CMP_ANY_LIST"
                | "PG_CMP_ALL_LIST"
                | "PG_BETWEEN"
                | "PG_IN_LIST"
                | "CONCAT_OP"
                | "JSON_EXTRACT"
                | "JSON_TEXT"
                | "JSON_FIELD"
                | "JSON_FIELD_TEXT"
                | "FTS_MATCH_COLS" => ColName::None,
                other => ColName::Strong(other.to_ascii_lowercase()),
            }
        }
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Cmp(_, _, _)
        | SqlExpr::And(_, _)
        | SqlExpr::Or(_, _)
        | SqlExpr::Not(_)
        | SqlExpr::IsNull(_)
        | SqlExpr::Like { .. }
        | SqlExpr::BinOp(_, _, _)
        | SqlExpr::Neg(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { negated: true, .. } => ColName::None,
    }
}

fn cast_target_col_name(target: &CastTarget) -> &'static str {
    match target {
        CastTarget::UnboundedNumeric => "numeric",
        CastTarget::Array(elem) => cast_target_col_name(elem),
        CastTarget::Scalar { data_type, bound } => match bound {
            Some(rizzdb_core::ColumnTypeBound::Varchar(_)) => "varchar",
            Some(rizzdb_core::ColumnTypeBound::Char(_)) => "bpchar",
            None => data_type.pg_short_name(),
        },
    }
}

/// Whether `select` references a table or CTE named `target` anywhere inside its `FROM`, `JOIN`,
/// set-operation branches, nested CTEs, or expression subqueries.
fn select_references_table(select: &SelectStmt, target: &str) -> bool {
    // A nested CTE with the same name shadows `target` inside this query.
    if select
        .ctes
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(target))
    {
        return false;
    }
    if select
        .ctes
        .iter()
        .any(|c| select_references_table(&c.query, target))
    {
        return true;
    }
    if select
        .from
        .as_ref()
        .is_some_and(|tr| table_ref_references_table(tr, target))
    {
        return true;
    }
    if select
        .joins
        .iter()
        .any(|j| table_ref_references_table(&j.table, target))
    {
        return true;
    }
    if select
        .joins
        .iter()
        .filter_map(|j| j.on.as_ref())
        .any(|e| expr_references_table(e, target))
    {
        return true;
    }
    if select.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_references_table(expr, target),
        SelectItem::Wildcard(_)
        | SelectItem::QualifiedWildcard(_, _)
        | SelectItem::Column { .. }
        | SelectItem::Agg { .. } => false,
    }) {
        return true;
    }
    if select
        .filter
        .as_ref()
        .is_some_and(|e| expr_references_table(e, target))
        || select
            .having
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select
            .group_by
            .iter()
            .any(|e| expr_references_table(e, target))
        || select
            .limit_expr
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select
            .offset_expr
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_references_table(e, target),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => false,
        })
    {
        return true;
    }
    select
        .unions
        .iter()
        .any(|(_, _, b)| select_references_table(b, target))
}

fn table_ref_references_table(tr: &TableRef, target: &str) -> bool {
    if let Some(sub) = &tr.subquery {
        return select_references_table(sub, target);
    }
    if let Some((_, args)) = &tr.table_func {
        return args.iter().any(|a| expr_references_table(a, target));
    }
    tr.name.eq_ignore_ascii_case(target)
}

fn expr_references_table(e: &SqlExpr, target: &str) -> bool {
    match e {
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_references_table(expr, target) || select_references_table(subquery, target)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_references_table(subquery, target),
        _ => {
            let mut found = false;
            e.for_each_child(|c| {
                if !found && expr_references_table(c, target) {
                    found = true;
                }
            });
            found
        }
    }
}

/// Extracts a literal sequence name from the first argument of `NEXTVAL`/`CURRVAL`/`SETVAL`
/// (accepting both `'seq'` and `'seq'::regclass`).
fn extract_sequence_arg_name(arg: Option<&TypedExpr>) -> Option<String> {
    match arg? {
        TypedExpr::Literal(Value::Text(s), _) => Some(s.to_string()),
        TypedExpr::Func { name, args, .. } if name == "PG_REGCLASS" => {
            extract_sequence_arg_name(args.first())
        }
        TypedExpr::Cast { expr, .. } => extract_sequence_arg_name(Some(expr)),
        _ => None,
    }
}

fn is_synthetic_qualifier(q: &str) -> bool {
    q.is_empty() || q.starts_with("__derived_") || q.starts_with("__set_branch")
}

fn format_qualified_entry(entry: &ScopeEntry) -> String {
    match entry
        .qualifier
        .as_deref()
        .filter(|q| !is_synthetic_qualifier(q))
    {
        Some(q) => crate::quote_qualified_ident(q, &entry.name),
        None => crate::quote_sql_ident(&entry.name),
    }
}

/// Returns `true` when `entry` can be safely referenced by name in expanded view SQL without
/// triggering ambiguity on re-bind (e.g., an unaliased derived table whose unqualified column
/// collides with another column in scope, or duplicate column names inside a derived table).
fn entry_ref_is_unambiguous(scope: &BindScope, entry: &ScopeEntry) -> bool {
    let name_lower = entry.name.to_ascii_lowercase();
    let qual = entry
        .qualifier
        .as_deref()
        .filter(|q| !is_synthetic_qualifier(q));
    match qual {
        Some(q) => {
            let q_lower = q.to_ascii_lowercase();
            let count = scope
                .entries
                .iter()
                .filter(|e| {
                    e.name.eq_ignore_ascii_case(&name_lower)
                        && e.qualifier
                            .as_deref()
                            .is_some_and(|eq| eq.eq_ignore_ascii_case(&q_lower))
                })
                .count();
            count == 1
        }
        None => {
            let count = scope
                .entries
                .iter()
                .filter(|e| e.name.eq_ignore_ascii_case(&name_lower))
                .count();
            count == 1
        }
    }
}

fn format_expanded_entry(scope: &BindScope, entry: &ScopeEntry) -> Option<String> {
    if !entry_ref_is_unambiguous(scope, entry) {
        return None;
    }
    if entry.coalesce_with.is_empty() {
        return Some(format_qualified_entry(entry));
    }
    let mut parts = Vec::with_capacity(1 + entry.coalesce_with.len());
    parts.push(format_qualified_entry(entry));
    for b in &entry.coalesce_with {
        if let Some(partner) = scope.entries.get(b.slot.0) {
            if !entry_ref_is_unambiguous(scope, partner) {
                return None;
            }
            parts.push(format_qualified_entry(partner));
        }
    }
    Some(format!(
        "COALESCE({}) AS {}",
        parts.join(", "),
        crate::quote_sql_ident(&entry.name)
    ))
}
