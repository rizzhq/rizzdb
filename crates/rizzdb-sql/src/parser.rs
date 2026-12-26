//! Recursive-descent SQL parser with an explicit expression recursion depth cap.

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnTypeBound, DataType, Error, ForeignKeyAction, Json, Result,
    Value,
};

use crate::ir::{JoinKind, SetOp};
use crate::lexer::{Token, tokenize_spanned};
use crate::limits::Limit;
pub(crate) use crate::utility::{
    AlterSequence, AlterTableOp, AutoSequenceCol, CreateIndex, CreateSequence, CreateTable,
    CreateView, ParsedForeignKey, SequenceOptions, Utility,
};

/// The operands of an associative operator (`AND`, `OR`, the equalities of an `IN` list), in
/// their order, as a tree of logarithmic depth: a chain of thousands of operands, which the
/// parser reads in a loop and the depth cap does not count, would otherwise be a tree as deep
/// as it is long, and every recursive pass over the expression would overflow the stack. Up
/// to three operands the tree is the left-deep one.
fn balanced(mut parts: Vec<SqlExpr>, combine: &impl Fn(SqlExpr, SqlExpr) -> SqlExpr) -> SqlExpr {
    if parts.len() == 1 {
        return parts.pop().expect("one operand");
    }
    let right = parts.split_off(parts.len().div_ceil(2));
    combine(balanced(parts, combine), balanced(right, combine))
}

fn balanced_extra_depth(n: usize) -> usize {
    if n <= 1 {
        0
    } else {
        (usize::BITS - (n - 1).leading_zeros()) as usize
    }
}

fn is_leaf_expr(e: &SqlExpr) -> bool {
    matches!(
        e,
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_)
    )
}

