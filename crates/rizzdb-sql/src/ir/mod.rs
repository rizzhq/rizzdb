//! Unified typed SQL intermediate representation (`BoundSelect`, `TypedExpr`) and scope-aware
//! [`SqlBinder`] (`ADR-0062`).
//!
//! Replaces ad-hoc string column resolution and duplicated type-inference passes across `describe`,
//! `binder`, `expr_eval`, `vec_expr`, and `subquery` with one integer-indexed (`ScopeId`,
//! `SlotId`, `ColumnBinding`) frontend representation.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::{
    BinaryTypeCoercer, CastTarget, ColumnId, DataType, Error, FxMap, Result, TableDef, TableId,
    Value, ViewDep,
};

use crate::CatalogLookup;
use crate::parser::{
    ColRef, InValueSet, OrderItem, OrderTarget, RowInValueSet, SelectItem, SelectStmt, SqlArithOp,
    SqlCastTarget, SqlExpr, SqlWindowFrame, SqlWindowFrameBound, SqlWindowOver, SqlWindowSpec,
    TableRef,
};

mod bind_expr;
mod bind_query;
mod distinct_on;
mod enums;
mod expr;
mod helpers;
mod row_cmp;
mod scope;
mod select;

pub use expr::*;
pub use helpers::*;
pub use scope::*;
pub use select::*;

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

impl core::fmt::Display for JoinKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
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

impl core::fmt::Display for SetOp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Union => f.write_str("UNION"),
            Self::Intersect => f.write_str("INTERSECT"),
            Self::Except => f.write_str("EXCEPT"),
        }
    }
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

pub(super) struct BoundTableRef {
    pub(super) from: BoundFrom,
    pub(super) cols: Vec<(String, DataType)>,
    pub(super) qualifier: String,
    pub(super) schema: Option<String>,
}

/// Maximum total view expansions permitted while binding a single statement (bounds exponential
/// view-DAG fanout even below the 16-level nesting depth cap).
pub(super) const MAX_VIEW_EXPANSIONS: usize = 64;
/// Maximum total bound select/expression nodes visited while binding a single statement
/// (`2 * Limit::AstNodes`, preserving the documented ~20,000-item `IN`/`OR` list contract while
/// bounding view-expansion fanout).
pub(super) const MAX_BOUND_NODES: usize = 262_144;
/// Maximum recursion depth for [`SqlBinder`] expression and subquery binding (2x
/// [`crate::limits::Limit::ExprDepth`] to allow legal view expansion while left-deep arithmetic
/// chains bind iteratively and programmatic deep ASTs fail cleanly even on 2 MiB debug stacks).
pub(super) const MAX_BIND_DEPTH: usize = crate::limits::Limit::ExprDepth.max() * 2;

