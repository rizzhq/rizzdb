//! Parsed SQL AST types (`Statement`, `SelectStmt`, `SqlExpr`, `InValueSet`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::{DataType, Error, Result, Value};

use crate::ir::{JoinKind, SetOp};
pub(crate) use crate::utility::Utility;

/// The operands of an associative operator (`AND`, `OR`, the equalities of an `IN` list), in
/// their order, as a tree of logarithmic depth: a chain of thousands of operands, which the
/// parser reads in a loop and the depth cap does not count, would otherwise be a tree as deep
/// as it is long, and every recursive pass over the expression would overflow the stack. Up
/// to three operands the tree is the left-deep one.
// recursion-bounded: halves input length per call (depth <= ceil(log2(N)) <= 64)
pub(super) fn balanced(
    mut parts: Vec<SqlExpr>,
    combine: &impl Fn(SqlExpr, SqlExpr) -> SqlExpr,
) -> SqlExpr {
    if parts.len() == 1 {
        return parts.pop().expect("one operand");
    }
    let right = parts.split_off(parts.len().div_ceil(2));
    combine(balanced(parts, combine), balanced(right, combine))
}

pub(super) fn balanced_extra_depth(n: usize) -> usize {
    if n <= 1 {
        0
    } else {
        (usize::BITS - (n - 1).leading_zeros()) as usize
    }
}

pub(super) fn is_leaf_expr(e: &SqlExpr) -> bool {
    matches!(
        e,
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_)
    )
}

pub(super) fn cmp_op_tag(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "<>",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

/// Target of a parsed `CAST(expr AS type)` or `expr::type` expression before user-defined type
/// resolution (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SqlCastTarget {
    /// A built-in [`rizzdb_core::CastTarget`].
    Builtin(rizzdb_core::CastTarget),
    /// A user-defined type name (possibly schema-qualified), with `array_dims` array brackets.
    UserDefined {
        name: Box<rizzdb_core::ParsedObjectName>,
        array_dims: usize,
    },
}

// recursion-bounded: array cast nesting bounded by parser Limit::ExprDepth
pub(super) fn apply_cast_target(mut expr: SqlExpr, target: SqlCastTarget) -> SqlExpr {
    match (&mut expr, target) {
        (
            SqlExpr::Func { name, args, .. },
            SqlCastTarget::Builtin(rizzdb_core::CastTarget::Array(elem_target)),
        ) if name == "PG_ARRAY" && !args.is_empty() => {
            let args = core::mem::take(args)
                .into_iter()
                .map(|a| apply_cast_target(a, SqlCastTarget::Builtin((*elem_target).clone())))
                .collect();
            SqlExpr::func(core::mem::take(name), args)
        }
        (
            SqlExpr::Func { name, args, .. },
            SqlCastTarget::UserDefined {
                name: type_name,
                array_dims,
            },
        ) if name == "PG_ARRAY" && array_dims > 0 && !args.is_empty() => {
            let elem_target = SqlCastTarget::UserDefined {
                name: type_name,
                array_dims: array_dims - 1,
            };
            let args = core::mem::take(args)
                .into_iter()
                .map(|a| apply_cast_target(a, elem_target.clone()))
                .collect();
            SqlExpr::func(core::mem::take(name), args)
        }
        (_, target) => SqlExpr::Cast {
            expr: Box::new(expr),
            target,
        },
    }
}

/// Counts how many `SqlExpr::Cast` nodes `apply_cast_target` will allocate for `expr` with
/// `dims` array dimensions, walking nested `PG_ARRAY` literals so chained multi-dimensional
/// array casts cannot bypass [`Limit::AstNodes`].
// recursion-bounded: decrements dims on every call (bounded by array dimensionality <= Limit::ExprDepth)
pub(super) fn count_array_cast_leaves(expr: &SqlExpr, dims: usize) -> usize {
    if dims == 0 {
        return 1;
    }
    match expr {
        SqlExpr::Func { name, args, .. } if name == "PG_ARRAY" && !args.is_empty() => {
            args.iter().fold(0usize, |acc, a| {
                acc.saturating_add(count_array_cast_leaves(a, dims - 1))
            })
        }
        _ => 1,
    }
}

/// `INSERT ... OVERRIDING {SYSTEM | USER} VALUE` modifier for identity columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverridingKind {
    /// `OVERRIDING SYSTEM VALUE` (allow explicit values for `GENERATED ALWAYS` identity columns).
    System,
    /// `OVERRIDING USER VALUE` (ignore explicit values and generate identity values).
    User,
}

