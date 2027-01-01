//! Scope and column-binding types (`BindScope`, `ColumnBinding`, `ExprType`) — single
//! authority for `FROM`/`JOIN` scoping rules (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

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
        AggFunc::JsonbAgg | AggFunc::JsonbAggDistinct | AggFunc::JsonbObjectAgg => DataType::Json,
        AggFunc::StddevSamp
        | AggFunc::StddevSampDistinct
        | AggFunc::StddevPop
        | AggFunc::StddevPopDistinct
        | AggFunc::VarSamp
        | AggFunc::VarSampDistinct
        | AggFunc::VarPop
        | AggFunc::VarPopDistinct => DataType::Float64,
        AggFunc::PercentileCont => match input {
            Some(DataType::Interval) => DataType::Interval,
            _ => DataType::Float64,
        },
        AggFunc::PercentileDisc => input.unwrap_or(DataType::Float64),
    }
}

/// Output type of an aggregate call accounting for array-fraction ordered-set aggregates
/// (`PERCENTILE_CONT(float8[])` / `PERCENTILE_DISC(float8[])`).
pub(crate) fn agg_expr_output_type(
    func: AggFunc,
    input: Option<DataType>,
    delim: Option<DataType>,
) -> DataType {
    let elem = agg_output_type(func, input);
    if matches!(func, AggFunc::PercentileCont | AggFunc::PercentileDisc)
        && delim.is_some_and(DataType::is_array)
    {
        DataType::array_of(elem).unwrap_or(DataType::Array(rizzdb_core::ArrayElemType::Float64))
    } else {
        elem
    }
}