fn cmp_op_tag(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "<>",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

fn apply_cast_target(mut expr: SqlExpr, target: rizzdb_core::CastTarget) -> SqlExpr {
    match (&mut expr, target) {
        (SqlExpr::Func { name, args }, rizzdb_core::CastTarget::Array(elem_target))
            if name == "PG_ARRAY" && !args.is_empty() =>
        {
            let args = std::mem::take(args)
                .into_iter()
                .map(|a| apply_cast_target(a, (*elem_target).clone()))
                .collect();
            SqlExpr::Func {
                name: std::mem::take(name),
                args,
            }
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
fn count_array_cast_leaves(expr: &SqlExpr, dims: usize) -> usize {
    if dims == 0 {
        return 1;
    }
    match expr {
        SqlExpr::Func { name, args } if name == "PG_ARRAY" && !args.is_empty() => {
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
        table: String,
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
    /// `UPDATE table SET col = expr, ... [WHERE expr] [RETURNING ...]`
    Update {
        /// Target table name.
        table: String,
        /// `(column_name, value_expr)` assignments.
        assignments: Vec<(String, SqlUpdateExpr)>,
        /// Optional `WHERE` filter.
        filter: Option<SqlExpr>,
        /// Optional `RETURNING <items>` projection.
        returning: Option<Vec<SelectItem>>,
    },
    /// `DELETE FROM table [WHERE expr] [RETURNING ...]`
    Delete {
        /// Target table name.
        table: String,
        /// Optional `WHERE` filter.
        filter: Option<SqlExpr>,
        /// Optional `RETURNING <items>` projection.
        returning: Option<Vec<SelectItem>>,
    },
    /// DDL and maintenance (`CREATE`, `DROP`, `ALTER`, `TRUNCATE`, `CHECKPOINT`, `COMPACT`).
    Utility(Utility),
    /// `BEGIN [WORK | TRANSACTION] ...` / `START TRANSACTION ...`.
    Begin,
    /// `COMMIT [WORK | TRANSACTION]` / `END [WORK | TRANSACTION]`.
    Commit,
    /// `ROLLBACK [WORK | TRANSACTION]` / `ABORT [WORK | TRANSACTION]`.
    Rollback,
    /// `SAVEPOINT <name>` (ADR-0056).
    Savepoint {
        /// Savepoint name.
        name: String,
    },
    /// `RELEASE [SAVEPOINT] <name>` (ADR-0056).
    ReleaseSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// `ROLLBACK [WORK | TRANSACTION] TO [SAVEPOINT] <name>` (ADR-0056).
    RollbackToSavepoint {
        /// Savepoint name.
        name: String,
    },
}

/// `ON CONFLICT [(cols)] DO NOTHING | DO UPDATE SET ... [WHERE ...]` clause on `INSERT`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OnConflictClause {
    /// Conflict arbiter columns (`None` only permitted with [`ConflictAction::DoNothing`]).
    pub target_columns: Option<Vec<String>>,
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
    /// Projection / aggregate items.
    pub items: Vec<SelectItem>,
    /// Optional base table in `FROM` (`None` for constant/expression `SELECT`).
    pub from: Option<TableRef>,
    /// Zero or more `JOIN` clauses.
    pub joins: Vec<JoinClause>,
    /// Optional `WHERE` expression.
    pub filter: Option<SqlExpr>,
    /// `GROUP BY` expressions (plain columns or scalar expressions, ADR-0049).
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
    /// Zero or more chained `UNION | INTERSECT | EXCEPT [ALL]` branches (`(op, all, branch)`).
    pub unions: Vec<(SetOp, bool, SelectStmt)>,
    /// Zero or more `FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE` clauses.
    pub locking: Vec<LockClause>,
}

/// A table reference `table [AS alias]`, derived table `(SELECT ...) [AS alias]`, or table-valued
/// function `func(args...) [AS alias]`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TableRef {
    /// Table name (or synthetic name for an unaliased derived table / table function).
    pub name: String,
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
}

impl TableRef {
    /// The name that qualifies this item's columns: its alias, else the table name without a
    /// schema prefix.
    #[must_use]
    pub fn qualifier(&self) -> String {
        self.alias.clone().unwrap_or_else(|| {
            self.name
                .rsplit_once('.')
                .map_or_else(|| self.name.clone(), |(_, bare)| bare.to_owned())
        })
    }
}

/// A `JOIN` clause.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JoinClause {
    /// Join kind.
    pub kind: JoinKind,
    /// Whether `NATURAL` was specified (equijoins on all common column names).
    pub natural: bool,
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
    },
    /// Explicit type cast `CAST(expr AS TYPE)` or `expr::TYPE` (ADR-0049).
    Cast {
        /// Inner expression.
        expr: Box<SqlExpr>,
        /// Canonical target type, optional bound, and array dimensions.
        target: rizzdb_core::CastTarget,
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
    /// Whether the node owns no expression subtree (subqueries aside).
    fn is_leaf(&self) -> bool {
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
        std::mem::replace(self, SqlExpr::Param(0))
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
            | SqlExpr::Neg(a)
            | SqlExpr::Cast { expr: a, .. }
            | SqlExpr::InSubquery { expr: a, .. } => f(a),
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
    pub fn for_each_child(&self, mut f: impl FnMut(&SqlExpr)) {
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
            | SqlExpr::Neg(a)
            | SqlExpr::Cast { expr: a, .. }
            | SqlExpr::InSubquery { expr: a, .. } => f(a),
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
/// however tall it is (subqueries are dropped as their own trees; ADR-0066).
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
    hashed: std::collections::HashSet<rizzdb_core::SqlSetKey>,
    /// Lazy `f64` projection of `Decimal` elements for O(1) `Float64 IN (SELECT Decimal)` lookups
    /// matching `Value::sql_cmp_mixed` / PostgreSQL `float8 = numeric` semantics (`ADR-0026`).
    dec_as_f64: std::sync::OnceLock<std::collections::HashSet<rizzdb_core::F64>>,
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
    /// Builds an [`InValueSet`] from a uniform-type single-column subquery result.
    pub fn new(data_type: Option<DataType>) -> Self {
        Self {
            values: Vec::new(),
            hashed: std::collections::HashSet::new(),
            dec_as_f64: std::sync::OnceLock::new(),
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
        let mut out = Self::new(Some(target));
        out.has_null = self.has_null;
        for v in coerced {
            out.insert(v);
        }
        Some(out)
    }

    /// Evaluates `lv [NOT] IN self` with full SQL 3-valued NULL semantics and type checks.
    pub fn eval(&self, lv: &Value, negated: bool) -> Result<Value> {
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
            if lv_dt.kind() != set_dt.kind() && !mixed_compat {
                return Err(Error::InvalidQuery {
                    message: format!("comparison of {lv_dt:?} with {set_dt:?}"),
                });
            }
            if self.values.is_empty() || lv.sql_cmp(lv).is_none() {
                false
            } else if matches!(set_dt, DataType::Float32 | DataType::Float64)
                && let Some(f) = lv.decimal_to_f64()
            {
                // Match `Value::sql_cmp_mixed` / PostgreSQL `numeric = float` semantics.
                self.hashed
                    .contains(&rizzdb_core::SqlSetKey(Value::Float64(f)))
            } else if let Some(f) = lv.as_f64()
                && set_dt.is_decimal()
            {
                let fset = self.dec_as_f64.get_or_init(|| {
                    self.values
                        .iter()
                        .filter_map(Value::decimal_to_f64)
                        .collect()
                });
                fset.contains(&rizzdb_core::F64::new(f))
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

/// Parses a single SQL statement (trailing `;` optional) with the default [`Limit::Tokens`]
/// lexer token ceiling.
#[cfg(test)]
pub(crate) fn parse_sql(sql: &str) -> Result<Statement> {
    parse_sql_counting_params(sql, Limit::Tokens.max()).map(|(stmt, _)| stmt)
}

/// Parses a single SQL statement (trailing `;` optional), capping tokenization at
/// `max_tokens` (at most [`Limit::Tokens`]) to bound transient lexer memory, and returns it
/// with the highest positional parameter `$n` it references (0 for none).
pub(crate) fn parse_sql_counting_params(
    sql: &str,
    max_tokens: usize,
) -> Result<(Statement, usize)> {
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::Plan);
    let spanned =
        crate::lexer::tokenize_spanned_with_limit(sql, max_tokens.min(Limit::Tokens.max()))?;
    let (tokens, spans): (Vec<_>, Vec<_>) =
        spanned.into_iter().map(|(tok, s, e)| (tok, (s, e))).unzip();
    let param_count = tokens
        .iter()
        .filter_map(|t| match t {
            Token::Param(i) => Some(*i),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let mut p = Parser {
        sql,
        tokens,
        spans,
        pos: 0,
        depth: 0,
        last_height: 0,
        select_max_height: 0,
        nodes: 0,
        total_ctes: 0,
    };
    let stmt = p.parse_statement()?;
    p.consume_if(&Token::Semicolon);
    if !p.is_eof() {
        return Err(p.err(format!("unexpected trailing token {:?}", p.peek())));
    }
    Ok((stmt, param_count))
}

/// Parses a standalone SQL expression (used for persisted column `DEFAULT` and table `CHECK`
/// expressions; ADR-0056).
pub(crate) fn parse_sql_expr(expr_sql: &str) -> Result<SqlExpr> {
    let spanned = tokenize_spanned(expr_sql)?;
    let (tokens, spans): (Vec<_>, Vec<_>) =
        spanned.into_iter().map(|(tok, s, e)| (tok, (s, e))).unzip();
    let mut p = Parser {
        sql: expr_sql,
        tokens,
        spans,
        pos: 0,
        depth: 0,
        last_height: 0,
        select_max_height: 0,
        nodes: 0,
        total_ctes: 0,
    };
    let expr = p.parse_expr()?;
    if !p.is_eof() {
        return Err(p.err(format!("unexpected trailing token {:?}", p.peek())));
    }
    Ok(expr)
}

/// Parses a persisted view definition's `SELECT` query.
pub(crate) fn parse_select_only(sql: &str) -> Result<SelectStmt> {
    let (stmt, _) = parse_sql_counting_params(sql, Limit::Tokens.max())?;
    match stmt {
        Statement::Select(s) => Ok(s),
        _ => Err(Error::InvalidQuery {
            message: "view definition must be a SELECT query".to_owned(),
        }),
    }
}

struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    spans: Vec<(usize, usize)>,
    pos: usize,
    depth: usize,
    /// Exact AST height of the most recently parsed `SqlExpr` subtree.
    last_height: usize,
    /// Maximum AST height observed inside the active `SelectStmt` (propagated across subqueries).
    select_max_height: usize,
    nodes: usize,
    total_ctes: usize,
}

impl<'a> Parser<'a> {
    fn slice_tokens(&self, start_idx: usize, end_idx: usize) -> String {
        if start_idx >= end_idx || end_idx > self.spans.len() {
            return String::new();
        }
        let s = self.spans[start_idx].0;
        let e = self.spans[end_idx - 1].1;
        self.sql[s..e].trim().to_owned()
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_next(&self) -> Option<&Token> {
        self.tokens.get(self.pos + 1)
    }

    fn bump(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn err(&self, msg: impl Into<String>) -> Error {
        Error::InvalidQuery {
            message: msg.into(),
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    /// Whether the next token starts a join clause (`[NATURAL] [INNER|LEFT|RIGHT|FULL|CROSS] JOIN`).
    fn peek_join_keyword(&self) -> bool {
        ["NATURAL", "INNER", "JOIN", "LEFT", "RIGHT", "FULL", "CROSS"]
            .iter()
            .any(|kw| self.is_kw(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(format!("expected keyword {kw}, found {:?}", self.peek())))
        }
    }

    fn consume_if(&mut self, tok: &Token) -> bool {
        if self.peek() == Some(tok) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: &Token) -> Result<()> {
        if self.consume_if(tok) {
            Ok(())
        } else {
            Err(self.err(format!("expected {tok:?}, found {:?}", self.peek())))
        }
    }

    /// Parses a SQL identifier using PostgreSQL case-folding rules (ADR-0058 amendment):
    /// unquoted identifiers fold ASCII uppercase to lowercase, while double-quoted identifiers
    /// preserve exact case and reject empty names.
    fn parse_ident(&mut self) -> Result<String> {
        match self.bump() {
            Some(Token::Ident(s)) => Ok(s.to_ascii_lowercase()),
            Some(Token::QuotedIdent(s)) => {
                if s.is_empty() {
                    Err(self.err("zero-length delimited identifier"))
                } else {
                    Ok(s)
                }
            }
            other => Err(self.err(format!("expected identifier, found {other:?}"))),
        }
    }

    /// Parses `[schema.]table`, preserving explicit schema qualification (including `public.`)
    /// and the exact case of double-quoted identifiers (ADR-0057, ADR-0058 amendment).
    fn parse_table_name(&mut self) -> Result<String> {
        let first = self.parse_ident()?;
        if self.consume_if(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok(format!("{first}.{second}"))
        } else {
            Ok(first)
        }
    }

    fn parse_col_ref(&mut self) -> Result<ColRef> {
        let first = self.parse_ident()?;
        if self.consume_if(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok(ColRef {
                table: Some(first),
                column: second,
            })
        } else {
            Ok(ColRef {
                table: None,
                column: first,
            })
        }
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.is_kw("SELECT")
            || self.is_kw("WITH")
            || self.is_kw("VALUES")
            || self.peek() == Some(&Token::LParen)
        {
            Ok(Statement::Select(self.parse_select()?))
        } else if self.eat_kw("EXPLAIN") {
            let analyze = self.eat_kw("ANALYZE");
            let logical = !analyze && self.eat_kw("LOGICAL");
            let query = self.parse_select()?;
            Ok(Statement::Explain {
                logical,
                analyze,
                query,
            })
        } else if self.eat_kw("INSERT") {
            self.parse_insert()
        } else if self.eat_kw("UPDATE") {
            self.parse_update()
        } else if self.eat_kw("DELETE") {
            self.parse_delete()
        } else if self.eat_kw("CREATE") {
            self.parse_create()
        } else if self.eat_kw("DROP") {
            self.parse_drop()
        } else if self.eat_kw("ALTER") {
            self.parse_alter()
        } else if self.eat_kw("TRUNCATE") {
            self.parse_truncate()
        } else if self.eat_kw("CHECKPOINT") {
            Ok(Statement::Utility(Utility::Checkpoint))
        } else if self.eat_kw("COMPACT") {
            self.parse_compact()
        } else if self.eat_kw("BEGIN") {
            self.parse_begin(false)
        } else if self.eat_kw("START") {
            self.parse_begin(true)
        } else if self.eat_kw("COMMIT") || self.eat_kw("END") {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
            Ok(Statement::Commit)
        } else if self.eat_kw("ROLLBACK") || self.eat_kw("ABORT") {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
            if self.eat_kw("TO") {
                let _ = self.eat_kw("SAVEPOINT");
                let name = self.parse_savepoint_name()?;
                Ok(Statement::RollbackToSavepoint { name })
            } else {
                Ok(Statement::Rollback)
            }
        } else if self.eat_kw("SAVEPOINT") {
            let name = self.parse_savepoint_name()?;
            Ok(Statement::Savepoint { name })
        } else if self.eat_kw("RELEASE") {
            let _ = self.eat_kw("SAVEPOINT");
            let name = self.parse_savepoint_name()?;
            Ok(Statement::ReleaseSavepoint { name })
        } else {
            Err(self.err(format!("unexpected start of statement: {:?}", self.peek())))
        }
    }

    /// Parses a savepoint identifier, folding unquoted names to ASCII lowercase while preserving
    /// the exact decoded case of double-quoted names (matching PostgreSQL identifier semantics).
    fn parse_savepoint_name(&mut self) -> Result<String> {
        match self.bump() {
            Some(Token::Ident(s)) => Ok(s.to_ascii_lowercase()),
            Some(Token::QuotedIdent(s)) => {
                if s.is_empty() {
                    Err(self.err("savepoint name cannot be empty"))
                } else {
                    Ok(s)
                }
            }
            other => Err(self.err(format!("expected savepoint name, found {other:?}"))),
        }
    }

    fn parse_begin(&mut self, require_transaction: bool) -> Result<Statement> {
        if require_transaction {
            self.expect_kw("TRANSACTION")?;
        } else {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
        }
        loop {
            let _ = self.consume_if(&Token::Comma);
            if self.eat_kw("READ") {
                if self.eat_kw("WRITE") {
                    continue;
                }
                return Err(Error::Unsupported {
                    message: "READ ONLY transactions are not supported (RizzDB executes Snapshot Isolation read-write transactions)".to_owned(),
                });
            }
            if self.eat_kw("ISOLATION") {
                self.expect_kw("LEVEL")?;
                if self.eat_kw("REPEATABLE") && self.eat_kw("READ") {
                    continue;
                }
                return Err(Error::Unsupported {
                    message: "unsupported transaction isolation level (only REPEATABLE READ / Snapshot Isolation is supported)".to_owned(),
                });
            }
            break;
        }
        Ok(Statement::Begin)
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        Ok(*self.parse_select_boxed()?)
    }

    fn parse_select_boxed(&mut self) -> Result<Box<SelectStmt>> {
        self.enter_depth()?;
        let prev_max = self.select_max_height;
        self.select_max_height = 1;
        let res = self.parse_select_inner();
        self.depth -= 1;
        let sub_h = self.select_max_height.saturating_add(1);
        self.select_max_height = prev_max.max(sub_h);
        if res.is_ok() {
            self.check_height(sub_h)?;
        }
        res
    }

    fn parse_select_inner(&mut self) -> Result<Box<SelectStmt>> {
        let mut ctes = Vec::new();
        let mut recursive = false;
        if self.eat_kw("WITH") {
            recursive = self.eat_kw("RECURSIVE");
            loop {
                self.total_ctes += 1;
                Limit::Ctes.check(self.total_ctes, || "query".into())?;
                let name = self.parse_ident()?;
                let columns = if self.consume_if(&Token::LParen) {
                    let mut cols = Vec::new();
                    loop {
                        cols.push(self.parse_ident()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                    Some(cols)
                } else {
                    None
                };
                self.expect_kw("AS")?;
                // Optional PostgreSQL CTE materialization hint (`[NOT] MATERIALIZED`).
                let materialized = if self.eat_kw("NOT") {
                    self.expect_kw("MATERIALIZED")?;
                    crate::ir::CteMaterialized::NotMaterialized
                } else if self.eat_kw("MATERIALIZED") {
                    crate::ir::CteMaterialized::Materialized
                } else {
                    crate::ir::CteMaterialized::Default
                };
                self.expect(&Token::LParen)?;
                let query = self.parse_select()?;
                self.expect(&Token::RParen)?;
                ctes.push(CteDef {
                    name,
                    columns,
                    materialized,
                    query,
                });
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        let mut first: Box<SelectStmt> = if self.consume_if(&Token::LParen) {
            let inner = self.parse_select_boxed()?;
            self.expect(&Token::RParen)?;
            inner
        } else {
            self.parse_select_branch()?
        };
        let mut chain: Vec<(SetOp, bool, SelectStmt)> = Vec::new();
        loop {
            let op = if self.eat_kw("UNION") {
                SetOp::Union
            } else if self.eat_kw("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_kw("EXCEPT") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("ALL");
            if !all {
                let _ = self.eat_kw("DISTINCT");
            }
            let rhs = if self.consume_if(&Token::LParen) {
                let inner = self.parse_select_boxed()?;
                self.expect(&Token::RParen)?;
                *inner
            } else {
                *self.parse_select_branch()?
            };
            chain.push((op, all, rhs));
        }
        if !chain.is_empty() {
            // Fold INTERSECT tighter than UNION/EXCEPT iteratively (no extra recursion depth).
            let mut out: Vec<(SetOp, bool, SelectStmt)> = Vec::with_capacity(chain.len());
            for (op, all, rhs) in chain {
                if op == SetOp::Intersect
                    && let Some((_, _, last_rhs)) = out.last_mut()
                {
                    if has_branch_modifiers(last_rhs) {
                        let prev = std::mem::replace(last_rhs, wrap_as_derived_placeholder());
                        *last_rhs = wrap_as_derived(prev);
                    }
                    last_rhs.unions.push((SetOp::Intersect, all, rhs));
                    continue;
                }
                if out.is_empty() && has_branch_modifiers(&first) {
                    *first = wrap_as_derived(*first);
                }
                out.push((op, all, rhs));
            }
            first.unions.extend(out);
        }
        if !ctes.is_empty() {
            if !first.ctes.is_empty() {
                *first = wrap_as_derived(*first);
            }
            first.ctes = ctes;
            first.recursive = recursive;
        }

        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.parse_expr()?;
                let target = match &expr {
                    SqlExpr::Column(col) => OrderTarget::Col(col.clone()),
                    SqlExpr::Literal(v) if v.as_i64().is_some() => {
                        let n = v.as_i64().expect("checked");
                        if n < 1 {
                            return Err(
                                self.err(format!("ORDER BY position {n} is not in select list"))
                            );
                        }
                        let pos = usize::try_from(n)
                            .map_err(|_| self.err("ORDER BY position out of range"))?;
                        OrderTarget::Ordinal(pos)
                    }
                    SqlExpr::Agg {
                        func,
                        arg: None,
                        delim: None,
                        filter: None,
                        order_by: None,
                    } => OrderTarget::Agg {
                        func: *func,
                        col: None,
                    },
                    SqlExpr::Agg {
                        func,
                        arg: Some(inner),
                        delim: None,
                        filter: None,
                        order_by: None,
                    } if matches!(inner.as_ref(), SqlExpr::Column(_)) => {
                        let SqlExpr::Column(col) = inner.as_ref() else {
                            unreachable!();
                        };
                        OrderTarget::Agg {
                            func: *func,
                            col: Some(col.clone()),
                        }
                    }
                    _ => OrderTarget::Expr(expr),
                };
                let is_desc = if self.eat_kw("DESC") {
                    true
                } else {
                    let _ = self.eat_kw("ASC");
                    false
                };
                let nulls_first = if self.eat_kw("NULLS") {
                    if self.eat_kw("FIRST") {
                        true
                    } else if self.eat_kw("LAST") {
                        false
                    } else {
                        return Err(self.err("expected FIRST or LAST after NULLS"));
                    }
                } else {
                    // PostgreSQL default: ASC -> NULLS LAST, DESC -> NULLS FIRST.
                    is_desc
                };
                let order = Order::new(is_desc, nulls_first);
                order_by.push(OrderItem { target, order });
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut limit_expr = None;
        let mut offset = None;
        let mut offset_expr = None;
        let mut seen_limit = false;
        let mut seen_offset = false;
        loop {
            if self.eat_kw("LIMIT") {
                if seen_limit {
                    return Err(self.err("multiple LIMIT clauses are not allowed"));
                }
                seen_limit = true;
                if self.eat_kw("ALL") {
                    limit = None;
                    limit_expr = None;
                } else {
                    let e = self.parse_expr()?;
                    match e {
                        SqlExpr::Literal(ref v) if v.as_i64().is_some() => {
                            let n = v.as_i64().expect("checked");
                            limit = Some(
                                usize::try_from(n).map_err(|_| self.err("LIMIT out of range"))?,
                            );
                        }
                        SqlExpr::Literal(Value::Null) => {
                            limit = None;
                        }
                        other => {
                            limit_expr = Some(Box::new(other));
                        }
                    }
                }
            } else if self.eat_kw("OFFSET") {
                if seen_offset {
                    return Err(self.err("multiple OFFSET clauses are not allowed"));
                }
                seen_offset = true;
                let e = self.parse_expr()?;
                match e {
                    SqlExpr::Literal(ref v) if v.as_i64().is_some() => {
                        let n = v.as_i64().expect("checked");
                        offset =
                            Some(usize::try_from(n).map_err(|_| self.err("OFFSET out of range"))?);
                    }
                    SqlExpr::Literal(Value::Null) => {
                        offset = None;
                    }
                    other => {
                        offset_expr = Some(Box::new(other));
                    }
                }
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
            } else {
                break;
            }
        }

        let mut locking = Vec::new();
        while self.eat_kw("FOR") {
            let mode = if self.eat_kw("UPDATE") {
                rizzdb_core::LockMode::Exclusive
            } else if self.eat_kw("SHARE") {
                rizzdb_core::LockMode::Shared
            } else if self.eat_kw("NO") {
                self.expect_kw("KEY")?;
                self.expect_kw("UPDATE")?;
                rizzdb_core::LockMode::Exclusive
            } else if self.eat_kw("KEY") {
                self.expect_kw("SHARE")?;
                rizzdb_core::LockMode::Shared
            } else {
                return Err(
                    self.err("expected UPDATE, NO KEY UPDATE, SHARE, or KEY SHARE after FOR")
                );
            };
            let mut of_tables = Vec::new();
            if self.eat_kw("OF") {
                loop {
                    of_tables.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            let wait = if self.eat_kw("NOWAIT") {
                rizzdb_core::LockWait::NoWait
            } else if self.eat_kw("SKIP") {
                self.expect_kw("LOCKED")?;
                rizzdb_core::LockWait::SkipLocked
            } else {
                rizzdb_core::LockWait::Wait
            };
            locking.push(LockClause {
                mode,
                wait,
                of_tables,
            });
        }

        let has_outer_mods = !order_by.is_empty()
            || limit.is_some()
            || offset.is_some()
            || limit_expr.is_some()
            || offset_expr.is_some()
            || !locking.is_empty();
        if has_outer_mods
            && (!first.order_by.is_empty()
                || first.limit.is_some()
                || first.offset.is_some()
                || first.limit_expr.is_some()
                || first.offset_expr.is_some())
        {
            let outer_ctes = std::mem::take(&mut first.ctes);
            let outer_rec = std::mem::replace(&mut first.recursive, false);
            *first = wrap_as_derived(*first);
            first.ctes = outer_ctes;
            first.recursive = outer_rec;
        }
        if !order_by.is_empty() {
            first.order_by = order_by;
        }
        if limit.is_some() {
            first.limit = limit;
        }
        if offset.is_some() {
            first.offset = offset;
        }
        if limit_expr.is_some() {
            first.limit_expr = limit_expr;
        }
        if offset_expr.is_some() {
            first.offset_expr = offset_expr;
        }
        if !locking.is_empty() {
            first.locking = locking;
        }
        Ok(first)
    }

    fn parse_select_branch(&mut self) -> Result<Box<SelectStmt>> {
        if self.eat_kw("VALUES") {
            let mut tuples: Vec<Vec<SqlExpr>> = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                loop {
                    Limit::Columns.check(row.len() + 1, || "VALUES tuple".into())?;
                    row.push(self.parse_expr()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                tuples.push(row);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            if let Some(first) = tuples.first() {
                let expected = first.len();
                if tuples.iter().any(|r| r.len() != expected) {
                    return Err(self.err("VALUES lists must all be the same length"));
                }
            }
            let make_row_stmt = |row: Vec<SqlExpr>| SelectStmt {
                ctes: Vec::new(),
                recursive: false,
                distinct: false,
                items: row
                    .into_iter()
                    .enumerate()
                    .map(|(i, expr)| SelectItem::Expr {
                        expr,
                        alias: Some(format!("column{}", i + 1)),
                    })
                    .collect(),
                from: None,
                joins: Vec::new(),
                filter: None,
                group_by: Vec::new(),
                having: None,
                windows: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_expr: None,
                offset_expr: None,
                unions: Vec::new(),
                locking: Vec::new(),
            };
            let mut iter = tuples.into_iter();
            let mut first = Box::new(make_row_stmt(
                iter.next().expect("at least one VALUES tuple"),
            ));
            for row in iter {
                first.unions.push((SetOp::Union, true, make_row_stmt(row)));
            }
            return Ok(first);
        }
        self.expect_kw("SELECT")?;
        let distinct = self.eat_kw("DISTINCT");
        let mut items = Vec::new();
        loop {
            Limit::Columns.check(items.len() + 1, || "SELECT list".into())?;
            items.push(self.parse_select_item()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        let from = if self.eat_kw("FROM") {
            Some(self.parse_table_ref()?)
        } else {
            None
        };
        let mut joins = Vec::new();
        if from.is_some() {
            loop {
                if self.peek() == Some(&Token::Comma) || self.peek_join_keyword() {
                    Limit::Joins.check(joins.len() + 1, || "FROM clause".into())?;
                }
                if self.consume_if(&Token::Comma) {
                    self.bump_nodes(1)?;
                    let table = self.parse_table_ref()?;
                    joins.push(JoinClause {
                        kind: JoinKind::Inner,
                        natural: false,
                        table,
                        on: None,
                    });
                    continue;
                }
                let natural = self.eat_kw("NATURAL");
                let kind = if self.eat_kw("INNER") {
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Inner)
                } else if self.eat_kw("JOIN") {
                    Some(JoinKind::Inner)
                } else if self.eat_kw("LEFT") {
                    if self.eat_kw("SEMI") {
                        self.expect_kw("JOIN")?;
                        Some(JoinKind::Semi)
                    } else if self.eat_kw("ANTI") {
                        self.expect_kw("JOIN")?;
                        Some(JoinKind::Anti)
                    } else {
                        let _ = self.eat_kw("OUTER");
                        self.expect_kw("JOIN")?;
                        Some(JoinKind::Left)
                    }
                } else if self.eat_kw("RIGHT") {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Right)
                } else if self.eat_kw("FULL") {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Full)
                } else if self.eat_kw("CROSS") {
                    if natural {
                        return Err(self.err("NATURAL CROSS JOIN is invalid SQL"));
                    }
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Inner)
                } else {
                    if natural {
                        return Err(self.err("expected JOIN after NATURAL"));
                    }
                    None
                };
                let Some(kind) = kind else {
                    break;
                };
                self.bump_nodes(1)?;
                let table = self.parse_table_ref()?;
                let on = if self.eat_kw("ON") {
                    if natural {
                        return Err(self.err("NATURAL JOIN cannot also specify an ON clause"));
                    }
                    Some(self.parse_expr()?)
                } else {
                    if !natural && matches!(kind, JoinKind::Right | JoinKind::Full) {
                        return Err(self.err("RIGHT/FULL OUTER JOIN requires an ON clause"));
                    }
                    None
                };
                joins.push(JoinClause {
                    kind,
                    natural,
                    table,
                    on,
                });
            }
        }

        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let windows = if self.eat_kw("WINDOW") {
            self.parse_window_clause()?
        } else {
            Vec::new()
        };

        Ok(Box::new(SelectStmt {
            ctes: Vec::new(),
            recursive: false,
            distinct,
            items,
            from,
            joins,
            filter,
            group_by,
            having,
            windows,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
            locking: Vec::new(),
        }))
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.consume_if(&Token::Star) {
            let span = self.spans.get(self.pos.saturating_sub(1)).copied();
            return Ok(SelectItem::Wildcard(span));
        }
        if matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
            && self.peek_next() == Some(&Token::Dot)
            && self.tokens.get(self.pos + 2) == Some(&Token::Star)
        {
            let start = self.spans.get(self.pos).map(|(s, _)| *s);
            let qual = self.parse_ident()?;
            self.pos += 2; // consume `.` and `*`
            let end = self.spans.get(self.pos.saturating_sub(1)).map(|(_, e)| *e);
            return Ok(SelectItem::QualifiedWildcard(qual, start.zip(end)));
        }
        let expr = self.parse_expr()?;
        let alias = self.parse_optional_column_alias()?;
        match &expr {
            SqlExpr::Column(col) => Ok(SelectItem::Column {
                col: col.clone(),
                alias,
            }),
            SqlExpr::Agg {
                func,
                arg: None,
                delim: None,
                filter: None,
                order_by: None,
            } => Ok(SelectItem::Agg {
                func: *func,
                col: None,
                alias,
            }),
            SqlExpr::Agg {
                func,
                arg: Some(inner),
                delim: None,
                filter: None,
                order_by: None,
            } if matches!(inner.as_ref(), SqlExpr::Column(_)) => {
                let SqlExpr::Column(col) = inner.as_ref() else {
                    unreachable!();
                };
                Ok(SelectItem::Agg {
                    func: *func,
                    col: Some(col.clone()),
                    alias,
                })
            }
            _ => Ok(SelectItem::Expr { expr, alias }),
        }
    }

    fn parse_optional_column_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Some(Token::QuotedIdent(_)) => Ok(Some(self.parse_ident()?)),
            Some(Token::Ident(s)) if !is_reserved_column_alias(s) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_optional_table_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Some(Token::QuotedIdent(_)) => Ok(Some(self.parse_ident()?)),
            Some(Token::Ident(s)) if !is_reserved_table_alias(s) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        if self.eat_kw("LATERAL") {
            return Err(Error::Unsupported {
                message: "LATERAL is not supported".into(),
            });
        }
        if self.consume_if(&Token::LParen) {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            let alias = self.parse_optional_table_alias()?;
            let mut column_aliases = Vec::new();
            if alias.is_some() && self.consume_if(&Token::LParen) {
                loop {
                    column_aliases.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let name = alias
                .clone()
                .unwrap_or_else(|| format!("__derived_{}", self.pos));
            return Ok(TableRef {
                name,
                alias,
                subquery: Some(Box::new(sub)),
                table_func: None,
                with_ordinality: false,
                column_aliases,
                name_span: None,
            });
        }
        let name_start = self.spans.get(self.pos).map(|(s, _)| *s);
        let name = self.parse_table_name()?;
        let name_end = self.spans.get(self.pos.saturating_sub(1)).map(|(_, e)| *e);
        if self.consume_if(&Token::LParen) {
            let mut args = Vec::new();
            if self.peek() != Some(&Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_table_alias()?;
            let mut column_aliases = Vec::new();
            if alias.is_some() && self.consume_if(&Token::LParen) {
                loop {
                    column_aliases.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let bare = name.rsplit_once('.').map_or(name.as_str(), |(_, f)| f);
            let func_name = bare.to_ascii_uppercase();
            let tbl_name = alias.clone().unwrap_or_else(|| bare.to_ascii_lowercase());
            return Ok(TableRef {
                name: tbl_name,
                alias,
                subquery: None,
                table_func: Some((func_name, args)),
                with_ordinality,
                column_aliases,
                name_span: None,
            });
        }
        let alias = self.parse_optional_table_alias()?;
        Ok(TableRef {
            name,
            alias,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: name_start.zip(name_end),
        })
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_kw("INTO")?;
        let table = self.parse_table_name()?;
        let columns = if self.consume_if(&Token::LParen) {
            let mut cols = Vec::new();
            loop {
                cols.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Some(cols)
        } else {
            None
        };
        let overriding = if self.eat_kw("OVERRIDING") {
            let kind = if self.eat_kw("SYSTEM") {
                OverridingKind::System
            } else if self.eat_kw("USER") {
                OverridingKind::User
            } else {
                return Err(self.err("expected SYSTEM or USER after OVERRIDING"));
            };
            self.expect_kw("VALUE")?;
            Some(kind)
        } else {
            None
        };
        let mut columns = columns;
        let source = if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            if columns.is_some() {
                return Err(self.err("INSERT ... DEFAULT VALUES cannot specify a column list"));
            }
            columns = Some(Vec::new());
            InsertSource::Values(vec![Vec::new()])
        } else if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut vals = Vec::new();
                loop {
                    Limit::Columns.check(vals.len() + 1, || "VALUES row".into())?;
                    vals.push(self.parse_insert_value()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(vals);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else if self.is_kw("SELECT") || self.is_kw("WITH") {
            InsertSource::Select(Box::new(self.parse_select()?))
        } else {
            return Err(self.err(format!(
                "expected VALUES, DEFAULT VALUES, or SELECT in INSERT, found {:?}",
                self.peek()
            )));
        };
        let on_conflict = if self.eat_kw("ON") {
            Some(self.parse_on_conflict()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Insert {
            table,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        })
    }

    fn parse_on_conflict(&mut self) -> Result<OnConflictClause> {
        self.expect_kw("CONFLICT")?;
        let target_columns = if self.consume_if(&Token::LParen) {
            let mut cols = Vec::new();
            loop {
                cols.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Some(cols)
        } else {
            None
        };
        self.expect_kw("DO")?;
        let action = if self.eat_kw("NOTHING") {
            ConflictAction::DoNothing
        } else if self.eat_kw("UPDATE") {
            if target_columns.is_none() {
                return Err(self.err("ON CONFLICT DO UPDATE requires inference specification"));
            }
            self.expect_kw("SET")?;
            let mut assignments = Vec::new();
            loop {
                self.bump_nodes(1)?;
                let col = self.parse_ident()?;
                self.expect(&Token::Eq)?;
                let val = self.parse_update_expr()?;
                assignments.push((col, val));
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            let filter = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            ConflictAction::DoUpdate {
                assignments,
                filter,
            }
        } else {
            return Err(self.err(format!(
                "expected NOTHING or UPDATE after ON CONFLICT DO, found {:?}",
                self.peek()
            )));
        };
        Ok(OnConflictClause {
            target_columns,
            action,
        })
    }

    fn parse_returning_list(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            Limit::Columns.check(items.len() + 1, || "RETURNING list".into())?;
            items.push(self.parse_select_item()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_insert_value(&mut self) -> Result<InsertValue> {
        if self.eat_kw("DEFAULT") {
            return Ok(InsertValue::Default);
        }
        // Flat scalar literals and parameters in `INSERT ... VALUES` carry no expression tree and
        // are already bounded by `Limit::Tokens`, `Limit::Columns`, and `QueryMemoryPool`
        // (ADR-0066), so parse them directly without charging `Limit::AstNodes`. Compound
        // expressions fall through to `parse_expr()` and remain fully bounded by `Limit::AstNodes`
        // and `Limit::ExprDepth`.
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && matches!(self.peek(), Some(Token::Comma | Token::RParen))
        {
            return Ok(InsertValue::DecimalText(dec));
        }
        self.pos = save;
        if let Some(&Token::Param(idx)) = self.peek()
            && matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
        {
            self.pos += 1;
            return Ok(InsertValue::Expr(SqlExpr::Param(idx)));
        }
        let flat_scalar = match self.peek() {
            Some(Token::Int(_) | Token::Float(_) | Token::Str(_)) => {
                matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
            }
            Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("NULL")
                    || s.eq_ignore_ascii_case("TRUE")
                    || s.eq_ignore_ascii_case("FALSE") =>
            {
                matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
            }
            Some(Token::Minus)
                if matches!(self.peek_next(), Some(Token::Int(_) | Token::Float(_))) =>
            {
                matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Comma | Token::RParen)
                )
            }
            _ => false,
        };
        if flat_scalar {
            return Ok(InsertValue::Expr(SqlExpr::Literal(self.parse_literal()?)));
        }
        Ok(InsertValue::Expr(self.parse_expr()?))
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table = self.parse_table_name()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            self.bump_nodes(1)?;
            let col = self.parse_ident()?;
            self.expect(&Token::Eq)?;
            let val = self.parse_update_expr()?;
            assignments.push((col, val));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            filter,
            returning,
        })
    }

    fn parse_update_expr(&mut self) -> Result<SqlUpdateExpr> {
        self.bump_nodes(1)?;
        if self.eat_kw("DEFAULT") {
            return Ok(SqlUpdateExpr::Default);
        }
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && (self.is_eof()
                || matches!(self.peek(), Some(Token::Comma | Token::Semicolon))
                || self.is_kw("WHERE")
                || self.is_kw("RETURNING"))
        {
            return Ok(SqlUpdateExpr::DecimalLiteral(dec));
        }
        self.pos = save;
        Ok(SqlUpdateExpr::Expr(self.parse_expr()?))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("FROM")?;
        let table = self.parse_table_name()?;
        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Delete {
            table,
            filter,
            returning,
        })
    }

    fn parse_create(&mut self) -> Result<Statement> {
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.eat_kw("VIEW") {
            let name = self.parse_table_name()?;
            let columns = if self.consume_if(&Token::LParen) {
                let mut cols = Vec::new();
                loop {
                    Limit::Columns.check(cols.len() + 1, || "CREATE VIEW".into())?;
                    cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                Some(cols)
            } else {
                None
            };
            self.expect_kw("AS")?;
            let query_start = self.pos;
            let _query = self.parse_select()?;
            let query_end = self.pos;
            if self.tokens[query_start..query_end]
                .iter()
                .any(|t| matches!(t, Token::Param(_)))
            {
                return Err(self.err("CREATE VIEW cannot contain query parameters"));
            }
            let query_sql = self.slice_tokens(query_start, query_end);
            return Ok(Statement::Utility(Utility::CreateView(CreateView {
                name,
                or_replace,
                columns,
                query_sql,
            })));
        }
        if or_replace {
            return Err(self.err("OR REPLACE is only supported for VIEW"));
        }
        if self.eat_kw("SCHEMA") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_ident()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_ident()?;
            }
            return Ok(Statement::Utility(Utility::CreateSchema {
                name,
                if_not_exists,
            }));
        }
        if self.eat_kw("SEQUENCE") {
            return self.parse_create_sequence();
        }
        if self.eat_kw("TABLE") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
            self.expect(&Token::LParen)?;
            let mut columns: Vec<ColumnDef> = Vec::new();
            let mut primary_key = Vec::new();
            let mut pk_clauses = 0usize;
            let mut default_exprs: Vec<(String, String)> = Vec::new();
            let mut checks: Vec<CheckConstraint> = Vec::new();
            let mut unique_constraints: Vec<(Option<String>, Vec<String>)> = Vec::new();
            let mut foreign_keys: Vec<ParsedForeignKey> = Vec::new();
            let mut type_bounds: Vec<(String, ColumnTypeBound)> = Vec::new();
            let mut auto_sequences: Vec<AutoSequenceCol> = Vec::new();
            let mut seen_cols: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut constraint_count = 0usize;
            loop {
                self.bump_nodes(1)?;
                let constraint_name = if self.eat_kw("CONSTRAINT") {
                    Some(self.parse_ident()?)
                } else {
                    None
                };
                if self.eat_kw("PRIMARY") {
                    self.expect_kw("KEY")?;
                    pk_clauses += 1;
                    if pk_clauses > 1 {
                        return Err(self
                            .err("CREATE TABLE cannot have more than one PRIMARY KEY constraint"));
                    }
                    self.expect(&Token::LParen)?;
                    loop {
                        self.bump_nodes(1)?;
                        Limit::Columns.check(primary_key.len() + 1, || "PRIMARY KEY".into())?;
                        primary_key.push(self.parse_ident()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                } else if self.eat_kw("UNIQUE") {
                    constraint_count += 1;
                    Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                    self.expect(&Token::LParen)?;
                    let mut cols = Vec::new();
                    loop {
                        self.bump_nodes(1)?;
                        Limit::Columns.check(cols.len() + 1, || "UNIQUE constraint".into())?;
                        cols.push(self.parse_ident()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                    unique_constraints.push((constraint_name, cols));
                } else if self.eat_kw("FOREIGN") {
                    constraint_count += 1;
                    Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                    self.expect_kw("KEY")?;
                    self.expect(&Token::LParen)?;
                    let mut cols = Vec::new();
                    loop {
                        self.bump_nodes(1)?;
                        Limit::Columns.check(cols.len() + 1, || "FOREIGN KEY".into())?;
                        cols.push(self.parse_ident()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                    self.expect_kw("REFERENCES")?;
                    foreign_keys.push(self.parse_references_clause(constraint_name, cols)?);
                } else if self.eat_kw("CHECK") {
                    constraint_count += 1;
                    Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                    self.expect(&Token::LParen)?;
                    let start = self.pos;
                    let _ = self.parse_expr()?;
                    let end = self.pos;
                    self.expect(&Token::RParen)?;
                    checks.push(CheckConstraint {
                        name: constraint_name,
                        expr: self.slice_tokens(start, end),
                    });
                } else if constraint_name.is_some() {
                    return Err(self.err(format!(
                        "expected PRIMARY KEY, UNIQUE, FOREIGN KEY, or CHECK after CONSTRAINT, found {:?}",
                        self.peek()
                    )));
                } else {
                    Limit::Columns.check(columns.len() + 1, || "CREATE TABLE".into())?;
                    let col_name = self.parse_ident()?;
                    if !seen_cols.insert(col_name.clone()) {
                        return Err(self.err(format!("duplicate column name {col_name:?}")));
                    }
                    let is_serial = matches!(
                        self.peek(),
                        Some(Token::Ident(s))
                            if s.eq_ignore_ascii_case("SERIAL")
                                || s.eq_ignore_ascii_case("BIGSERIAL")
                                || s.eq_ignore_ascii_case("SMALLSERIAL")
                    );
                    let (data_type, bound) = self.parse_column_data_type_with_bound()?;
                    if let Some(b) = bound {
                        type_bounds.push((col_name.clone(), b));
                    }
                    let mut nullable = !is_serial;
                    let mut has_default = false;
                    let mut has_identity = false;
                    if is_serial {
                        auto_sequences.push(AutoSequenceCol {
                            column: col_name.clone(),
                            data_type,
                            identity: None,
                            options: SequenceOptions::default(),
                        });
                    }
                    loop {
                        self.bump_nodes(1)?;
                        let col_constraint_name = if self.eat_kw("CONSTRAINT") {
                            Some(self.parse_ident()?)
                        } else {
                            None
                        };
                        if self.eat_kw("NOT") {
                            self.expect_kw("NULL")?;
                            nullable = false;
                        } else if self.eat_kw("NULL") {
                            nullable = true;
                        } else if self.eat_kw("PRIMARY") {
                            self.expect_kw("KEY")?;
                            pk_clauses += 1;
                            if pk_clauses > 1 {
                                return Err(self.err(
                                    "CREATE TABLE cannot have more than one PRIMARY KEY constraint",
                                ));
                            }
                            nullable = false;
                            primary_key.push(col_name.clone());
                        } else if self.eat_kw("UNIQUE") {
                            constraint_count += 1;
                            Limit::TableConstraints
                                .check(constraint_count, || "CREATE TABLE".into())?;
                            unique_constraints.push((col_constraint_name, vec![col_name.clone()]));
                        } else if self.eat_kw("REFERENCES") {
                            constraint_count += 1;
                            Limit::TableConstraints
                                .check(constraint_count, || "CREATE TABLE".into())?;
                            foreign_keys.push(self.parse_references_clause(
                                col_constraint_name,
                                vec![col_name.clone()],
                            )?);
                        } else if self.eat_kw("GENERATED") {
                            if has_default || has_identity || is_serial {
                                return Err(self.err(format!(
                                    "column {col_name:?} cannot combine DEFAULT/SERIAL with GENERATED AS IDENTITY"
                                )));
                            }
                            let kind = if self.eat_kw("ALWAYS") {
                                rizzdb_core::IdentityKind::Always
                            } else if self.eat_kw("BY") {
                                self.expect_kw("DEFAULT")?;
                                rizzdb_core::IdentityKind::ByDefault
                            } else {
                                return Err(
                                    self.err("expected ALWAYS or BY DEFAULT after GENERATED")
                                );
                            };
                            self.expect_kw("AS")?;
                            self.expect_kw("IDENTITY")?;
                            let mut seq_opts = SequenceOptions::default();
                            if self.consume_if(&Token::LParen) {
                                seq_opts = self.parse_sequence_options(false)?;
                                self.expect(&Token::RParen)?;
                            }
                            nullable = false;
                            has_identity = true;
                            auto_sequences.push(AutoSequenceCol {
                                column: col_name.clone(),
                                data_type,
                                identity: Some(kind),
                                options: seq_opts,
                            });
                        } else if self.eat_kw("DEFAULT") {
                            if has_default || has_identity {
                                return Err(self.err(format!(
                                    "column {col_name:?} has multiple DEFAULT/IDENTITY clauses"
                                )));
                            }
                            let start = self.pos;
                            let _ = self.parse_expr()?;
                            let end = self.pos;
                            default_exprs.push((col_name.clone(), self.slice_tokens(start, end)));
                            has_default = true;
                        } else if self.eat_kw("CHECK") {
                            constraint_count += 1;
                            Limit::TableConstraints
                                .check(constraint_count, || "CREATE TABLE".into())?;
                            self.expect(&Token::LParen)?;
                            let start = self.pos;
                            let _ = self.parse_expr()?;
                            let end = self.pos;
                            self.expect(&Token::RParen)?;
                            checks.push(CheckConstraint {
                                name: col_constraint_name,
                                expr: self.slice_tokens(start, end),
                            });
                        } else if col_constraint_name.is_some() {
                            return Err(self.err(format!(
                                "expected column constraint after CONSTRAINT, found {:?}",
                                self.peek()
                            )));
                        } else {
                            break;
                        }
                    }
                    columns.push(ColumnDef {
                        name: col_name,
                        data_type,
                        nullable,
                    });
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            for pk_col in &primary_key {
                if let Some(col) = columns.iter_mut().find(|c| c.name == *pk_col) {
                    col.nullable = false;
                }
            }
            let mut storage = None;
            if self.eat_kw("WITH") {
                self.expect(&Token::LParen)?;
                loop {
                    self.bump_nodes(1)?;
                    let opt = self.parse_ident()?;
                    self.expect(&Token::Eq)?;
                    let val = match self.bump() {
                        Some(Token::Str(s)) => s,
                        Some(Token::Ident(s)) => s,
                        other => {
                            return Err(self.err(format!(
                                "expected option value for '{opt}', found {other:?}"
                            )));
                        }
                    };
                    if opt.eq_ignore_ascii_case("storage") {
                        storage = match val.to_ascii_lowercase().as_str() {
                            "row" | "lsm" => Some(rizzdb_core::TableStorage::Lsm),
                            "column" | "col" => Some(rizzdb_core::TableStorage::Column),
                            _ => {
                                return Err(self.err(format!(
                                    "unknown storage '{val}' (expected 'row' or 'column')"
                                )));
                            }
                        };
                    } else {
                        return Err(self.err(format!("unknown table option '{opt}'")));
                    }
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            return Ok(Statement::Utility(Utility::CreateTable(CreateTable {
                name,
                if_not_exists,
                columns,
                primary_key,
                storage,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
                auto_sequences,
            })));
        }
        let unique = self.eat_kw("UNIQUE");
        let prefix_fulltext = self.eat_kw("FULLTEXT");
        let mut fulltext = prefix_fulltext;
        if self.eat_kw("INDEX") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_ident()?;
            self.expect_kw("ON")?;
            let table = self.parse_table_name()?;
            let mut bitmap = false;
            if self.eat_kw("USING") {
                if self.eat_kw("BITMAP") {
                    if prefix_fulltext {
                        return Err(self.err("FULLTEXT index cannot use USING BITMAP"));
                    }
                    bitmap = true;
                } else if self.eat_kw("ORDERED") {
                    if prefix_fulltext {
                        return Err(self.err("FULLTEXT index cannot use USING ORDERED"));
                    }
                    bitmap = false;
                } else if self.eat_kw("FULLTEXT") {
                    bitmap = false;
                    fulltext = true;
                } else {
                    return Err(self.err("expected BITMAP, ORDERED, or FULLTEXT after USING"));
                }
            }
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            let mut desc = Vec::new();
            let mut has_explicit_dir = false;
            let mut bands = Vec::new();
            loop {
                columns.push(self.parse_ident()?);
                let is_desc = if self.eat_kw("DESC") {
                    has_explicit_dir = true;
                    true
                } else if self.eat_kw("ASC") {
                    has_explicit_dir = true;
                    false
                } else {
                    false
                };
                desc.push(is_desc);
                bands.push(if self.eat_kw("BANDS") {
                    self.expect(&Token::LParen)?;
                    let mut bounds = vec![self.parse_literal()?];
                    while self.consume_if(&Token::Comma) {
                        bounds.push(self.parse_literal()?);
                    }
                    self.expect(&Token::RParen)?;
                    Some(bounds)
                } else {
                    None
                });
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if !bitmap && bands.iter().any(Option::is_some) {
                return Err(self.err("BANDS only on a BITMAP index's column"));
            }
            if (bitmap || fulltext) && has_explicit_dir {
                return Err(self.err("ASC/DESC only on an ORDERED index's column"));
            }
            if bitmap && unique {
                return Err(self.err("BITMAP index cannot be UNIQUE"));
            }
            if fulltext && unique {
                return Err(self.err("FULLTEXT index cannot be UNIQUE"));
            }
            return Ok(Statement::Utility(Utility::CreateIndex(CreateIndex {
                name,
                if_not_exists,
                table,
                columns,
                desc,
                bands,
                unique,
                bitmap,
                fulltext,
            })));
        }
        Err(self.err(format!("unexpected token after CREATE: {:?}", self.peek())))
    }

    fn parse_references_clause(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ParsedForeignKey> {
        let parent_table = self.parse_table_name()?;
        let parent_columns = if self.consume_if(&Token::LParen) {
            let mut pcols = Vec::new();
            loop {
                pcols.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Some(pcols)
        } else {
            None
        };
        if self.eat_kw("MATCH") && !self.eat_kw("SIMPLE") {
            return Err(Error::Unsupported {
                message: "only MATCH SIMPLE is supported for FOREIGN KEY constraints".to_owned(),
            });
        }
        let mut on_delete: Option<ForeignKeyAction> = None;
        let mut on_update: Option<ForeignKeyAction> = None;
        while self.eat_kw("ON") {
            if self.eat_kw("DELETE") {
                if on_delete.is_some() {
                    return Err(self.err("multiple ON DELETE clauses specified for FOREIGN KEY"));
                }
                on_delete = Some(self.parse_fk_action()?);
            } else if self.eat_kw("UPDATE") {
                if on_update.is_some() {
                    return Err(self.err("multiple ON UPDATE clauses specified for FOREIGN KEY"));
                }
                on_update = Some(self.parse_fk_action()?);
            } else {
                return Err(self.err(format!(
                    "expected DELETE or UPDATE after ON in FOREIGN KEY, found {:?}",
                    self.peek()
                )));
            }
        }
        Ok(ParsedForeignKey {
            name,
            columns,
            parent_table,
            parent_columns,
            on_delete: on_delete.unwrap_or(ForeignKeyAction::NoAction),
            on_update: on_update.unwrap_or(ForeignKeyAction::NoAction),
        })
    }

    fn parse_fk_action(&mut self) -> Result<ForeignKeyAction> {
        if self.eat_kw("RESTRICT") {
            Ok(ForeignKeyAction::Restrict)
        } else if self.eat_kw("NO") {
            self.expect_kw("ACTION")?;
            Ok(ForeignKeyAction::NoAction)
        } else if self.eat_kw("CASCADE") {
            Ok(ForeignKeyAction::Cascade)
        } else if self.eat_kw("SET") {
            if self.eat_kw("NULL") {
                Ok(ForeignKeyAction::SetNull)
            } else if self.eat_kw("DEFAULT") {
                Err(Error::Unsupported {
                    message: "ON DELETE/UPDATE SET DEFAULT is not supported".to_owned(),
                })
            } else {
                Err(self.err(format!(
                    "expected NULL after SET in FOREIGN KEY action, found {:?}",
                    self.peek()
                )))
            }
        } else {
            Err(self.err(format!(
                "expected RESTRICT, NO ACTION, CASCADE, or SET NULL, found {:?}",
                self.peek()
            )))
        }
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        if self.eat_kw("INDEX") {
            let name = self.parse_ident()?;
            return Ok(Statement::Utility(Utility::DropIndex { name }));
        }
        if self.eat_kw("TABLE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropTable {
                name,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("VIEW") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_table_name()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropView {
                names,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropSchema {
                names,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_table_name()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropSequence {
                names,
                if_exists,
                cascade,
            }));
        }
        Err(Error::Unsupported {
            message: format!("DROP {:?} is not supported yet", self.peek()),
        })
    }

    #[inline(never)]
    fn parse_create_sequence(&mut self) -> Result<Statement> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_table_name()?;
        let options = self.parse_sequence_options(false)?;
        Ok(Statement::Utility(Utility::CreateSequence(
            CreateSequence {
                name,
                if_not_exists,
                options,
            },
        )))
    }

    #[inline(never)]
    fn parse_signed_i64(&mut self, label: &str) -> Result<i64> {
        let neg = self.consume_if(&Token::Minus);
        if !neg {
            let _ = self.consume_if(&Token::Plus);
        }
        match self.bump() {
            Some(Token::Int(v)) => {
                if neg {
                    if v == i64::MIN.unsigned_abs() {
                        Ok(i64::MIN)
                    } else {
                        i64::try_from(v)
                            .map(|n| -n)
                            .map_err(|_| self.err(format!("{label} out of BIGINT range")))
                    }
                } else {
                    i64::try_from(v).map_err(|_| self.err(format!("{label} out of BIGINT range")))
                }
            }
            other => Err(self.err(format!("expected integer for {label}, found {other:?}"))),
        }
    }

    #[inline(never)]
    fn parse_sequence_options(&mut self, allow_restart: bool) -> Result<SequenceOptions> {
        let mut opts = SequenceOptions::default();
        loop {
            if self.eat_kw("AS") {
                let dt = self.parse_data_type()?;
                let _ = rizzdb_core::SequenceDef::type_limits(dt)?;
                opts.data_type = Some(dt);
            } else if self.eat_kw("INCREMENT") {
                let _ = self.eat_kw("BY");
                opts.increment = Some(self.parse_signed_i64("INCREMENT")?);
            } else if self.eat_kw("MINVALUE") {
                opts.min_value = Some(Some(self.parse_signed_i64("MINVALUE")?));
            } else if self.eat_kw("NOMINVALUE") {
                opts.min_value = Some(None);
            } else if self.eat_kw("MAXVALUE") {
                opts.max_value = Some(Some(self.parse_signed_i64("MAXVALUE")?));
            } else if self.eat_kw("NOMAXVALUE") {
                opts.max_value = Some(None);
            } else if self.eat_kw("START") {
                let _ = self.eat_kw("WITH");
                opts.start_value = Some(self.parse_signed_i64("START")?);
            } else if allow_restart && self.eat_kw("RESTART") {
                let has_with = self.eat_kw("WITH");
                if has_with
                    || matches!(
                        self.peek(),
                        Some(Token::Int(_) | Token::Minus | Token::Plus)
                    )
                {
                    opts.restart = Some(Some(self.parse_signed_i64("RESTART")?));
                } else {
                    opts.restart = Some(None);
                }
            } else if self.eat_kw("CACHE") {
                opts.cache = Some(self.parse_signed_i64("CACHE")?);
            } else if self.eat_kw("CYCLE") {
                opts.cycle = Some(true);
            } else if self.eat_kw("NOCYCLE") {
                opts.cycle = Some(false);
            } else if self.eat_kw("NO") {
                if self.eat_kw("MINVALUE") {
                    opts.min_value = Some(None);
                } else if self.eat_kw("MAXVALUE") {
                    opts.max_value = Some(None);
                } else if self.eat_kw("CYCLE") {
                    opts.cycle = Some(false);
                } else {
                    return Err(self.err(format!(
                        "expected MINVALUE, MAXVALUE, or CYCLE after NO, found {:?}",
                        self.peek()
                    )));
                }
            } else if self.eat_kw("OWNED") {
                self.expect_kw("BY")?;
                if self.eat_kw("NONE") {
                    opts.owned_by = Some(None);
                } else {
                    let first = self.parse_ident()?;
                    self.expect(&Token::Dot)?;
                    let second = self.parse_ident()?;
                    if self.consume_if(&Token::Dot) {
                        let col = self.parse_ident()?;
                        let tbl = rizzdb_core::make_schema_key(&first, &second);
                        opts.owned_by = Some(Some((tbl, col)));
                    } else {
                        opts.owned_by = Some(Some((first, second)));
                    }
                }
            } else {
                break;
            }
        }
        Ok(opts)
    }

    fn parse_alter(&mut self) -> Result<Statement> {
        if self.eat_kw("SEQUENCE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
            let options = self.parse_sequence_options(true)?;
            return Ok(Statement::Utility(Utility::AlterSequence(AlterSequence {
                name,
                if_exists,
                options,
            })));
        }
        self.expect_kw("TABLE")?;
        let table = self.parse_table_name()?;
        if self.eat_kw("ADD") {
            let _ = self.eat_kw("COLUMN");
            let name = self.parse_ident()?;
            if let Some(Token::Ident(s)) = self.peek()
                && (s.eq_ignore_ascii_case("SERIAL")
                    || s.eq_ignore_ascii_case("BIGSERIAL")
                    || s.eq_ignore_ascii_case("SMALLSERIAL"))
            {
                return Err(Error::Unsupported {
                    message: format!(
                        "ALTER TABLE ADD COLUMN with {} is not supported; add an integer column with an explicit sequence instead",
                        s.to_ascii_uppercase()
                    ),
                });
            }
            let (data_type, type_bound) = self.parse_column_data_type_with_bound()?;
            let mut nullable = true;
            let mut default = Value::Null;
            loop {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    nullable = false;
                } else if self.eat_kw("NULL") {
                    nullable = true;
                } else if self.eat_kw("GENERATED") {
                    return Err(Error::Unsupported {
                        message:
                            "ALTER TABLE ADD COLUMN ... GENERATED AS IDENTITY is not supported"
                                .to_owned(),
                    });
                } else if self.eat_kw("DEFAULT") {
                    default = if let Some(dec) = self.try_take_decimal_text() {
                        match data_type.parse_decimal_literal(&dec)? {
                            Some(val) => val,
                            None => Value::float(self.parse_finite_f64(&dec)?),
                        }
                    } else {
                        self.parse_literal()?
                    };
                } else {
                    break;
                }
            }
            return Ok(Statement::Utility(Utility::AlterTable {
                table,
                op: AlterTableOp::AddColumn {
                    column: ColumnDef {
                        name,
                        data_type,
                        nullable,
                    },
                    default,
                    type_bound,
                },
            }));
        }
        if self.eat_kw("DROP") {
            let _ = self.eat_kw("COLUMN");
            let name = self.parse_ident()?;
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::AlterTable {
                table,
                op: AlterTableOp::DropColumn { name, cascade },
            }));
        }
        if self.eat_kw("RENAME") {
            let _ = self.eat_kw("COLUMN");
            let old_name = self.parse_ident()?;
            self.expect_kw("TO")?;
            let new_name = self.parse_ident()?;
            return Ok(Statement::Utility(Utility::AlterTable {
                table,
                op: AlterTableOp::RenameColumn { old_name, new_name },
            }));
        }
        Err(self.err(format!(
            "expected ADD, DROP, or RENAME after ALTER TABLE {table:?}, found {:?}",
            self.peek()
        )))
    }

    fn parse_truncate(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let table = self.parse_table_name()?;
        let mut restart_identity = false;
        if self.eat_kw("RESTART") {
            self.expect_kw("IDENTITY")?;
            restart_identity = true;
        } else if self.eat_kw("CONTINUE") {
            self.expect_kw("IDENTITY")?;
        }
        let cascade = if self.eat_kw("CASCADE") {
            true
        } else {
            let _ = self.eat_kw("RESTRICT");
            false
        };
        Ok(Statement::Utility(Utility::Truncate {
            table,
            restart_identity,
            cascade,
        }))
    }

    fn parse_compact(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let table = self.parse_table_name()?;
        Ok(Statement::Utility(Utility::CompactTable { table }))
    }

    fn parse_data_type(&mut self) -> Result<DataType> {
        self.parse_column_data_type_with_bound().map(|(dt, _)| dt)
    }

    fn parse_column_data_type_with_bound(&mut self) -> Result<(DataType, Option<ColumnTypeBound>)> {
        let (dt, bound) = self.parse_data_type_with_bound()?;
        let mut array_dims = 0usize;
        loop {
            if self.consume_if(&Token::LBracket) {
                // Accept optional dimension length like `INT[3]` (PostgreSQL ignores declared bounds).
                if matches!(self.peek(), Some(Token::Int(_))) {
                    self.pos += 1;
                }
                self.expect(&Token::RBracket)?;
                array_dims += 1;
            } else if self.eat_kw("ARRAY") {
                if self.consume_if(&Token::LBracket) {
                    if matches!(self.peek(), Some(Token::Int(_))) {
                        self.pos += 1;
                    }
                    self.expect(&Token::RBracket)?;
                }
                array_dims += 1;
            } else {
                break;
            }
            if array_dims > rizzdb_core::array::MAX_ARRAY_DIMS {
                return Err(Error::InvalidQuery {
                    message: "array dimensions exceed maximum (6)".to_owned(),
                });
            }
        }
        if array_dims > 0 {
            let arr_dt = DataType::array_of(dt)
                .ok_or_else(|| self.err(format!("cannot create array of type {dt:?}")))?;
            Ok((arr_dt, None))
        } else {
            Ok((dt, bound))
        }
    }

    fn parse_data_type_with_bound(&mut self) -> Result<(DataType, Option<ColumnTypeBound>)> {
        // Accept optional `pg_catalog.` schema qualifier before built-in type names (ADR-0057).
        if self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot) {
            self.pos += 2;
        }
        let name = self.parse_ident()?;
        // Multi-word standard PostgreSQL type spellings.
        if name.eq_ignore_ascii_case("DOUBLE") {
            let _ = self.eat_kw("PRECISION");
            return Ok((DataType::Float64, None));
        }
        if name.eq_ignore_ascii_case("CHARACTER") {
            let varying = self.eat_kw("VARYING");
            let len = self.parse_optional_type_len(if varying {
                "character varying"
            } else {
                "character"
            })?;
            let bound = if varying {
                len.map(ColumnTypeBound::Varchar)
            } else {
                Some(ColumnTypeBound::Char(len.unwrap_or(1)))
            };
            return Ok((DataType::Text, bound));
        }
        if name.eq_ignore_ascii_case("VARCHAR") {
            let len = self.parse_optional_type_len("character varying")?;
            return Ok((DataType::Text, len.map(ColumnTypeBound::Varchar)));
        }
        if name.eq_ignore_ascii_case("CHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok((
                DataType::Text,
                Some(ColumnTypeBound::Char(len.unwrap_or(1))),
            ));
        }
        if name.eq_ignore_ascii_case("BPCHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok((DataType::Text, len.map(ColumnTypeBound::Char)));
        }
        if name.eq_ignore_ascii_case("TIMESTAMP") {
            let _ = self.parse_optional_type_len("timestamp")?;
            let with_tz = if self.eat_kw("WITH") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                true
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                false
            } else {
                false
            };
            return Ok((
                if with_tz {
                    DataType::Timestamptz
                } else {
                    DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP is a core type")
                },
                None,
            ));
        }
        if name.eq_ignore_ascii_case("TIMESTAMPTZ") {
            let _ = self.parse_optional_type_len("timestamp")?;
            return Ok((DataType::Timestamptz, None));
        }
        if let Some(dt) = DataType::from_sql_name(&name) {
            return Ok((dt, None));
        }
        if name.eq_ignore_ascii_case("DECIMAL") || name.eq_ignore_ascii_case("NUMERIC") {
            if !self.consume_if(&Token::LParen) {
                return DataType::decimal(18, 6).map(|dt| (dt, None));
            }
            let parse_mod_int = |p: &mut Self, label: &str| -> Result<(bool, u64)> {
                let neg = p.consume_if(&Token::Minus);
                match p.bump() {
                    Some(Token::Int(v)) => Ok((neg, v)),
                    Some(Token::Decimal(s))
                        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        Ok((neg, u64::MAX))
                    }
                    other => Err(p.err(format!("expected {label}, found {other:?}"))),
                }
            };
            let (p_neg, p_mag) = parse_mod_int(self, "precision")?;
            let (s_neg, s_mag) = if self.consume_if(&Token::Comma) {
                parse_mod_int(self, "scale")?
            } else {
                (false, 0)
            };
            self.expect(&Token::RParen)?;
            let bad_param = || Error::InvalidParameterValue {
                message: format!(
                    "Decimal({}{p_mag}, {}{s_mag}): needs 1 ≤ p ≤ {} and s ≤ p",
                    if p_neg { "-" } else { "" },
                    if s_neg { "-" } else { "" },
                    rizzdb_core::types::MAX_DECIMAL_PRECISION
                ),
            };
            if p_neg || s_neg {
                return Err(bad_param());
            }
            let precision = u8::try_from(p_mag).map_err(|_| bad_param())?;
            let scale = u8::try_from(s_mag).map_err(|_| bad_param())?;
            return DataType::decimal(precision, scale).map(|dt| (dt, None));
        }
        Err(self.err(format!("unknown data type {name:?}")))
    }

    fn parse_optional_type_len(&mut self, type_label: &str) -> Result<Option<u32>> {
        if !self.consume_if(&Token::LParen) {
            return Ok(None);
        }
        let neg = self.consume_if(&Token::Minus);
        let mag = match self.bump() {
            Some(Token::Int(v)) => v,
            Some(Token::Decimal(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                u64::MAX
            }
            other => {
                return Err(self.err(format!("expected type length integer, found {other:?}")));
            }
        };
        self.expect(&Token::RParen)?;
        if type_label == "timestamp" {
            if neg || mag > 6 {
                return Err(Error::InvalidParameterValue {
                    message: format!(
                        "TIMESTAMP({}{mag}): precision must be 0..=6",
                        if neg { "-" } else { "" }
                    ),
                });
            }
            return Ok(Some(mag as u32));
        }
        let max_len = match type_label {
            "character" => rizzdb_core::MAX_CHAR_LEN,
            "character varying" => rizzdb_core::MAX_VARCHAR_LEN,
            _ => rizzdb_core::MAX_VARCHAR_LEN,
        };
        if neg || mag == 0 {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} must be at least 1 (got {}{mag})",
                    if neg { "-" } else { "" }
                ),
            });
        }
        if mag > u64::from(max_len) {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} cannot exceed {max_len} (got {mag})"
                ),
            });
        }
        Ok(Some(mag as u32))
    }

    fn parse_expr(&mut self) -> Result<SqlExpr> {
        self.enter_depth()?;
        let res = self.parse_or();
        self.depth -= 1;
        res
    }

    fn enter_depth(&mut self) -> Result<()> {
        self.depth += 1;
        Limit::ExprDepth.check(self.depth, || "expression nesting".into())?;
        self.bump_nodes(1)
    }

    fn bump_nodes(&mut self, n: usize) -> Result<()> {
        self.nodes = self.nodes.saturating_add(n);
        Limit::AstNodes.check(self.nodes, || "statement expression".into())
    }

    /// Records the AST height `h` of the expression just constructed and rejects any tree taller
    /// than [`Limit::TreeDepth`], preventing stack overflow during recursive walks and drops.
    fn check_height(&mut self, h: usize) -> Result<()> {
        Limit::TreeDepth.check(h, || "expression height".into())?;
        self.last_height = h;
        if h > self.select_max_height {
            self.select_max_height = h;
        }
        Ok(())
    }

    fn enter_chain_step(&mut self, operators: usize) -> Result<()> {
        Limit::ArithChain.check(operators, || "an arithmetic expression".into())?;
        self.bump_nodes(1)
    }

    fn parse_or(&mut self) -> Result<SqlExpr> {
        let mut parts = vec![self.parse_and()?];
        let mut max_h = self.last_height;
        while self.eat_kw("OR") {
            self.bump_nodes(1)?;
            parts.push(self.parse_and()?);
            max_h = max_h.max(self.last_height);
        }
        self.check_height(max_h + balanced_extra_depth(parts.len()))?;
        Ok(balanced(parts, &|a, b| {
            SqlExpr::Or(Box::new(a), Box::new(b))
        }))
    }

    fn parse_and(&mut self) -> Result<SqlExpr> {
        let mut parts = vec![self.parse_not()?];
        let mut max_h = self.last_height;
        while self.eat_kw("AND") {
            self.bump_nodes(1)?;
            parts.push(self.parse_not()?);
            max_h = max_h.max(self.last_height);
        }
        self.check_height(max_h + balanced_extra_depth(parts.len()))?;
        Ok(balanced(parts, &|a, b| {
            SqlExpr::And(Box::new(a), Box::new(b))
        }))
    }

    fn parse_not(&mut self) -> Result<SqlExpr> {
        if self.eat_kw("NOT") {
            self.enter_depth()?;
            let inner = self.parse_not();
            self.depth -= 1;
            let inner = inner?;
            self.check_height(self.last_height + 1)?;
            Ok(SqlExpr::Not(Box::new(inner)))
        } else {
            self.parse_cmp()
        }
    }

    fn parse_cmp(&mut self) -> Result<SqlExpr> {
        let lhs = self.parse_concat()?;
        let has_tail = match self.peek() {
            Some(
                Token::Eq
                | Token::Ne
                | Token::Lt
                | Token::Le
                | Token::Gt
                | Token::Ge
                | Token::Tilde
                | Token::NotTilde
                | Token::TildeStar
                | Token::NotTildeStar,
            ) => true,
            Some(Token::Ident(s)) => {
                s.eq_ignore_ascii_case("IS")
                    || s.eq_ignore_ascii_case("ISNULL")
                    || s.eq_ignore_ascii_case("NOTNULL")
                    || s.eq_ignore_ascii_case("NOT")
                    || s.eq_ignore_ascii_case("BETWEEN")
                    || s.eq_ignore_ascii_case("IN")
                    || s.eq_ignore_ascii_case("LIKE")
                    || s.eq_ignore_ascii_case("ILIKE")
                    || s.eq_ignore_ascii_case("OPERATOR")
            }
            _ => false,
        };
        if !has_tail {
            return Ok(lhs);
        }
        self.parse_cmp_tail(lhs)
    }

    #[inline(never)]
    fn parse_cmp_tail(&mut self, lhs: SqlExpr) -> Result<SqlExpr> {
        let lhs_h = self.last_height;
        if self.eat_kw("ISNULL") {
            self.bump_nodes(1)?;
            self.check_height(lhs_h + 1)?;
            return Ok(SqlExpr::IsNull(Box::new(lhs)));
        }
        if self.eat_kw("NOTNULL") {
            self.bump_nodes(1)?;
            self.check_height(lhs_h + 2)?;
            return Ok(SqlExpr::Not(Box::new(SqlExpr::IsNull(Box::new(lhs)))));
        }
        if self.eat_kw("IS") {
            let negated = self.eat_kw("NOT");
            if self.eat_kw("NULL") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1 + usize::from(negated))?;
                let is_null = SqlExpr::IsNull(Box::new(lhs));
                return Ok(if negated {
                    SqlExpr::Not(Box::new(is_null))
                } else {
                    is_null
                });
            }
            if self.eat_kw("TRUE") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "PG_IS_NOT_TRUE"
                    } else {
                        "PG_IS_TRUE"
                    }
                    .to_owned(),
                    args: vec![lhs],
                });
            }
            if self.eat_kw("FALSE") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "PG_IS_NOT_FALSE"
                    } else {
                        "PG_IS_FALSE"
                    }
                    .to_owned(),
                    args: vec![lhs],
                });
            }
            if self.eat_kw("UNKNOWN") {
                self.check_height(lhs_h + 1 + usize::from(negated))?;
                let is_null = SqlExpr::IsNull(Box::new(lhs));
                return Ok(if negated {
                    SqlExpr::Not(Box::new(is_null))
                } else {
                    is_null
                });
            }
            if self.eat_kw("DISTINCT") {
                self.expect_kw("FROM")?;
                let rhs = self.parse_concat()?;
                self.check_height(lhs_h.max(self.last_height) + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "IS_NOT_DISTINCT_FROM"
                    } else {
                        "IS_DISTINCT_FROM"
                    }
                    .to_owned(),
                    args: vec![lhs, rhs],
                });
            }
            return Err(self.err(format!(
                "expected NULL, TRUE, FALSE, UNKNOWN, or DISTINCT FROM after IS, found {:?}",
                self.peek()
            )));
        }
        // `[NOT] BETWEEN low AND high`, `[NOT] IN (e1, ...)`, `[NOT] LIKE|ILIKE pattern`
        if self.is_kw("NOT")
            && matches!(
                self.peek_next(),
                Some(Token::Ident(s))
                    if s.eq_ignore_ascii_case("BETWEEN")
                        || s.eq_ignore_ascii_case("IN")
                        || s.eq_ignore_ascii_case("LIKE")
                        || s.eq_ignore_ascii_case("ILIKE")
            )
        {
            self.pos += 1;
            if self.eat_kw("BETWEEN") {
                return self.parse_between(lhs, lhs_h, true);
            }
            if self.eat_kw("IN") {
                return self.parse_in_list(lhs, lhs_h, true);
            }
            if self.eat_kw("LIKE") {
                let pattern = self.parse_concat()?;
                let pat_h = self.last_height;
                return self.finish_like(lhs, lhs_h, pattern, pat_h, false, true);
            }
            if self.eat_kw("ILIKE") {
                let pattern = self.parse_concat()?;
                let pat_h = self.last_height;
                return self.finish_like(lhs, lhs_h, pattern, pat_h, true, true);
            }
            unreachable!("guarded by peek_next");
        }
        if self.eat_kw("BETWEEN") {
            return self.parse_between(lhs, lhs_h, false);
        }
        if self.eat_kw("IN") {
            return self.parse_in_list(lhs, lhs_h, false);
        }
        if self.eat_kw("LIKE") {
            let pattern = self.parse_concat()?;
            let pat_h = self.last_height;
            return self.finish_like(lhs, lhs_h, pattern, pat_h, false, false);
        }
        if self.eat_kw("ILIKE") {
            let pattern = self.parse_concat()?;
            let pat_h = self.last_height;
            return self.finish_like(lhs, lhs_h, pattern, pat_h, true, false);
        }
        // PostgreSQL schema-qualified operator syntax: `expr OPERATOR(pg_catalog.~) pattern`.
        if self.eat_kw("OPERATOR") {
            self.expect(&Token::LParen)?;
            if self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot) {
                self.pos += 2;
            }
            let op_tok = self.bump();
            self.expect(&Token::RParen)?;
            let rhs = self.parse_concat()?;
            let extra = if matches!(op_tok, Some(Token::NotTilde | Token::NotTildeStar)) {
                2
            } else {
                1
            };
            self.check_height(lhs_h.max(self.last_height) + extra)?;
            return self.build_pg_operator(lhs, op_tok, rhs);
        }
        if matches!(
            self.peek(),
            Some(Token::Tilde | Token::NotTilde | Token::TildeStar | Token::NotTildeStar)
        ) {
            let op_tok = self.bump();
            let rhs = self.parse_concat()?;
            let extra = if matches!(op_tok, Some(Token::NotTilde | Token::NotTildeStar)) {
                2
            } else {
                1
            };
            self.check_height(lhs_h.max(self.last_height) + extra)?;
            return self.build_pg_operator(lhs, op_tok, rhs);
        }
        let op = match self.peek() {
            Some(Token::Eq) => Some(CmpOp::Eq),
            Some(Token::Ne) => Some(CmpOp::Ne),
            Some(Token::Lt) => Some(CmpOp::Lt),
            Some(Token::Le) => Some(CmpOp::Le),
            Some(Token::Gt) => Some(CmpOp::Gt),
            Some(Token::Ge) => Some(CmpOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            if (self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL"))
                && self.peek_next() == Some(&Token::LParen)
            {
                let is_all = self.eat_kw("ALL");
                if !is_all {
                    let _ = self.bump(); // ANY or SOME
                }
                return self.parse_quantified_cmp(lhs, lhs_h, op, is_all);
            }
            let rhs = self.parse_concat()?;
            self.check_height(lhs_h.max(self.last_height) + 1)?;
            Ok(SqlExpr::Cmp(op, Box::new(lhs), Box::new(rhs)))
        } else {
            self.last_height = lhs_h;
            Ok(lhs)
        }
    }

    fn finish_like(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        pattern: SqlExpr,
        pat_h: usize,
        case_insensitive: bool,
        negated: bool,
    ) -> Result<SqlExpr> {
        let mut max_h = lhs_h.max(pat_h);
        if self.eat_kw("ESCAPE") {
            let esc = self.parse_concat()?;
            max_h = max_h.max(self.last_height);
            self.check_height(max_h + 1 + usize::from(negated))?;
            let func = SqlExpr::Func {
                name: if case_insensitive {
                    "PG_ILIKE_ESCAPE"
                } else {
                    "PG_LIKE_ESCAPE"
                }
                .to_owned(),
                args: vec![lhs, pattern, esc],
            };
            return Ok(if negated {
                SqlExpr::Not(Box::new(func))
            } else {
                func
            });
        }
        let plain_literal = matches!(
            &pattern,
            SqlExpr::Literal(Value::Text(s)) if !s.contains('\\')
        );
        if !plain_literal {
            self.check_height(max_h + 1 + usize::from(negated))?;
            let func = SqlExpr::Func {
                name: if case_insensitive {
                    "PG_ILIKE_ESCAPE"
                } else {
                    "PG_LIKE_ESCAPE"
                }
                .to_owned(),
                args: vec![lhs, pattern, SqlExpr::Literal(Value::text("\\"))],
            };
            return Ok(if negated {
                SqlExpr::Not(Box::new(func))
            } else {
                func
            });
        }
        if case_insensitive {
            self.check_height(max_h + 2)?;
            Ok(SqlExpr::Like {
                expr: Box::new(SqlExpr::Func {
                    name: "LOWER".to_owned(),
                    args: vec![lhs],
                }),
                pattern: Box::new(SqlExpr::Func {
                    name: "LOWER".to_owned(),
                    args: vec![pattern],
                }),
                negated,
            })
        } else {
            self.check_height(max_h + 1)?;
            Ok(SqlExpr::Like {
                expr: Box::new(lhs),
                pattern: Box::new(pattern),
                negated,
            })
        }
    }

    fn build_pg_operator(
        &self,
        lhs: SqlExpr,
        op_tok: Option<Token>,
        rhs: SqlExpr,
    ) -> Result<SqlExpr> {
        match op_tok {
            Some(Token::Tilde) => Ok(SqlExpr::Func {
                name: "PG_REGEX_MATCH".to_owned(),
                args: vec![lhs, rhs],
            }),
            Some(Token::NotTilde) => Ok(SqlExpr::Not(Box::new(SqlExpr::Func {
                name: "PG_REGEX_MATCH".to_owned(),
                args: vec![lhs, rhs],
            }))),
            Some(Token::TildeStar) => Ok(SqlExpr::Func {
                name: "PG_REGEX_IMATCH".to_owned(),
                args: vec![lhs, rhs],
            }),
            Some(Token::NotTildeStar) => Ok(SqlExpr::Not(Box::new(SqlExpr::Func {
                name: "PG_REGEX_IMATCH".to_owned(),
                args: vec![lhs, rhs],
            }))),
            Some(Token::Eq) => Ok(SqlExpr::Cmp(CmpOp::Eq, Box::new(lhs), Box::new(rhs))),
            Some(Token::Ne) => Ok(SqlExpr::Cmp(CmpOp::Ne, Box::new(lhs), Box::new(rhs))),
            Some(Token::Lt) => Ok(SqlExpr::Cmp(CmpOp::Lt, Box::new(lhs), Box::new(rhs))),
            Some(Token::Le) => Ok(SqlExpr::Cmp(CmpOp::Le, Box::new(lhs), Box::new(rhs))),
            Some(Token::Gt) => Ok(SqlExpr::Cmp(CmpOp::Gt, Box::new(lhs), Box::new(rhs))),
            Some(Token::Ge) => Ok(SqlExpr::Cmp(CmpOp::Ge, Box::new(lhs), Box::new(rhs))),
            other => Err(self.err(format!("unsupported OPERATOR({other:?})"))),
        }
    }

    fn parse_quantified_cmp(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        op: CmpOp,
        is_all: bool,
    ) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        if self.is_kw("SELECT") || self.is_kw("WITH") {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            self.check_height(lhs_h.max(self.last_height).saturating_add(1))?;
            if op == CmpOp::Eq && !is_all {
                return Ok(SqlExpr::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(sub),
                    negated: false,
                });
            }
            if op == CmpOp::Ne && is_all {
                return Ok(SqlExpr::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(sub),
                    negated: true,
                });
            }
            return Err(self.err("only = ANY(subquery) and <> ALL(subquery) are supported"));
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LBracket) {
            self.pos += 1;
            self.expect(&Token::LBracket)?;
            let mut elems = Vec::new();
            let mut max_h = lhs_h;
            if self.peek() != Some(&Token::RBracket) {
                loop {
                    let elem = self.parse_expr()?;
                    max_h = max_h.max(self.last_height);
                    self.bump_nodes(1)?;
                    elems.push(elem);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RBracket)?;
            // Apply optional `::type[]` cast(s) on the ARRAY literal to every element so
            // element coercion and validation match PostgreSQL (`1 = ANY(ARRAY[1.4, 2.6]::int[])`).
            let mut cast_chain = 0usize;
            while self.consume_if(&Token::DoubleColon) {
                cast_chain += 1;
                self.enter_chain_step(cast_chain)?;
                let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
                    && self.peek_next() != Some(&Token::LParen))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s))
                                if s.eq_ignore_ascii_case("NUMERIC")
                                    || s.eq_ignore_ascii_case("DECIMAL")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
                let (elem_dt, elem_bound) = self.parse_data_type_with_bound()?;
                if self.consume_if(&Token::LBracket) {
                    self.expect(&Token::RBracket)?;
                } else {
                    return Err(
                        self.err("ANY/ALL array cast requires an array target type (`type[]`)")
                    );
                }
                max_h += 1;
                self.check_height(max_h)?;
                self.bump_nodes(elems.len())?;
                let elem_target = if is_bare_numeric {
                    rizzdb_core::CastTarget::UnboundedNumeric
                } else {
                    rizzdb_core::CastTarget::scalar_bounded(elem_dt, elem_bound)
                };
                elems = elems
                    .into_iter()
                    .map(|e| apply_cast_target(e, elem_target.clone()))
                    .collect();
            }
            self.expect(&Token::RParen)?;
            if elems.is_empty() {
                self.bump_nodes(2)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if is_all {
                        "PG_CMP_ALL_ARRAY"
                    } else {
                        "PG_CMP_ANY_ARRAY"
                    }
                    .to_owned(),
                    args: vec![
                        SqlExpr::Literal(Value::text(cmp_op_tag(op))),
                        lhs,
                        SqlExpr::Literal(Value::text("{}")),
                    ],
                });
            }
            if is_leaf_expr(&lhs) {
                self.bump_nodes(elems.len())?;
                self.check_height(max_h + 1 + balanced_extra_depth(elems.len()))?;
                let items: Vec<SqlExpr> = elems
                    .into_iter()
                    .map(|elem| SqlExpr::Cmp(op, Box::new(lhs.clone()), Box::new(elem)))
                    .collect();
                return Ok(if is_all {
                    balanced(items, &|a, b| SqlExpr::And(Box::new(a), Box::new(b)))
                } else {
                    balanced(items, &|a, b| SqlExpr::Or(Box::new(a), Box::new(b)))
                });
            }
            self.check_height(max_h + 1)?;
            let mut args = Vec::with_capacity(elems.len() + 2);
            args.push(SqlExpr::Literal(Value::text(cmp_op_tag(op))));
            args.push(lhs);
            args.extend(elems);
            return Ok(SqlExpr::Func {
                name: if is_all {
                    "PG_CMP_ALL_LIST"
                } else {
                    "PG_CMP_ANY_LIST"
                }
                .to_owned(),
                args,
            });
        }
        let rhs = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.check_height(lhs_h.max(self.last_height) + 1)?;
        Ok(SqlExpr::Func {
            name: if is_all {
                "PG_CMP_ALL_ARRAY"
            } else {
                "PG_CMP_ANY_ARRAY"
            }
            .to_owned(),
            args: vec![SqlExpr::Literal(Value::text(cmp_op_tag(op))), lhs, rhs],
        })
    }

    fn parse_between(&mut self, lhs: SqlExpr, lhs_h: usize, negated: bool) -> Result<SqlExpr> {
        let low = self.parse_concat()?;
        let low_h = self.last_height;
        self.expect_kw("AND")?;
        let high = self.parse_concat()?;
        let max_h = lhs_h.max(low_h).max(self.last_height);
        let pred = if is_leaf_expr(&lhs) {
            self.bump_nodes(3)?;
            self.check_height(max_h + 2 + usize::from(negated))?;
            SqlExpr::And(
                Box::new(SqlExpr::Cmp(
                    CmpOp::Ge,
                    Box::new(lhs.clone()),
                    Box::new(low),
                )),
                Box::new(SqlExpr::Cmp(CmpOp::Le, Box::new(lhs), Box::new(high))),
            )
        } else {
            self.bump_nodes(1)?;
            self.check_height(max_h + 1 + usize::from(negated))?;
            SqlExpr::Func {
                name: "PG_BETWEEN".to_owned(),
                args: vec![lhs, low, high],
            }
        };
        Ok(if negated {
            SqlExpr::Not(Box::new(pred))
        } else {
            pred
        })
    }

    fn parse_in_list(&mut self, lhs: SqlExpr, lhs_h: usize, negated: bool) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        if self.is_kw("SELECT") || self.is_kw("WITH") {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            self.check_height(lhs_h.max(self.last_height).saturating_add(1))?;
            return Ok(SqlExpr::InSubquery {
                expr: Box::new(lhs),
                subquery: Box::new(sub),
                negated,
            });
        }
        if self.peek() == Some(&Token::RParen) {
            return Err(self.err("empty IN (...) list is not supported"));
        }
        let mut elems = Vec::new();
        let mut max_h = lhs_h;
        loop {
            let item = self.parse_concat()?;
            max_h = max_h.max(self.last_height);
            self.bump_nodes(1)?;
            elems.push(item);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let expr = if is_leaf_expr(&lhs) {
            self.bump_nodes(elems.len())?;
            self.check_height(
                max_h + 1 + balanced_extra_depth(elems.len()) + usize::from(negated),
            )?;
            let items: Vec<SqlExpr> = elems
                .into_iter()
                .map(|item| SqlExpr::Cmp(CmpOp::Eq, Box::new(lhs.clone()), Box::new(item)))
                .collect();
            balanced(items, &|a, b| SqlExpr::Or(Box::new(a), Box::new(b)))
        } else {
            self.check_height(max_h + 1 + usize::from(negated))?;
            let mut args = Vec::with_capacity(elems.len() + 1);
            args.push(lhs);
            args.extend(elems);
            SqlExpr::Func {
                name: "PG_IN_LIST".to_owned(),
                args,
            }
        };
        Ok(if negated {
            SqlExpr::Not(Box::new(expr))
        } else {
            expr
        })
    }

    fn parse_concat(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_additive()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        while self.consume_if(&Token::Concat) {
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_additive()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::Func {
                name: "CONCAT_OP".to_owned(),
                args: vec![lhs, rhs],
            };
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    fn parse_additive(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_multiplicative()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => Some(SqlArithOp::Add),
                Some(Token::Minus) => Some(SqlArithOp::Sub),
                _ => None,
            };
            let Some(op) = op else {
                break;
            };
            self.pos += 1;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_multiplicative()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::BinOp(op, Box::new(lhs), Box::new(rhs));
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    fn parse_multiplicative(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_unary()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => Some(SqlArithOp::Mul),
                Some(Token::Slash) => Some(SqlArithOp::Div),
                Some(Token::Percent) => Some(SqlArithOp::Mod),
                _ => None,
            };
            let Some(op) = op else {
                break;
            };
            self.pos += 1;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_unary()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::BinOp(op, Box::new(lhs), Box::new(rhs));
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<SqlExpr> {
        if self.peek() == Some(&Token::Minus)
            && !matches!(
                self.peek_next(),
                Some(Token::Int(_) | Token::Float(_) | Token::Decimal(_))
            )
        {
            self.pos += 1;
            self.enter_depth()?;
            let inner = self.parse_unary();
            self.depth -= 1;
            let inner = inner?;
            self.check_height(self.last_height + 1)?;
            return Ok(SqlExpr::Neg(Box::new(inner)));
        }
        self.parse_postfix()
    }

    fn is_bare_numeric_at(&self, pos: usize) -> Option<usize> {
        let is_num_tok = |t: Option<&Token>| {
            matches!(
                t,
                Some(Token::Ident(s))
                    if s.eq_ignore_ascii_case("NUMERIC") || s.eq_ignore_ascii_case("DECIMAL")
            )
        };
        if is_num_tok(self.tokens.get(pos))
            && !matches!(
                self.tokens.get(pos + 1),
                Some(Token::LParen | Token::LBracket)
            )
        {
            return Some(pos + 1);
        }
        if matches!(
            self.tokens.get(pos),
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("PG_CATALOG")
        ) && self.tokens.get(pos + 1) == Some(&Token::Dot)
            && is_num_tok(self.tokens.get(pos + 2))
            && !matches!(
                self.tokens.get(pos + 3),
                Some(Token::LParen | Token::LBracket)
            )
        {
            return Some(pos + 3);
        }
        None
    }

    #[inline(never)]
    fn try_parse_decimal_postfix_cast(&mut self) -> Result<Option<SqlExpr>> {
        let start_pos = self.pos;
        let dec_candidate = if self.consume_if(&Token::LParen) {
            match self.try_take_decimal_text() {
                Some(dec) if self.consume_if(&Token::RParen) => Some(dec),
                _ => {
                    self.pos = start_pos;
                    None
                }
            }
        } else {
            self.try_take_decimal_text()
        };
        let Some(dec) = dec_candidate else {
            return Ok(None);
        };
        if self.peek() != Some(&Token::DoubleColon) {
            self.pos = start_pos;
            return Ok(None);
        }
        let save = self.pos;
        self.pos += 1;
        if let Some(after_num) = self.is_bare_numeric_at(self.pos) {
            self.pos = after_num;
            self.last_height = 1;
            return Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)));
        }
        let data_type = self.parse_data_type()?;
        if self.peek() == Some(&Token::LBracket) {
            self.pos = save;
            self.last_height = 1;
            return Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)));
        }
        if let Some(val) = data_type.parse_decimal_literal(&dec)? {
            self.last_height = 1;
            Ok(Some(SqlExpr::Literal(val)))
        } else if data_type == DataType::Float64 {
            self.last_height = 1;
            Ok(Some(SqlExpr::Literal(Value::float(
                self.parse_finite_f64(&dec)?,
            ))))
        } else {
            self.pos = save;
            self.last_height = 1;
            Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)))
        }
    }

    fn parse_postfix(&mut self) -> Result<SqlExpr> {
        let lhs = if matches!(
            self.peek(),
            Some(Token::LParen | Token::Decimal(_) | Token::Minus)
        ) {
            match self.try_parse_decimal_postfix_cast()? {
                Some(expr) => expr,
                None => self.parse_primary()?,
            }
        } else {
            self.parse_primary()?
        };
        if !matches!(
            self.peek(),
            Some(Token::Arrow | Token::ArrowText | Token::DoubleColon | Token::LBracket)
        ) && !self.is_kw("COLLATE")
        {
            return Ok(lhs);
        }
        self.parse_postfix_tail(lhs)
    }

    #[inline(never)]
    fn parse_json_key(&mut self) -> Result<SqlExpr> {
        if self.consume_if(&Token::Minus) {
            let expr = self.parse_primary()?;
            self.check_height(self.last_height + 1)?;
            return Ok(SqlExpr::Neg(Box::new(expr)));
        }
        let _ = self.consume_if(&Token::Plus);
        self.parse_primary()
    }

    #[inline(never)]
    fn parse_position(&mut self) -> Result<SqlExpr> {
        self.enter_depth()?;
        let res = (|| {
            self.pos += 2; // consume POSITION and '('
            let sub = self.parse_concat()?;
            let sub_h = self.last_height;
            self.expect_kw("IN")?;
            let haystack = self.parse_expr()?;
            let h = sub_h.max(self.last_height) + 1;
            self.expect(&Token::RParen)?;
            self.check_height(h)?;
            Ok(SqlExpr::Func {
                name: "POSITION".to_owned(),
                args: vec![sub, haystack],
            })
        })();
        self.depth -= 1;
        res
    }

    #[inline(never)]
    fn parse_postfix_tail(&mut self, mut lhs: SqlExpr) -> Result<SqlExpr> {
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            if self.consume_if(&Token::Arrow) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let key = self.parse_json_key()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                lhs = fuse_json_step(lhs, key, false);
            } else if self.consume_if(&Token::ArrowText) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let key = self.parse_json_key()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                lhs = fuse_json_step(lhs, key, true);
            } else if self.consume_if(&Token::DoubleColon) {
                chain += 1;
                self.enter_chain_step(chain)?;
                lhs_h += 1;
                self.check_height(lhs_h)?;
                let is_regclass = (self.is_kw("REGCLASS")
                    && self.peek_next() != Some(&Token::LBracket))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGCLASS")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LBracket));
                let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
                    && self.peek_next() != Some(&Token::LParen))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s))
                                if s.eq_ignore_ascii_case("NUMERIC")
                                    || s.eq_ignore_ascii_case("DECIMAL")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
                if is_regclass {
                    let _ = self.parse_data_type()?;
                    lhs = SqlExpr::Func {
                        name: "PG_REGCLASS".to_owned(),
                        args: vec![lhs],
                    };
                } else {
                    let (data_type, bound) = self.parse_data_type_with_bound()?;
                    let mut array_dims = 0usize;
                    while self.consume_if(&Token::LBracket) {
                        self.expect(&Token::RBracket)?;
                        array_dims += 1;
                        if array_dims > 6 {
                            return Err(Error::InvalidQuery {
                                message: "array dimensions exceed maximum (6)".to_owned(),
                            });
                        }
                        self.bump_nodes(1)?;
                    }
                    let base = if is_bare_numeric {
                        rizzdb_core::CastTarget::UnboundedNumeric
                    } else {
                        rizzdb_core::CastTarget::scalar_bounded(data_type, bound)
                    };
                    let target = base.with_array_dims(array_dims);
                    if array_dims > 0
                        && let SqlExpr::Func { name, .. } = &lhs
                        && name == "PG_ARRAY"
                    {
                        self.bump_nodes(count_array_cast_leaves(&lhs, array_dims))?;
                    }
                    lhs = apply_cast_target(lhs, target);
                }
            } else if self.consume_if(&Token::LBracket) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let idx = self.parse_expr()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                self.expect(&Token::RBracket)?;
                lhs = SqlExpr::Func {
                    name: "PG_ARRAY_INDEX".to_owned(),
                    args: vec![lhs, idx],
                };
            } else if self.eat_kw("COLLATE") {
                chain += 1;
                self.enter_chain_step(chain)?;
                let _ = self.parse_ident()?;
                if self.consume_if(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
            } else {
                break;
            }
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    #[inline(never)]
    fn parse_case(&mut self) -> Result<SqlExpr> {
        self.enter_depth()?;
        let res = (|| {
            let mut max_h = 0usize;
            let operand = if self.is_kw("WHEN") {
                None
            } else {
                let op = self.parse_expr()?;
                max_h = max_h.max(self.last_height);
                Some(Box::new(op))
            };
            let mut branches = Vec::new();
            while self.eat_kw("WHEN") {
                let cond = self.parse_expr()?;
                max_h = max_h.max(self.last_height);
                self.expect_kw("THEN")?;
                let val = self.parse_expr()?;
                max_h = max_h.max(self.last_height);
                branches.push((cond, val));
            }
            if branches.is_empty() {
                return Err(self.err("CASE requires at least one WHEN ... THEN branch"));
            }
            let else_expr = if self.eat_kw("ELSE") {
                let el = self.parse_expr()?;
                max_h = max_h.max(self.last_height);
                Some(Box::new(el))
            } else {
                None
            };
            self.expect_kw("END")?;
            self.check_height(max_h + 1)?;
            Ok(SqlExpr::Case {
                operand,
                branches,
                else_expr,
            })
        })();
        self.depth -= 1;
        res
    }

    #[inline(never)]
    fn parse_paren_subquery(&mut self) -> Result<SqlExpr> {
        let sub = self.parse_select_boxed()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::ScalarSubquery(sub))
    }

    #[inline(never)]
    fn parse_exists_expr(&mut self) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        let sub = self.parse_select_boxed()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::Exists {
            subquery: sub,
            negated: false,
        })
    }

    #[inline(never)]
    fn parse_array_literal_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume ARRAY and '['
        let mut args = Vec::new();
        let mut max_h = 0usize;
        if self.peek() != Some(&Token::RBracket) {
            loop {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RBracket)?;
        self.check_height(max_h + 1)?;
        Ok(SqlExpr::Func {
            name: "PG_ARRAY".to_owned(),
            args,
        })
    }

    #[inline(never)]
    fn parse_array_subquery_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume ARRAY and '('
        let sub = self.parse_select()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::ArraySubquery(Box::new(sub)))
    }

    #[inline(never)]
    fn parse_match_against_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume MATCH and '('
        let mut args = Vec::new();
        loop {
            args.push(SqlExpr::Column(self.parse_col_ref()?));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        self.expect_kw("AGAINST")?;
        self.expect(&Token::LParen)?;
        let query_expr = self.parse_expr()?;
        let h = self.last_height.max(1) + 1;
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        args.push(query_expr);
        Ok(SqlExpr::Func {
            name: "FTS_MATCH_COLS".to_owned(),
            args,
        })
    }

    #[inline(never)]
    fn parse_cast_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2;
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && self.eat_kw("AS")
        {
            if let Some(after_num) = self.is_bare_numeric_at(self.pos)
                && self.tokens.get(after_num) == Some(&Token::RParen)
            {
                self.pos = after_num + 1;
                self.last_height = 1;
                return Ok(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?));
            }
            let (data_type, bound) = self.parse_data_type_with_bound()?;
            if self.peek() == Some(&Token::LBracket) {
                self.pos = save;
            } else {
                self.expect(&Token::RParen)?;
                if let Some(val) = data_type.parse_decimal_literal(&dec)? {
                    self.last_height = 1;
                    return Ok(SqlExpr::Literal(val));
                }
                if data_type == DataType::Float64 {
                    self.last_height = 1;
                    return Ok(SqlExpr::Literal(Value::float(self.parse_finite_f64(&dec)?)));
                }
                self.last_height = 2;
                return Ok(SqlExpr::Cast {
                    expr: Box::new(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)),
                    target: rizzdb_core::CastTarget::scalar_bounded(data_type, bound),
                });
            }
        }
        self.pos = save;
        let expr = self.parse_expr()?;
        let h = self.last_height + 1;
        self.expect_kw("AS")?;
        let is_regclass = self.is_kw("REGCLASS")
            || (self.is_kw("PG_CATALOG")
                && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGCLASS")
                ));
        let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
            && self.peek_next() != Some(&Token::LParen))
            || (self.is_kw("PG_CATALOG")
                && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Ident(s))
                        if s.eq_ignore_ascii_case("NUMERIC") || s.eq_ignore_ascii_case("DECIMAL")
                )
                && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
        let (data_type, bound) = self.parse_data_type_with_bound()?;
        let mut array_dims = 0usize;
        while self.consume_if(&Token::LBracket) {
            self.expect(&Token::RBracket)?;
            array_dims += 1;
            if array_dims > 6 {
                return Err(Error::InvalidQuery {
                    message: "array dimensions exceed maximum (6)".to_owned(),
                });
            }
            self.bump_nodes(1)?;
        }
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        if is_regclass && array_dims == 0 {
            return Ok(SqlExpr::Func {
                name: "PG_REGCLASS".to_owned(),
                args: vec![expr],
            });
        }
        let base = if is_bare_numeric {
            rizzdb_core::CastTarget::UnboundedNumeric
        } else {
            rizzdb_core::CastTarget::scalar_bounded(data_type, bound)
        };
        let target = base.with_array_dims(array_dims);
        if array_dims > 0
            && let SqlExpr::Func { name, .. } = &expr
            && name == "PG_ARRAY"
        {
            self.bump_nodes(count_array_cast_leaves(&expr, array_dims))?;
        }
        Ok(apply_cast_target(expr, target))
    }

    #[inline(never)]
    fn parse_extract_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2;
        let field = self.parse_ident()?;
        self.expect_kw("FROM")?;
        let source = self.parse_expr()?;
        let h = self.last_height.max(1) + 1;
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        Ok(SqlExpr::Func {
            name: "EXTRACT".to_owned(),
            args: vec![SqlExpr::Literal(Value::text(&field)), source],
        })
    }

    #[inline(never)]
    fn parse_call_expr(&mut self, name: String) -> Result<SqlExpr> {
        if let Some(base_func) = parse_agg_func_name(&name) {
            self.pos += 2; // consume func name and '('
            let distinct = self.eat_kw("DISTINCT");
            let func = if distinct {
                base_func.distinct()
            } else {
                base_func
            };
            let (arg, delim, mut h) = if func == AggFunc::Count && self.consume_if(&Token::Star) {
                (None, None, 1)
            } else if matches!(base_func, AggFunc::StringAgg) {
                let val_expr = self.parse_expr()?;
                let mut mh = self.last_height;
                self.expect(&Token::Comma)?;
                let delim_expr = self.parse_expr()?;
                mh = mh.max(self.last_height);
                (Some(Box::new(val_expr)), Some(Box::new(delim_expr)), mh + 1)
            } else {
                let e = self.parse_expr()?;
                (Some(Box::new(e)), None, self.last_height + 1)
            };
            let order_by = if self.eat_kw("ORDER") {
                self.expect_kw("BY")?;
                let mut obs = Vec::new();
                loop {
                    let oe = self.parse_expr()?;
                    h = h.max(self.last_height + 1);
                    let is_desc = if self.eat_kw("DESC") {
                        true
                    } else {
                        let _ = self.eat_kw("ASC");
                        false
                    };
                    let nulls_first = if self.eat_kw("NULLS") {
                        if self.eat_kw("FIRST") {
                            true
                        } else if self.eat_kw("LAST") {
                            false
                        } else {
                            return Err(self.err("expected FIRST or LAST after NULLS"));
                        }
                    } else {
                        is_desc
                    };
                    obs.push((oe, Order::new(is_desc, nulls_first)));
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                Some(Box::new(obs))
            } else {
                None
            };
            self.expect(&Token::RParen)?;
            let filter = self.parse_optional_filter(&mut h)?;
            if self.eat_kw("OVER") {
                if order_by.is_some() {
                    return Err(
                        self.err("aggregate ORDER BY is not supported with OVER window clause")
                    );
                }
                let over = self.parse_window_over(&mut h)?;
                self.check_height(h)?;
                let mut args = Vec::new();
                if let Some(a) = arg {
                    args.push(*a);
                }
                if let Some(d) = delim {
                    args.push(*d);
                }
                return Ok(SqlExpr::Window(Box::new(SqlWindowCall {
                    func_name: name.to_ascii_uppercase(),
                    distinct,
                    args,
                    filter,
                    over,
                })));
            }
            self.check_height(h)?;
            return Ok(SqlExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
            });
        }
        self.pos += 2; // consume func name and '('
        let upper = name.to_ascii_uppercase();
        let mut args = Vec::new();
        let mut max_h = 0usize;
        if self.peek() != Some(&Token::RParen) {
            loop {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        let mut h = max_h + 1;
        let filter = self.parse_optional_filter(&mut h)?;
        if self.eat_kw("OVER") {
            let over = self.parse_window_over(&mut h)?;
            self.check_height(h)?;
            return Ok(SqlExpr::Window(Box::new(SqlWindowCall {
                func_name: upper,
                distinct: false,
                args,
                filter,
                over,
            })));
        }
        if filter.is_some() {
            return Err(self.err(format!(
                "FILTER is only supported on aggregate functions, not {upper}"
            )));
        }
        self.check_height(h)?;
        Ok(SqlExpr::Func { name: upper, args })
    }

    fn parse_optional_filter(&mut self, max_h: &mut usize) -> Result<Option<Box<SqlExpr>>> {
        if !self.eat_kw("FILTER") {
            return Ok(None);
        }
        self.expect(&Token::LParen)?;
        self.expect_kw("WHERE")?;
        let pred = self.parse_expr()?;
        *max_h = (*max_h).max(self.last_height + 1);
        self.expect(&Token::RParen)?;
        Ok(Some(Box::new(pred)))
    }

    fn parse_window_over(&mut self, max_h: &mut usize) -> Result<SqlWindowOver> {
        if self.consume_if(&Token::LParen) {
            let spec = self.parse_window_spec_height(max_h)?;
            self.expect(&Token::RParen)?;
            Ok(SqlWindowOver::Inline(Box::new(spec)))
        } else {
            let wname = self.parse_ident()?;
            Ok(SqlWindowOver::Named(wname))
        }
    }

    #[inline(never)]
    fn parse_window_clause(&mut self) -> Result<Vec<(String, SqlWindowSpec)>> {
        let mut windows = Vec::new();
        loop {
            Limit::Windows.check(windows.len() + 1, || "WINDOW clause".into())?;
            self.bump_nodes(1)?;
            let wname = self.parse_ident()?;
            self.expect_kw("AS")?;
            self.expect(&Token::LParen)?;
            let spec = self.parse_window_spec()?;
            self.expect(&Token::RParen)?;
            windows.push((wname, spec));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(windows)
    }

    #[inline(never)]
    fn parse_window_spec(&mut self) -> Result<SqlWindowSpec> {
        let mut h = 1usize;
        let spec = self.parse_window_spec_height(&mut h)?;
        self.check_height(h)?;
        Ok(spec)
    }

    fn parse_window_spec_height(&mut self, max_h: &mut usize) -> Result<SqlWindowSpec> {
        let base_window = if matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
            && !self.is_kw("PARTITION")
            && !self.is_kw("ORDER")
            && !self.is_kw("ROWS")
            && !self.is_kw("RANGE")
            && !self.is_kw("GROUPS")
        {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let mut partition_by = Vec::new();
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                let e = self.parse_expr()?;
                *max_h = (*max_h).max(self.last_height + 1);
                partition_by.push(e);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let e = self.parse_expr()?;
                *max_h = (*max_h).max(self.last_height + 1);
                let is_desc = if self.eat_kw("DESC") {
                    true
                } else {
                    let _ = self.eat_kw("ASC");
                    false
                };
                let nulls_first = if self.eat_kw("NULLS") {
                    if self.eat_kw("FIRST") {
                        true
                    } else if self.eat_kw("LAST") {
                        false
                    } else {
                        return Err(self.err("expected FIRST or LAST after NULLS"));
                    }
                } else {
                    is_desc
                };
                order_by.push((e, Order::new(is_desc, nulls_first)));
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        let frame = if self.eat_kw("ROWS") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Rows, max_h)?)
        } else if self.eat_kw("RANGE") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Range, max_h)?)
        } else if self.eat_kw("GROUPS") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Groups, max_h)?)
        } else {
            None
        };
        Ok(SqlWindowSpec {
            base_window,
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_window_frame(
        &mut self,
        units: crate::ir::WindowFrameUnits,
        max_h: &mut usize,
    ) -> Result<SqlWindowFrame> {
        let (start, end) = if self.eat_kw("BETWEEN") {
            let start = self.parse_window_frame_bound(max_h)?;
            self.expect_kw("AND")?;
            let end = self.parse_window_frame_bound(max_h)?;
            (start, end)
        } else {
            let start = self.parse_window_frame_bound(max_h)?;
            (start, SqlWindowFrameBound::CurrentRow)
        };
        Ok(SqlWindowFrame { units, start, end })
    }

    fn parse_window_frame_bound(&mut self, max_h: &mut usize) -> Result<SqlWindowFrameBound> {
        if self.eat_kw("UNBOUNDED") {
            if self.eat_kw("PRECEDING") {
                return Ok(SqlWindowFrameBound::UnboundedPreceding);
            }
            if self.eat_kw("FOLLOWING") {
                return Ok(SqlWindowFrameBound::UnboundedFollowing);
            }
            return Err(self.err("expected PRECEDING or FOLLOWING after UNBOUNDED"));
        }
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(SqlWindowFrameBound::CurrentRow);
        }
        let offset = if self.eat_kw("INTERVAL") {
            let Some(Token::Str(s)) = self.bump() else {
                return Err(self.err("expected string literal after INTERVAL"));
            };
            let mut text = s;
            if let Some(Token::Ident(unit)) = self.peek()
                && matches!(
                    unit.to_ascii_uppercase().as_str(),
                    "DAY" | "DAYS" | "HOUR" | "HOURS" | "MINUTE" | "MINUTES" | "SECOND" | "SECONDS"
                )
            {
                let Some(Token::Ident(u)) = self.bump() else {
                    unreachable!()
                };
                text.push(' ');
                text.push_str(&u);
            }
            self.last_height = 1;
            SqlExpr::Literal(Value::text(&text))
        } else {
            self.enter_depth()?;
            let res = self.parse_concat();
            self.depth -= 1;
            res?
        };
        *max_h = (*max_h).max(self.last_height + 1);
        if self.eat_kw("PRECEDING") {
            Ok(SqlWindowFrameBound::Preceding(Box::new(offset)))
        } else if self.eat_kw("FOLLOWING") {
            Ok(SqlWindowFrameBound::Following(Box::new(offset)))
        } else {
            Err(self.err("expected PRECEDING or FOLLOWING after window frame offset"))
        }
    }

    #[inline(never)]
    fn parse_column_primary(&mut self) -> Result<SqlExpr> {
        let mut col_ref = self.parse_col_ref()?;
        if self.peek() == Some(&Token::Dot)
            && col_ref.table.as_deref().is_some_and(|s| {
                s.eq_ignore_ascii_case("pg_catalog")
                    || s.eq_ignore_ascii_case("public")
                    || s.eq_ignore_ascii_case("information_schema")
            })
        {
            self.pos += 1;
            let col_name = self.parse_ident()?;
            col_ref = ColRef {
                table: Some(col_ref.column),
                column: col_name,
            };
        }
        if self.consume_if(&Token::Dot) {
            // 3+ part dot path: `alias.json_col.key1[.key2...]` (ADR-0049).
            let mut segs = vec![self.parse_ident()?];
            while self.consume_if(&Token::Dot) {
                segs.push(self.parse_ident()?);
            }
            let path = segs.join(".");
            self.last_height = 2;
            return Ok(SqlExpr::Func {
                name: "JSON_TEXT".to_owned(),
                args: vec![
                    SqlExpr::Column(col_ref),
                    SqlExpr::Literal(Value::text(&path)),
                ],
            });
        }
        self.last_height = 1;
        Ok(SqlExpr::Column(col_ref))
    }

    #[inline(never)]
    fn parse_trim_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume TRIM and '('
        let func_name = if self.eat_kw("LEADING") {
            "LTRIM"
        } else if self.eat_kw("TRAILING") {
            "RTRIM"
        } else if self.eat_kw("BOTH") {
            "BTRIM"
        } else {
            let first = self.parse_expr()?;
            let first_h = self.last_height;
            if self.eat_kw("FROM") {
                let target = self.parse_expr()?;
                let h = first_h.max(self.last_height) + 1;
                self.expect(&Token::RParen)?;
                self.check_height(h)?;
                return Ok(SqlExpr::Func {
                    name: "BTRIM".to_owned(),
                    args: vec![target, first],
                });
            }
            let mut args = vec![first];
            let mut max_h = first_h;
            if self.consume_if(&Token::Comma) {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
            }
            self.expect(&Token::RParen)?;
            self.check_height(max_h + 1)?;
            return Ok(SqlExpr::Func {
                name: "TRIM".to_owned(),
                args,
            });
        };
        let mut max_h = 0usize;
        let chars = if self.eat_kw("FROM") {
            None
        } else {
            let ch = self.parse_expr()?;
            max_h = max_h.max(self.last_height);
            self.expect_kw("FROM")?;
            Some(ch)
        };
        let target = self.parse_expr()?;
        max_h = max_h.max(self.last_height);
        self.expect(&Token::RParen)?;
        self.check_height(max_h + 1)?;
        let args = match chars {
            Some(ch) => vec![target, ch],
            None => vec![target],
        };
        Ok(SqlExpr::Func {
            name: func_name.to_owned(),
            args,
        })
    }

    #[inline(never)]
    fn parse_substring_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume SUBSTRING and '('
        let source = self.parse_expr()?;
        let mut max_h = self.last_height;
        if self.eat_kw("FROM") {
            let start = self.parse_expr()?;
            max_h = max_h.max(self.last_height);
            let mut args = vec![source, start];
            if self.eat_kw("FOR") {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
            }
            self.expect(&Token::RParen)?;
            self.check_height(max_h + 1)?;
            return Ok(SqlExpr::Func {
                name: "SUBSTRING".to_owned(),
                args,
            });
        }
        let mut args = vec![source];
        while self.consume_if(&Token::Comma) {
            args.push(self.parse_expr()?);
            max_h = max_h.max(self.last_height);
        }
        self.expect(&Token::RParen)?;
        self.check_height(max_h + 1)?;
        Ok(SqlExpr::Func {
            name: "SUBSTRING".to_owned(),
            args,
        })
    }

    fn parse_primary(&mut self) -> Result<SqlExpr> {
        self.bump_nodes(1)?;
        if self.consume_if(&Token::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") {
                return self.parse_paren_subquery();
            }
            let inner = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(inner);
        }
        if self.eat_kw("EXISTS") {
            return self.parse_exists_expr();
        }
        if self.eat_kw("CASE") {
            return self.parse_case();
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LBracket) {
            return self.parse_array_literal_expr();
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_array_subquery_expr();
        }
        if self.is_kw("MATCH") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_match_against_expr();
        }
        if self.is_kw("CAST") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_cast_expr();
        }
        if self.is_kw("EXTRACT") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_extract_expr();
        }
        if self.is_kw("POSITION") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_position();
        }
        if self.is_kw("TRIM") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_trim_expr();
        }
        if self.is_kw("SUBSTRING") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_substring_expr();
        }
        for kw in [
            "CURRENT_TIMESTAMP",
            "CURRENT_DATE",
            "CURRENT_USER",
            "SESSION_USER",
            "CURRENT_SCHEMA",
        ] {
            if self.is_kw(kw) && self.peek_next() != Some(&Token::LParen) {
                self.pos += 1;
                self.last_height = 1;
                return Ok(SqlExpr::Func {
                    name: kw.to_owned(),
                    args: Vec::new(),
                });
            }
        }
        if let Some(&Token::Param(idx)) = self.peek() {
            self.pos += 1;
            self.last_height = 1;
            return Ok(SqlExpr::Param(idx));
        }
        if ((self.is_kw("TEXT") || self.is_kw("UUID") || self.is_kw("TIMESTAMPTZ"))
            && matches!(self.peek_next(), Some(Token::Str(_))))
            || (self.is_kw("TIMESTAMP")
                && matches!(
                    self.tokens.get(self.pos + 1),
                    Some(Token::Ident(w))
                        if w.eq_ignore_ascii_case("WITH") || w.eq_ignore_ascii_case("WITHOUT")
                )
                && matches!(self.tokens.get(self.pos + 4), Some(Token::Str(_))))
        {
            return self.parse_typed_string_literal();
        }
        if self.is_literal_start() {
            let val = self.parse_literal()?;
            self.last_height = 1;
            return Ok(SqlExpr::Literal(val));
        }
        // Strip optional `pg_catalog.` prefix on built-in function calls (ADR-0057).
        if self.is_kw("PG_CATALOG")
            && self.peek_next() == Some(&Token::Dot)
            && matches!(self.tokens.get(self.pos + 2), Some(Token::Ident(_)))
            && self.tokens.get(self.pos + 3) == Some(&Token::LParen)
        {
            self.pos += 2;
        }
        if let Some(Token::Ident(name)) = self.peek()
            && self.peek_next() == Some(&Token::LParen)
        {
            let name = name.clone();
            return self.parse_call_expr(name);
        }
        self.parse_column_primary()
    }

    #[inline(never)]
    fn parse_typed_string_literal(&mut self) -> Result<SqlExpr> {
        let dt = if self.is_kw("TIMESTAMP") {
            self.pos += 1;
            let with_tz = self.eat_kw("WITH");
            if !with_tz {
                self.expect_kw("WITHOUT")?;
            }
            self.expect_kw("TIME")?;
            self.expect_kw("ZONE")?;
            if with_tz {
                DataType::Timestamptz
            } else {
                DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP is a core type")
            }
        } else {
            let Some(Token::Ident(kw)) = self.bump() else {
                unreachable!()
            };
            DataType::from_sql_name(&kw).expect("TEXT, UUID, or TIMESTAMPTZ")
        };
        let Some(Token::Str(s)) = self.bump() else {
            return Err(self.err("expected string literal after type name"));
        };
        self.last_height = 2;
        Ok(SqlExpr::Cast {
            expr: Box::new(SqlExpr::Literal(Value::text(&s))),
            target: rizzdb_core::CastTarget::scalar(dt),
        })
    }

    fn try_take_decimal_text(&mut self) -> Option<String> {
        match self.peek() {
            Some(Token::Decimal(_)) => {
                if let Some(Token::Decimal(s)) = self.bump() {
                    Some(s)
                } else {
                    unreachable!()
                }
            }
            Some(Token::Minus) if matches!(self.peek_next(), Some(Token::Decimal(_))) => {
                self.pos += 1;
                if let Some(Token::Decimal(s)) = self.bump() {
                    Some(format!("-{s}"))
                } else {
                    unreachable!()
                }
            }
            _ => None,
        }
    }

    fn parse_finite_f64(&self, text: &str) -> Result<f64> {
        let f: f64 = text
            .parse()
            .map_err(|_| self.err(format!("invalid float literal {text:?}")))?;
        if !f.is_finite() {
            return Err(self.err(format!("float literal {text:?} out of range")));
        }
        Ok(f)
    }

    fn is_literal_start(&self) -> bool {
        match self.peek() {
            Some(
                Token::Int(_) | Token::Float(_) | Token::Decimal(_) | Token::Str(_) | Token::Minus,
            ) => true,
            Some(Token::Ident(s)) => {
                s.eq_ignore_ascii_case("NULL")
                    || s.eq_ignore_ascii_case("TRUE")
                    || s.eq_ignore_ascii_case("FALSE")
                    || ((s.eq_ignore_ascii_case("DECIMAL")
                        || s.eq_ignore_ascii_case("NUMERIC")
                        || s.eq_ignore_ascii_case("DATE")
                        || s.eq_ignore_ascii_case("TIMESTAMP")
                        || s.eq_ignore_ascii_case("BOOL")
                        || s.eq_ignore_ascii_case("BOOLEAN")
                        || s.eq_ignore_ascii_case("TEXT")
                        || s.eq_ignore_ascii_case("JSON"))
                        && matches!(self.peek_next(), Some(Token::Str(_))))
            }
            _ => false,
        }
    }

    #[inline(never)]
    fn parse_literal(&mut self) -> Result<Value> {
        if self.consume_if(&Token::Minus) {
            return match self.bump() {
                Some(Token::Int(n)) => {
                    const I32_MIN_ABS: u64 = i32::MIN.unsigned_abs() as u64;
                    const I64_MIN_ABS: u64 = i64::MIN.unsigned_abs();
                    if n == I32_MIN_ABS {
                        Ok(Value::Int32(i32::MIN))
                    } else if let Ok(pos) = i32::try_from(n) {
                        Ok(Value::Int32(-pos))
                    } else if n == I64_MIN_ABS {
                        Ok(Value::Int64(i64::MIN))
                    } else if let Ok(pos) = i64::try_from(n) {
                        Ok(Value::Int64(-pos))
                    } else {
                        Value::decimal(-i128::from(n), 0)
                    }
                }
                Some(Token::Float(f)) => Ok(Value::float(-f)),
                Some(Token::Decimal(s)) => Value::parse_decimal_untyped_signed(&s, true),
                other => Err(self.err(format!("expected number after '-', found {other:?}"))),
            };
        }
        if self.eat_kw("NULL") {
            return Ok(Value::Null);
        }
        if self.eat_kw("TRUE") {
            return Ok(Value::Bool(true));
        }
        if self.eat_kw("FALSE") {
            return Ok(Value::Bool(false));
        }
        if (self.is_kw("DECIMAL") || self.is_kw("NUMERIC"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Value::parse_decimal_untyped(&s);
        }
        if (self.is_kw("DATE") || self.is_kw("TIMESTAMP"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            let Some(Token::Ident(kw)) = self.bump() else {
                unreachable!()
            };
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            let dt = DataType::from_sql_name(&kw).expect("DATE or TIMESTAMP");
            return dt.parse_value(&s);
        }
        if (self.is_kw("BOOL") || self.is_kw("BOOLEAN"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return DataType::parse_pg_bool(&s).map(Value::Bool);
        }
        if self.is_kw("TEXT") && matches!(self.peek_next(), Some(Token::Str(_))) {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Ok(Value::text(&s));
        }
        if self.is_kw("JSON") && matches!(self.peek_next(), Some(Token::Str(_))) {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Ok(Value::Json(Json::parse(&s)?));
        }
        match self.bump() {
            Some(Token::Int(n)) => {
                if let Ok(v) = i32::try_from(n) {
                    Ok(Value::Int32(v))
                } else if let Ok(v) = i64::try_from(n) {
                    Ok(Value::Int64(v))
                } else {
                    Value::decimal(i128::from(n), 0)
                }
            }
            Some(Token::Float(f)) => Ok(Value::float(f)),
            Some(Token::Decimal(s)) => Value::parse_decimal_untyped(&s),
            Some(Token::Str(s)) => Ok(Value::text(&s)),
            other => Err(self.err(format!("expected literal, found {other:?}"))),
        }
    }
}

fn parse_agg_func_name(name: &str) -> Option<AggFunc> {
    if name.eq_ignore_ascii_case("COUNT") {
        Some(AggFunc::Count)
    } else if name.eq_ignore_ascii_case("SUM") {
        Some(AggFunc::Sum)
    } else if name.eq_ignore_ascii_case("AVG") {
        Some(AggFunc::Avg)
    } else if name.eq_ignore_ascii_case("MIN") {
        Some(AggFunc::Min)
    } else if name.eq_ignore_ascii_case("MAX") {
        Some(AggFunc::Max)
    } else if name.eq_ignore_ascii_case("BOOL_AND") || name.eq_ignore_ascii_case("EVERY") {
        Some(AggFunc::BoolAnd)
    } else if name.eq_ignore_ascii_case("BOOL_OR") {
        Some(AggFunc::BoolOr)
    } else if name.eq_ignore_ascii_case("ARRAY_AGG") {
        Some(AggFunc::ArrayAgg)
    } else if name.eq_ignore_ascii_case("STRING_AGG") {
        Some(AggFunc::StringAgg)
    } else {
        None
    }
}

fn fuse_json_step(mut lhs: SqlExpr, key: SqlExpr, is_text: bool) -> SqlExpr {
    if let SqlExpr::Literal(Value::Text(p2)) = &key
        && !p2.is_empty()
        && !p2.contains('.')
        && p2.as_ref() != "$"
    {
        let path_func = if is_text { "JSON_TEXT" } else { "JSON_EXTRACT" };
        if let SqlExpr::Func { name, args } = &mut lhs
            && name == "JSON_EXTRACT"
            && args.len() == 2
            && let SqlExpr::Literal(Value::Text(p1)) = &args[1]
            && !p1.is_empty()
            && !p1.contains('.')
            && p1.as_ref() != "$"
        {
            let combined = format!("{p1}.{p2}");
            let target = args.remove(0);
            return SqlExpr::Func {
                name: path_func.to_owned(),
                args: vec![target, SqlExpr::Literal(Value::text(&combined))],
            };
        }
        return SqlExpr::Func {
            name: path_func.to_owned(),
            args: vec![lhs, key],
        };
    }
    let field_func = if is_text {
        "JSON_FIELD_TEXT"
    } else {
        "JSON_FIELD"
    };
    SqlExpr::Func {
        name: field_func.to_owned(),
        args: vec![lhs, key],
    }
}

fn has_branch_modifiers(s: &SelectStmt) -> bool {
    !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || !s.ctes.is_empty()
        || !s.locking.is_empty()
}

fn wrap_as_derived_placeholder() -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: Vec::new(),
        from: None,
        joins: Vec::new(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        windows: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

fn wrap_as_derived(stmt: SelectStmt) -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: vec![SelectItem::Wildcard(None)],
        from: Some(TableRef {
            name: "__set_branch".to_owned(),
            alias: Some("__set_branch".to_owned()),
            subquery: Some(Box::new(stmt)),
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: None,
        }),
        joins: Vec::new(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        windows: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

/// Keywords that cannot be used as bare (unquoted, `AS`-less) table aliases (PG / `sqlparser-rs`,
/// `ADR-0099`): prevents clause starters like `FOR` (`SELECT * FROM t FOR UPDATE`), `USING`
/// (`JOIN (...) USING (id)`), `FETCH`, `INTO`, `LATERAL`, `TABLESAMPLE`, `ISNULL`/`NOTNULL`, and
/// core reserved keywords from being swallowed as table aliases.
pub(crate) fn is_reserved_table_alias(s: &str) -> bool {
    const RESERVED_FOR_TABLE_ALIAS: &[&str] = &[
        "ALL",
        "ANALYSE",
        "ANALYZE",
        "AND",
        "ANTI",
        "ANY",
        "ARRAY",
        "AS",
        "ASC",
        "ASYMMETRIC",
        "BETWEEN",
        "BOTH",
        "CASE",
        "CAST",
        "CHECK",
        "COLLATE",
        "CONFLICT",
        "CONSTRAINT",
        "CREATE",
        "CROSS",
        "DEFAULT",
        "DEFERRABLE",
        "DELETE",
        "DESC",
        "DISTINCT",
        "DO",
        "DROP",
        "ELSE",
        "END",
        "EXCEPT",
        "EXISTS",
        "FALSE",
        "FETCH",
        "FOR",
        "FOREIGN",
        "FROM",
        "FULL",
        "GRANT",
        "GROUP",
        "HAVING",
        "ILIKE",
        "IN",
        "INITIALLY",
        "INNER",
        "INSERT",
        "INTERSECT",
        "INTO",
        "IS",
        "ISNULL",
        "JOIN",
        "LATERAL",
        "LEADING",
        "LEFT",
        "LIKE",
        "LIMIT",
        "NATURAL",
        "NOT",
        "NOTNULL",
        "NULL",
        "OFFSET",
        "ON",
        "ONLY",
        "OPERATOR",
        "OR",
        "ORDER",
        "OUTER",
        "OVER",
        "PLACING",
        "PRIMARY",
        "REFERENCES",
        "RETURNING",
        "RIGHT",
        "SELECT",
        "SEMI",
        "SET",
        "SOME",
        "SYMMETRIC",
        "TABLE",
        "TABLESAMPLE",
        "THEN",
        "TO",
        "TRAILING",
        "TRUE",
        "UNION",
        "UNIQUE",
        "UPDATE",
        "USING",
        "VALUES",
        "VARIADIC",
        "WHEN",
        "WHERE",
        "WINDOW",
        "WITH",
    ];
    RESERVED_FOR_TABLE_ALIAS
        .iter()
        .any(|kw| s.eq_ignore_ascii_case(kw))
}

/// Keywords that cannot be used as bare (unquoted, `AS`-less) column aliases (PG `AS_LABEL`,
/// `ADR-0099`): permits common unquoted labels like `SELECT 1 key`, `SELECT 1 value`, `SELECT 1
/// count`, while rejecting clause starters and operators (`FROM`, `WHERE`, `FOR`, `FETCH`,
/// `ISNULL`, `NOTNULL`, `UNION`, `RETURNING`, `USING`, etc.).
fn is_reserved_column_alias(s: &str) -> bool {
    const RESERVED_FOR_COLUMN_ALIAS: &[&str] = &[
        "ALL",
        "ANALYSE",
        "ANALYZE",
        "AND",
        "ANY",
        "ARRAY",
        "AS",
        "ASC",
        "ASYMMETRIC",
        "BETWEEN",
        "BOTH",
        "CASE",
        "CAST",
        "CHECK",
        "COLLATE",
        "CONSTRAINT",
        "CREATE",
        "CROSS",
        "DEFAULT",
        "DEFERRABLE",
        "DESC",
        "DISTINCT",
        "DO",
        "ELSE",
        "END",
        "EXCEPT",
        "EXISTS",
        "FALSE",
        "FETCH",
        "FILTER",
        "FOR",
        "FOREIGN",
        "FROM",
        "FULL",
        "GRANT",
        "GROUP",
        "HAVING",
        "ILIKE",
        "IN",
        "INITIALLY",
        "INNER",
        "INTERSECT",
        "INTO",
        "IS",
        "ISNULL",
        "JOIN",
        "LATERAL",
        "LEADING",
        "LEFT",
        "LIKE",
        "LIMIT",
        "NATURAL",
        "NOT",
        "NOTNULL",
        "NULL",
        "OFFSET",
        "ON",
        "ONLY",
        "OPERATOR",
        "OR",
        "ORDER",
        "OUTER",
        "OVER",
        "PLACING",
        "PRECISION",
        "PRIMARY",
        "REFERENCES",
        "RETURNING",
        "RIGHT",
        "SELECT",
        "SEMI",
        "SET",
        "SOME",
        "SYMMETRIC",
        "TABLE",
        "THEN",
        "TO",
        "TRAILING",
        "TRUE",
        "UNION",
        "UNIQUE",
        "USING",
        "VALUES",
        "VARIADIC",
        "WHEN",
        "WHERE",
        "WINDOW",
        "WITH",
        "WITHIN",
    ];
    RESERVED_FOR_COLUMN_ALIAS
        .iter()
        .any(|kw| s.eq_ignore_ascii_case(kw))
}

#[cfg(test)]
mod tests {
    use super::{CreateIndex, Statement, Utility, parse_sql};

    #[test]
    fn parses_checkpoint_and_compact_statements() {
        assert_eq!(
            parse_sql("CHECKPOINT").unwrap(),
            Statement::Utility(Utility::Checkpoint)
        );
        assert_eq!(
            parse_sql("checkpoint;").unwrap(),
            Statement::Utility(Utility::Checkpoint)
        );
        assert_eq!(
            parse_sql("COMPACT TABLE items").unwrap(),
            Statement::Utility(Utility::CompactTable {
                table: "items".to_owned(),
            })
        );
        assert_eq!(
            parse_sql("compact items;").unwrap(),
            Statement::Utility(Utility::CompactTable {
                table: "items".to_owned(),
            })
        );
        assert_eq!(
            parse_sql(r#"COMPACT TABLE "my items""#).unwrap(),
            Statement::Utility(Utility::CompactTable {
                table: "my items".to_owned(),
            })
        );
        assert_eq!(
            parse_sql(r#"COMPACT "table""#).unwrap(),
            Statement::Utility(Utility::CompactTable {
                table: "table".to_owned(),
            })
        );

        assert!(parse_sql("CHECKPOINT now").is_err());
        assert!(parse_sql("COMPACT").is_err());
        assert!(parse_sql("COMPACT TABLE").is_err());
        assert!(parse_sql("COMPACT TABLE a b").is_err());

        // `checkpoint` and `compact` remain unreserved as column/table/alias identifiers (ADR-0054).
        assert!(matches!(
            parse_sql("SELECT checkpoint, compact FROM checkpoint AS compact").unwrap(),
            Statement::Select(_)
        ));
    }

    #[test]
    fn parses_fulltext_index_syntax_and_rejects_conflicts() {
        let using_fts =
            parse_sql("CREATE INDEX idx_fts ON products USING FULLTEXT (name, brand)").unwrap();
        let shorthand =
            parse_sql("CREATE FULLTEXT INDEX idx_fts ON products (name, brand)").unwrap();
        assert_eq!(using_fts, shorthand);
        assert!(matches!(
            using_fts,
            Statement::Utility(Utility::CreateIndex(CreateIndex {
                fulltext: true,
                bitmap: false,
                unique: false,
                if_not_exists: false,
                ..
            }))
        ));

        let using_fts_ine =
            parse_sql("CREATE INDEX IF NOT EXISTS idx_fts ON products USING FULLTEXT (name)")
                .unwrap();
        let shorthand_ine =
            parse_sql("CREATE FULLTEXT INDEX IF NOT EXISTS idx_fts ON products (name)").unwrap();
        assert_eq!(using_fts_ine, shorthand_ine);

        assert!(
            parse_sql("CREATE FULLTEXT INDEX idx_bad ON products USING BITMAP (name)").is_err()
        );
        assert!(
            parse_sql("CREATE FULLTEXT INDEX idx_bad ON products USING ORDERED (name)").is_err()
        );
        assert!(
            parse_sql("CREATE UNIQUE INDEX idx_bad ON products USING FULLTEXT (name)").is_err()
        );
        assert!(parse_sql("CREATE UNIQUE FULLTEXT INDEX idx_bad ON products (name)").is_err());
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // explicit 1 MiB thread stack guards debug frame size
    fn max_expr_depth_fits_in_small_debug_stack() {
        let handle = std::thread::Builder::new()
            .name("parser-stack-guard".to_owned())
            .stack_size(1024 * 1024)
            .spawn(|| {
                let nested_expr = format!(
                    "{}1{}",
                    "(".repeat(crate::limits::MAX_EXPR_DEPTH - 1),
                    ")".repeat(crate::limits::MAX_EXPR_DEPTH - 1),
                );
                assert!(super::parse_sql_expr(&nested_expr).is_ok());

                let nested_select = format!(
                    "SELECT {}1{}",
                    "(".repeat(crate::limits::MAX_EXPR_DEPTH - 2),
                    ")".repeat(crate::limits::MAX_EXPR_DEPTH - 2),
                );
                assert!(parse_sql(&nested_select).is_ok());

                let too_deep = format!(
                    "SELECT {}1{}",
                    "(".repeat(crate::limits::MAX_EXPR_DEPTH),
                    ")".repeat(crate::limits::MAX_EXPR_DEPTH),
                );
                assert!(parse_sql(&too_deep).is_err());
            })
            .expect("spawn bounded-stack parser thread");
        handle
            .join()
            .expect("parser thread must not overflow 1 MiB stack");
    }

    #[test]
    fn nested_is_true_between_in_and_any_do_not_blow_up_ast() {
        // 1. Nested `IS TRUE` depth 28 (would have been 2^28 nodes with lhs cloning).
        let mut s = "true".to_owned();
        for _ in 0..28 {
            s = format!("({s} IS TRUE)");
        }
        assert!(parse_sql(&format!("SELECT {s}")).is_ok());

        // 2. Nested `BETWEEN`, `IN (...)`, and `= ANY(ARRAY[...])` depth 24.
        let mut b = "1".to_owned();
        for _ in 0..24 {
            b = format!("({b} BETWEEN 0 AND 2)");
        }
        assert!(parse_sql(&format!("SELECT {b}")).is_ok());

        let mut in_expr = "1".to_owned();
        for _ in 0..24 {
            in_expr = format!("({in_expr} IN (1, 2, 3))");
        }
        assert!(parse_sql(&format!("SELECT {in_expr}")).is_ok());

        let mut any_expr = "1".to_owned();
        for _ in 0..24 {
            any_expr = format!("({any_expr} = ANY(ARRAY[1, 2, 3]))");
        }
        assert!(parse_sql(&format!("SELECT {any_expr}")).is_ok());

        // 3. Leaf columns still expand to Cmp/And/Or for index pushdown.
        let Statement::Select(sel) = parse_sql("SELECT * FROM t WHERE a BETWEEN 1 AND 10").unwrap()
        else {
            panic!("expected select");
        };
        assert!(matches!(sel.filter, Some(super::SqlExpr::And(_, _))));

        let Statement::Select(sel) = parse_sql("SELECT * FROM t WHERE a IN (1, 2, 3)").unwrap()
        else {
            panic!("expected select");
        };
        assert!(matches!(sel.filter, Some(super::SqlExpr::Or(_, _))));

        // 4. Exceeding MAX_AST_NODES returns a clean error instead of unbounded allocation.
        let mut big_or = String::from("SELECT * FROM t WHERE 1 = 1");
        for _ in 0..(crate::limits::MAX_AST_NODES / 2 + 100) {
            big_or.push_str(" OR 1 = 1");
        }
        let err = parse_sql(&big_or).unwrap_err();
        assert!(
            err.to_string().contains("maximum complexity"),
            "unexpected error: {err}"
        );

        // 5. Exceeding MAX_TOKENS is rejected cleanly in the lexer before allocating a huge Vec.
        let too_many_tokens = "(".repeat(crate::limits::MAX_TOKENS + 16);
        let err = parse_sql(&too_many_tokens).unwrap_err();
        assert!(
            err.to_string().contains("maximum token limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn bulk_insert_values_flat_literals_and_limits() {
        // 1. 5,000 rows x 16 flat scalar columns (80,000 cells, ~175k tokens) parses cleanly
        // without exhausting Limit::AstNodes, preserving exact literal/decimal/default ASTs.
        let mut bulk = String::from("INSERT INTO facts VALUES ");
        for i in 0..5_000 {
            if i > 0 {
                bulk.push_str(", ");
            }
            bulk.push_str(&format!(
                "({i}, -1, 100, 3, 1700000000, 42000, 5, 0.25, true, 'paid', 'tag-1', 'lbl', NULL, -9.5, DEFAULT, $1)"
            ));
        }
        let Statement::Insert {
            source: super::InsertSource::Values(rows),
            ..
        } = parse_sql(&bulk).expect("5000x16 flat INSERT VALUES must parse")
        else {
            panic!("expected INSERT VALUES");
        };
        assert_eq!(rows.len(), 5_000);
        assert_eq!(rows[0].len(), 16);
        assert!(matches!(
            rows[0][0],
            super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Int32(0)))
        ));
        assert!(matches!(
            rows[0][1],
            super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Int32(-1)))
        ));
        assert!(matches!(rows[0][7], super::InsertValue::DecimalText(_)));
        assert!(matches!(
            rows[0][12],
            super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Null))
        ));
        assert!(matches!(rows[0][13], super::InsertValue::DecimalText(ref s) if s == "-9.5"));
        assert!(matches!(rows[0][14], super::InsertValue::Default));
        assert!(matches!(
            rows[0][15],
            super::InsertValue::Expr(super::SqlExpr::Param(1))
        ));

        // 2. Compound expressions inside VALUES still count toward Limit::AstNodes.
        let mut complex = String::from("INSERT INTO t VALUES ");
        for i in 0..(crate::limits::MAX_AST_NODES / 4 + 100) {
            if i > 0 {
                complex.push_str(", ");
            }
            complex.push_str("(1 + 2)");
        }
        let err = parse_sql(&complex).unwrap_err();
        assert!(
            err.to_string().contains("maximum complexity"),
            "unexpected error: {err}"
        );

        // 3. VALUES rows exceeding Limit::Columns fail cleanly.
        let wide_row = vec!["1"; crate::limits::MAX_COLUMNS + 1].join(", ");
        let err = parse_sql(&format!("INSERT INTO t VALUES ({wide_row})")).unwrap_err();
        assert!(
            err.to_string().contains("maximum column limit"),
            "unexpected error: {err}"
        );
    }
}