/// A parsed SQL statement.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Statement {
    /// `SELECT …`
    Select(SelectStmt),
    /// `EXPLAIN [LOGICAL | ANALYZE] <select>`
    Explain {
        /// `true` for `EXPLAIN LOGICAL`, `false` for physical `EXPLAIN`.
        logical: bool,
        /// `true` for `EXPLAIN ANALYZE` (the query runs; its profile follows the plan).
        analyze: bool,
        /// The explained query.
        query: SelectStmt,
    },
    /// `INSERT INTO table [(cols)] [OVERRIDING {SYSTEM|USER} VALUE] (VALUES ... | SELECT ...) [ON CONFLICT ...] [RETURNING ...]`
    Insert {
        /// Target table name.
        table: rizzdb_core::ParsedObjectName,
        /// Optional explicit column list.
        columns: Option<Vec<String>>,
        /// Optional `OVERRIDING SYSTEM VALUE` / `OVERRIDING USER VALUE` modifier.
        overriding: Option<OverridingKind>,
        /// Row source (`VALUES` or `SELECT`).
        source: InsertSource,
        /// Optional `ON CONFLICT (...) DO NOTHING | DO UPDATE SET ...` clause.
        on_conflict: Option<OnConflictClause>,
        /// Optional `RETURNING <items>` projection.
        returning: Option<Vec<SelectItem>>,
    },
    /// `[WITH ...] UPDATE [ONLY] table [[AS] alias] SET ... [FROM ...] [WHERE expr] [RETURNING ...]`
    Update {
        /// Optional leading `WITH` CTE definitions.
        ctes: Vec<CteDef>,
        /// Whether `WITH RECURSIVE` was specified.
        recursive: bool,
        /// Target table name.
        table: rizzdb_core::ParsedObjectName,
        /// Optional target table alias.
        alias: Option<String>,
        /// Single-column and multi-column `SET` assignments.
        assignments: Vec<SqlUpdateAssignment>,
        /// Optional `FROM` relation list (`(first_table, joins)`).
        from: Option<(TableRef, Vec<JoinClause>)>,
        /// Optional `WHERE` filter.
        filter: Option<SqlExpr>,
        /// Optional `RETURNING <items>` projection.
        returning: Option<Vec<SelectItem>>,
    },
    /// `[WITH ...] DELETE FROM [ONLY] table [[AS] alias] [USING ...] [WHERE expr] [RETURNING ...]`
    Delete {
        /// Optional leading `WITH` CTE definitions.
        ctes: Vec<CteDef>,
        /// Whether `WITH RECURSIVE` was specified.
        recursive: bool,
        /// Target table name.
        table: rizzdb_core::ParsedObjectName,
        /// Optional target table alias.
        alias: Option<String>,
        /// Optional `USING` relation list (`(first_table, joins)`).
        using: Option<(TableRef, Vec<JoinClause>)>,
        /// Optional `WHERE` filter.
        filter: Option<SqlExpr>,
        /// Optional `RETURNING <items>` projection.
        returning: Option<Vec<SelectItem>>,
    },
    /// DDL and maintenance (`CREATE`, `DROP`, `ALTER`, `TRUNCATE`, `CHECKPOINT`, `COMPACT`).
    Utility(Utility),
    /// `BEGIN [WORK | TRANSACTION] ...` / `START TRANSACTION ...`.
    Begin {
        /// `Some(true)` for `READ ONLY`, `Some(false)` for `READ WRITE`, `None` for session default.
        read_only: Option<bool>,
    },
    /// `COMMIT [WORK | TRANSACTION]` / `END [WORK | TRANSACTION]`.
    Commit,
    /// `ROLLBACK [WORK | TRANSACTION]` / `ABORT [WORK | TRANSACTION]`.
    Rollback,
    /// `SAVEPOINT <name>` (docs/internals/mvcc-and-transactions.md).
    Savepoint {
        /// Savepoint name.
        name: String,
    },
    /// `RELEASE [SAVEPOINT] <name>` (docs/internals/mvcc-and-transactions.md).
    ReleaseSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// `ROLLBACK [WORK | TRANSACTION] TO [SAVEPOINT] <name>` (docs/internals/mvcc-and-transactions.md).
    RollbackToSavepoint {
        /// Savepoint name.
        name: String,
    },
}

/// One target item in `ON CONFLICT (item, ...) [WHERE pred]` (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ConflictTargetItem {
    /// Plain column identifier (including normalized `(col)`).
    Column(String),
    /// Expression target (e.g. `lower(email)` or `(a + b)`).
    Expr(SqlExpr),
}

/// `ON CONFLICT [(items) [WHERE pred]] DO NOTHING | DO UPDATE SET ... [WHERE ...]` clause on
/// `INSERT`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OnConflictClause {
    /// Conflict arbiter items (`None` only permitted with [`ConflictAction::DoNothing`]).
    pub target_items: Option<Vec<ConflictTargetItem>>,
    /// Optional partial-index arbiter inference predicate (`ON CONFLICT (...) WHERE pred`).
    pub target_predicate: Option<SqlExpr>,
    /// Conflict resolution action.
    pub action: ConflictAction,
}