/// One column entry inside a [`BindScope`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeEntry {
    /// Resolved schema name for unaliased catalog relations (`None` for aliased relations, CTEs,
    /// derived tables, and synthetic scopes) so 3-part `schema.table.col` checks match PostgreSQL.
    pub schema: Option<String>,
    /// Table name or alias qualifying this column (`None` for unqualified synthetic scopes).
    pub qualifier: Option<String>,
    /// Column name.
    pub name: String,
    /// Integer slot coordinate and static type.
    pub binding: ColumnBinding,
    /// `true` for the shadowed side of a `NATURAL`/`USING` join common column, hidden from
    /// `SELECT *` and unqualified column lookups (still reachable when table-qualified).
    pub natural_shadow: bool,
    /// Extra common-column bindings merged via `COALESCE` for unqualified and `*` references to a
    /// `NATURAL FULL JOIN` or `FULL JOIN ... USING` common column.
    pub coalesce_with: Vec<ColumnBinding>,
    /// Base catalog `(TableId, ColumnId)` when this slot originates directly from a base table
    /// (`docs/internals/mvcc-and-transactions.md`).
    pub origin: Option<(TableId, ColumnId)>,
    /// Base catalog origins of merged `NATURAL`/`USING` `FULL JOIN` partner columns (`docs/internals/mvcc-and-transactions.md`).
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
    /// `NATURAL`/`USING` `FULL JOIN`, otherwise a direct column reference).
    #[must_use]
    pub fn to_expr(&self, depth: u16) -> TypedExpr {
        let mut first = self.binding;
        first.depth = depth;
        if self.coalesce_with.is_empty() {
            return TypedExpr::Column(first);
        }
        let mut args = Vec::with_capacity(1 + self.coalesce_with.len());
        args.push(TypedExpr::Column(first));
        let mut merged_ty = self.binding.data_type;
        for &b in &self.coalesce_with {
            let mut b = b;
            b.depth = depth;
            if let Some(common) = merged_ty.common_type(b.data_type) {
                merged_ty = common;
            }
            args.push(TypedExpr::Column(b));
        }
        let ty = ExprType::Known(merged_ty);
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
    /// Visible column slot indices in PostgreSQL `*` expansion order (`NATURAL`/`USING` joins
    /// place common columns first, followed by remaining left columns, then remaining right
    /// columns).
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
                schema: None,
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
                schema: None,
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

    /// Resolves a 3-part `schema.table.col` reference within this scope frame.
    ///
    /// Returns `Ok(Some(Some(entry)))` when both relation and column match, `Ok(Some(None))` when
    /// an unaliased relation matches `(schema, table)` without column `col`, and `Ok(None)` when
    /// no relation matches `(schema, table)`.
    pub(crate) fn resolve_schema_local_entry(
        &self,
        schema: &str,
        table: &str,
        col: &str,
    ) -> Result<Option<Option<&ScopeEntry>>> {
        let mut has_rel = false;
        let mut found: Option<usize> = None;
        for (i, entry) in self.entries.iter().enumerate() {
            let rel_matches = entry
                .schema
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(schema))
                && entry.qualifier.as_deref() == Some(table);
            if !rel_matches {
                continue;
            }
            has_rel = true;
            if entry.name == col {
                if found.is_some() {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::AmbiguousColumn,
                        format!("ambiguous column {col:?}"),
                    ));
                }
                found = Some(i);
            }
        }
        Ok(has_rel.then(|| found.map(|i| &self.entries[i])))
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
    ) -> Result<core::ops::Range<usize>> {
        let slots = self.push_cols(qualifier, cols, |_| false)?;
        self.star_order.extend(slots.clone());
        Ok(slots)
    }

    /// Appends the right-hand item of a join with optional `NATURAL` or `USING (col, ...)`
    /// common-column coalescing. Common columns are returned as `(left_slot, right_slot)` pairs
    /// and the right-side column is shadowed (reachable only qualified, omitted from `*`).
    ///
    /// # Errors
    ///
    /// `InvalidQuery` past the column limit, for duplicate `USING` names (`42701`), missing
    /// `USING` columns (`42703`), ambiguous common columns on either side (`42702`), or
    /// incompatible common-column types (`42804`).
    pub fn push_join(
        &mut self,
        qualifier: Option<String>,
        cols: Vec<(String, DataType)>,
        natural: bool,
        using: &[String],
    ) -> Result<JoinedItem> {
        let pairs = if !using.is_empty() {
            self.match_using_pairs(&cols, using)?
        } else if natural {
            self.match_natural_pairs(&cols)?
        } else {
            Vec::new()
        };
        let start = self.entries.len();
        let slots = self.push_cols(qualifier, cols, |i| {
            pairs.iter().any(|&(_, r)| r == start + i)
        })?;
        if !using.is_empty() || natural {
            self.reorder_star_for_common(slots.clone(), &pairs, !using.is_empty());
        } else {
            self.star_order.extend(slots.clone());
        }
        Ok(JoinedItem {
            slots,
            natural_pairs: pairs,
        })
    }

    fn match_using_pairs(
        &self,
        cols: &[(String, DataType)],
        using: &[String],
    ) -> Result<Vec<(usize, usize)>> {
        let mut pairs = Vec::with_capacity(using.len());
        let mut seen: Vec<&str> = Vec::with_capacity(using.len());
        for name in using {
            if seen.contains(&name.as_str()) {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::DuplicateColumn,
                    format!("column name {name:?} appears more than once in USING clause"),
                ));
            }
            seen.push(name.as_str());
            let mut right = cols.iter().enumerate().filter(|(_, (n, _))| n == name);
            let Some((r_idx, (_, dt))) = right.next() else {
                return Err(Error::UnknownColumnName { name: name.clone() });
            };
            if right.next().is_some() {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::AmbiguousColumn,
                    format!("common column name {name:?} appears more than once in right table"),
                ));
            }
            let Some(l_slot) = self.match_left_common(name, *dt, "JOIN USING")? else {
                return Err(Error::UnknownColumnName { name: name.clone() });
            };
            pairs.push((l_slot, self.entries.len() + r_idx));
        }
        Ok(pairs)
    }

    fn match_natural_pairs(&self, cols: &[(String, DataType)]) -> Result<Vec<(usize, usize)>> {
        let mut pairs = Vec::new();
        for (r_idx, (name, dt)) in cols.iter().enumerate() {
            let Some(l_slot) = self.match_left_common(name, *dt, "NATURAL JOIN")? else {
                continue;
            };
            if cols.iter().filter(|(n, _)| n == name).count() > 1 {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::AmbiguousColumn,
                    format!("NATURAL JOIN column {name:?} is ambiguous on right side"),
                ));
            }
            pairs.push((l_slot, self.entries.len() + r_idx));
        }
        Ok(pairs)
    }

    fn match_left_common(&self, name: &str, r_dt: DataType, kind: &str) -> Result<Option<usize>> {
        let mut left = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.natural_shadow && e.name == name);
        let Some((l_slot, l)) = left.next() else {
            return Ok(None);
        };
        if left.next().is_some() {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::AmbiguousColumn,
                format!("{kind} column {name:?} is ambiguous on left side"),
            ));
        }
        if rizzdb_core::BinaryTypeCoercer::comparison_type(l.binding.data_type, r_dt).is_none() {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::DatatypeMismatch,
                format!(
                    "{kind} column {name:?} has incompatible types {:?} and {r_dt:?}",
                    l.binding.data_type
                ),
            ));
        }
        Ok(Some(l_slot))
    }

    fn reorder_star_for_common(
        &mut self,
        slots: core::ops::Range<usize>,
        pairs: &[(usize, usize)],
        in_pair_order: bool,
    ) {
        let mut next_star = Vec::with_capacity(self.star_order.len() + slots.len());
        // PostgreSQL rule: common columns first (in USING list order for USING, or left-hand
        // order for NATURAL), then remaining left columns, then remaining right columns.
        if in_pair_order {
            for &(l, _) in pairs {
                next_star.push(l);
            }
        } else {
            for &s in &self.star_order {
                if pairs.iter().any(|&(l, _)| l == s) {
                    next_star.push(s);
                }
            }
        }
        for &s in &self.star_order {
            if !pairs.iter().any(|&(l, _)| l == s) {
                next_star.push(s);
            }
        }
        for s in slots {
            if !self.entries[s].natural_shadow {
                next_star.push(s);
            }
        }
        self.star_order = next_star;
    }

    /// Ends a join after its `ON` condition was bound (the right-hand columns are visible to
    /// `ON`): a `SEMI` or `ANTI` join keeps only the left columns; a `NATURAL`/`USING` `RIGHT
    /// JOIN` exposes the right common column; a `NATURAL`/`USING` `FULL JOIN` merges common
    /// columns via `COALESCE`.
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
        slots: core::ops::Range<usize>,
        table_id: TableId,
        def: &TableDef,
    ) {
        for (slot, (cid, _)) in slots.zip(def.live_columns()) {
            if let Some(entry) = self.entries.get_mut(slot) {
                entry.origin = Some((table_id, cid));
            }
        }
    }

    /// Stamps the resolved catalog schema onto unaliased relation slots so 3-part
    /// `schema.table.col` references validate their schema prefix.
    pub(crate) fn stamp_schema(&mut self, slots: core::ops::Range<usize>, schema: &str) {
        for slot in slots {
            if let Some(entry) = self.entries.get_mut(slot) {
                entry.schema = Some(schema.to_owned());
            }
        }
    }

    /// The columns of `*`: every column but the shadowed `NATURAL`/`USING` ones, in PostgreSQL
    /// expansion order.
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

    pub(super) fn push_cols(
        &mut self,
        qualifier: Option<String>,
        cols: Vec<(String, DataType)>,
        shadow: impl Fn(usize) -> bool,
    ) -> Result<core::ops::Range<usize>> {
        let start = self.entries.len();
        crate::Limit::Columns.check(start.saturating_add(cols.len()), || "query".into())?;
        self.entries.reserve(cols.len());
        for (i, (name, dt)) in cols.into_iter().enumerate() {
            self.entries.push(ScopeEntry {
                schema: None,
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
pub(super) fn resolve_in<'a>(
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
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::AmbiguousColumn,
                    format!("ambiguous column {:?}", r.column),
                ));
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
    pub slots: core::ops::Range<usize>,
    /// For `NATURAL`, the `(left slot, right slot)` of each common column.
    pub natural_pairs: Vec<(usize, usize)>,
}
