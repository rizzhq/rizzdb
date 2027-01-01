//! Bound `SELECT`, `FROM`/`JOIN`, CTE, ordering, and row-lock IR structures.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

/// A bound relation source in `FROM` or `JOIN`.
#[derive(Clone, Debug, PartialEq)]
pub enum BoundFrom {
    /// Base catalog table.
    Table {
        /// Catalog table identifier.
        table_id: TableId,
        /// Snapshot table definition.
        def: alloc::sync::Arc<TableDef>,
        /// Effective table qualifier (alias or bare table name).
        qualifier: String,
        /// When `true`, appends the physical `RowId` (`sequence as i64`) as a trailing `Int64`
        /// slot for joined DML target-row tracking (`UPDATE ... FROM` / `DELETE ... USING`).
        emit_row_id: bool,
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
    /// Join kind (`Inner`, `Left`, `Right`, `Full`, `Semi`, `Anti`).
    pub kind: JoinKind,
    /// Whether `NATURAL` was specified.
    pub natural: bool,
    /// Column names from `USING (col, ...)` (empty when `ON`, `NATURAL`, or `CROSS`).
    pub using: Vec<String>,
    /// Right-hand relation source.
    pub right: BoundFrom,
    /// Bound `ON` predicate (with `SlotId` coordinates into the combined join scope).
    pub on: Option<TypedExpr>,
    /// Whether `right` references left-hand sibling columns (`LATERAL` subquery or correlated SRF).
    pub lateral: bool,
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

/// Canonical uppercase names of PostgreSQL-compatible volatile functions whose value may change
/// across evaluations within the same query. Single source of truth shared by `rizzdb-sql` and
/// `rizzdb-exec`.
pub const VOLATILE_FUNC_NAMES: &[&str] = &[
    "NEXTVAL",
    "SETVAL",
    "CURRVAL",
    "LASTVAL",
    "RANDOM",
    "GEN_RANDOM_UUID",
    "CLOCK_TIMESTAMP",
    "TIMEOFDAY",
];

/// Returns `true` if `name` (case-insensitive) is a PostgreSQL-compatible volatile function whose
/// value may change across evaluations within the same query (`NEXTVAL`, `SETVAL`, `CURRVAL`,
/// `LASTVAL`, `RANDOM`, `GEN_RANDOM_UUID`, `CLOCK_TIMESTAMP`, `TIMEOFDAY`).
#[must_use]
pub fn is_volatile_func(name: &str) -> bool {
    VOLATILE_FUNC_NAMES
        .iter()
        .any(|v| name.eq_ignore_ascii_case(v))
}

impl WindowFrameBound {
    /// Returns `true` if this frame bound contains a volatile expression.
    #[must_use]
    // recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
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
    // recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
    pub fn is_volatile(&self) -> bool {
        match self {
            Self::Column(_)
            | Self::UnresolvedColumn(_)
            | Self::Literal(_, _)
            | Self::Param { .. }
            | Self::InitPlan { .. } => false,
            Self::Cast { expr, .. }
            | Self::Neg { expr, .. }
            | Self::Not(expr)
            | Self::IsNull(expr)
            | Self::InSet { expr, .. }
            | Self::InitIn { expr, .. } => expr.is_volatile(),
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
            Self::RowCompare { lhs, rhs, .. } => {
                lhs.iter().any(Self::is_volatile) || rhs.iter().any(Self::is_volatile)
            }
            Self::RowInList { lhs, rows, .. } => {
                lhs.iter().any(Self::is_volatile)
                    || rows.iter().any(|r| r.iter().any(Self::is_volatile))
            }
            Self::RowInSet { exprs, .. } | Self::InitRowIn { exprs, .. } => {
                exprs.iter().any(Self::is_volatile)
            }
            Self::RowInSubquery {
                exprs, subquery, ..
            } => exprs.iter().any(Self::is_volatile) || subquery.is_volatile(),
        }
    }
}

impl BoundFrom {
    /// Recursively checks whether this `FROM` item contains a volatile function or subquery.
    #[must_use]
    // recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
    pub fn is_volatile(&self) -> bool {
        match self {
            Self::Table { .. } | Self::CteRef { .. } | Self::Virtual { .. } => false,
            Self::Subquery { query, .. } => query.is_volatile(),
            Self::TableFunc { name, args, .. } => {
                is_volatile_func(name) || args.iter().any(TypedExpr::is_volatile)
            }
        }
    }

    /// Returns the effective qualifier string of this relation source.
    #[must_use]
    pub fn qualifier(&self) -> &str {
        match self {
            Self::Table { qualifier, .. }
            | Self::Subquery { qualifier, .. }
            | Self::CteRef { qualifier, .. }
            | Self::TableFunc { qualifier, .. }
            | Self::Virtual { qualifier, .. } => qualifier,
        }
    }

    /// Returns the positional `(name, DataType)` columns exposed by this relation, or `None` for
    /// opaque virtual relations.
    #[must_use]
    pub fn output_columns(&self) -> Option<Vec<(String, DataType)>> {
        match self {
            Self::Table {
                def, emit_row_id, ..
            } => {
                let mut cols: Vec<(String, DataType)> = def
                    .live_columns()
                    .map(|(_, c)| (c.name.clone(), c.data_type))
                    .collect();
                if *emit_row_id {
                    cols.push((String::new(), DataType::Int64));
                }
                Some(cols)
            }
            Self::Subquery { columns, .. }
            | Self::CteRef { columns, .. }
            | Self::TableFunc { columns, .. } => Some(columns.clone()),
            Self::Virtual { .. } => None,
        }
    }
}

impl BoundCte {
    /// Recursively checks whether this CTE's body (or recursive term) is volatile.
    #[must_use]
    // recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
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
    // recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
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
            || self.distinct_on.iter().any(|t| match t {
                BoundOrderTarget::OutputSlot(_) => false,
                BoundOrderTarget::Expr(e) => e.is_volatile(),
            })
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

    /// Rebuilds [`Self::input_scope`] to match the exact positional columns exposed by
    /// [`Self::from`] and non-`Semi`/non-`Anti` [`Self::joins`]. No-op when an opaque
    /// [`BoundFrom::Virtual`] relation is present.
    pub fn rebuild_input_scope_from_relations(&mut self) {
        let mut cols = Vec::new();
        let mut quals = Vec::new();
        if let Some(from) = &self.from {
            let Some(fc) = from.output_columns() else {
                return;
            };
            let q = from.qualifier().to_owned();
            quals.resize(quals.len() + fc.len(), q);
            cols.extend(fc);
        }
        for j in &self.joins {
            if matches!(j.kind, JoinKind::Semi | JoinKind::Anti) {
                continue;
            }
            let Some(jc) = j.right.output_columns() else {
                return;
            };
            let q = j.right.qualifier().to_owned();
            quals.resize(quals.len() + jc.len(), q);
            cols.extend(jc);
        }
        self.input_scope = BindScope::from_meta(self.input_scope.scope_id, &cols, &quals);
    }

    /// Replaces `from` and clears `joins` with a single derived subquery, unconditionally
    /// rebuilding [`Self::input_scope`] so downstream planners (e.g. window/SRF extraction)
    /// cannot observe stale slot counts or collide on `SlotId`s.
    pub fn set_derived_from(
        &mut self,
        query: BoundSelect,
        qualifier: impl Into<String>,
        columns: Vec<(String, DataType)>,
    ) {
        self.from = Some(BoundFrom::Subquery {
            query: Box::new(query),
            qualifier: qualifier.into(),
            columns,
        });
        self.joins.clear();
        self.rebuild_input_scope_from_relations();
    }

    /// Replaces a leading `FROM`/`JOIN` prefix with a derived subquery while keeping
    /// `remaining_joins`, and rebuilds [`Self::input_scope`] to match.
    pub fn replace_from_prefix(
        &mut self,
        query: BoundSelect,
        qualifier: impl Into<String>,
        columns: Vec<(String, DataType)>,
        remaining_joins: Vec<BoundJoin>,
    ) {
        self.from = Some(BoundFrom::Subquery {
            query: Box::new(query),
            qualifier: qualifier.into(),
            columns,
        });
        self.joins = remaining_joins;
        self.rebuild_input_scope_from_relations();
    }

    /// Verifies structural IR invariants recursively across this `BoundSelect` and all nested
    /// CTEs, derived subqueries, `UNION` branches, and expression subqueries:
    /// - `input_scope.entries` matches the exact width, slot indices, and column types of
    ///   `from` + non-`Semi`/non-`Anti` `joins` (skipped when opaque `Virtual` sources exist),
    /// - every `BoundFrom::Subquery` exposes `query.projections.len() == columns.len()`,
    /// - every local `ColumnBinding` (`depth == 0`) in `filter`, `group_by`, `having`,
    ///   `projections`, and `order_by` (and `depth == d` in nested subqueries) is in bounds of
    ///   `input_scope`,
    /// - every join `ON` predicate only reads slots within `prefix_width + right_width`, and
    /// - every `BoundOrderTarget::OutputSlot` is in bounds of `projections`.
    pub fn verify_invariants(&self) -> Result<()> {
        self.verify_invariants_with_outer(&[], false)
    }

    /// Variant of [`Self::verify_invariants`] for `Apply`-shaped queries whose trailing
    /// projections execute sequentially (each step `p_idx` may read prior steps `0..p_idx`).
    pub fn verify_invariants_apply(&self) -> Result<()> {
        self.verify_invariants_with_outer(&[], true)
    }

    // recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
    fn verify_invariants_with_outer(
        &self,
        outer_widths: &[Option<usize>],
        sequential_projections: bool,
    ) -> Result<()> {
        let mut child_from_outer = outer_widths.to_vec();
        child_from_outer.push(Some(0));
        for cte in &self.ctes {
            cte.query
                .verify_invariants_with_outer(&child_from_outer, false)?;
            if let Some(rec) = &cte.recursive_term {
                rec.verify_invariants_with_outer(&child_from_outer, false)?;
            }
        }
        for u in &self.unions {
            u.select.verify_invariants_with_outer(outer_widths, false)?;
        }

        let mut has_virtual = false;
        let mut expected_types: Vec<DataType> = Vec::new();
        if let Some(from) = &self.from {
            verify_from_invariants(from, Some(0), outer_widths, &child_from_outer)?;
            match from.output_columns() {
                Some(cols) => expected_types.extend(cols.into_iter().map(|(_, dt)| dt)),
                None => has_virtual = true,
            }
        }
        let mut running_width = expected_types.len();
        for j in &self.joins {
            if j.lateral {
                if !matches!(j.kind, JoinKind::Inner | JoinKind::Left) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        message:
                            "BoundSelect invariant violation: LATERAL join must be INNER or LEFT"
                                .into(),
                    });
                }
                let lat_local = if has_virtual {
                    None
                } else {
                    Some(running_width)
                };
                let mut lat_outer = outer_widths.to_vec();
                lat_outer.push(lat_local);
                verify_from_invariants(&j.right, lat_local, outer_widths, &lat_outer)?;
            } else {
                verify_from_invariants(&j.right, Some(0), outer_widths, &child_from_outer)?;
            }
            let right_cols = j.right.output_columns();
            let right_width = match &right_cols {
                Some(cols) => cols.len(),
                None => {
                    has_virtual = true;
                    0
                }
            };
            if let Some(on) = &j.on {
                let on_width = if has_virtual {
                    None
                } else {
                    Some(running_width + right_width)
                };
                verify_expr_invariants(on, on_width, outer_widths)?;
            }
            if !matches!(j.kind, JoinKind::Semi | JoinKind::Anti)
                && let Some(cols) = right_cols
            {
                running_width += cols.len();
                expected_types.extend(cols.into_iter().map(|(_, dt)| dt));
            }
        }