/// Unified SQL binder translating the parsed statement into [`BoundSelect`] and
/// [`TypedExpr`] with integer [`ColumnBinding`] / [`SlotId`] coordinates (`ADR-0062`).
pub struct SqlBinder<'a, C: CatalogLookup> {
    catalog: &'a C,
    mode: BindMode,
    resources: Option<&'a dyn rizzdb_core::ctx::Resources>,
    next_scope_id: u32,
    scope_stack: Vec<BindScope>,
    cte_schemas: FxMap<String, alloc::sync::Arc<[(String, DataType)]>>,
    outer_ref_stack: Vec<Vec<ColumnBinding>>,
    view_stack: Vec<rizzdb_core::ObjectName>,
    view_expansions: usize,
    bound_nodes: usize,
    depth: rizzdb_core::DepthBudget,
    window_defs: FxMap<String, SqlWindowSpec>,
    in_window: bool,
    /// When enabled for `CREATE VIEW` (`docs/internals/mvcc-and-transactions.md`), collects direct catalog dependencies of the
    /// view definition (entries inside nested views are excluded via `view_stack.is_empty()`).
    dep_sink: Option<Vec<ViewDep>>,
    /// When enabled for `CREATE VIEW` (`docs/internals/mvcc-and-transactions.md`), collects `(start, end, expanded_sql)` byte
    /// spans replacing `*` / `qual.*` with explicit qualified column references.
    star_expansions: Option<Vec<(usize, usize, String)>>,
    /// Qualifier of an `UPDATE`/`DELETE` target table while binding its `FROM`/`USING` clause,
    /// so illegal `LATERAL` references to the target table report `42P10` instead of `42P01`.
    dml_target_qualifier: Option<String>,
    /// True while binding a `LATERAL` (or implicitly lateral `TableFunc`) item in a DML
    /// `FROM`/`USING` clause.
    in_dml_lateral: bool,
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
            cte_schemas: FxMap::new(),
            outer_ref_stack: Vec::new(),
            view_stack: Vec::new(),
            view_expansions: 0,
            bound_nodes: 0,
            depth: rizzdb_core::DepthBudget::new(MAX_BIND_DEPTH),
            window_defs: FxMap::new(),
            in_window: false,
            dep_sink: None,
            star_expansions: None,
            dml_target_qualifier: None,
            in_dml_lateral: false,
        }
    }

    /// Marks the DML target table's qualifier while binding an `UPDATE ... FROM` / `DELETE ...
    /// USING` select so `LATERAL` references to the target raise `42P10`.
    #[must_use]
    pub(crate) fn with_dml_target_qualifier(mut self, qualifier: String) -> Self {
        self.dml_target_qualifier = Some(qualifier);
        self
    }

    /// Attaches a cooperative cancellation [`rizzdb_core::ctx::Resources`] hook to this binder.
    #[must_use]
    pub fn with_resources(mut self, resources: &'a dyn rizzdb_core::ctx::Resources) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Consumes one level of [`rizzdb_core::DepthBudget`], runs `f`, and restores the budget.
    pub(super) fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let Some(next) = self.depth.try_enter() else {
            crate::limits::Limit::TreeDepth.check(usize::MAX, || "binder nesting".into())?;
            unreachable!("Limit::TreeDepth.check rejects usize::MAX");
        };
        let prev = self.depth;
        self.depth = next;
        let res = f(self);
        self.depth = prev;
        res
    }

    pub(super) fn check_bind_budget(&mut self) -> Result<()> {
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
    /// (`docs/internals/mvcc-and-transactions.md`).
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

    pub(super) fn capturing_view(&self) -> bool {
        self.dep_sink.is_some() && self.view_stack.is_empty()
    }

    pub(super) fn record_dep(&mut self, dep: ViewDep) {
        if self.view_stack.is_empty()
            && let Some(sink) = &mut self.dep_sink
            && !sink.contains(&dep)
        {
            sink.push(dep);
        }
    }

    pub(super) fn record_origins(
        &mut self,
        origins: impl IntoIterator<Item = (TableId, ColumnId)>,
    ) {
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

    pub(super) fn record_star_expansion(&mut self, span: Option<(usize, usize)>, expanded: String) {
        if self.view_stack.is_empty()
            && let Some((start, end)) = span
            && let Some(exps) = &mut self.star_expansions
        {
            exps.push((start, end, expanded));
        }
    }

    pub(super) fn alloc_scope_id(&mut self) -> ScopeId {
        let id = ScopeId(self.next_scope_id);
        self.next_scope_id = self.next_scope_id.wrapping_add(1);
        id
    }

    /// `json_col.key` read as `JSON_TEXT(json_col, 'key')` (docs/internals/indexes-and-segments.md): when no item in scope is
    /// named `json_col` and it names one `Json` column in scope.
    pub(super) fn json_dot_path(&mut self, r: &ColRef) -> Result<Option<SqlExpr>> {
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
        Ok(json.then(|| {
            SqlExpr::func(
                "JSON_TEXT",
                vec![
                    SqlExpr::Column(col),
                    SqlExpr::Literal(Value::text(&r.column)),
                ],
            )
        }))
    }

    /// A column reference; `json_col.key` where no item is named `json_col` is the key's text.
    #[inline(never)]
    pub(super) fn bind_column(
        &mut self,
        col: &ColRef,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        match self.resolve_col_expr(col) {
            Ok(Some(e)) => Ok(e),
            Ok(None)
            | Err(
                Error::UnknownColumnName { .. }
                | Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::UndefinedTable,
                    ..
                },
            ) => match self.json_dot_path(col)? {
                Some(call) => self.bind_expr_inner(&call, params),
                None => Ok(match self.resolve_col_expr(col)? {
                    Some(e) => e,
                    None => TypedExpr::UnresolvedColumn(col.clone()),
                }),
            },
            Err(e) => Err(e),
        }
    }

    /// A function call, a 3-part `schema.table.col` reference, or a multi-key JSON dot path (see
    /// [`Self::json_dot_path_call`]).
    #[inline(never)]
    pub(super) fn bind_func_or_dot_path(
        &mut self,
        name: &str,
        args: &[SqlExpr],
        arg0_str_span: Option<(u32, u32)>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        if let Some(expr) = self.resolve_schema_qualified_col_call(name, args)? {
            return Ok(expr);
        }
        match self.json_dot_path_call(name, args)? {
            Some(call) => self.bind_expr_inner(&call, params),
            None => self.bind_func_expr(name, args, arg0_str_span, params),
        }
    }

    /// Resolves `schema.table.col` (parsed as `JSON_TEXT(schema.table, 'col')`) only when an
    /// unaliased catalog relation in scope matches both `schema` and `table`.
    fn resolve_schema_qualified_col_call(
        &mut self,
        name: &str,
        args: &[SqlExpr],
    ) -> Result<Option<TypedExpr>> {
        let [SqlExpr::Column(c), SqlExpr::Literal(Value::Text(rest))] = args else {
            return Ok(None);
        };
        if name != "JSON_TEXT" || rest.contains('.') {
            return Ok(None);
        }
        let Some(want_schema) = c.table.as_deref() else {
            return Ok(None);
        };
        if matches!(self.resolve_col(c), Ok(Some(_))) {
            return Ok(None);
        }
        let capture = self.capturing_view();
        let mut matched: Option<(ColumnBinding, Vec<(TableId, ColumnId)>)> = None;
        for (rev_idx, scope) in self.scope_stack.iter().rev().enumerate() {
            let Some(found) =
                scope.resolve_schema_local_entry(want_schema, &c.column, rest.as_ref())?
            else {
                continue;
            };
            let Some(entry) = found else {
                if self.mode == BindMode::Permissive {
                    return Ok(None);
                }
                return Err(Error::UnknownColumnName {
                    name: format!("{}.{rest}", c.column),
                });
            };
            let mut binding = entry.binding;
            binding.depth = u16::try_from(rev_idx).unwrap_or(u16::MAX);
            let origins = if capture {
                entry.origins().collect()
            } else {
                Vec::new()
            };
            matched = Some((binding, origins));
            break;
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
            return Ok(Some(TypedExpr::Column(binding)));
        }
        Ok(None)
    }

    /// `json_col.key1.key2...`, which the parser reads as `JSON_TEXT(first.second, 'rest')`.
    pub(super) fn json_dot_path_call(
        &mut self,
        name: &str,
        args: &[SqlExpr],
    ) -> Result<Option<SqlExpr>> {
        let [SqlExpr::Column(c), SqlExpr::Literal(Value::Text(rest))] = args else {
            return Ok(None);
        };
        if name != "JSON_TEXT" || c.table.is_none() || matches!(self.resolve_col(c), Ok(Some(_))) {
            return Ok(None);
        }
        Ok(self.json_dot_path(c)?.map(|_| {
            SqlExpr::func(
                name,
                vec![
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: c.table.clone().unwrap_or_default(),
                    }),
                    SqlExpr::Literal(Value::text(&format!("{}.{rest}", c.column))),
                ],
            )
        }))
    }

    pub(super) fn unresolved_col_err(&self, r: &ColRef) -> Error {
        if let Some(t) = &r.table {
            let has_table = self.scope_stack.iter().any(|scope| {
                scope
                    .entries
                    .iter()
                    .any(|e| e.qualifier.as_deref() == Some(t.as_str()))
            });
            if !has_table {
                if self.in_dml_lateral && self.dml_target_qualifier.as_deref() == Some(t.as_str()) {
                    return Error::query_error(
                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        format!("invalid reference to FROM-clause entry for table {t:?}"),
                    );
                }
                return Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedTable,
                    format!("missing FROM-clause entry for table {t:?}"),
                );
            }
            return Error::UnknownColumnName {
                name: format!("{t}.{}", r.column),
            };
        }
        Error::UnknownColumnName {
            name: r.column.clone(),
        }
    }

    /// Resolves `r` across the lexical scope stack (`depth == 0` is active scope, `depth > 0`
    /// walks outer scopes and records correlated references in `outer_ref_stack`).
    pub(super) fn resolve_col(&mut self, r: &ColRef) -> Result<Option<ColumnBinding>> {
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
        Err(self.unresolved_col_err(r))
    }

    /// Like [`Self::resolve_col`], returning a `COALESCE` expression for unqualified references
    /// to common columns merged by a `NATURAL FULL JOIN`.
    pub(super) fn resolve_col_expr(&mut self, r: &ColRef) -> Result<Option<TypedExpr>> {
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
                        core::iter::once(entry.binding)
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
        Err(self.unresolved_col_err(r))
    }
}