/// Resolution action for `INSERT ... ON CONFLICT`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ConflictAction {
    /// `DO NOTHING`: skip conflicting rows.
    DoNothing,
    /// `DO UPDATE SET col = expr, ... [WHERE cond]`: update conflicting row in place.
    DoUpdate {
        /// Column assignments (`EXCLUDED.<col>` refers to the proposed incoming row).
        assignments: Vec<(String, SqlUpdateExpr)>,
        /// Optional `WHERE` predicate evaluated against target row and `EXCLUDED`.
        filter: Option<SqlExpr>,
    },
}

/// One Common Table Expression (`name [(c1, c2)] AS [[NOT] MATERIALIZED] (SELECT ...)`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CteDef {
    /// CTE name.
    pub name: String,
    /// Optional explicit column rename list.
    pub columns: Option<Vec<String>>,
    /// Explicit materialization hint (`[NOT] MATERIALIZED`), if any.
    pub materialized: crate::ir::CteMaterialized,
    /// CTE body query.
    pub query: SelectStmt,
}

/// A row-locking clause on `SELECT`: `FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE
/// [OF table, ...] [NOWAIT | SKIP LOCKED]` (`ADR-0082`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockClause {
    pub mode: rizzdb_core::LockMode,
    pub wait: rizzdb_core::LockWait,
    pub of_tables: Vec<String>,
}

/// A parsed `SELECT` statement.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SelectStmt {
    /// Zero or more `WITH` Common Table Expressions.
    pub ctes: Vec<CteDef>,
    /// `WITH RECURSIVE`.
    pub recursive: bool,
    /// `SELECT DISTINCT`.
    pub distinct: bool,
    /// `SELECT DISTINCT ON (expr, ...)` expressions (mutually exclusive with `distinct`).
    pub distinct_on: Vec<SqlExpr>,
    /// Projection / aggregate items.
    pub items: Vec<SelectItem>,
    /// Optional base table in `FROM` (`None` for constant/expression `SELECT`).
    pub from: Option<TableRef>,
    /// Zero or more `JOIN` clauses.
    pub joins: Vec<JoinClause>,
    /// Optional `WHERE` expression.
    pub filter: Option<SqlExpr>,
    /// `GROUP BY` expressions (plain columns or scalar expressions, docs/internals/indexes-and-segments.md).
    pub group_by: Vec<SqlExpr>,
    /// Optional `HAVING` expression.
    pub having: Option<SqlExpr>,
    /// Named `WINDOW w AS (...)` definitions in declaration order.
    pub windows: Vec<(String, SqlWindowSpec)>,
    /// `ORDER BY` items.
    pub order_by: Vec<OrderItem>,
    /// Optional `LIMIT`.
    pub limit: Option<usize>,
    /// Optional `OFFSET`.
    pub offset: Option<usize>,
    /// Optional parameterized/expression `LIMIT` (resolved before execution).
    pub limit_expr: Option<Box<SqlExpr>>,
    /// Optional parameterized/expression `OFFSET` (resolved before execution).
    pub offset_expr: Option<Box<SqlExpr>>,
    /// Whether `FETCH FIRST ... WITH TIES` was specified.
    pub fetch_with_ties: bool,
    /// Zero or more chained `UNION | INTERSECT | EXCEPT [ALL]` branches (`(op, all, branch)`).
    pub unions: Vec<(SetOp, bool, SelectStmt)>,
    /// Zero or more `FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE` clauses.
    pub locking: Vec<LockClause>,
}

/// A table reference `table [AS alias]`, derived table `(SELECT ...) [AS alias]`, or table-valued
/// function `func(args...) [AS alias]`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TableRef {
    /// Parsed table name (or unqualified synthetic name for an unaliased derived table / table function).
    pub name: rizzdb_core::ParsedObjectName,
    /// Optional alias.
    pub alias: Option<String>,
    /// Derived-table subquery when `FROM (SELECT ...)` or `JOIN (SELECT ...)`.
    pub subquery: Option<Box<SelectStmt>>,
    /// Table-valued function invocation (`(UPPER_NAME, args)`) when `FROM func(...)`.
    pub table_func: Option<(String, Vec<SqlExpr>)>,
    /// Whether `WITH ORDINALITY` was specified on a table function (appends 1-based `Int64`
    /// `ordinality` column).
    pub with_ordinality: bool,
    /// Optional explicit column alias list (`AS alias(c1, c2, ...)`).
    pub column_aliases: Vec<String>,
    /// Source byte span of the relation name token(s) for canonical view schema qualification.
    pub name_span: Option<(usize, usize)>,
    /// Whether `LATERAL` preceded this subquery or table function.
    pub lateral: bool,
}

impl TableRef {
    /// The name that qualifies this item's columns: its alias, else the bare table name without a
    /// schema prefix.
    #[must_use]
    pub fn qualifier(&self) -> String {
        self.alias.clone().unwrap_or_else(|| self.name.name.clone())
    }
}

