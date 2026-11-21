//! Logical queries (Phase 6 spec, "Logical query"): a builder, binding against a table with
//! the ADR 0010 typing rules, and columnar result sets (ADR 0021). Evaluation lives elsewhere
//! (the engine's operators and the model's reference evaluator), so the two stay independent.

use std::fmt;

use crate::batch::{Column, ResultBatch};
use crate::error::{Error, Result};
use crate::ids::ColumnId;
use crate::schema::{DataType, TableDef};
use crate::types::TypeKind;
use crate::value::Value;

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
    pub fn holds(self, ordering: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::{Equal, Greater, Less};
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

/// A column reference.
pub fn col(name: &str) -> Expr {
    Expr::Column(name.to_owned())
}

/// A literal.
pub fn lit(value: impl Into<Value>) -> Expr {
    Expr::Literal(value.into())
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Int64(v)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Self::float(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::text(v)
    }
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

impl std::ops::Not for Expr {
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
}

impl AggFunc {
    fn name(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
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

/// Sort direction. `Asc` is the total value order with `NULL` first; `Desc` its reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Ascending.
    Asc,
    /// Descending.
    Desc,
}

/// A physical access path (Phase 6 spec, "Execution").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessPath {
    /// The row store.
    Row,
    /// A secondary index (bitmap or ordered).
    Index,
    /// Phase 15: the table authority's columnar scan (`Txn::scan_table_columns`); what the
    /// planner uses for column-primary tables, and forceable on every table. Phase 25b (ADR
    /// 0035): the projection path `Column` is deleted; this is the one columnar path.
    TableColumns,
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

    /// Binds names and checks types against the table (ADR 0010: no implicit casts).
    pub fn bind(&self, table: &TableDef) -> Result<BoundQuery> {
        // Phase 16: names bind to live slots only (a dropped name is free for reuse).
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
                let bound = bind_expr(e, &column)?;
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
        message: message.to_owned(),
    })
}

fn bind_expr(
    e: &Expr,
    column: &impl Fn(&str) -> Result<(ColumnId, DataType)>,
) -> Result<BoundExpr> {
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
            let (a, b) = (bind_expr(a, column)?, bind_expr(b, column)?);
            // ADR 0026 decision 5: same kind, and a decimal's scale (not its precision).
            match (a.data_type(), b.data_type()) {
                (Some(x), Some(y)) if !DataType::comparable(x, y) => {
                    return invalid(&format!("comparison of {x:?} with {y:?}"));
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
            let (x, y) = (bind_expr(a, column)?, bind_expr(b, column)?);
            boolean(&x, "AND/OR")?;
            boolean(&y, "AND/OR")?;
            if matches!(e, Expr::And(..)) {
                BoundExpr::And(Box::new(x), Box::new(y))
            } else {
                BoundExpr::Or(Box::new(x), Box::new(y))
            }
        }
        Expr::Not(a) => {
            let x = bind_expr(a, column)?;
            boolean(&x, "NOT")?;
            BoundExpr::Not(Box::new(x))
        }
        Expr::IsNull(a) => BoundExpr::IsNull(Box::new(bind_expr(a, column)?)),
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
    // ADR 0026 decision 5: the result types come from the input type.
    let output = match agg.func {
        AggFunc::Count => Some(DataType::Int64),
        AggFunc::Sum => input.sum_type(),
        AggFunc::Avg => input.avg_type(),
        AggFunc::Min | AggFunc::Max => input.is_orderable().then_some(input),
    };
    let Some(output) = output else {
        return invalid(&format!("{}({input:?})", agg.func.name()));
    };
    let bound = BoundAgg {
        func: agg.func,
        column: Some(id),
        input,
    };
    Ok((bound, format!("{}({name})", agg.func.name()), output))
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

    /// The top-level conjuncts (`a AND (b AND c)` → `[a, b, c]`).
    pub fn conjuncts(&self) -> Vec<&BoundExpr> {
        match self {
            Self::And(a, b) => {
                let mut out = a.conjuncts();
                out.extend(b.conjuncts());
                out
            }
            other => vec![other],
        }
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
        match self {
            Self::Column(c, _) => {
                if !out.contains(c) {
                    out.push(*c);
                }
            }
            Self::Literal(_) => {}
            Self::Cmp(_, a, b) | Self::And(a, b) | Self::Or(a, b) => {
                a.columns(out);
                b.columns(out);
            }
            Self::Not(a) | Self::IsNull(a) => a.columns(out),
        }
    }
}

impl std::fmt::Display for BoundExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Column(c, _) => write!(f, "#{}", c.get()),
            Self::Literal(v) => write!(f, "{v:?}"),
            Self::Cmp(op, a, b) => write!(f, "({a} {} {b})", op.symbol()),
            Self::And(a, b) => write!(f, "({a} AND {b})"),
            Self::Or(a, b) => write!(f, "({a} OR {b})"),
            Self::Not(a) => write!(f, "(NOT {a})"),
            Self::IsNull(a) => write!(f, "({a} IS NULL)"),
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
        let mut out = Vec::new();
        if let Some(f) = &self.filter {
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

/// A query result: named, typed output columns and the rows in the defined output order,
/// stored as column batches (ADR 0021). Equality is logical (see the `PartialEq` impl): it is
/// what Invariant 1 (snapshot equivalence) compares across access paths.
///
/// Invariants (checked by the constructors): every batch has `columns.len()` columns, column
/// `i` of type `columns[i].1`; no batch is empty (an empty result has no batches). Consumers
/// must not rely on batch boundaries.
#[derive(Clone)]
pub struct ResultSet {
    columns: Vec<(String, DataType)>,
    batches: Vec<ResultBatch>,
}

impl ResultSet {
    /// A result from column metadata and batches; drops empty batches.
    ///
    /// # Panics
    ///
    /// Panics if a batch's column count or a column's type does not match `columns`.
    pub fn new(columns: Vec<(String, DataType)>, batches: Vec<ResultBatch>) -> Self {
        let batches: Vec<ResultBatch> = batches.into_iter().filter(|b| !b.is_empty()).collect();
        for b in &batches {
            assert_eq!(
                b.columns().len(),
                columns.len(),
                "result batch column count differs from the output columns"
            );
            for (c, (name, t)) in b.columns().iter().zip(&columns) {
                assert_eq!(
                    c.data_type(),
                    *t,
                    "result column {name:?} has the wrong type"
                );
            }
        }
        Self { columns, batches }
    }

    /// One batch built with [`Column::push`] (plain `Text`); for tests and small results.
    ///
    /// # Panics
    ///
    /// Panics as [`ResultSet::new`], or if a value does not fit its column's type.
    pub fn from_rows(columns: Vec<(String, DataType)>, rows: Vec<Vec<Value>>) -> Self {
        if rows.is_empty() {
            return Self::new(columns, Vec::new());
        }
        let mut out: Vec<Column> = columns
            .iter()
            .map(|(_, t)| Column::with_capacity(*t, rows.len()))
            .collect();
        for row in &rows {
            assert_eq!(
                row.len(),
                columns.len(),
                "row width differs from the columns"
            );
            for (c, v) in out.iter_mut().zip(row) {
                c.push(v);
            }
        }
        Self::new(columns, vec![ResultBatch::new(out)])
    }

    /// Output column names and types.
    pub fn columns(&self) -> &[(String, DataType)] {
        &self.columns
    }

    /// The batches, in output order (none empty).
    pub fn batches(&self) -> &[ResultBatch] {
        &self.batches
    }

    /// The batches, by value.
    pub fn into_batches(self) -> Vec<ResultBatch> {
        self.batches
    }

    /// Total rows over all batches.
    pub fn row_count(&self) -> usize {
        self.batches.iter().map(ResultBatch::len).sum()
    }

    /// Whether the result has no rows.
    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    /// Borrowed row views in output order (no allocation per row).
    pub fn rows(&self) -> Rows<'_> {
        Rows {
            batches: &self.batches,
            batch: 0,
            row: 0,
            remaining: self.row_count(),
        }
    }

    /// Every row as values: the P0 shape, one `Vec` per row (the API-boundary cost, paid only
    /// by callers that want rows).
    pub fn to_rows(&self) -> Vec<Vec<Value>> {
        self.rows().map(|r| r.to_vec()).collect()
    }
}

/// Logical equality: same output columns, same number of rows, and equal values row by row in
/// order ([`Column`] equality per cell: `Dict` equals `Text` with the same strings, NULL slots
/// compare by validity only, floats as [`crate::value::F64`]), regardless of batch boundaries.
impl PartialEq for ResultSet {
    fn eq(&self, other: &Self) -> bool {
        if self.columns != other.columns || self.row_count() != other.row_count() {
            return false;
        }
        let same_boundaries = self.batches.len() == other.batches.len()
            && self
                .batches
                .iter()
                .zip(&other.batches)
                .all(|(a, b)| a.len() == b.len());
        if same_boundaries {
            return self
                .batches
                .iter()
                .zip(&other.batches)
                .all(|(a, b)| a.columns() == b.columns());
        }
        let width = self.columns.len();
        self.rows()
            .zip(other.rows())
            .all(|(a, b)| (0..width).all(|c| a.get(c) == b.get(c)))
    }
}

impl Eq for ResultSet {}

/// Rows shown before the `Debug` output truncates.
const DEBUG_ROWS: usize = 20;

/// Logical rows, not batches: the column metadata, `row_count`, then the first 20 rows as value
/// lists and `… (N more rows)`, so `assert_eq!` failures read like P0's row results.
impl fmt::Debug for ResultSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Shown<'a>(&'a ResultSet);
        impl fmt::Debug for Shown<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut list = f.debug_list();
                list.entries(self.0.rows().take(DEBUG_ROWS).map(|r| r.to_vec()));
                let more = self.0.row_count().saturating_sub(DEBUG_ROWS);
                if more > 0 {
                    list.entry(&format_args!("… ({more} more rows)"));
                }
                list.finish()
            }
        }
        f.debug_struct("ResultSet")
            .field("columns", &self.columns)
            .field("row_count", &self.row_count())
            .field("rows", &Shown(self))
            .finish()
    }
}

