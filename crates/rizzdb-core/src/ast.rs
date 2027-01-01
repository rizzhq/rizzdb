//! Logical queries: the query AST, its builder, and its binding against a table with the
//! docs/internals/sql-and-types.md typing rules. Planning and execution live in `rizzdb-query`; the reference evaluator
//! lives in `rizzdb-model`, so the two evaluations stay independent without a circular dependency.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::ids::ColumnId;
use crate::schema::{DataType, TableDef};
use crate::types::TypeKind;
use crate::value::Value;

pub use crate::error::AccessPath;
pub use crate::result::{ResultSet, RowView, Rows};

/// A comparison operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    /// `=`
    Eq,
    /// `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

impl CmpOp {
    /// The SQL spelling.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }

    /// Whether `ordering` (left vs right) satisfies the operator.
    pub fn holds(self, ordering: core::cmp::Ordering) -> bool {
        use core::cmp::Ordering::{Equal, Greater, Less};
        match self {
            Self::Eq => ordering == Equal,
            Self::Ne => ordering != Equal,
            Self::Lt => ordering == Less,
            Self::Le => ordering != Greater,
            Self::Gt => ordering == Greater,
            Self::Ge => ordering != Less,
        }
    }

    /// The operator with its operands swapped (`a < b` ⇔ `b > a`).
    pub fn flipped(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            other => other,
        }
    }

    /// The logical negation (`NOT (a op b)` ⇔ `a negated(op) b`, exact under 3-valued NULLs).
    pub fn negated(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Lt => Self::Ge,
            Self::Le => Self::Gt,
            Self::Gt => Self::Le,
            Self::Ge => Self::Lt,
        }
    }
}

/// An unbound expression over column names.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// A column by name.
    Column(String),
    /// A constant.
    Literal(Value),
    /// A comparison.
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    /// Conjunction.
    And(Box<Expr>, Box<Expr>),
    /// Disjunction.
    Or(Box<Expr>, Box<Expr>),
    /// Negation.
    Not(Box<Expr>),
    /// `IS NULL`.
    IsNull(Box<Expr>),
}