/// A `JOIN` clause.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JoinClause {
    /// Join kind.
    pub kind: JoinKind,
    /// Whether `NATURAL` was specified (equijoins on all common column names).
    pub natural: bool,
    /// Column names from `USING (col, ...)` (empty when `ON`, `NATURAL`, or `CROSS`).
    pub using: Vec<String>,
    /// Right table reference.
    pub table: TableRef,
    /// Join predicate (`ON expr`).
    pub on: Option<SqlExpr>,
}

/// A qualified or unqualified column reference (`[table.]column`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColRef {
    /// Optional table name or alias.
    pub table: Option<String>,
    /// Column name.
    pub column: String,
}

/// One item in a `SELECT` list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SelectItem {
    /// `*` (all columns from all tables in `FROM`/`JOIN`), with optional source byte span.
    Wildcard(Option<(usize, usize)>),
    /// `table.*` / `alias.*` (all columns from one named/aliased relation), with optional byte span.
    QualifiedWildcard(String, Option<(usize, usize)>),
    /// `[table.]col [AS alias]`
    Column {
        /// Column reference.
        col: ColRef,
        /// Optional output alias.
        alias: Option<String>,
    },
    /// `FUNC(* | [table.]col) [AS alias]`
    Agg {
        /// Aggregate function.
        func: AggFunc,
        /// Input column (`None` for `COUNT(*)`).
        col: Option<ColRef>,
        /// Optional output alias.
        alias: Option<String>,
    },
    /// General scalar/arithmetic/`CASE`/function expression `[AS alias]`.
    Expr {
        /// Expression to evaluate.
        expr: SqlExpr,
        /// Optional output alias.
        alias: Option<String>,
    },
}

/// Target of an `ORDER BY` key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrderTarget {
    /// Column reference or output alias (`col` or `table.col`).
    Col(ColRef),
    /// 1-based ordinal position in the `SELECT` list (`ORDER BY 2 DESC`).
    Ordinal(usize),
    /// Aggregate over `*` or a column (`ORDER BY SUM(amount) DESC`, `ORDER BY COUNT(*) DESC`).
    Agg {
        /// Aggregate function.
        func: AggFunc,
        /// Input column (`None` for `COUNT(*)`).
        col: Option<ColRef>,
    },
    /// General scalar or aggregate expression (evaluated by the expression evaluator).
    Expr(SqlExpr),
}

/// One `ORDER BY` key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OrderItem {
    /// Sort key target (column/alias, 1-based ordinal, aggregate, or general expression).
    pub target: OrderTarget,
    /// Direction (`Asc` by default).
    pub order: Order,
}

/// One cell in an `INSERT ... VALUES (...)` row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InsertValue {
    /// Explicit `DEFAULT` keyword.
    Default,
    /// Fixed-point decimal literal text (parsed directly to target `Decimal` or `Float64`).
    DecimalText(String),
    /// Arbitrary scalar expression (literals, parameters, arithmetic, functions, `CASE`, `CAST`).
    Expr(SqlExpr),
}

/// Row source for an `INSERT INTO` statement.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InsertSource {
    /// `VALUES (...), ...`
    Values(Vec<Vec<InsertValue>>),
    /// `[WITH ...] SELECT ...`
    Select(Box<SelectStmt>),
}

/// Binary arithmetic operator in `SELECT` and `UPDATE SET` expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlArithOp {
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

impl SqlArithOp {
    /// The runtime operator.
    #[must_use]
    pub const fn numeric_op(self) -> rizzdb_core::NumericOp {
        match self {
            Self::Add => rizzdb_core::NumericOp::Add,
            Self::Sub => rizzdb_core::NumericOp::Sub,
            Self::Mul => rizzdb_core::NumericOp::Mul,
            Self::Div => rizzdb_core::NumericOp::Div,
            Self::Mod => rizzdb_core::NumericOp::Rem,
        }
    }
}

/// Right-hand-side expression of an `UPDATE table SET col = <expr>` assignment.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SqlUpdateExpr {
    /// Explicit `DEFAULT` keyword.
    Default,
    /// Fixed-point decimal literal text (parsed directly to target `Decimal` or `Float64`).
    DecimalLiteral(String),
    /// Arbitrary scalar expression over the row's columns, literals, parameters, and functions.
    Expr(SqlExpr),
}

/// A `SET` target item in an `UPDATE` statement.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SqlUpdateAssignment {
    /// `col = expr | DEFAULT`
    Single(String, SqlUpdateExpr),
    /// `(col1, col2, ...) = [ROW] (expr1, expr2, ...)`
    MultiExpr {
        /// Target column names, in order.
        columns: Vec<String>,
        /// RHS expressions / `DEFAULT` items, in order.
        values: Vec<SqlUpdateExpr>,
    },
    /// `(col1, col2, ...) = (SELECT ...)`
    MultiSubquery {
        /// Target column names, in order.
        columns: Vec<String>,
        /// RHS sub-SELECT producing one tuple per target row.
        query: Box<SelectStmt>,
    },
}

