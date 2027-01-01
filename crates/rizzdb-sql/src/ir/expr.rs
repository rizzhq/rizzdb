//! Typed SQL expression IR (`TypedExpr`), window definitions, and expression type inference.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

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
    /// Ordered row-value comparison `(l0, l1, ...) < | <= | > | >= (r0, r1, ...)` (arity >= 2),
    /// evaluated left-to-right with PostgreSQL NULL short-circuiting.
    RowCompare {
        /// Ordered comparison operator (`Lt`, `Le`, `Gt`, or `Ge`).
        op: CmpOp,
        /// Bound left-hand tuple elements (length >= 2, equal to `rhs.len()`).
        lhs: Vec<TypedExpr>,
        /// Bound right-hand tuple elements (length >= 2, equal to `lhs.len()`).
        rhs: Vec<TypedExpr>,
    },
    /// Multi-column `(e0, e1, ...) [NOT] IN ((r0_0, r0_1, ...), ...)` value list, evaluating
    /// `lhs` once per row and matching iteratively with exact 3VL NULL semantics.
    RowInList {
        /// Bound left-hand tuple elements (length >= 1).
        lhs: Vec<TypedExpr>,
        /// Bound right-hand tuple rows (each of length `lhs.len()`).
        rows: Vec<Vec<TypedExpr>>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Multi-column `(e0, e1, ...) [NOT] IN (SELECT c0, c1, ...)` (arity >= 2).
    RowInSubquery {
        /// Bound left-hand tuple elements (length >= 2, equal to `subquery.output_schema.len()`).
        exprs: Vec<TypedExpr>,
        /// Bound subquery returning `exprs.len()` columns.
        subquery: Box<BoundSelect>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Materialized multi-column `(e0, e1, ...) [NOT] IN (<hashed tuple set>)` (arity >= 2).
    RowInSet {
        /// Bound left-hand tuple elements (length >= 2).
        exprs: Vec<TypedExpr>,
        /// Materialized set of subquery tuples with exact 3VL NULL evaluation.
        values: Arc<RowInValueSet>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Reference to a lazily evaluated uncorrelated subquery (`Scalar`, `EXISTS`, `ARRAY`)
    /// cached in the enclosing `WithInitPlans` arena.
    InitPlan {
        /// Slot index in the enclosing `WithInitPlans` arena.
        id: InitPlanId,
        /// Static expression type.
        ty: ExprType,
    },
    /// Lazily evaluated uncorrelated `expr [NOT] IN (SELECT ...)` backed by an `InitPlan` slot.
    InitIn {
        /// Slot index in the enclosing `WithInitPlans` arena.
        id: InitPlanId,
        /// Bound left-hand expression.
        expr: Box<TypedExpr>,
        /// Subquery output column type.
        rhs_type: DataType,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Lazily evaluated uncorrelated `(e0, e1, ...) [NOT] IN (SELECT ...)` backed by an
    /// `InitPlan` slot.
    InitRowIn {
        /// Slot index in the enclosing `WithInitPlans` arena.
        id: InitPlanId,
        /// Bound left-hand tuple elements.
        exprs: Vec<TypedExpr>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
}

/// Slot identifier for a lazily evaluated uncorrelated subquery inside `WithInitPlans`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InitPlanId(pub usize);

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
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        if matches!(cur, TypedExpr::Window { .. }) {
            return true;
        }
        cur.for_each_child(|c| stack.push(c));
    }
    false
}

/// Drops `TypedExpr` trees iteratively using an explicit heap stack so dropping a deeply nested
/// expression never overflows the thread stack (`docs/internals/sql-and-types.md`).
impl Drop for TypedExpr {
    fn drop(&mut self) {
        fn is_leaf(e: &TypedExpr) -> bool {
            matches!(
                e,
                TypedExpr::Column(_)
                    | TypedExpr::UnresolvedColumn(_)
                    | TypedExpr::Literal(..)
                    | TypedExpr::Param { .. }
            )
        }
        fn take_children(e: &mut TypedExpr, stack: &mut Vec<TypedExpr>) {
            e.for_each_child_mut(|c| {
                if !is_leaf(c) {
                    stack.push(core::mem::replace(
                        c,
                        TypedExpr::Literal(Value::Null, ExprType::Null),
                    ));
                }
            });
        }
        if is_leaf(self) {
            return;
        }
        let mut stack = Vec::new();
        take_children(self, &mut stack);
        while let Some(mut e) = stack.pop() {
            take_children(&mut e, &mut stack);
        }
    }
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
        Self::in_values_with_seed(expr, values, data_type, negated, (0, 0))
    }

    /// `expr [NOT] IN (values)` keyed with `hash_seed` (`ADR-0105`).
    #[must_use]
    pub fn in_values_with_seed(
        expr: TypedExpr,
        values: impl IntoIterator<Item = Value>,
        data_type: DataType,
        negated: bool,
        hash_seed: (u64, u64),
    ) -> Self {
        let mut values = values.into_iter().peekable();
        let mut set = crate::parser::InValueSet::new_with_seed(
            values.peek().is_some().then_some(data_type),
            hash_seed,
        );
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
            | Self::ArraySubquery { .. }
            | Self::InitPlan { .. } => {}
            Self::Cast { expr: a, .. }
            | Self::Neg { expr: a, .. }
            | Self::Not(a)
            | Self::IsNull(a)
            | Self::InSet { expr: a, .. }
            | Self::InSubquery { expr: a, .. }
            | Self::InitIn { expr: a, .. } => f(a),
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
            Self::RowCompare { lhs, rhs, .. } => {
                lhs.iter_mut().for_each(&mut f);
                rhs.iter_mut().for_each(f);
            }
            Self::RowInList { lhs, rows, .. } => {
                lhs.iter_mut().for_each(&mut f);
                for row in rows {
                    row.iter_mut().for_each(&mut f);
                }
            }
            Self::RowInSubquery { exprs, .. }
            | Self::RowInSet { exprs, .. }
            | Self::InitRowIn { exprs, .. } => {
                exprs.iter_mut().for_each(f);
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
            | Self::ArraySubquery { .. }
            | Self::InitPlan { .. } => {}
            Self::Cast { expr: a, .. }
            | Self::Neg { expr: a, .. }
            | Self::Not(a)
            | Self::IsNull(a)
            | Self::InSet { expr: a, .. }
            | Self::InSubquery { expr: a, .. }
            | Self::InitIn { expr: a, .. } => f(a),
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
            Self::RowCompare { lhs, rhs, .. } => {
                lhs.iter().for_each(&mut f);
                rhs.iter().for_each(f);
            }
            Self::RowInList { lhs, rows, .. } => {
                lhs.iter().for_each(&mut f);
                for row in rows {
                    row.iter().for_each(&mut f);
                }
            }
            Self::RowInSubquery { exprs, .. }
            | Self::RowInSet { exprs, .. }
            | Self::InitRowIn { exprs, .. } => {
                exprs.iter().for_each(f);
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
            | Self::ScalarSubquery { ty, .. }
            | Self::InitPlan { ty, .. } => *ty,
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
            | Self::InSubquery { .. }
            | Self::RowCompare { .. }
            | Self::RowInList { .. }
            | Self::RowInSubquery { .. }
            | Self::RowInSet { .. }
            | Self::InitIn { .. }
            | Self::InitRowIn { .. } => ExprType::Known(DataType::Bool),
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
    // recursion-bounded: TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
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
            | "PG_IS_UNKNOWN"
            | "PG_IS_NOT_UNKNOWN"
            | "PG_BETWEEN"
            | "PG_BETWEEN_SYMMETRIC"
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
            | "PG_COLLATION_IS_VISIBLE"
            | "JSONB_CONTAINS"
            | "JSONB_CONTAINED"
            | "JSONB_EXISTS"
            | "JSONB_EXISTS_ANY"
            | "JSONB_EXISTS_ALL"
            | "ARRAY_CONTAINS"
            | "ARRAY_CONTAINED" => ExprType::Known(DataType::Bool),
            "JSON_EXTRACT"
            | "JSON_FIELD"
            | "JSON_BUILD_OBJECT"
            | "JSONB_BUILD_OBJECT"
            | "JSON_BUILD_ARRAY"
            | "JSONB_BUILD_ARRAY"
            | "JSONB_PATH_EXTRACT"
            | "JSONB_EXTRACT_PATH"
            | "JSON_EXTRACT_PATH"
            | "JSONB_CONCAT"
            | "JSONB_DELETE"
            | "JSONB_DELETE_ARRAY"
            | "JSONB_DELETE_IDX"
            | "JSONB_DELETE_PATH"
            | "JSONB_SET"
            | "JSONB_STRIP_NULLS"
            | "JSON_STRIP_NULLS"
            | "TO_JSONB"
            | "TO_JSON"
            | "ROW_TO_JSON"
            | "JSONB_ARRAY_ELEMENTS"
            | "JSON_ARRAY_ELEMENTS" => ExprType::Known(DataType::Json),
            "PG_REGCLASS" | "PG_REGTYPE" => {
                if args.first().and_then(Self::data_type) == Some(DataType::Text) {
                    ExprType::Known(DataType::Int64)
                } else {
                    ExprType::Known(DataType::Text)
                }
            }
            "ASCII" => ExprType::Known(DataType::Int32),
            "DECODE" => ExprType::Known(DataType::Bytes),
            "TO_DATE" => ExprType::Known(DataType::date_type()),
            "TO_TIMESTAMP" => ExprType::Known(DataType::Timestamptz),
            "BIT_NOT" | "BIT_SHL" | "BIT_SHR" => match args.first().and_then(Self::data_type) {
                Some(dt @ (DataType::Int16 | DataType::Int32 | DataType::Int64)) => {
                    ExprType::Known(dt)
                }
                _ => ExprType::Known(DataType::Int32),
            },
            "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
                let a = args.first().and_then(Self::data_type);
                let b = args.get(1).and_then(Self::data_type);
                let dt = match (a, b) {
                    (Some(DataType::Int64), _) | (_, Some(DataType::Int64)) => DataType::Int64,
                    (Some(DataType::Int32), _) | (_, Some(DataType::Int32)) => DataType::Int32,
                    (Some(DataType::Int16), Some(DataType::Int16)) => DataType::Int16,
                    (Some(DataType::Int16), None) | (None, Some(DataType::Int16)) => {
                        DataType::Int16
                    }
                    _ => DataType::Int32,
                };
                ExprType::Known(dt)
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
            | "SPLIT_PART"
            | "INITCAP"
            | "TRANSLATE"
            | "CHR"
            | "FORMAT"
            | "MD5"
            | "ENCODE"
            | "TO_CHAR"
            | "REGEXP_REPLACE"
            | "REVERSE"
            | "REPLACE"
            | "CONCAT_WS"
            | "JSON_TEXT"
            | "JSON_FIELD_TEXT"
            | "JSONB_PATH_EXTRACT_TEXT"
            | "JSONB_EXTRACT_PATH_TEXT"
            | "JSON_EXTRACT_PATH_TEXT"
            | "JSONB_TYPEOF"
            | "JSON_TYPEOF"
            | "JSONB_ARRAY_ELEMENTS_TEXT"
            | "JSON_ARRAY_ELEMENTS_TEXT"
            | "JSONB_OBJECT_KEYS"
            | "JSON_OBJECT_KEYS"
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
            | "PG_GET_VIEWDEF"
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
            "CURRENT_SCHEMAS" | "REGEXP_MATCH" | "REGEXP_MATCHES" => {
                ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Text))
            }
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
            "PG_ARRAY_INDEX" => {
                let mut base = args.first();
                while let Some(TypedExpr::Func {
                    name: inner,
                    args: inner_args,
                    ..
                }) = base
                    && inner == "PG_ARRAY_INDEX"
                {
                    base = inner_args.first();
                }
                match base
                    .and_then(Self::describe_data_type)
                    .and_then(DataType::array_elem)
                {
                    Some(elem) => ExprType::Known(elem),
                    None => ExprType::Known(DataType::Text),
                }
            }
            "UNNEST" => match args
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
            | "ARRAY_POSITION"
            | "JSONB_ARRAY_LENGTH"
            | "JSON_ARRAY_LENGTH" => ExprType::Known(DataType::Int32),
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
            "CURRENT_TIMESTAMP" | "NOW" => ExprType::Known(DataType::Timestamptz),
            "PG_AT_TIME_ZONE" => match args.first().and_then(Self::describe_data_type) {
                Some(DataType::Timestamptz) => ExprType::Known(DataType::timestamp_type()),
                _ => ExprType::Known(DataType::Timestamptz),
            },
            "DATE_TRUNC" => match args.get(1).and_then(Self::describe_data_type) {
                Some(DataType::Timestamptz) => ExprType::Known(DataType::Timestamptz),
                Some(DataType::Interval) => ExprType::Known(DataType::Interval),
                _ => ExprType::Known(DataType::timestamp_type()),
            },
            "DATE_BIN" => match args.get(1).and_then(Self::describe_data_type) {
                Some(DataType::Timestamptz) => ExprType::Known(DataType::Timestamptz),
                _ => ExprType::Known(DataType::timestamp_type()),
            },
            "MAKE_DATE" | "CURRENT_DATE" => ExprType::Known(DataType::date_type()),
            "MAKE_TIME" => ExprType::Known(DataType::Time),
            "MAKE_INTERVAL" | "JUSTIFY_DAYS" | "JUSTIFY_HOURS" | "JUSTIFY_INTERVAL" => {
                ExprType::Known(DataType::Interval)
            }
            "ENUM_FIRST" | "ENUM_LAST" => match args.first() {
                Some(Self::Literal(Value::Int64(id), _)) => u32::try_from(*id)
                    .ok()
                    .and_then(rizzdb_core::EnumTypeId::try_new)
                    .map_or(ExprType::Unknown, |eid| {
                        ExprType::Known(DataType::Enum(eid))
                    }),
                _ => ExprType::Unknown,
            },
            "ENUM_RANGE" | "ENUM_RANGE_ALL" => match args.first() {
                Some(Self::Literal(Value::Int64(id), _)) => u32::try_from(*id)
                    .ok()
                    .and_then(rizzdb_core::EnumTypeId::try_new)
                    .map_or(ExprType::Unknown, |eid| {
                        ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Enum(eid)))
                    }),
                _ => ExprType::Unknown,
            },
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