/// Drops `Expr` trees iteratively using an explicit heap stack so dropping deeply nested
/// programmatic expressions never overflows the thread stack.
impl Drop for Expr {
    fn drop(&mut self) {
        fn push_children(e: &mut Expr, stack: &mut Vec<Expr>) {
            let take = |slot: &mut Expr| core::mem::replace(slot, Expr::Literal(Value::Null));
            match e {
                Expr::Column(_) | Expr::Literal(_) => {}
                Expr::Cmp(_, a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
                    stack.push(take(a));
                    stack.push(take(b));
                }
                Expr::Not(a) | Expr::IsNull(a) => {
                    stack.push(take(a));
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

/// A column reference.
pub fn col(name: &str) -> Expr {
    Expr::Column(name.to_owned())
}

/// A literal.
pub fn lit(value: impl Into<Value>) -> Expr {
    Expr::Literal(value.into())
}

macro_rules! cmp_builders {
    ($($name:ident => $op:ident),*) => {
        $(
            #[doc = concat!("`self ", stringify!($name), " other`.")]
            #[must_use]
            pub fn $name(self, other: Expr) -> Expr {
                Expr::Cmp(CmpOp::$op, Box::new(self), Box::new(other))
            }
        )*
    };
}

impl Expr {
    cmp_builders!(eq => Eq, ne => Ne, lt => Lt, le => Le, gt => Gt, ge => Ge);

    /// `self AND other`.
    #[must_use]
    pub fn and(self, other: Expr) -> Expr {
        Expr::And(Box::new(self), Box::new(other))
    }

    /// `self OR other`.
    #[must_use]
    pub fn or(self, other: Expr) -> Expr {
        Expr::Or(Box::new(self), Box::new(other))
    }

    /// `self IS NULL`.
    #[must_use]
    pub fn is_null(self) -> Expr {
        Expr::IsNull(Box::new(self))
    }
}

impl core::ops::Not for Expr {
    type Output = Expr;
    /// `NOT self`.
    fn not(self) -> Expr {
        Expr::Not(Box::new(self))
    }
}

/// An aggregate function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    /// `COUNT`
    Count,
    /// `SUM`
    Sum,
    /// `MIN`
    Min,
    /// `MAX`
    Max,
    /// `AVG`
    Avg,
    /// `COUNT(DISTINCT column)`: the column's distinct non-NULL values.
    CountDistinct,
    /// `SUM(DISTINCT column)`
    SumDistinct,
    /// `AVG(DISTINCT column)`
    AvgDistinct,
    /// `BOOL_AND(column)` / `EVERY(column)`
    BoolAnd,
    /// `BOOL_OR(column)`
    BoolOr,
    /// `ARRAY_AGG(column [ORDER BY ...])`
    ArrayAgg,
    /// `ARRAY_AGG(DISTINCT column [ORDER BY ...])`
    ArrayAggDistinct,
    /// `STRING_AGG(column, delim [ORDER BY ...])`
    StringAgg,
    /// `STRING_AGG(DISTINCT column, delim [ORDER BY ...])`
    StringAggDistinct,
    /// `JSONB_AGG(column [ORDER BY ...])` / `JSON_AGG(column [ORDER BY ...])`
    JsonbAgg,
    /// `JSONB_AGG(DISTINCT column [ORDER BY ...])` / `JSON_AGG(DISTINCT column [ORDER BY ...])`
    JsonbAggDistinct,
    /// `JSONB_OBJECT_AGG(key, value [ORDER BY ...])` / `JSON_OBJECT_AGG(key, value [ORDER BY ...])`
    JsonbObjectAgg,
    /// `STDDEV(column)` / `STDDEV_SAMP(column)`
    StddevSamp,
    /// `STDDEV(DISTINCT column)` / `STDDEV_SAMP(DISTINCT column)`
    StddevSampDistinct,
    /// `STDDEV_POP(column)`
    StddevPop,
    /// `STDDEV_POP(DISTINCT column)`
    StddevPopDistinct,
    /// `VARIANCE(column)` / `VAR_SAMP(column)`
    VarSamp,
    /// `VARIANCE(DISTINCT column)` / `VAR_SAMP(DISTINCT column)`
    VarSampDistinct,
    /// `VAR_POP(column)`
    VarPop,
    /// `VAR_POP(DISTINCT column)`
    VarPopDistinct,
    /// `PERCENTILE_CONT(f) WITHIN GROUP (ORDER BY expr [ASC|DESC])`
    PercentileCont,
    /// `PERCENTILE_DISC(f) WITHIN GROUP (ORDER BY expr [ASC|DESC])`
    PercentileDisc,
}

impl AggFunc {
    /// The function's name in an output column, without its argument's parenthesis.
    pub fn name(self) -> &'static str {
        match self {
            Self::Count | Self::CountDistinct => "count",
            Self::Sum | Self::SumDistinct => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg | Self::AvgDistinct => "avg",
            Self::BoolAnd => "bool_and",
            Self::BoolOr => "bool_or",
            Self::ArrayAgg | Self::ArrayAggDistinct => "array_agg",
            Self::StringAgg | Self::StringAggDistinct => "string_agg",
            Self::JsonbAgg | Self::JsonbAggDistinct => "jsonb_agg",
            Self::JsonbObjectAgg => "jsonb_object_agg",
            Self::StddevSamp | Self::StddevSampDistinct => "stddev_samp",
            Self::StddevPop | Self::StddevPopDistinct => "stddev_pop",
            Self::VarSamp | Self::VarSampDistinct => "var_samp",
            Self::VarPop | Self::VarPopDistinct => "var_pop",
            Self::PercentileCont => "percentile_cont",
            Self::PercentileDisc => "percentile_disc",
        }
    }

    /// The function over the distinct values of its input (`MIN`, `MAX`, `BOOL_AND`, `BOOL_OR` are
    /// their own).
    #[must_use]
    pub fn distinct(self) -> Self {
        match self {
            Self::Count | Self::CountDistinct => Self::CountDistinct,
            Self::Sum | Self::SumDistinct => Self::SumDistinct,
            Self::Avg | Self::AvgDistinct => Self::AvgDistinct,
            Self::ArrayAgg | Self::ArrayAggDistinct => Self::ArrayAggDistinct,
            Self::StringAgg | Self::StringAggDistinct => Self::StringAggDistinct,
            Self::JsonbAgg | Self::JsonbAggDistinct => Self::JsonbAggDistinct,
            Self::StddevSamp | Self::StddevSampDistinct => Self::StddevSampDistinct,
            Self::StddevPop | Self::StddevPopDistinct => Self::StddevPopDistinct,
            Self::VarSamp | Self::VarSampDistinct => Self::VarSampDistinct,
            Self::VarPop | Self::VarPopDistinct => Self::VarPopDistinct,
            Self::Min
            | Self::Max
            | Self::BoolAnd
            | Self::BoolOr
            | Self::JsonbObjectAgg
            | Self::PercentileCont
            | Self::PercentileDisc => self,
        }
    }

    /// The function over every value, and whether `self` is over the distinct ones.
    #[must_use]
    pub fn plain(self) -> (Self, bool) {
        match self {
            Self::CountDistinct => (Self::Count, true),
            Self::SumDistinct => (Self::Sum, true),
            Self::AvgDistinct => (Self::Avg, true),
            Self::ArrayAggDistinct => (Self::ArrayAgg, true),
            Self::StringAggDistinct => (Self::StringAgg, true),
            Self::JsonbAggDistinct => (Self::JsonbAgg, true),
            Self::StddevSampDistinct => (Self::StddevSamp, true),
            Self::StddevPopDistinct => (Self::StddevPop, true),
            Self::VarSampDistinct => (Self::VarSamp, true),
            Self::VarPopDistinct => (Self::VarPop, true),
            f => (f, false),
        }
    }

    /// An output column's default name: `count(distinct x)`, `sum(x)`, `count(*)`.
    pub fn output_name(self, column: Option<&str>) -> String {
        let distinct = if self.plain().1 { "distinct " } else { "" };
        format!("{}({distinct}{})", self.name(), column.unwrap_or("*"))
    }

    /// The result type over an input of type `input` (docs/internals/sql-and-types.md), `None` when the
    /// function does not take the type.
    pub fn output_type(self, input: DataType) -> Option<DataType> {
        match self.plain().0 {
            Self::Sum => input.sum_type(),
            Self::Avg => input.avg_type(),
            Self::StddevSamp | Self::StddevPop | Self::VarSamp | Self::VarPop => {
                input.is_numeric().then_some(DataType::Float64)
            }
            Self::PercentileCont => {
                if input == DataType::Interval {
                    Some(DataType::Interval)
                } else if input.is_numeric() {
                    Some(DataType::Float64)
                } else {
                    None
                }
            }
            Self::PercentileDisc => input.is_orderable().then_some(input),
            Self::Min | Self::Max => input.is_orderable().then_some(input),
            Self::BoolAnd | Self::BoolOr => (input == DataType::Bool).then_some(DataType::Bool),
            Self::ArrayAgg => DataType::array_of(input),
            Self::StringAgg => Some(DataType::Text),
            Self::JsonbAgg | Self::JsonbObjectAgg => Some(DataType::Json),
            _ => Some(DataType::Int64),
        }
    }
}

/// An aggregate over a column, or `COUNT(*)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agg {
    /// The function.
    pub func: AggFunc,
    /// The column; `None` only for `COUNT(*)`.
    pub column: Option<String>,
}

impl Agg {
    /// The aggregate over the column's distinct values ([`AggFunc::distinct`]).
    #[must_use]
    pub fn distinct(mut self) -> Self {
        self.func = self.func.distinct();
        self
    }
}

/// `COUNT(*)`.
pub fn count_star() -> Agg {
    Agg {
        func: AggFunc::Count,
        column: None,
    }
}

macro_rules! agg_builders {
    ($($name:ident => $func:ident),*) => {
        $(
            #[doc = concat!("`", stringify!($name), "(column)`.")]
            pub fn $name(column: &str) -> Agg {
                Agg { func: AggFunc::$func, column: Some(column.to_owned()) }
            }
        )*
    };
}

agg_builders!(count => Count, sum => Sum, min => Min, max => Max, avg => Avg);

/// Sort direction and `NULL` placement (`ADR-0029`).
///
/// `Asc` (`ASC NULLS FIRST`) and `Desc` (`DESC NULLS LAST`) match Rust `Value::Ord` and the
/// ordered-index key encoding. `AscNullsLast` (`ASC NULLS LAST`) and `DescNullsFirst`
/// (`DESC NULLS FIRST`) match PostgreSQL SQL `ORDER BY` defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Ascending, `NULL` first (`ASC NULLS FIRST`, `Value::Ord`).
    Asc,
    /// Descending, `NULL` last (`DESC NULLS LAST`, reverse of `Value::Ord`).
    Desc,
    /// Ascending, `NULL` last (`ASC NULLS LAST`, PostgreSQL SQL default for `ASC`).
    AscNullsLast,
    /// Descending, `NULL` first (`DESC NULLS FIRST`, PostgreSQL SQL default for `DESC`).
    DescNullsFirst,
}

impl Order {
    /// Whether non-`NULL` values sort descending.
    #[inline]
    pub const fn is_desc(self) -> bool {
        matches!(self, Self::Desc | Self::DescNullsFirst)
    }