/// A parsed SQL expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SqlExpr {
    /// Column reference.
    Column(ColRef),
    /// Aggregate call (`SUM(expr)`, `COUNT(*)`, `COUNT(DISTINCT expr)`, ...), optionally filtered.
    Agg {
        /// Aggregate function.
        func: AggFunc,
        /// Input scalar expression (`None` for `COUNT(*)`).
        arg: Option<Box<SqlExpr>>,
        /// Optional second argument (`STRING_AGG` delimiter).
        delim: Option<Box<SqlExpr>>,
        /// Optional `FILTER (WHERE ...)` predicate.
        filter: Option<Box<SqlExpr>>,
        /// Optional intra-aggregate `ORDER BY` items (`array_agg(x ORDER BY ...)`).
        #[allow(clippy::box_collection)]
        order_by: Option<Box<Vec<(SqlExpr, Order)>>>,
    },
    /// Window function call (`ROW_NUMBER() OVER (...)`, `SUM(x) FILTER (...) OVER (...)`).
    Window(Box<SqlWindowCall>),
    /// Constant literal.
    Literal(Value),
    /// Positional parameter (`$1`, `$2`, ...; 1-based).
    Param(usize),
    /// Comparison.
    Cmp(CmpOp, Box<SqlExpr>, Box<SqlExpr>),
    /// Conjunction.
    And(Box<SqlExpr>, Box<SqlExpr>),
    /// Disjunction.
    Or(Box<SqlExpr>, Box<SqlExpr>),
    /// Negation.
    Not(Box<SqlExpr>),
    /// `IS NULL`.
    IsNull(Box<SqlExpr>),
    /// `IS NOT NULL` / `NOTNULL` (kept distinct from `Not(IsNull(..))` until bind time because
    /// composite `(1, NULL) IS NOT NULL` is `FALSE` while `NOT ((1, NULL) IS NULL)` is `TRUE`).
    IsNotNull(Box<SqlExpr>),
    /// Explicit `ROW(e1, ...)` (0+ elements) or implicit `(e1, e2, ...)` (2+ elements) row
    /// constructor.
    Row(Vec<SqlExpr>),
    /// `[NOT] LIKE`.
    Like {
        /// Subject expression.
        expr: Box<SqlExpr>,
        /// Pattern expression.
        pattern: Box<SqlExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// Arithmetic binary operation `+`, `-`, `*`, `/`.
    BinOp(SqlArithOp, Box<SqlExpr>, Box<SqlExpr>),
    /// Unary negation `-expr`.
    Neg(Box<SqlExpr>),
    /// `CASE [operand] WHEN cond THEN val ... [ELSE val] END`.
    Case {
        /// Optional simple-CASE operand (`None` for searched `CASE WHEN ...`).
        operand: Option<Box<SqlExpr>>,
        /// `(when_expr, then_expr)` branches in order.
        branches: Vec<(SqlExpr, SqlExpr)>,
        /// Optional `ELSE` expression (defaults to `NULL`).
        else_expr: Option<Box<SqlExpr>>,
    },
    /// Scalar function call `FUNC(arg1, ...)`.
    Func {
        /// Uppercase function name.
        name: String,
        /// Argument expressions.
        args: Vec<SqlExpr>,
        /// Optional source byte span of the sole string literal in `args[0]` for IR-level
        /// view sequence qualification (`nextval('seq')` / `currval` / `setval`).
        arg0_str_span: Option<(u32, u32)>,
    },
    /// Explicit type cast `CAST(expr AS TYPE)` or `expr::TYPE` (docs/internals/indexes-and-segments.md, docs/internals/sql-and-types.md).
    Cast {
        /// Inner expression.
        expr: Box<SqlExpr>,
        /// Built-in cast target or unresolved user-defined type name.
        target: SqlCastTarget,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        /// Left-hand expression.
        expr: Box<SqlExpr>,
        /// Subquery returning a single column.
        subquery: Box<SelectStmt>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        /// Subquery tested for non-emptiness.
        subquery: Box<SelectStmt>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
    },
    /// Scalar subquery `(SELECT ...)` returning at most one row of one column.
    ScalarSubquery(Box<SelectStmt>),
    /// Array constructor subquery `ARRAY(SELECT ...)` returning all rows of one column as an array.
    ArraySubquery(Box<SelectStmt>),
}

/// Boxed payload of [`SqlExpr::Window`] (keeps `size_of::<SqlExpr>()` small on debug stacks).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SqlWindowCall {
    pub func_name: String,
    pub distinct: bool,
    pub args: Vec<SqlExpr>,
    pub filter: Option<Box<SqlExpr>>,
    pub over: SqlWindowOver,
}

/// Parsed `OVER` target: either a named window (`OVER w`) or an inline spec (`OVER (...)`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SqlWindowOver {
    Named(String),
    Inline(Box<SqlWindowSpec>),
}

/// Parsed window specification (`[base_window] [PARTITION BY ...] [ORDER BY ...] [frame]`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SqlWindowSpec {
    pub base_window: Option<String>,
    pub partition_by: Vec<SqlExpr>,
    pub order_by: Vec<(SqlExpr, Order)>,
    pub frame: Option<SqlWindowFrame>,
}