/// One row of a result, borrowed from its batch.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    batch: &'a ResultBatch,
    index: usize,
}

impl RowView<'_> {
    /// Number of values (output columns).
    pub fn len(&self) -> usize {
        self.batch.columns().len()
    }

    /// Whether the row has no values (never, for a valid result).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value of output column `c` (one `Value`; text and JSON clone an `Arc`).
    ///
    /// # Panics
    ///
    /// Panics if `c` is out of bounds.
    pub fn get(&self, c: usize) -> Value {
        self.batch.column(c).get(self.index)
    }

    /// The row's values (one `Vec`).
    pub fn to_vec(&self) -> Vec<Value> {
        (0..self.len()).map(|c| self.get(c)).collect()
    }
}

impl fmt::Debug for RowView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RowView").field(&self.to_vec()).finish()
    }
}

/// Iterator over a result's rows in output order, batch by batch.
#[derive(Clone)]
pub struct Rows<'a> {
    batches: &'a [ResultBatch],
    batch: usize,
    row: usize,
    remaining: usize,
}

impl<'a> Iterator for Rows<'a> {
    type Item = RowView<'a>;

    fn next(&mut self) -> Option<RowView<'a>> {
        while let Some(batch) = self.batches.get(self.batch) {
            if self.row < batch.len() {
                let view = RowView {
                    batch,
                    index: self.row,
                };
                self.row += 1;
                self.remaining -= 1;
                return Some(view);
            }
            self.batch += 1;
            self.row = 0;
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Rows<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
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
            name: "items".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c("category", DataType::Text, false),
                c("value", DataType::Float64, true),
                c("payload", DataType::Json, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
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
}

/// Phase 12 test plan U2–U4: result construction, logical equality and `Debug`, row views.
#[cfg(test)]
mod result_tests {
    use super::*;
    use crate::batch::testing::{column, value};
    use proptest::prelude::*;

    /// Seeds of one row: `Int64`, `Text`, `Float64` (kinds 0, 3, 1).
    type Seeds = [Option<u8>; 3];
    const KINDS: [usize; 3] = [0, 3, 1];

    fn meta() -> Vec<(String, DataType)> {
        vec![
            ("a".to_owned(), DataType::Int64),
            ("t".to_owned(), DataType::Text),
            ("f".to_owned(), DataType::Float64),
        ]
    }

    fn values(rows: &[Seeds]) -> Vec<Vec<Value>> {
        rows.iter()
            .map(|r| {
                (0..3)
                    .map(|c| r[c].map_or(Value::Null, |k| value(KINDS[c], k)))
                    .collect()
            })
            .collect()
    }

    /// One batch of the rows; text as `Dict` if `dict`, NULL payloads `junk`.
    fn batch(rows: &[Seeds], dict: bool, junk: u8) -> ResultBatch {
        ResultBatch::new(
            (0..3)
                .map(|c| {
                    let kind = if c == 1 && dict { 5 } else { KINDS[c] };
                    let seeds: Vec<Option<u8>> = rows.iter().map(|r| r[c]).collect();
                    column(kind, &seeds, junk)
                })
                .collect(),
        )
    }

    /// The rows split after every `i` with `cuts[i]`.
    fn split(rows: &[Seeds], cuts: &[bool], dict: bool, junk: u8) -> ResultSet {
        let mut batches = Vec::new();
        let mut start = 0;
        for i in 0..rows.len() {
            if i + 1 == rows.len() || cuts[i] {
                batches.push(batch(&rows[start..=i], dict, junk));
                start = i + 1;
            }
        }
        ResultSet::new(meta(), batches)
    }

    fn lengths(r: &ResultSet) -> Vec<usize> {
        r.batches().iter().map(ResultBatch::len).collect()
    }

    fn row_seeds() -> impl Strategy<Value = Vec<Seeds>> {
        let cell = || prop::option::weighted(0.8, any::<u8>());
        prop::collection::vec([cell(), cell(), cell()], 0..30)
    }

    fn cuts() -> impl Strategy<Value = Vec<bool>> {
        prop::collection::vec(any::<bool>(), 30)
    }

    proptest! {
        #![proptest_config(nexdb_model::seed::proptest_config())]

        /// U3: equality ignores batch boundaries, text's physical form and NULL payloads, and
        /// sees one changed cell, one extra row and other column names.
        #[test]
        fn equality_is_logical(
            rows in row_seeds(),
            (c1, c2) in (cuts(), cuts()),
            (d1, d2) in (any::<bool>(), any::<bool>()),
            (j1, j2) in (any::<u8>(), any::<u8>()),
            pick in (any::<prop::sample::Index>(), 0..3usize),
        ) {
            let a = split(&rows, &c1, d1, j1);
            let b = split(&rows, &c2, d2, j2);
            prop_assert_eq!(&a, &b);
            prop_assert_eq!(&b, &a);
            // Same boundaries, other text form and payloads: the batch-wise fast path.
            let same = split(&rows, &c1, !d1, j1.wrapping_add(1));
            prop_assert_eq!(lengths(&same), lengths(&a));
            prop_assert_eq!(&a, &same);
            prop_assert_eq!(&a, &ResultSet::from_rows(meta(), values(&rows)));
            // One changed cell.
            if !rows.is_empty() {
                let (r, c) = (pick.0.index(rows.len()), pick.1);
                let mut changed = rows.clone();
                changed[r][c] = match changed[r][c] {
                    // `Int64` and `Text` (`s{k % 10}`): `k ^ 1` always changes the value;
                    // floats could map to −0.0 and 0.0, which are equal (ADR 0010).
                    Some(k) if c < 2 => Some(k ^ 1),
                    Some(_) => None,
                    None => Some(1),
                };
                prop_assert_ne!(&a, &split(&changed, &c2, d2, j2));
                prop_assert_ne!(&a, &split(&changed, &c1, d1, j1));
            }
            // One extra row.
            let mut longer = rows.clone();
            longer.push([Some(1), None, Some(2)]);
            prop_assert_ne!(&a, &split(&longer, &c2, d2, j2));
            // Other column names.
            let mut renamed = meta();
            renamed[2].0 = "g".to_owned();
            prop_assert_ne!(&a, &ResultSet::new(renamed, b.into_batches()));
        }

        /// U4: row views yield every row in order across batch boundaries, with an exact
        /// length; `to_rows` of `from_rows` is the input.
        #[test]
        fn row_views_cross_boundaries(rows in row_seeds(), c in cuts(), d in any::<bool>()) {
            let expected = values(&rows);
            let r = split(&rows, &c, d, 0);
            prop_assert_eq!(r.row_count(), rows.len());
            prop_assert_eq!(r.is_empty(), rows.is_empty());
            let mut it = r.rows();
            for (i, want) in expected.iter().enumerate() {
                prop_assert_eq!(it.len(), rows.len() - i);
                let view = it.next().expect("a row");
                prop_assert_eq!(view.len(), 3);
                for (c, v) in want.iter().enumerate() {
                    prop_assert_eq!(&view.get(c), v);
                }
                prop_assert_eq!(&view.to_vec(), want);
            }
            prop_assert_eq!(it.len(), 0);
            prop_assert!(it.next().is_none());
            prop_assert_eq!(&r.to_rows(), &expected);
            prop_assert_eq!(ResultSet::from_rows(meta(), expected.clone()).to_rows(), expected);
        }
    }

    /// U2: empty batches are dropped; an empty result has none.
    #[test]
    fn new_drops_empty_batches() {
        let rows = [[Some(1), Some(2), None], [None, Some(3), Some(4)]];
        let r = ResultSet::new(
            meta(),
            vec![
                batch(&[], true, 0),
                batch(&rows, true, 0),
                batch(&[], false, 0),
            ],
        );
        assert_eq!(lengths(&r), vec![2]);
        let empty = ResultSet::new(meta(), vec![batch(&[], false, 0)]);
        assert!(empty.is_empty() && empty.batches().is_empty());
        assert_eq!(empty.row_count(), 0);
        assert_eq!(empty, ResultSet::from_rows(meta(), Vec::new()));
        assert!(
            ResultSet::from_rows(meta(), Vec::new())
                .batches()
                .is_empty()
        );
    }

    #[test]
    #[should_panic(expected = "column count")]
    fn new_checks_the_column_count() {
        let b = ResultBatch::new(vec![column(0, &[Some(1)], 0)]);
        let _ = ResultSet::new(meta(), vec![b]);
    }

    #[test]
    #[should_panic(expected = "wrong type")]
    fn new_checks_column_types() {
        let b = ResultBatch::new(vec![
            column(0, &[Some(1)], 0),
            column(0, &[Some(1)], 0),
            column(1, &[Some(1)], 0),
        ]);
        let _ = ResultSet::new(meta(), vec![b]);
    }

    /// U3: `Debug` prints logical rows, at most 20, then the remaining count.
    #[test]
    fn debug_prints_logical_rows() {
        let columns = vec![("n".to_owned(), DataType::Int64)];
        let rows: Vec<Vec<Value>> = (0..25).map(|i| vec![Value::Int64(i * 1000)]).collect();
        let int_batch = |rows: &[Vec<Value>]| {
            let mut c = Column::empty(DataType::Int64);
            rows.iter().for_each(|r| c.push(&r[0]));
            ResultBatch::new(vec![c])
        };
        let batches = vec![int_batch(&rows[..7]), int_batch(&rows[7..])];
        let text = format!("{:?}", ResultSet::new(columns.clone(), batches));
        assert!(
            text.starts_with(
                "ResultSet { columns: [(\"n\", Int64)], row_count: 25, \
                 rows: [[Int64(0)], [Int64(1000)]"
            ),
            "{text}"
        );
        assert!(text.contains("[Int64(19000)], … (5 more rows)]"), "{text}");
        assert!(!text.contains("Int64(20000)"), "{text}");
        let short = format!("{:?}", ResultSet::from_rows(columns, rows[..2].to_vec()));
        assert!(!short.contains("more rows"), "{short}");
        assert!(
            short.ends_with("rows: [[Int64(0)], [Int64(1000)]] }"),
            "{short}"
        );
    }
}