    /// Whether `NULL` sorts before all non-`NULL` values (`NULLS FIRST`).
    #[inline]
    pub const fn nulls_first(self) -> bool {
        matches!(self, Self::Asc | Self::DescNullsFirst)
    }

    /// Constructs an [`Order`] from `(desc, nulls_first)`.
    #[inline]
    pub const fn new(desc: bool, nulls_first: bool) -> Self {
        match (desc, nulls_first) {
            (false, true) => Self::Asc,
            (true, false) => Self::Desc,
            (false, false) => Self::AscNullsLast,
            (true, true) => Self::DescNullsFirst,
        }
    }

    /// PostgreSQL SQL default for `ASC` (`NULLS LAST`) / `DESC` (`NULLS FIRST`).
    #[inline]
    pub const fn sql_default(desc: bool) -> Self {
        Self::new(desc, desc)
    }

    /// Compares two values under this sort direction and `NULL` placement.
    #[inline]
    pub fn cmp_values(self, a: &Value, b: &Value) -> core::cmp::Ordering {
        use core::cmp::Ordering;
        match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => {
                if self.nulls_first() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Value::Null) => {
                if self.nulls_first() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (x, y) => {
                let ord = x.sql_order_cmp(y);
                if self.is_desc() { ord.reverse() } else { ord }
            }
        }
    }

    /// Short display label for plan explain output.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
            Self::AscNullsLast => "asc nulls last",
            Self::DescNullsFirst => "desc nulls first",
        }
    }
}

/// A logical query on one table.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    /// Table name.
    pub table: String,
    /// Filter; rows where it is `TRUE` are kept.
    pub filter: Option<Expr>,
    /// Output columns of a non-aggregate query; empty means all columns.
    pub select: Vec<String>,
    /// Grouping columns.
    pub group_by: Vec<String>,
    /// Aggregates.
    pub aggs: Vec<Agg>,
    /// Sort keys by output column name.
    pub order_by: Vec<(String, Order)>,
    /// Maximum number of output rows.
    pub limit: Option<usize>,
    /// Forced access path (tests); `None` selects by rule.
    pub force: Option<AccessPath>,
}