/// Parsed window frame clause.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SqlWindowFrame {
    pub units: crate::ir::WindowFrameUnits,
    pub start: SqlWindowFrameBound,
    pub end: SqlWindowFrameBound,
}

/// Parsed window frame bound.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SqlWindowFrameBound {
    UnboundedPreceding,
    Preceding(Box<SqlExpr>),
    CurrentRow,
    Following(Box<SqlExpr>),
    UnboundedFollowing,
}

impl SqlExpr {
    /// Constructs a scalar function expression without a recorded argument string span.
    pub(crate) fn func(name: impl Into<String>, args: Vec<SqlExpr>) -> Self {
        Self::Func {
            name: name.into(),
            args,
            arg0_str_span: None,
        }
    }

    /// Whether the node owns no expression subtree (subqueries aside).
    pub(super) fn is_leaf(&self) -> bool {
        matches!(
            self,
            SqlExpr::Column(_)
                | SqlExpr::Literal(_)
                | SqlExpr::Param(_)
                | SqlExpr::Agg {
                    arg: None,
                    delim: None,
                    filter: None,
                    order_by: None,
                    ..
                }
                | SqlExpr::Exists { .. }
                | SqlExpr::ScalarSubquery(_)
                | SqlExpr::ArraySubquery(_)
        )
    }

    /// Moves the expression out, leaving a leaf that owns nothing.
    pub fn take(&mut self) -> SqlExpr {
        core::mem::replace(self, SqlExpr::Param(0))
    }

    /// Calls `f` on each direct child expression, subqueries aside.
    pub fn for_each_child_mut(&mut self, mut f: impl FnMut(&mut SqlExpr)) {
        match self {
            SqlExpr::Column(_)
            | SqlExpr::Literal(_)
            | SqlExpr::Param(_)
            | SqlExpr::Exists { .. }
            | SqlExpr::ScalarSubquery(_)
            | SqlExpr::ArraySubquery(_) => {}
            SqlExpr::Agg {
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
                    for (e, _) in obs.iter_mut() {
                        f(e);
                    }
                }
            }
            SqlExpr::Window(w) => {
                w.args.iter_mut().for_each(&mut f);
                w.filter.iter_mut().for_each(|flt| f(flt));
                if let SqlWindowOver::Inline(spec) = &mut w.over {
                    spec.partition_by.iter_mut().for_each(&mut f);
                    for (e, _) in &mut spec.order_by {
                        f(e);
                    }
                    if let Some(frame) = &mut spec.frame {
                        for b in [&mut frame.start, &mut frame.end] {
                            match b {
                                SqlWindowFrameBound::Preceding(e)
                                | SqlWindowFrameBound::Following(e) => f(e),
                                _ => {}
                            }
                        }
                    }
                }
            }
            SqlExpr::Cmp(_, a, b)
            | SqlExpr::And(a, b)
            | SqlExpr::Or(a, b)
            | SqlExpr::BinOp(_, a, b)
            | SqlExpr::Like {
                expr: a,
                pattern: b,
                ..
            } => {
                f(a);
                f(b);
            }
            SqlExpr::Not(a)
            | SqlExpr::IsNull(a)
            | SqlExpr::IsNotNull(a)
            | SqlExpr::Neg(a)
            | SqlExpr::Cast { expr: a, .. }
            | SqlExpr::InSubquery { expr: a, .. } => f(a),
            SqlExpr::Row(elems) => elems.iter_mut().for_each(f),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => {
                operand.iter_mut().for_each(|a| f(a));
                for (w, t) in branches {
                    f(w);
                    f(t);
                }
                else_expr.iter_mut().for_each(|a| f(a));
            }
            SqlExpr::Func { args, .. } => args.iter_mut().for_each(f),
        }
    }

    /// Calls `f` on each direct child expression, subqueries aside.
    pub fn for_each_child<'e>(&'e self, mut f: impl FnMut(&'e SqlExpr)) {
        match self {
            SqlExpr::Column(_)
            | SqlExpr::Literal(_)
            | SqlExpr::Param(_)
            | SqlExpr::Exists { .. }
            | SqlExpr::ScalarSubquery(_)
            | SqlExpr::ArraySubquery(_) => {}
            SqlExpr::Agg {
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
                    for (e, _) in obs.iter() {
                        f(e);
                    }
                }
            }
            SqlExpr::Window(w) => {
                w.args.iter().for_each(&mut f);
                w.filter.iter().for_each(|flt| f(flt));
                if let SqlWindowOver::Inline(spec) = &w.over {
                    spec.partition_by.iter().for_each(&mut f);
                    for (e, _) in &spec.order_by {
                        f(e);
                    }
                    if let Some(frame) = &spec.frame {
                        for b in [&frame.start, &frame.end] {
                            match b {
                                SqlWindowFrameBound::Preceding(e)
                                | SqlWindowFrameBound::Following(e) => f(e),
                                _ => {}
                            }
                        }
                    }
                }
            }
            SqlExpr::Cmp(_, a, b)
            | SqlExpr::And(a, b)
            | SqlExpr::Or(a, b)
            | SqlExpr::BinOp(_, a, b)
            | SqlExpr::Like {
                expr: a,
                pattern: b,
                ..
            } => {
                f(a);
                f(b);
            }
            SqlExpr::Not(a)
            | SqlExpr::IsNull(a)
            | SqlExpr::IsNotNull(a)
            | SqlExpr::Neg(a)
            | SqlExpr::Cast { expr: a, .. }
            | SqlExpr::InSubquery { expr: a, .. } => f(a),
            SqlExpr::Row(elems) => elems.iter().for_each(f),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => {
                operand.iter().for_each(|a| f(a));
                for (w, t) in branches {
                    f(w);
                    f(t);
                }
                else_expr.iter().for_each(|a| f(a));
            }
            SqlExpr::Func { args, .. } => args.iter().for_each(f),
        }
    }
}