        let scope_width = if has_virtual {
            None
        } else {
            if self.input_scope.entries.len() != expected_types.len() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "BoundSelect invariant violation: input_scope has {} entries, relations expose {}",
                        self.input_scope.entries.len(),
                        expected_types.len()
                    ),
                });
            }
            for (i, (entry, &expected_dt)) in self
                .input_scope
                .entries
                .iter()
                .zip(expected_types.iter())
                .enumerate()
            {
                if entry.binding.slot != SlotId(i) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "BoundSelect invariant violation: input_scope[{i}] has slot {:?}, expected SlotId({i})",
                            entry.binding.slot
                        ),
                    });
                }
                if entry.binding.data_type != expected_dt {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "BoundSelect invariant violation: input_scope[{i}] has type {:?}, relation exposes {expected_dt:?}",
                            entry.binding.data_type
                        ),
                    });
                }
            }
            Some(expected_types.len())
        };

        if let Some(f) = &self.filter {
            verify_expr_invariants(f, scope_width, outer_widths)?;
        }
        for g in &self.group_by {
            verify_expr_invariants(g, scope_width, outer_widths)?;
        }
        if let Some(h) = &self.having {
            verify_expr_invariants(h, scope_width, outer_widths)?;
        }
        for (p_idx, p) in self.projections.iter().enumerate() {
            // `\0apply` derived queries execute steps sequentially in `projections[width..]`,
            // appending each step's result so step `p_idx` may read prior steps `0..p_idx`.
            let proj_width = if sequential_projections {
                scope_width.map(|w| w.max(p_idx))
            } else {
                scope_width
            };
            verify_expr_invariants(&p.expr, proj_width, outer_widths)?;
        }
        for target in &self.distinct_on {
            match target {
                BoundOrderTarget::OutputSlot(slot) => {
                    if slot.0 >= self.projections.len() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "BoundSelect invariant violation: DISTINCT ON OutputSlot({}) out of bounds (projections={})",
                                slot.0,
                                self.projections.len()
                            ),
                        });
                    }
                }
                BoundOrderTarget::Expr(e) => {
                    verify_expr_invariants(e, scope_width, outer_widths)?;
                }
            }
        }
        for o in &self.order_by {
            match &o.target {
                BoundOrderTarget::OutputSlot(slot) => {
                    if slot.0 >= self.projections.len() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "BoundSelect invariant violation: ORDER BY OutputSlot({}) out of bounds (projections={})",
                                slot.0,
                                self.projections.len()
                            ),
                        });
                    }
                }
                BoundOrderTarget::Expr(e) => {
                    verify_expr_invariants(e, scope_width, outer_widths)?;
                }
            }
        }
        if let Some(e) = &self.limit_expr {
            verify_expr_invariants(e, scope_width, outer_widths)?;
        }
        if let Some(e) = &self.offset_expr {
            verify_expr_invariants(e, scope_width, outer_widths)?;
        }
        Ok(())
    }
}