impl Query {
    /// A query reading all of `table`.
    pub fn table(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            filter: None,
            select: Vec::new(),
            group_by: Vec::new(),
            aggs: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            force: None,
        }
    }

    /// Adds a filter (combined with an existing one by `AND`).
    #[must_use]
    pub fn filter(mut self, e: Expr) -> Self {
        self.filter = Some(match self.filter.take() {
            Some(f) => f.and(e),
            None => e,
        });
        self
    }

    /// Sets the output columns.
    #[must_use]
    pub fn select<'a>(mut self, columns: impl IntoIterator<Item = &'a str>) -> Self {
        self.select = columns.into_iter().map(str::to_owned).collect();
        self
    }

    /// Sets the grouping columns.
    #[must_use]
    pub fn group_by<'a>(mut self, columns: impl IntoIterator<Item = &'a str>) -> Self {
        self.group_by = columns.into_iter().map(str::to_owned).collect();
        self
    }

    /// Adds an aggregate.
    #[must_use]
    pub fn agg(mut self, agg: Agg) -> Self {
        self.aggs.push(agg);
        self
    }

    /// Adds a sort key.
    #[must_use]
    pub fn order_by(mut self, column: &str, order: Order) -> Self {
        self.order_by.push((column.to_owned(), order));
        self
    }

    /// Limits the output.
    #[must_use]
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }

    /// Forces an access path.
    #[must_use]
    pub fn force_access_path(mut self, path: AccessPath) -> Self {
        self.force = Some(path);
        self
    }

    /// Whether the query aggregates (has aggregates or grouping).
    pub fn is_aggregate(&self) -> bool {
        !self.aggs.is_empty() || !self.group_by.is_empty()
    }

    /// Binds names and checks types against the table (docs/internals/sql-and-types.md: no implicit casts).
    pub fn bind(&self, table: &TableDef) -> Result<BoundQuery> {
        // Names bind to live slots only (a dropped name is free for reuse).
        let column = |name: &str| -> Result<(ColumnId, DataType)> {
            table
                .live_column_named(name)
                .map(|id| (id, table.columns[id.index()].data_type))
                .ok_or_else(|| Error::UnknownColumnName {
                    name: name.to_owned(),
                })
        };
        let filter = match &self.filter {
            None => None,
            Some(e) => {
                let bound = bind_expr(
                    e,
                    &column,
                    crate::DepthBudget::new(crate::DEFAULT_RECURSION_DEPTH * 2),
                )?;
                if !is_boolean(&bound) {
                    return invalid("the filter is not boolean");
                }
                Some(bound)
            }
        };
        let mut output = Vec::new();
        let (select, group_by, aggs) = if self.is_aggregate() {
            if !self.select.is_empty() {
                return invalid("select columns with aggregates (use group_by)");
            }
            let mut group_by = Vec::new();
            for name in &self.group_by {
                let (id, t) = column(name)?;
                if t == DataType::Json {
                    return invalid("GROUP BY on Json");
                }
                group_by.push(id);
                output.push((name.clone(), t));
            }
            let mut aggs = Vec::new();
            for agg in &self.aggs {
                let (bound, name, t) = bind_agg(agg, &column)?;
                aggs.push(bound);
                output.push((name, t));
            }
            (Vec::new(), group_by, aggs)
        } else {
            let names: Vec<String> = if self.select.is_empty() {
                table.live_columns().map(|(_, c)| c.name.clone()).collect()
            } else {
                self.select.clone()
            };
            let mut select = Vec::new();
            for name in names {
                let (id, t) = column(&name)?;
                select.push(id);
                output.push((name, t));
            }
            (select, Vec::new(), Vec::new())
        };
        for (i, (name, _)) in output.iter().enumerate() {
            if output[..i].iter().any(|(n, _)| n == name) {
                return invalid(&format!("duplicate output column {name:?}"));
            }
        }
        let mut order_by = Vec::new();
        for (name, order) in &self.order_by {
            let position = output
                .iter()
                .position(|(n, _)| n == name)
                .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
            if !output[position].1.is_orderable() {
                return invalid("ORDER BY on Json");
            }
            order_by.push((position, *order));
        }
        Ok(BoundQuery {
            filter,
            select,
            group_by,
            aggs,
            order_by,
            limit: self.limit,
            output,
        })
    }
}

/// Whether an expression is boolean or a NULL literal (a filter, an `AND`/`OR`/`NOT`
/// operand).
fn is_boolean(e: &BoundExpr) -> bool {
    e.data_type().is_none_or(|t| t.kind() == TypeKind::Bool)
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(Error::InvalidQuery {
        kind: crate::QueryErrorKind::Syntax,
        message: message.to_owned(),
    })
}

fn bind_expr(
    e: &Expr,
    column: &impl Fn(&str) -> Result<(ColumnId, DataType)>,
    budget: crate::DepthBudget,
) -> Result<BoundExpr> {
    let budget = budget.enter("depth", || "expression binding".to_owned())?;
    let boolean = |b: &BoundExpr, what: &str| {
        if is_boolean(b) {
            Ok(())
        } else {
            invalid(&format!("{what} needs boolean operands"))
        }
    };
    Ok(match e {
        Expr::Column(name) => {
            let (id, t) = column(name)?;
            BoundExpr::Column(id, t)
        }
        Expr::Literal(v) => BoundExpr::Literal(v.clone()),
        Expr::Cmp(op, a, b) => {
            let (a, b) = (bind_expr(a, column, budget)?, bind_expr(b, column, budget)?);
            // docs/internals/sql-and-types.md: same kind, and a decimal's scale (not its precision).
            match (a.data_type(), b.data_type()) {
                (Some(x), Some(y)) if !DataType::comparable(x, y) => {
                    return Err(Error::query_error(
                        crate::QueryErrorKind::UndefinedFunction,
                        format!("comparison of {x:?} with {y:?}"),
                    ));
                }
                (Some(DataType::Json), _) | (_, Some(DataType::Json))
                    if !matches!(op, CmpOp::Eq | CmpOp::Ne) =>
                {
                    return invalid("Json supports only = and <>");
                }
                _ => {}
            }
            BoundExpr::Cmp(*op, Box::new(a), Box::new(b))
        }
        Expr::And(a, b) | Expr::Or(a, b) => {
            let (x, y) = (bind_expr(a, column, budget)?, bind_expr(b, column, budget)?);
            boolean(&x, "AND/OR")?;
            boolean(&y, "AND/OR")?;
            if matches!(e, Expr::And(..)) {
                BoundExpr::And(Box::new(x), Box::new(y))
            } else {
                BoundExpr::Or(Box::new(x), Box::new(y))
            }
        }
        Expr::Not(a) => {
            let x = bind_expr(a, column, budget)?;
            boolean(&x, "NOT")?;
            BoundExpr::Not(Box::new(x))
        }
        Expr::IsNull(a) => BoundExpr::IsNull(Box::new(bind_expr(a, column, budget)?)),
    })
}

fn bind_agg(
    agg: &Agg,
    column: &impl Fn(&str) -> Result<(ColumnId, DataType)>,
) -> Result<(BoundAgg, String, DataType)> {
    let Some(name) = &agg.column else {
        if agg.func != AggFunc::Count {
            return invalid("only COUNT takes *");
        }
        let bound = BoundAgg {
            func: AggFunc::Count,
            column: None,
            input: DataType::Int64,
        };
        return Ok((bound, "count(*)".to_owned(), DataType::Int64));
    };
    let (id, input) = column(name)?;
    let Some(output) = agg.func.output_type(input) else {
        return invalid(&format!("{}({input:?})", agg.func.name()));
    };
    let bound = BoundAgg {
        func: agg.func,
        column: Some(id),
        input,
    };
    Ok((bound, agg.func.output_name(Some(name)), output))
}