/// Drops the tree with an explicit stack, so dropping an expression takes the same stack
/// however tall it is (subqueries are dropped as their own trees; docs/internals/sql-and-types.md).
impl Drop for SqlExpr {
    fn drop(&mut self) {
        fn take_subtrees(e: &mut SqlExpr, stack: &mut Vec<SqlExpr>) {
            e.for_each_child_mut(|c| {
                if !c.is_leaf() {
                    stack.push(c.take());
                }
            });
        }
        let mut stack = Vec::new();
        take_subtrees(self, &mut stack);
        while let Some(mut e) = stack.pop() {
            take_subtrees(&mut e, &mut stack);
        }
    }
}

/// Deduplicated, O(1)-lookup value set materialized from an `IN (SELECT ...)` subquery.
#[derive(Debug)]
pub struct InValueSet {
    values: Vec<Value>,
    hashed: rizzdb_core::FoldSet<rizzdb_core::SqlSetKey>,
    /// Lazy `f64` projection of `Decimal` elements for O(1) `Float64 IN (SELECT Decimal)` lookups
    /// matching `Value::sql_cmp_mixed` / PostgreSQL `float8 = numeric` semantics (`docs/internals/sql-and-types.md`).
    #[cfg(feature = "std")]
    dec_as_f64: std::sync::OnceLock<rizzdb_core::FoldSet<rizzdb_core::F64>>,
    hash_seed: (u64, u64),
    data_type: Option<DataType>,
    has_null: bool,
}

impl PartialEq for InValueSet {
    fn eq(&self, other: &Self) -> bool {
        self.has_null == other.has_null
            && self.data_type == other.data_type
            && self.values == other.values
    }
}

impl InValueSet {
    /// Returns a copy of the set's values (including `Value::Null` when `has_null` is true).
    #[must_use]
    pub(crate) fn raw_values(&self) -> Vec<Value> {
        let mut out = self.values.clone();
        if self.has_null && !out.iter().any(|v| matches!(v, Value::Null)) {
            out.push(Value::Null);
        }
        out
    }

    /// Builds an [`InValueSet`] from a uniform-type single-column subquery result using the
    /// default deterministic seed `(0, 0)`.
    pub fn new(data_type: Option<DataType>) -> Self {
        Self::new_with_seed(data_type, (0, 0))
    }

    /// Builds an [`InValueSet`] keyed with `hash_seed` (`ADR-0105`).
    pub fn new_with_seed(data_type: Option<DataType>, hash_seed: (u64, u64)) -> Self {
        Self {
            values: Vec::new(),
            hashed: rizzdb_core::FoldSet::with_seed(hash_seed),
            #[cfg(feature = "std")]
            dec_as_f64: std::sync::OnceLock::new(),
            hash_seed,
            data_type,
            has_null: false,
        }
    }

    /// Inserts one value from the subquery into the set; returns `true` if a new non-null
    /// distinct entry was added.
    pub fn insert(&mut self, v: Value) -> bool {
        if v == Value::Null {
            self.has_null = true;
            return false;
        }
        if self.data_type.is_none() {
            self.data_type = rizzdb_core::ast::BoundExpr::Literal(v.clone()).data_type();
        }
        // NaN never equals anything in SQL (`sql_cmp` returns `None`), so skip inserting NaN
        // into the equality hash set.
        if v.sql_cmp(&v).is_none() {
            return false;
        }
        if self.hashed.insert(rizzdb_core::SqlSetKey(v.clone())) {
            self.values.push(v);
            true
        } else {
            false
        }
    }

