//! Bound `SELECT`, `FROM`/`JOIN`, CTE, ordering, and row-lock IR structures.

use super::*;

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