/// A bound, type-checked expression.
#[derive(Clone, Debug, PartialEq)]
pub enum BoundExpr {
    /// A column with its type.
    Column(ColumnId, DataType),
    /// A constant.
    Literal(Value),
    /// A comparison of operands of one type (or a NULL literal).
    Cmp(CmpOp, Box<BoundExpr>, Box<BoundExpr>),
    /// Conjunction.
    And(Box<BoundExpr>, Box<BoundExpr>),
    /// Disjunction.
    Or(Box<BoundExpr>, Box<BoundExpr>),
    /// Negation.
    Not(Box<BoundExpr>),
    /// `IS NULL`.
    IsNull(Box<BoundExpr>),
    /// SQL `[NOT] LIKE` (`%` matches any sequence of chars, `_` matches any single char).
    Like {
        /// Subject text expression.
        expr: Box<BoundExpr>,
        /// Pattern text expression.
        pattern: Box<BoundExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// `column IN (values)`: what an `OR` of equalities on one column simplifies to.
    InList(alloc::sync::Arc<InList>),
}

impl Drop for BoundExpr {
    fn drop(&mut self) {
        fn take_children(e: &mut BoundExpr, stack: &mut Vec<BoundExpr>) {
            match e {
                BoundExpr::Column(..) | BoundExpr::Literal(_) | BoundExpr::InList(_) => {}
                BoundExpr::Cmp(_, a, b)
                | BoundExpr::And(a, b)
                | BoundExpr::Or(a, b)
                | BoundExpr::Like {
                    expr: a,
                    pattern: b,
                    ..
                } => {
                    let placeholder = BoundExpr::Literal(Value::Null);
                    stack.push(core::mem::replace(a.as_mut(), placeholder));
                    stack.push(core::mem::replace(
                        b.as_mut(),
                        BoundExpr::Literal(Value::Null),
                    ));
                }
                BoundExpr::Not(inner) | BoundExpr::IsNull(inner) => {
                    stack.push(core::mem::replace(
                        inner.as_mut(),
                        BoundExpr::Literal(Value::Null),
                    ));
                }
            }
        }
        let mut stack = Vec::new();
        take_children(self, &mut stack);
        while let Some(mut node) = stack.pop() {
            take_children(&mut node, &mut stack);
        }
    }
}

/// A list of values a column is tested against (`x IN (...)`, or `x = a OR x = b`): NULL
/// for a NULL value of the column, TRUE for a value in the list, otherwise NULL when the
/// list held a NULL, else FALSE (SQL's three values).
#[derive(Clone, Debug)]
pub struct InList {
    column: ColumnId,
    data_type: DataType,
    values: Vec<Value>,
    has_null: bool,
    /// Built at the first batch: the planner's lists are never probed.
    #[cfg(feature = "std")]
    ints: std::sync::OnceLock<Option<IntSet>>,
    #[cfg(not(feature = "std"))]
    ints: Option<IntSet>,
}

impl PartialEq for InList {
    fn eq(&self, other: &Self) -> bool {
        // Not the set: it is built from the values at the first use.
        (self.column, self.data_type, self.has_null)
            == (other.column, other.data_type, other.has_null)
            && self.values == other.values
    }
}

fn build_int_set(values: &[Value]) -> Option<IntSet> {
    let ints: Option<Vec<i64>> = values
        .iter()
        .map(|v| match v.physical() {
            crate::Physical::I16(x) => Some(i64::from(x)),
            crate::Physical::I32(x) => Some(i64::from(x)),
            crate::Physical::I64(x) => Some(x),
            _ => None,
        })
        .collect();
    ints.filter(|v| !v.is_empty()).map(|v| IntSet::new(&v))
}

impl InList {
    /// The values a printed list shows before their count.
    pub const SHOWN: usize = 8;

    /// The list over `column` of type `data_type`: `values` are literals the type admits
    /// (the caller's rule), in any order and with repeats; NULLs among them set
    /// [`InList::has_null`].
    pub fn new(column: ColumnId, data_type: DataType, mut values: Vec<Value>) -> Self {
        let before = values.len();
        values.retain(|v| *v != Value::Null);
        let has_null = values.len() != before;
        values.sort();
        values.dedup();
        #[cfg(not(feature = "std"))]
        let ints = build_int_set(&values);
        Self {
            column,
            data_type,
            values,
            has_null,
            #[cfg(feature = "std")]
            ints: std::sync::OnceLock::new(),
            #[cfg(not(feature = "std"))]
            ints,
        }
    }

    /// The values, for a longer list.
    pub fn into_values(self) -> Vec<Value> {
        self.values
    }

    /// The column.
    pub fn column(&self) -> ColumnId {
        self.column
    }

    /// The column's type.
    pub fn data_type(&self) -> DataType {
        self.data_type
    }

    /// The distinct non-NULL values, ascending.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Whether the list held a NULL.
    pub fn has_null(&self) -> bool {
        self.has_null
    }

    /// The set of the values' integers, when every value is stored as one.
    pub fn ints(&self) -> Option<&IntSet> {
        #[cfg(feature = "std")]
        {
            self.ints
                .get_or_init(|| build_int_set(&self.values))
                .as_ref()
        }
        #[cfg(not(feature = "std"))]
        {
            self.ints.as_ref()
        }
    }

    /// The same list over another column.
    pub fn on(&self, column: ColumnId) -> Self {
        Self {
            column,
            ..self.clone()
        }
    }

    /// The answer for a value in the list (`found`) or not, for a non-NULL value.
    #[inline]
    pub fn answer(&self, found: bool) -> Option<bool> {
        if found {
            Some(true)
        } else if self.has_null {
            None
        } else {
            Some(false)
        }
    }