    /// Whether the subquery produced zero rows (no non-null values and no NULLs).
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && !self.has_null
    }

    /// Distinct non-null values in insertion order.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Whether the subquery contained at least one `NULL`.
    pub fn has_null(&self) -> bool {
        self.has_null
    }

    /// Element type of the subquery column, if known.
    pub fn data_type(&self) -> Option<DataType> {
        self.data_type
    }

    /// Returns a copy of this set with every element losslessly coerced to `target`, or `None` if
    /// the set is already typed as `target`, has no non-null values, or any element cannot be
    /// represented losslessly in `target`.
    #[must_use]
    pub fn try_coerce_lossless(&self, target: DataType) -> Option<Self> {
        if self.data_type == Some(target) || self.values.is_empty() {
            return None;
        }
        let mut coerced = Vec::with_capacity(self.values.len());
        for v in &self.values {
            coerced.push(v.try_coerce_cmp_literal(target)?);
        }
        let mut out = Self::new_with_seed(Some(target), self.hash_seed);
        out.has_null = self.has_null;
        for v in coerced {
            out.insert(v);
        }
        Some(out)
    }

    /// Evaluates `lv [NOT] IN self` in UTC with full SQL 3-valued NULL semantics and type checks.
    pub fn eval(&self, lv: &Value, negated: bool) -> Result<Value> {
        self.eval_in_tz(lv, negated, &rizzdb_core::TimeZone::Utc)
    }

    /// Evaluates `lv [NOT] IN self` in `tz` with full SQL 3-valued NULL semantics and type checks.
    pub fn eval_in_tz(
        &self,
        lv: &Value,
        negated: bool,
        tz: &rizzdb_core::TimeZone,
    ) -> Result<Value> {
        if self.is_empty() {
            return Ok(Value::Bool(negated));
        }
        if *lv == Value::Null {
            return Ok(Value::Null);
        }
        let Some(lv_dt) = rizzdb_core::ast::BoundExpr::Literal(lv.clone()).data_type() else {
            return Ok(Value::Null);
        };
        let found = if let Some(set_dt) = self.data_type {
            let mixed_compat = DataType::is_mixed_comparable(lv_dt, set_dt);
            if (lv_dt.kind() != set_dt.kind() && !mixed_compat)
                || lv_dt.enum_type_id() != set_dt.enum_type_id()
            {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::UndefinedFunction,
                    message: format!("comparison of {lv_dt:?} with {set_dt:?}"),
                });
            }
            if self.values.is_empty() || lv.sql_cmp(lv).is_none() {
                false
            } else if !tz.is_utc() && lv_dt.is_tz_dependent_cmp_with(set_dt) {
                let mut matched = false;
                for v in &self.values {
                    if lv.sql_cmp_mixed_in_tz(v, tz)? == Some(core::cmp::Ordering::Equal) {
                        matched = true;
                        break;
                    }
                }
                matched
            } else if matches!(set_dt, DataType::Float32 | DataType::Float64)
                && let Some(f) = lv.decimal_to_f64()
            {
                // Match `Value::sql_cmp_mixed` / PostgreSQL `numeric = float` semantics.
                self.hashed
                    .contains(&rizzdb_core::SqlSetKey(Value::Float64(f)))
            } else if let Some(f) = lv.as_f64()
                && set_dt.is_decimal()
            {
                #[cfg(feature = "std")]
                {
                    let fset = self.dec_as_f64.get_or_init(|| {
                        let mut set = rizzdb_core::FoldSet::with_seed(self.hash_seed);
                        for v in self.values.iter().filter_map(Value::decimal_to_f64) {
                            set.insert(v);
                        }
                        set
                    });
                    fset.contains(&rizzdb_core::F64::new(f))
                }
                #[cfg(not(feature = "std"))]
                {
                    let target = rizzdb_core::F64::new(f);
                    self.values
                        .iter()
                        .filter_map(Value::decimal_to_f64)
                        .any(|x| x == target)
                }
            } else if mixed_compat || lv_dt == set_dt || set_dt.admits(lv) {
                self.hashed.contains(&rizzdb_core::SqlSetKey(lv.clone()))
            } else if let Ok(coerced) = lv.clone().coerce_to_type(set_dt) {
                self.hashed.contains(&rizzdb_core::SqlSetKey(coerced))
            } else {
                false
            }
        } else {
            false
        };
        if found {
            Ok(Value::Bool(!negated))
        } else if self.has_null {
            Ok(Value::Null)
        } else {
            Ok(Value::Bool(negated))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::{EnumTypeId, EnumVal, TimeZone};

    #[test]
    fn in_value_set_rejects_cross_enum_comparison() {
        let e1 = EnumTypeId::try_new(1).expect("enum 1");
        let e2 = EnumTypeId::try_new(2).expect("enum 2");
        let mut set = InValueSet::new(Some(DataType::Enum(e1)));
        set.insert(Value::Enum(EnumVal {
            type_id: e1,
            sort_order: 1,
        }));
        let probe = Value::Enum(EnumVal {
            type_id: e2,
            sort_order: 1,
        });
        let err = set
            .eval_in_tz(&probe, false, &TimeZone::Utc)
            .expect_err("cross-enum IN lookup must fail");
        assert!(matches!(
            err,
            Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::UndefinedFunction,
                ..
            }
        ));
    }
}