/// Whether `from` actually references a left-hand sibling column (`depth == 1` in a derived
/// subquery, or a depth-0 column / depth-1 subquery ref in a `TableFunc` argument).
pub(super) fn from_has_lateral_ref(from: &BoundFrom) -> bool {
    match from {
        BoundFrom::Subquery { query, .. } => query.outer_refs.iter().any(|b| b.depth == 1),
        BoundFrom::TableFunc { args, .. } => args.iter().any(expr_reads_local_scope),
        _ => false,
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn expr_reads_local_scope(expr: &TypedExpr) -> bool {
    match expr {
        TypedExpr::Column(b) => b.depth == 0,
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            subquery.outer_refs.iter().any(|b| b.depth == 1)
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            expr_reads_local_scope(expr) || subquery.outer_refs.iter().any(|b| b.depth == 1)
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            exprs.iter().any(expr_reads_local_scope)
                || subquery.outer_refs.iter().any(|b| b.depth == 1)
        }
        _ => {
            let mut found = false;
            expr.for_each_child(|c| found |= expr_reads_local_scope(c));
            found
        }
    }
}

/// Rejects aggregates inside a `LATERAL` subquery whose arguments reference only the lateral
/// left-sibling query level (`depth == target_depth`, no closer column), matching PostgreSQL
/// `42803` (`aggregate functions are not allowed in FROM clause of their own query level`).
pub(super) fn check_lateral_outer_aggregates(query: &BoundSelect) -> Result<()> {
    check_lateral_aggs_at(query, 1)
}

/// Rejects aggregates belonging to the current query level (`depth == 0`, including zero-column
/// aggregates such as `COUNT(*)`) inside a `FROM` table-valued function argument, and checks
/// nested subqueries inside the argument for lateral outer aggregates (`42803`).
pub(super) fn check_table_func_aggregates(expr: &TypedExpr) -> Result<()> {
    check_lateral_aggs_in_expr(expr, 0)
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn check_lateral_aggs_at(s: &BoundSelect, target_depth: u16) -> Result<()> {
    for cte in &s.ctes {
        check_lateral_aggs_at(&cte.query, target_depth + 1)?;
        if let Some(rec) = &cte.recursive_term {
            check_lateral_aggs_at(rec, target_depth + 1)?;
        }
    }
    if let Some(from) = &s.from {
        check_lateral_aggs_in_from(from, target_depth)?;
    }
    for j in &s.joins {
        check_lateral_aggs_in_from(&j.right, target_depth)?;
        if let Some(on) = &j.on {
            check_lateral_aggs_in_expr(on, target_depth)?;
        }
    }
    for u in &s.unions {
        check_lateral_aggs_at(&u.select, target_depth)?;
    }
    for e in s
        .filter
        .iter()
        .chain(&s.group_by)
        .chain(&s.having)
        .chain(s.projections.iter().map(|p| &p.expr))
        .chain(s.distinct_on.iter().filter_map(|t| match t {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(s.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(&s.limit_expr)
        .chain(&s.offset_expr)
    {
        check_lateral_aggs_in_expr(e, target_depth)?;
    }
    Ok(())
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn check_lateral_aggs_in_from(from: &BoundFrom, target_depth: u16) -> Result<()> {
    match from {
        BoundFrom::Subquery { query, .. } => check_lateral_aggs_at(query, target_depth + 1),
        BoundFrom::TableFunc { args, .. } => {
            for a in args {
                check_lateral_aggs_in_expr(a, target_depth)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn check_lateral_aggs_in_expr(expr: &TypedExpr, target_depth: u16) -> Result<()> {
    let is_agg = matches!(expr, TypedExpr::Agg { .. })
        || matches!(expr, TypedExpr::Func { name, .. } if crate::grouping::is_agg_func(name));
    if is_agg {
        let (mut closer, mut hits_target, mut further) = (false, false, false);
        scan_agg_depths(
            expr,
            target_depth,
            &mut closer,
            &mut hits_target,
            &mut further,
        );
        if target_depth == 0 {
            if hits_target || !further {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::GroupingError,
                    "aggregate functions are not allowed in functions in FROM",
                ));
            }
        } else if hits_target && !closer {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::GroupingError,
                "aggregate functions are not allowed in FROM clause of their own query level",
            ));
        }
    }
    match expr {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            check_lateral_aggs_at(subquery, target_depth + 1)
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            check_lateral_aggs_in_expr(expr, target_depth)?;
            check_lateral_aggs_at(subquery, target_depth + 1)
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            for e in exprs {
                check_lateral_aggs_in_expr(e, target_depth)?;
            }
            check_lateral_aggs_at(subquery, target_depth + 1)
        }
        _ => {
            let mut err: Option<Error> = None;
            expr.for_each_child(|c| {
                if err.is_none()
                    && let Err(e) = check_lateral_aggs_in_expr(c, target_depth)
                {
                    err = Some(e);
                }
            });
            err.map_or(Ok(()), Err)
        }
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn scan_agg_depths(
    expr: &TypedExpr,
    target_depth: u16,
    closer: &mut bool,
    hits_target: &mut bool,
    further: &mut bool,
) {
    match expr {
        TypedExpr::Column(b) => {
            if b.depth < target_depth {
                *closer = true;
            } else if b.depth == target_depth {
                *hits_target = true;
            } else {
                *further = true;
            }
        }
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => {}
        _ => {
            expr.for_each_child(|c| scan_agg_depths(c, target_depth, closer, hits_target, further))
        }
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn verify_from_invariants(
    from: &BoundFrom,
    tf_local_width: Option<usize>,
    outer_widths: &[Option<usize>],
    subquery_outer_widths: &[Option<usize>],
) -> Result<()> {
    match from {
        BoundFrom::Subquery {
            query,
            qualifier,
            columns,
        } => {
            if !columns.is_empty() && query.projections.len() != columns.len() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "BoundSelect invariant violation: derived subquery has {} projections, columns has {}",
                        query.projections.len(),
                        columns.len()
                    ),
                });
            }
            let is_apply = qualifier == "\u{0}apply";
            let child_outer = if is_apply {
                outer_widths
            } else {
                subquery_outer_widths
            };
            query.verify_invariants_with_outer(child_outer, is_apply)
        }
        BoundFrom::TableFunc { args, .. } => {
            for a in args {
                verify_expr_invariants(a, tf_local_width, outer_widths)?;
            }
            Ok(())
        }
        BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => Ok(()),
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn verify_expr_invariants(
    expr: &TypedExpr,
    local_width: Option<usize>,
    outer_widths: &[Option<usize>],
) -> Result<()> {
    match expr {
        TypedExpr::Column(b) => {
            if b.depth == 0 {
                if let Some(w) = local_width
                    && b.slot.0 >= w
                {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "BoundSelect invariant violation: depth-0 slot {} out of bounds (width={w})",
                            b.slot.0
                        ),
                    });
                }
            } else {
                let d = b.depth as usize;
                let Some(idx) = outer_widths.len().checked_sub(d) else {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "BoundSelect invariant violation: depth-{} exceeds outer scope stack len {}",
                            b.depth,
                            outer_widths.len()
                        ),
                    });
                };
                if let Some(w) = outer_widths[idx]
                    && b.slot.0 >= w
                {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "BoundSelect invariant violation: depth-{} slot {} out of bounds (outer width={w})",
                            b.depth, b.slot.0
                        ),
                    });
                }
            }
            Ok(())
        }
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            let mut next_outer = outer_widths.to_vec();
            next_outer.push(local_width);
            subquery.verify_invariants_with_outer(&next_outer, false)
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            verify_expr_invariants(expr, local_width, outer_widths)?;
            let mut next_outer = outer_widths.to_vec();
            next_outer.push(local_width);
            subquery.verify_invariants_with_outer(&next_outer, false)
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            for e in exprs {
                verify_expr_invariants(e, local_width, outer_widths)?;
            }
            let mut next_outer = outer_widths.to_vec();
            next_outer.push(local_width);
            subquery.verify_invariants_with_outer(&next_outer, false)
        }
        _ => {
            let mut err: Option<Error> = None;
            expr.for_each_child(|c| {
                if err.is_none()
                    && let Err(e) = verify_expr_invariants(c, local_width, outer_widths)
                {
                    err = Some(e);
                }
            });
            err.map_or(Ok(()), Err)
        }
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
    /// Bound `SELECT DISTINCT ON (expr, ...)` targets (aligned with the initial prefix of
    /// `order_by`; mutually exclusive with `distinct`).
    pub distinct_on: Vec<BoundOrderTarget>,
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
    /// Whether `FETCH FIRST ... WITH TIES` was specified.
    pub fetch_with_ties: bool,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_select(scope_id: ScopeId) -> BoundSelect {
        BoundSelect {
            input_scope: BindScope::new(scope_id),
            ctes: Vec::new(),
            distinct: false,
            distinct_on: Vec::new(),
            from: None,
            joins: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            having: None,
            projections: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            fetch_with_ties: false,
            unions: Vec::new(),
            locking: Vec::new(),
            output_schema: Vec::new(),
            outer_refs: Vec::new(),
            wildcard: false,
        }
    }

    #[test]
    fn verify_invariants_rejects_stale_input_scope_and_set_derived_from_fixes_it() {
        let mut inner = empty_select(ScopeId(0));
        inner.projections.push(BoundProjection {
            name: "c0".to_owned(),
            expr: TypedExpr::Literal(Value::Int64(1), ExprType::Known(DataType::Int64)),
            data_type: DataType::Int64,
        });
        inner.projections.push(BoundProjection {
            name: "c1".to_owned(),
            expr: TypedExpr::Literal(Value::Int64(2), ExprType::Known(DataType::Int64)),
            data_type: DataType::Int64,
        });
        let cols = vec![
            ("c0".to_owned(), DataType::Int64),
            ("c1".to_owned(), DataType::Int64),
        ];
        inner.output_schema = cols.clone();

        // Manually setting `from` without updating `input_scope` must fail `verify_invariants`.
        let mut stale = empty_select(ScopeId(1));
        stale.from = Some(BoundFrom::Subquery {
            query: Box::new(inner.clone()),
            qualifier: "\u{0}apply".to_owned(),
            columns: cols.clone(),
        });
        assert!(
            stale.verify_invariants().is_err(),
            "stale input_scope must fail verify_invariants"
        );

        // Using `set_derived_from` unconditionally rebuilds `input_scope` and passes.
        let mut clean = empty_select(ScopeId(1));
        clean.set_derived_from(inner, "\u{0}apply", cols);
        clean.projections.push(BoundProjection {
            name: "c1".to_owned(),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(1),
                slot: SlotId(1),
                depth: 0,
                data_type: DataType::Int64,
            }),
            data_type: DataType::Int64,
        });
        clean
            .verify_invariants()
            .expect("set_derived_from must satisfy invariants");
    }
}