    /// The three-valued result for one value of the column.
    pub fn eval(&self, v: &Value) -> Value {
        if *v == Value::Null {
            return Value::Null;
        }
        self.answer(self.values.binary_search(v).is_ok())
            .map_or(Value::Null, Value::Bool)
    }
}

/// A set of integers built once and probed per row: a bitmap over the range when the range
/// is at most [`IntSet::BITS_PER_VALUE`] bits per value, else an open-addressing table.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub enum IntSet {
    /// Bit `x - lo` is set for each value `x`.
    Bits {
        /// Lowest value in the bitmap.
        lo: i64,
        /// Packed membership bits.
        bits: Vec<u64>,
    },
    /// Slots of `mask + 1` (a power of two, at least twice the values): `vacant` marks an
    /// empty slot and is itself in the set when `holds_vacant`.
    Table {
        /// Open-addressing hash slots.
        slots: Vec<i64>,
        /// Bitmask (`slots.len() - 1`).
        mask: usize,
        /// Sentinel marking empty slots.
        vacant: i64,
        /// Whether `vacant` itself is a member.
        holds_vacant: bool,
    },
}

impl IntSet {
    const BITS_PER_VALUE: u128 = 64;

    /// The set of `values` (not empty, ascending).
    fn new(values: &[i64]) -> Self {
        let (lo, hi) = (values[0], values[values.len() - 1]);
        let span = (i128::from(hi) - i128::from(lo)).unsigned_abs() + 1;
        if span <= values.len() as u128 * Self::BITS_PER_VALUE {
            let mut bits = vec![0u64; (span as usize).div_ceil(64)];
            for x in values {
                let at = x.wrapping_sub(lo) as u64 as usize;
                bits[at / 64] |= 1 << (at % 64);
            }
            return Self::Bits { lo, bits };
        }
        let vacant = i64::MIN;
        let mask = (values.len() * 2).next_power_of_two() - 1;
        let mut slots = vec![vacant; mask + 1];
        let mut holds_vacant = false;
        for &x in values {
            if x == vacant {
                holds_vacant = true;
                continue;
            }
            let mut at = Self::slot(x, mask);
            while slots[at] != vacant {
                at = (at + 1) & mask;
            }
            slots[at] = x;
        }
        Self::Table {
            slots,
            mask,
            vacant,
            holds_vacant,
        }
    }

    #[inline]
    fn slot(x: i64, mask: usize) -> usize {
        // Fibonacci hashing: the high bits of the product spread close keys.
        ((x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask
    }

    /// Whether `x` is in the set.
    #[inline]
    pub fn contains(&self, x: i64) -> bool {
        match self {
            Self::Bits { lo, bits } => {
                let at = x.wrapping_sub(*lo) as u64;
                x >= *lo
                    && bits
                        .get((at / 64) as usize)
                        .is_some_and(|w| w >> (at % 64) & 1 == 1)
            }
            Self::Table {
                slots,
                mask,
                vacant,
                holds_vacant,
            } => {
                if x == *vacant {
                    return *holds_vacant;
                }
                let mut at = Self::slot(x, *mask);
                loop {
                    let s = slots[at];
                    if s == x {
                        return true;
                    }
                    if s == *vacant {
                        return false;
                    }
                    at = (at + 1) & mask;
                }
            }
        }
    }
}

pub use crate::LikePattern;

/// SQL `LIKE` of one text and one pattern ([`LikePattern`]).
pub fn sql_like_match(text: &str, pattern: &str) -> bool {
    LikePattern::new(pattern).matches(text)
}

/// The matcher before [`LikePattern`] (non-recursive, O(N×M), a buffer of characters per
/// call): the reference of its tests.
#[cfg(test)]
fn like_reference(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

/// 3-valued SQL `[NOT] LIKE` evaluation over `Value`s.
pub fn eval_like(val: &Value, pat: &Value, negated: bool) -> Value {
    match (val, pat) {
        (Value::Text(s), Value::Text(p)) => {
            let matched = sql_like_match(s, p);
            Value::Bool(if negated { !matched } else { matched })
        }
        _ => Value::Null,
    }
}

impl BoundExpr {
    /// The result type; `None` for a NULL literal.
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Self::Column(_, t) => Some(*t),
            Self::Literal(v) => DataType::of_literal(v),
            _ => Some(DataType::Bool),
        }
    }

    /// Appends the top-level conjuncts (`a AND (b AND c)` → `[a, b, c]`) into `out`.
    pub fn push_conjuncts<'a>(&'a self, out: &mut Vec<&'a BoundExpr>) {
        let mut stack = vec![self];
        while let Some(cur) = stack.pop() {
            match cur {
                Self::And(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                other => out.push(other),
            }
        }
    }

    /// Visits each top-level conjunct (`a AND (b AND c)` → `a`, `b`, `c`) in left-to-right order.
    pub fn for_each_conjunct<'a>(&'a self, f: &mut impl FnMut(&'a BoundExpr)) {
        let mut stack = vec![self];
        while let Some(cur) = stack.pop() {
            match cur {
                Self::And(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                other => f(other),
            }
        }
    }

    /// The top-level conjuncts (`a AND (b AND c)` → `[a, b, c]`).
    pub fn conjuncts(&self) -> Vec<&BoundExpr> {
        let mut out = Vec::new();
        self.push_conjuncts(&mut out);
        out
    }

    /// `column op literal` (either side order, normalized to column on the left) with a
    /// non-NULL literal.
    pub fn as_column_cmp(&self) -> Option<(ColumnId, CmpOp, &Value)> {
        let Self::Cmp(op, a, b) = self else {
            return None;
        };
        match (a.as_ref(), b.as_ref()) {
            (Self::Column(c, _), Self::Literal(v)) if *v != Value::Null => Some((*c, *op, v)),
            (Self::Literal(v), Self::Column(c, _)) if *v != Value::Null => {
                Some((*c, op.flipped(), v))
            }
            _ => None,
        }
    }

    /// Every column the expression reads.
    pub fn columns(&self, out: &mut Vec<ColumnId>) {
        let mut stack = vec![self];
        while let Some(cur) = stack.pop() {
            match cur {
                Self::Column(c, _) => {
                    if !out.contains(c) {
                        out.push(*c);
                    }
                }
                Self::Literal(_) => {}
                Self::Cmp(_, a, b) | Self::And(a, b) | Self::Or(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Self::Like { expr, pattern, .. } => {
                    stack.push(pattern);
                    stack.push(expr);
                }
                Self::Not(a) | Self::IsNull(a) => stack.push(a),
                Self::InList(list) => {
                    if !out.contains(&list.column) {
                        out.push(list.column);
                    }
                }
            }
        }
    }
}

impl core::fmt::Display for BoundExpr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Column(c, _) => write!(f, "#{}", c.get()),
            Self::Literal(v) => write!(f, "{v:?}"),
            Self::Cmp(op, a, b) => write!(f, "({a} {} {b})", op.symbol()),
            Self::And(a, b) => write!(f, "({a} AND {b})"),
            Self::Or(a, b) => write!(f, "({a} OR {b})"),
            Self::Not(a) => write!(f, "(NOT {a})"),
            Self::IsNull(a) => write!(f, "({a} IS NULL)"),
            Self::Like {
                expr,
                pattern,
                negated,
            } => {
                let op = if *negated { "NOT LIKE" } else { "LIKE" };
                write!(f, "({expr} {op} {pattern})")
            }
            Self::InList(list) => {
                write!(f, "(#{} IN (", list.column.get())?;
                for (i, v) in list.values.iter().take(InList::SHOWN).enumerate() {
                    write!(f, "{}{v:?}", if i == 0 { "" } else { ", " })?;
                }
                if list.has_null {
                    write!(f, "{}Null", if list.values.is_empty() { "" } else { ", " })?;
                }
                if list.values.len() > InList::SHOWN {
                    write!(f, ", ... {} values", list.values.len())?;
                }
                write!(f, "))")
            }
        }
    }
}

/// A bound aggregate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundAgg {
    /// The function.
    pub func: AggFunc,
    /// The input column; `None` for `COUNT(*)`.
    pub column: Option<ColumnId>,
    /// The input column's type (`Int64` for `COUNT(*)`).
    pub input: DataType,
}

/// A query bound to a table.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundQuery {
    /// Filter.
    pub filter: Option<BoundExpr>,
    /// Output columns of a non-aggregate query.
    pub select: Vec<ColumnId>,
    /// Grouping columns.
    pub group_by: Vec<ColumnId>,
    /// Aggregates.
    pub aggs: Vec<BoundAgg>,
    /// Sort keys: output position and direction.
    pub order_by: Vec<(usize, Order)>,
    /// Row limit.
    pub limit: Option<usize>,
    /// Output column names and types.
    pub output: Vec<(String, DataType)>,
}

impl BoundQuery {
    /// Whether the query aggregates.
    pub fn is_aggregate(&self) -> bool {
        !self.aggs.is_empty() || !self.group_by.is_empty()
    }

    /// Every table column the query reads, in first-use order.
    pub fn needed_columns(&self) -> Vec<ColumnId> {
        self.needed_columns_with_filter(self.filter.as_ref())
    }

    /// Every table column the query reads when its filter is replaced by `filter`, in first-use
    /// order (avoids cloning `BoundQuery` during planning).
    pub fn needed_columns_with_filter(&self, filter: Option<&BoundExpr>) -> Vec<ColumnId> {
        let mut out = Vec::new();
        if let Some(f) = filter {
            f.columns(&mut out);
        }
        for c in self
            .select
            .iter()
            .chain(&self.group_by)
            .chain(self.aggs.iter().filter_map(|a| a.column.as_ref()))
        {
            if !out.contains(c) {
                out.push(*c);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The compiled matcher equals the matcher it replaced: random texts and patterns over a
    /// small alphabet with multi-byte characters, and the edge cases.
    #[test]
    fn a_compiled_like_pattern_equals_the_reference() {
        use rand::{RngExt, SeedableRng};
        for (text, pattern) in [
            ("", ""),
            ("", "%"),
            ("", "_"),
            ("a", ""),
            ("abc", "%%%"),
            ("abc", "abcd%"),
            ("abc", "%abcd"),
            ("aba", "ab%ba"),
            ("abba", "ab%ba"),
            ("aXbXc", "a%b%c"),
            ("abab", "%ab"),
            ("žluťoučký", "ž%ť%ý"),
            ("žluťoučký", "_luť%"),
            ("é", "_"),
            ("é", "__"),
        ] {
            assert_eq!(
                sql_like_match(text, pattern),
                like_reference(text, pattern),
                "{text:?} LIKE {pattern:?}"
            );
        }
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(11));
        let word = |rng: &mut rand_chacha::ChaCha8Rng, alphabet: &[char], max: usize| -> String {
            (0..rng.random_range(0..=max))
                .map(|_| alphabet[rng.random_range(0..alphabet.len())])
                .collect()
        };
        for _ in 0..20_000 {
            let text = word(&mut rng, &['a', 'b', 'é', '好'], 9);
            // A pattern with `_` and one without, so both forms run.
            for alphabet in [
                &['a', 'b', 'é', '好', '%', '%', '_'][..],
                &['a', 'b', 'é', '%'][..],
            ] {
                let pattern = word(&mut rng, alphabet, 6);
                let compiled = LikePattern::new(&pattern);
                assert_eq!(
                    compiled.matches(&text),
                    like_reference(&text, &pattern),
                    "{text:?} LIKE {pattern:?}"
                );
            }
        }
    }
    use crate::ids::TableId;
    use crate::schema::ColumnDef;

    fn items() -> TableDef {
        let c = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        TableDef {
            id: TableId::ZERO,
            name: crate::ObjectName::in_public("items"),
            columns: vec![
                c("id", DataType::Int64, false),
                c("category", DataType::Text, false),
                c("value", DataType::Float64, true),
                c("payload", DataType::Json, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(crate::ids::IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn err(q: &Query) -> String {
        q.bind(&items()).unwrap_err().to_string()
    }

    #[test]
    fn binding_checks_names_and_types() {
        let q = Query::table("items");
        assert!(err(&q.clone().filter(col("nope").eq(lit(1)))).contains("nope"));
        assert!(err(&q.clone().filter(col("id").eq(lit(1.0)))).contains("comparison"));
        assert!(err(&q.clone().filter(col("payload").lt(col("payload")))).contains("Json"));
        assert!(err(&q.clone().filter(col("id"))).contains("boolean"));
        assert!(err(&q.clone().filter(col("id").eq(lit(1)).and(col("id")))).contains("boolean"));
        assert!(err(&q.clone().agg(sum("category"))).contains("sum"));
        assert!(err(&q.clone().agg(max("payload"))).contains("max"));
        assert!(err(&q.clone().select(["id"]).agg(count_star())).contains("aggregates"));
        assert!(err(&q.clone().select(["id"]).order_by("value", Order::Asc)).contains("value"));
        assert!(err(&q.clone().group_by(["payload"])).contains("Json"));
        assert!(err(&q.clone().order_by("payload", Order::Asc)).contains("Json"));
        assert!(err(&q.clone().agg(count_star()).agg(count_star())).contains("duplicate"));
        assert!(err(&q.clone().select(["id", "id"])).contains("duplicate"));
        let ok = q
            .clone()
            .filter(col("value").gt(lit(1.0)).or(col("value").is_null()))
            .filter(lit(Value::Null).eq(col("id")))
            .group_by(["category"])
            .agg(count_star())
            .agg(avg("id"))
            .agg(sum("value"))
            .order_by("sum(value)", Order::Desc)
            .bind(&items())
            .unwrap();
        assert_eq!(
            ok.output,
            vec![
                ("category".to_owned(), DataType::Text),
                ("count(*)".to_owned(), DataType::Int64),
                ("avg(id)".to_owned(), DataType::Float64),
                ("sum(value)".to_owned(), DataType::Float64),
            ]
        );
        assert_eq!(ok.order_by, vec![(3, Order::Desc)]);
        assert_eq!(
            ok.needed_columns(),
            vec![ColumnId::new(2), ColumnId::ZERO, ColumnId::new(1)]
        );
        assert_eq!(ok.filter.as_ref().unwrap().conjuncts().len(), 2);
    }

    /// Names bind to live slots: a dropped name is unknown, a reused name binds the new slot,
    /// and `SELECT *` skips the dropped slot (matches `schema.rs`'s `evolve_conform_and_slot`:
    /// `items`, then add `n`, rename `category` to `cat`, drop it, add `cat` again).
    #[test]
    fn names_bind_to_live_slots() {
        use crate::ids::Timestamp;
        use crate::schema::SchemaChange;
        let c = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        let d = TableDef {
            id: TableId::ZERO,
            name: crate::ObjectName::in_public("items"),
            columns: vec![
                c("id", DataType::Int64, false),
                c("category", DataType::Text, false),
                c("value", DataType::Float64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(crate::ids::IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let add = SchemaChange::AddColumn {
            column: c("n", DataType::Int64, false),
            default: Value::Int64(9),
        };
        let d2 = d.evolve(&add, Timestamp::new(4), 2).unwrap();
        let rename = SchemaChange::RenameColumn {
            column: ColumnId::new(1),
            name: "cat".to_owned(),
        };
        let d3 = d2.evolve(&rename, Timestamp::new(5), 3).unwrap();
        let drop = SchemaChange::DropColumn {
            column: ColumnId::new(1),
        };
        let d4 = d3.evolve(&drop, Timestamp::new(6), 4).unwrap();
        let reuse = SchemaChange::AddColumn {
            column: c("cat", DataType::Text, true),
            default: Value::Null,
        };
        let bind = |def: &TableDef, name: &str| {
            Query::table("items")
                .select([name])
                .bind(def)
                .map(|q| q.select)
        };
        assert!(matches!(
            bind(&d4, "cat"),
            Err(Error::UnknownColumnName { .. })
        ));
        let d5 = d4.evolve(&reuse, Timestamp::new(7), 5).unwrap();
        assert_eq!(bind(&d5, "cat").unwrap(), vec![ColumnId::new(4)]);
        let all = Query::table("items").bind(&d5).unwrap().select;
        assert_eq!(all.len(), 4, "SELECT * skips the dropped slot: {all:?}");
    }

    #[test]
    fn column_comparisons_are_normalized() {
        let b = Query::table("items")
            .filter(lit(3).lt(col("id")))
            .bind(&items())
            .unwrap();
        assert_eq!(
            b.filter.unwrap().as_column_cmp(),
            Some((ColumnId::ZERO, CmpOp::Gt, &Value::Int64(3)))
        );
    }

    #[test]
    fn order_nulls_semantics() {
        use core::cmp::Ordering;
        assert_eq!(Order::sql_default(false), Order::AscNullsLast);
        assert_eq!(Order::sql_default(true), Order::DescNullsFirst);

        for (desc, nulls_first, expected) in [
            (false, true, Order::Asc),
            (false, false, Order::AscNullsLast),
            (true, false, Order::Desc),
            (true, true, Order::DescNullsFirst),
        ] {
            let ord = Order::new(desc, nulls_first);
            assert_eq!(ord, expected);
            assert_eq!(ord.is_desc(), desc);
            assert_eq!(ord.nulls_first(), nulls_first);
            assert_eq!(ord.cmp_values(&Value::Null, &Value::Null), Ordering::Equal);
            assert_eq!(
                ord.cmp_values(&Value::Null, &Value::Int64(1)),
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            );
            assert_eq!(
                ord.cmp_values(&Value::Int64(1), &Value::Null),
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            );
            assert_eq!(
                ord.cmp_values(&Value::Int64(1), &Value::Int64(2)),
                if desc {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            );
        }
    }
}
