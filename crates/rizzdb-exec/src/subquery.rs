//! `WITH` items and expression subqueries (ADR-0079).
//!
//! - A reference to a `WITH` item becomes the derived table of its statement, so a `WITH` item
//!   is planned where it is read.
//! - A subquery that reads no outer row runs once per execution, before the statement: its
//!   value (a scalar, a truth value, an `IN` set, an array) replaces it, and the statement is
//!   planned with those values, so its access paths see them as constants.

use std::collections::HashMap;

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundFrom, BoundOrderTarget, BoundProjection, BoundSelect, ColumnBinding, ExprType, JoinKind,
    ScopeId, SlotId, TypedExpr,
};

use crate::expr::Env;
use crate::select::{self, SelectPlan};
use crate::storage::Storage;

/// `s` with every `WITH` reference, at any depth, replaced by the derived table of its item;
/// `None` when a reference names no item in scope.
/// Whether `s` has no `WITH` items, derived tables, `UNION` arms or subqueries: a statement
/// the select planner takes as it is.
pub(crate) fn plain(s: &BoundSelect) -> bool {
    fn no_subquery(e: &TypedExpr) -> bool {
        if subquery_of(e).is_some() {
            return false;
        }
        let mut ok = true;
        e.for_each_child(|c| ok = ok && no_subquery(c));
        ok
    }
    let from_plain = |f: &BoundFrom| !matches!(f, BoundFrom::Subquery { .. });
    let mut ok = s.ctes.is_empty()
        && s.unions.is_empty()
        && s.from.as_ref().is_none_or(from_plain)
        && s.joins.iter().all(|j| from_plain(&j.right));
    for_each_expr(s, &mut |e| ok = ok && no_subquery(e));
    ok
}

pub(crate) fn inline_ctes(s: &BoundSelect) -> Option<BoundSelect> {
    let mut s = s.clone();
    inline(&mut s, &mut Vec::new(), 0).then_some(s)
}

/// Merges into `s` each derived table it reads (outermost last) whose statement only renames
/// and filters one table's columns: `s` then reads the table, the derived table's filter
/// before its own, so its conjuncts reach the table's keys and indexes.
pub(crate) fn flatten_derived(s: &mut BoundSelect) {
    let Some(BoundFrom::Subquery { query, .. }) = &mut s.from else {
        return;
    };
    flatten_derived(query);
    let q = &**query;
    let renames = matches!(q.from, Some(BoundFrom::Table { .. }))
        && q.joins.is_empty()
        && q.ctes.is_empty()
        && !q.distinct
        && q.group_by.is_empty()
        && q.having.is_none()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.limit_expr.is_none()
        && q.offset_expr.is_none()
        && q.unions.is_empty()
        && q.outer_refs.is_empty()
        && q.filter.as_ref().is_none_or(|f| !reads_subquery(f))
        && q.projections
            .iter()
            .all(|p| matches!(&p.expr, TypedExpr::Column(b) if b.depth == 0));
    let mut plain = s.joins.is_empty() && s.outer_refs.is_empty();
    for_each_expr_mut(s, &mut |e| plain &= !reads_subquery(e));
    if !renames || !plain {
        return;
    }
    let Some(BoundFrom::Subquery { query, .. }) = s.from.take() else {
        unreachable!("matched above");
    };
    let q = *query;
    let outputs: Vec<TypedExpr> = q.projections.into_iter().map(|p| p.expr).collect();
    for_each_expr_mut(s, &mut |e| renamed(e, &outputs));
    s.from = q.from;
    s.input_scope = q.input_scope;
    // The derived table's filter first: the statement's runs only on the rows it keeps
    // (`WHERE d <> 0` guards a `1 / d` outside).
    s.filter = match (q.filter, s.filter.take()) {
        (Some(a), Some(b)) => Some(TypedExpr::And(Box::new(a), Box::new(b))),
        (a, b) => a.or(b),
    };
}

/// `e` with each column of the statement's input replaced by the expression `outputs` gives
/// it.
fn renamed(e: &mut TypedExpr, outputs: &[TypedExpr]) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        *e = outputs[b.slot.0].clone();
        return;
    }
    e.for_each_child_mut(|c| renamed(c, outputs));
}

/// Whether `e` holds a subquery.
fn reads_subquery(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= subquery_of(n).is_some());
    found
}

/// A `WITH` item in scope: its name, statement and the nesting level of the statement that
/// A `WITH` item in scope: its name, `Some(statement)` when non-recursive (inlined) or `None`
/// when recursive (kept as `BoundFrom::CteRef`), and the nesting level of the defining statement.
type CteScope = Vec<(String, Option<BoundSelect>, u16)>;

/// Inlines the non-recursive `WITH` items of `s`, which sits `level` statements below the top,
/// while retaining recursive `WITH RECURSIVE` items on `s.ctes` for fixpoint execution.
fn inline(s: &mut BoundSelect, scope: &mut CteScope, level: u16) -> bool {
    let depth = scope.len();
    let mut kept_recursive = Vec::new();
    for mut cte in std::mem::take(&mut s.ctes) {
        if cte.recursive {
            if !inline(&mut cte.query, scope, level + 1) {
                scope.truncate(depth);
                return false;
            }
            scope.push((cte.name.clone(), None, level));
            if let Some(rec) = &mut cte.recursive_term
                && !inline(rec, scope, level + 1)
            {
                scope.truncate(depth);
                return false;
            }
            kept_recursive.push(cte);
        } else {
            if !inline(&mut cte.query, scope, level + 1) {
                scope.truncate(depth);
                return false;
            }
            scope.push((cte.name, Some(cte.query), level));
        }
    }
    s.ctes = kept_recursive;
    let mut ok = relation(s.from.as_mut(), scope, level);
    for j in &mut s.joins {
        ok &= relation(Some(&mut j.right), scope, level);
    }
    for u in &mut s.unions {
        ok &= inline(&mut u.select, scope, level);
    }
    for_each_expr_mut(s, &mut |e| ok &= inline_expr(e, scope, level));
    scope.truncate(depth);
    ok
}

fn relation(f: Option<&mut BoundFrom>, scope: &mut CteScope, level: u16) -> bool {
    match f {
        Some(BoundFrom::CteRef {
            cte_name,
            qualifier,
            columns,
        }) => {
            let Some((_, opt_cte, defined)) = scope.iter().rev().find(|(n, _, _)| n == cte_name)
            else {
                return false;
            };
            let Some(cte) = opt_cte else {
                return true;
            };
            let mut query = cte.clone();
            // Read from a statement nested below the one that defines it, the item's reads of
            // outer rows are that many levels further out.
            shift_outer(&mut query, level - *defined);
            let derived = BoundFrom::Subquery {
                query: Box::new(query),
                qualifier: qualifier.clone(),
                columns: columns.clone(),
            };
            *f.expect("matched") = derived;
            true
        }
        Some(BoundFrom::Subquery { query, .. }) => inline(query, scope, level + 1),
        _ => true,
    }
}

fn inline_expr(e: &mut TypedExpr, scope: &mut CteScope, level: u16) -> bool {
    let mut ok = true;
    if let Some(sub) = subquery_mut(e) {
        ok &= inline(sub, scope, level + 1);
    }
    e.for_each_child_mut(|c| ok &= inline_expr(c, scope, level));
    ok
}

/// `s` with each `UNION` arm that reads a correlated subquery as a derived table (`SELECT *
/// FROM (<arm>)`), which plans it like any statement; the arms keep their order and the
/// union its `ORDER BY`, `OFFSET` and `LIMIT`.
fn arms_derived(s: &BoundSelect) -> BoundSelect {
    let mut out = s.clone();
    if correlated_in(s) {
        let mut first = s.clone();
        first.unions.clear();
        first.order_by.clear();
        (
            first.limit,
            first.offset,
            first.limit_expr,
            first.offset_expr,
        ) = (None, None, None, None);
        let mut w = derived(first);
        w.unions = std::mem::take(&mut out.unions);
        w.order_by = std::mem::take(&mut out.order_by);
        (w.limit, w.offset, w.limit_expr, w.offset_expr) = (
            out.limit,
            out.offset,
            out.limit_expr.take(),
            out.offset_expr.take(),
        );
        out = w;
    }
    for u in &mut out.unions {
        if correlated_in(&u.select) {
            u.select = derived(u.select.clone());
        }
    }
    out
}

/// `SELECT <its columns> FROM (<arm>)`.
fn derived(mut arm: BoundSelect) -> BoundSelect {
    let columns: Vec<(String, DataType)> = arm
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let mut w = arm.clone();
    // The arm's reads of outer rows are one level further out from inside the derived table.
    shift_outer(&mut arm, 1);
    w.ctes.clear();
    w.distinct = false;
    w.joins.clear();
    w.filter = None;
    w.group_by.clear();
    w.having = None;
    w.projections = columns
        .iter()
        .enumerate()
        .map(|(i, (name, data_type))| BoundProjection {
            name: name.clone(),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type: *data_type,
            }),
            data_type: *data_type,
        })
        .collect();
    w.order_by.clear();
    (w.limit, w.offset, w.limit_expr, w.offset_expr) = (None, None, None, None);
    w.unions.clear();
    w.output_schema = columns.clone();
    w.outer_refs.clear();
    w.wildcard = false;
    w.from = Some(BoundFrom::Subquery {
        query: Box::new(arm),
        qualifier: "\u{0}arm".into(),
        columns,
    });
    w
}

/// Adds `k` to the depth of every read in `s` of a row outside `s`.
fn shift_outer(s: &mut BoundSelect, k: u16) {
    if k == 0 {
        return;
    }
    fn shift(e: &mut TypedExpr, n: u16, k: u16) {
        if let TypedExpr::Column(b) = e
            && b.depth > n
        {
            b.depth += k;
        }
        e.for_each_child_mut(|c| shift(c, n, k));
    }
    visit_at(s, 0, &mut |q, n| {
        for_each_expr_mut(q, &mut |e| shift(e, n, k));
        for b in &mut q.outer_refs {
            if b.depth > n {
                b.depth += k;
            }
        }
    });
}

/// The statement of an expression subquery.
fn subquery_mut(e: &mut TypedExpr) -> Option<&mut BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

fn subquery_of(e: &TypedExpr) -> Option<&BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

/// [`for_each_expr_mut`], reading.
fn for_each_expr(s: &BoundSelect, f: &mut dyn FnMut(&TypedExpr)) {
    for j in &s.joins {
        if let Some(on) = &j.on {
            f(on);
        }
    }
    s.filter.iter().for_each(&mut *f);
    s.group_by.iter().for_each(&mut *f);
    s.having.iter().for_each(&mut *f);
    for p in &s.projections {
        f(&p.expr);
    }
    for o in &s.order_by {
        if let BoundOrderTarget::Expr(e) = &o.target {
            f(e);
        }
    }
    s.limit_expr.iter().chain(s.offset_expr.iter()).for_each(f);
}

/// Calls `f` on each clause expression of `s` (not its `FROM` items' or arms' statements).
pub(crate) fn for_each_expr_mut(s: &mut BoundSelect, f: &mut dyn FnMut(&mut TypedExpr)) {
    for j in &mut s.joins {
        if let Some(on) = &mut j.on {
            f(on);
        }
    }
    if let Some(e) = &mut s.filter {
        f(e);
    }
    for e in &mut s.group_by {
        f(e);
    }
    if let Some(e) = &mut s.having {
        f(e);
    }
    for p in &mut s.projections {
        f(&mut p.expr);
    }
    for o in &mut s.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            f(e);
        }
    }
    for e in s.limit_expr.iter_mut().chain(s.offset_expr.iter_mut()) {
        f(e);
    }
}

/// Calls `f` on each subquery of `s` that reads no outer row, outermost first and in one fixed
/// order: its clauses, then its derived tables, then its `UNION` arms.
fn for_each_uncorrelated(
    s: &mut BoundSelect,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    let mut res = Ok(());
    for_each_expr_mut(s, &mut |e| {
        if res.is_ok() {
            res = uncorrelated_in(e, f);
        }
    });
    res?;
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        for_each_uncorrelated(query, f)?;
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            for_each_uncorrelated(query, f)?;
        }
    }
    for u in &mut s.unions {
        for_each_uncorrelated(&mut u.select, f)?;
    }
    Ok(())
}

fn uncorrelated_in(
    e: &mut TypedExpr,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    if let TypedExpr::InSubquery { expr, subquery, .. } = e
        && subquery.outer_refs.is_empty()
    {
        uncorrelated_in(expr, f)?;
        return f(e);
    }
    if subquery_of(e).is_some_and(|s| s.outer_refs.is_empty()) {
        return f(e);
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = uncorrelated_in(c, f);
        }
    });
    res
}

/// What a subquery that reads no outer row gives.
#[derive(Clone, Debug)]
enum Kind {
    Scalar(ExprType),
    Exists(bool),
    In(bool),
    Array,
}

/// A subquery run once per execution.
#[derive(Clone, Debug)]
pub(crate) struct Sub {
    kind: Kind,
    plan: Box<Statement>,
    /// The type of its first column.
    column: DataType,
}

/// A planned recursive CTE (`WITH RECURSIVE name AS (anchor UNION [ALL] step)`).
#[derive(Clone, Debug)]
pub(crate) struct RecursiveCte {
    name: String,
    union_all: bool,
    anchor: Statement,
    step: Statement,
}

/// A planned `SELECT`: directly, or once its subqueries' values are known.
#[derive(Clone, Debug)]
pub(crate) enum Statement {
    Plan(Box<SelectPlan>),
    WithSubqueries {
        /// The statement as bound (its `WITH` items inlined).
        select: Box<BoundSelect>,
        columns: Vec<(String, DataType)>,
        subs: Vec<Sub>,
        /// The plan with each subquery's value `NULL` (or empty), for the plan's properties.
        probe: Box<SelectPlan>,
    },
    /// The rows of `input` with, after its columns, the value of each correlated subquery
    /// for the row.
    Apply(Box<Apply>),
    /// A `LEFT JOIN` whose `ON` clause contains one or more correlated subqueries.
    CorrelatedLeftJoin(Box<CorrelatedLeftJoin>),
    /// The rows of a table function.
    TableFunc(Box<TableFunc>),
    /// Reads the current working or materialized table of a recursive CTE from [`Env::cte_tables`].
    CteScan {
        name: String,
    },
    /// Evaluates one or more `WITH RECURSIVE` CTEs to fixpoint, then executes `body`.
    WithRecursive {
        ctes: Vec<RecursiveCte>,
        body: Box<Statement>,
    },
}

/// A table function of the `FROM` list.
#[derive(Clone, Debug)]
pub(crate) struct TableFunc {
    name: String,
    args: Vec<TypedExpr>,
    with_ordinality: bool,
    col_type: DataType,
}

/// The most rows `generate_series` gives.
const SERIES_MAX_ROWS: usize = 1_000_000;

/// Rows per output batch of a table function.
const TABLE_FUNC_BATCH: usize = 1024;

/// The table function `f` (a `FROM` item), when the engine runs it.
pub(crate) fn table_func(f: &BoundFrom) -> Option<Statement> {
    let BoundFrom::TableFunc {
        name,
        args,
        columns,
        with_ordinality,
        ..
    } = f
    else {
        return None;
    };
    let col_type = columns.first().map_or(DataType::Int64, |c| c.1);
    let ok = match name.as_str() {
        "GENERATE_SERIES" => {
            (2..=3).contains(&args.len())
                && (matches!(col_type, DataType::Int32 | DataType::Int64)
                    || col_type.decimal_scale().is_some())
        }
        "UNNEST" => args.len() == 1,
        "GENERATE_SUBSCRIPTS" => (2..=3).contains(&args.len()),
        "PG_PARTITION_ANCESTORS" => true,
        _ => false,
    };
    if !ok || !args.iter().all(select::covered) || args.iter().any(reads_row) {
        return None;
    }
    Some(Statement::TableFunc(Box::new(TableFunc {
        name: name.clone(),
        args: args.clone(),
        with_ordinality: *with_ordinality,
        col_type,
    })))
}

fn reads_row(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= matches!(n, TypedExpr::Column(_)));
    found
}

impl TableFunc {
    fn run<'a>(&self, env: Env<'a>) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut values = Vec::with_capacity(self.args.len());
        for a in &self.args {
            values.push(crate::expr::eval_row(a, &[], &[], &env)?);
        }
        let with_ordinality = self.with_ordinality;
        let col_type = self.col_type;
        if self.name == "UNNEST" {
            let elem_dt = self
                .args
                .first()
                .and_then(|a| a.describe_data_type())
                .and_then(DataType::array_elem)
                .unwrap_or(col_type);
            let items = match &values[0] {
                Value::Array(a) => a.decode_values(),
                Value::Text(raw) => rizzdb_core::array::parse_pg_array_values(raw, elem_dt)?,
                _ => return Ok(Box::new(std::iter::empty())),
            };
            return Ok(stream_table_func_values(
                items,
                col_type,
                with_ordinality,
                env,
            ));
        }
        if self.name == "GENERATE_SUBSCRIPTS" {
            let Some(dim) = values[1].as_i64() else {
                return Ok(Box::new(std::iter::empty()));
            };
            let reverse = match values.get(2) {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(Value::Null) => return Ok(Box::new(std::iter::empty())),
                Some(_) => {
                    return Err(Error::InvalidQuery {
                        message: "GENERATE_SUBSCRIPTS reverse argument must be boolean".into(),
                    });
                }
            };
            let Ok(dim_i32) = i32::try_from(dim) else {
                return Ok(Box::new(std::iter::empty()));
            };
            let subs: Vec<Value> = match &values[0] {
                Value::Array(a) => match (a.dim_lower(dim_i32), a.dim_upper(dim_i32)) {
                    (Some(lo), Some(hi)) => {
                        if reverse {
                            (lo..=hi).rev().map(Value::Int32).collect()
                        } else {
                            (lo..=hi).map(Value::Int32).collect()
                        }
                    }
                    _ => Vec::new(),
                },
                Value::Text(raw) => rizzdb_core::array::array_subscripts(raw, dim_i32, reverse)?
                    .into_iter()
                    .map(Value::Int32)
                    .collect(),
                _ => return Ok(Box::new(std::iter::empty())),
            };
            return Ok(stream_table_func_values(
                subs,
                DataType::Int32,
                with_ordinality,
                env,
            ));
        }
        if self.name != "GENERATE_SERIES" {
            return Ok(Box::new(std::iter::empty()));
        }
        if let Some(scale) = col_type.decimal_scale() {
            let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
            let (Some(start), Some(stop), Some(step)) = (
                values[0].to_decimal(),
                values[1].to_decimal(),
                step_val.to_decimal(),
            ) else {
                return Ok(Box::new(std::iter::empty()));
            };
            if step.units() == 0 {
                return Err(Error::InvalidParameterValue {
                    message: "step size cannot equal zero in generate_series".into(),
                });
            }
            let step_pos = step.units() > 0;
            let in_bounds = move |cur: rizzdb_core::Decimal| {
                let ord = cur.cmp_mixed(stop);
                if step_pos {
                    ord != std::cmp::Ordering::Greater
                } else {
                    ord != std::cmp::Ordering::Less
                }
            };
            let mut next = Some(start);
            let mut rows = 0usize;
            return Ok(Box::new(std::iter::from_fn(move || {
                let mut cur = next?;
                if !in_bounds(cur) {
                    return None;
                }
                if let Err(e) = env.rc.check_cancel() {
                    next = None;
                    return Some(Err(e));
                }
                let mut col = Column::with_capacity(col_type, TABLE_FUNC_BATCH);
                let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
                while col.len() < TABLE_FUNC_BATCH && in_bounds(cur) {
                    if rows >= SERIES_MAX_ROWS {
                        next = None;
                        return Some(Err(Error::InvalidQuery {
                            message: "generate_series exceeded row limit".into(),
                        }));
                    }
                    rows += 1;
                    let scaled = match cur.rescale(scale) {
                        Ok(d) => d,
                        Err(e) => {
                            next = None;
                            return Some(Err(e));
                        }
                    };
                    col.push(&Value::from_decimal(scaled));
                    if with_ordinality {
                        ord.push_i64(rows as i64);
                    }
                    match cur.checked_add_mixed(step) {
                        Ok(n) => cur = n,
                        Err(_) => {
                            next = None;
                            let mut cols = vec![col];
                            if with_ordinality {
                                cols.push(ord);
                            }
                            return Some(Ok(ResultBatch::new(cols)));
                        }
                    }
                }
                next = Some(cur);
                let mut cols = vec![col];
                if with_ordinality {
                    cols.push(ord);
                }
                Some(Ok(ResultBatch::new(cols)))
            })));
        }
        let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
        let (Some(start), Some(stop), Some(step)) =
            (values[0].as_i64(), values[1].as_i64(), step_val.as_i64())
        else {
            return Ok(Box::new(std::iter::empty()));
        };
        if step == 0 {
            return Err(Error::InvalidParameterValue {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        let mut next = Some(start);
        let mut rows = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let mut cur = next?;
            if !((step > 0 && cur <= stop) || (step < 0 && cur >= stop)) {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                next = None;
                return Some(Err(e));
            }
            let mut col = Column::with_capacity(col_type, TABLE_FUNC_BATCH);
            let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            while col.len() < TABLE_FUNC_BATCH
                && ((step > 0 && cur <= stop) || (step < 0 && cur >= stop))
            {
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Some(Err(Error::InvalidQuery {
                        message: "generate_series exceeded row limit".into(),
                    }));
                }
                rows += 1;
                if col_type == DataType::Int32 {
                    let Ok(v) = i32::try_from(cur) else {
                        next = None;
                        return Some(Err(Error::NumericOverflow));
                    };
                    col.push_i32(v);
                } else {
                    col.push_i64(cur);
                }
                if with_ordinality {
                    ord.push_i64(rows as i64);
                }
                match cur.checked_add(step) {
                    Some(n) => cur = n,
                    None => {
                        next = None;
                        let mut cols = vec![col];
                        if with_ordinality {
                            cols.push(ord);
                        }
                        return Some(Ok(ResultBatch::new(cols)));
                    }
                }
            }
            next = Some(cur);
            let mut cols = vec![col];
            if with_ordinality {
                cols.push(ord);
            }
            Some(Ok(ResultBatch::new(cols)))
        })))
    }
}

fn stream_table_func_values<'a>(
    items: Vec<Value>,
    col_type: DataType,
    with_ordinality: bool,
    env: Env<'a>,
) -> Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> {
    let mut pos = 0usize;
    Box::new(std::iter::from_fn(move || {
        if pos >= items.len() {
            return None;
        }
        if let Err(e) = env.rc.check_cancel() {
            pos = items.len();
            return Some(Err(e));
        }
        let end = (pos + TABLE_FUNC_BATCH).min(items.len());
        let mut col = Column::with_capacity(col_type, end - pos);
        let mut ord = Column::with_capacity(DataType::Int64, end - pos);
        for (offset, v) in items[pos..end].iter().enumerate() {
            if let Err(message) = col.try_push(v) {
                pos = items.len();
                return Some(Err(Error::InvalidQuery { message }));
            }
            if with_ordinality {
                ord.push_i64((pos + offset + 1) as i64);
            }
        }
        pos = end;
        let mut cols = vec![col];
        if with_ordinality {
            cols.push(ord);
        }
        Some(Ok(ResultBatch::new(cols)))
    }))
}

/// Subqueries that read outer columns, run once per distinct outer value: their outer columns
/// are parameters after the statement's own.
#[derive(Clone, Debug)]
pub(crate) struct Apply {
    input: SelectPlan,
    subs: Vec<Correlated>,
}

#[derive(Clone, Debug)]
struct Correlated {
    sub: Sub,
    /// The input columns it reads, in parameter order.
    outer: Vec<usize>,
    /// The statement's own parameters before them.
    own_params: usize,
    /// Run only for the rows where this holds (over the input's columns); `NULL` elsewhere.
    guard: Option<TypedExpr>,
    /// The left operand of `[NOT] IN`, over the input's columns.
    lhs: Option<TypedExpr>,
}

/// The grouping errors of `s` and the statements nested in its clauses: a grouped statement
/// whose select list or subqueries read a column it does not group by is an error, as it is
/// when bound.
///
/// # Errors
///
/// The first grouping error found.
pub(crate) fn check_grouping(s: &BoundSelect) -> Result<()> {
    let mut nested = false;
    for_each_expr(s, &mut |e| {
        crate::select::walk(e, |n| nested |= subquery_of(n).is_some());
    });
    if !nested {
        return Ok(());
    }
    if crate::aggregate::aggregates(s) {
        rizzdb_sql::grouping::AggregatePlan::from_bound(s)?;
    }
    let mut out = Ok(());
    for_each_expr(s, &mut |e| {
        crate::select::walk(e, |n| {
            if out.is_ok()
                && let Some(q) = subquery_of(n)
            {
                out = check_grouping(q);
            }
        });
    });
    out
}

/// Plans `s` (its `WITH` items inlined), or `None` when a shape is not covered.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<Statement> {
    if !s.ctes.is_empty() {
        let mut planned_ctes = Vec::with_capacity(s.ctes.len());
        for cte in &s.ctes {
            if !cte.recursive {
                return None;
            }
            let anchor = plan(&cte.query, &cte.query.output_schema)?;
            let rec = cte.recursive_term.as_ref()?;
            let step = plan(rec, &rec.output_schema)?;
            planned_ctes.push(RecursiveCte {
                name: cte.name.clone(),
                union_all: cte.union_all,
                anchor,
                step,
            });
        }
        let mut body = s.clone();
        body.ctes.clear();
        let body = plan(&body, columns)?;
        return Some(Statement::WithRecursive {
            ctes: planned_ctes,
            body: Box::new(body),
        });
    }
    if plain(s) && !correlated_in(s) {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    if !s.unions.is_empty()
        && (correlated_in(s) || s.unions.iter().any(|u| correlated_in(&u.select)))
    {
        return plan(&arms_derived(s), columns);
    }
    if correlated_in(s) {
        if apply_shaped(s) {
            return apply_of(s).map(|a| Statement::Apply(Box::new(a)));
        }
        if left_join_apply_shaped(s) {
            return left_join_apply_of(s).map(|j| Statement::CorrelatedLeftJoin(Box::new(j)));
        }
        let (s1, columns1) = split_correlated(s, columns)?;
        return plan(&s1, &columns1);
    }
    let mut select = s.clone();
    let mut subs = Vec::new();
    let mut ok = true;
    let _ = for_each_uncorrelated(&mut select, &mut |e| {
        match sub_of(e) {
            Some(sub) => subs.push(sub),
            None => ok = false,
        }
        Ok(())
    });
    if !ok {
        return None;
    }
    if subs.is_empty() {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    let values: Vec<Value> = subs.iter().map(|_| Value::Null).collect();
    let probe = select::plan(&substitute(&select, &subs, &values, &[]).ok()?, columns)?;
    Some(Statement::WithSubqueries {
        select: Box::new(select),
        columns: columns.to_vec(),
        subs,
        probe: Box::new(probe),
    })
}

fn sub_of(e: &TypedExpr) -> Option<Sub> {
    let (kind, q) = match e {
        TypedExpr::ScalarSubquery { subquery, ty } => (Kind::Scalar(*ty), subquery),
        TypedExpr::Exists { subquery, negated } => (Kind::Exists(*negated), subquery),
        TypedExpr::InSubquery {
            subquery, negated, ..
        } => (Kind::In(*negated), subquery),
        TypedExpr::ArraySubquery { subquery, .. } => (Kind::Array, subquery),
        _ => return None,
    };
    let columns: Vec<(String, DataType)> = q
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let column = columns.first().map_or(DataType::Int64, |c| c.1);
    Some(Sub {
        kind,
        plan: Box::new(plan(q, &columns)?),
        column,
    })
}

/// `select` with the `k`-th subquery replaced by its value `values[k]` (an `IN` set's values
/// `sets[k]`).
fn substitute(
    select: &BoundSelect,
    subs: &[Sub],
    values: &[Value],
    sets: &[Vec<Value>],
) -> Result<BoundSelect> {
    let mut s = select.clone();
    let mut k = 0;
    for_each_uncorrelated(&mut s, &mut |e| {
        let sub = &subs[k];
        let v = values[k].clone();
        *e = match (&sub.kind, &*e) {
            (Kind::Scalar(ty), _) => {
                let ty = match ty {
                    ExprType::Known(dt) => ExprType::Known(*dt),
                    _ => ExprType::of_value(&v),
                };
                TypedExpr::Literal(v, ty)
            }
            (Kind::Exists(_), _) => TypedExpr::Literal(v, ExprType::Known(DataType::Bool)),
            (Kind::In(negated), TypedExpr::InSubquery { expr, .. }) => TypedExpr::in_values(
                (**expr).clone(),
                sets.get(k).cloned().unwrap_or_default(),
                sub.column,
                *negated,
            ),
            (Kind::Array, _) => {
                let ty = e.expr_type();
                TypedExpr::Literal(v, ty)
            }
            (Kind::In(_), _) => {
                return Err(Error::InvalidQuery {
                    message: "IN subquery out of place".into(),
                });
            }
        };
        k += 1;
        Ok(())
    })?;
    Ok(s)
}

impl Sub {
    /// The subquery's value, and its rows' values when it is an `IN` set.
    fn value(&self, env: Env<'_>, storage: &dyn Storage) -> Result<(Value, Vec<Value>)> {
        let width = |b: &ResultBatch, what: &str| {
            if b.columns().len() == 1 {
                Ok(())
            } else {
                Err(Error::InvalidQuery {
                    message: format!("{what} must return 1 column, got {}", b.columns().len()),
                })
            }
        };
        match self.kind {
            Kind::Exists(negated) => {
                let mut found = false;
                self.plan.for_each(env, storage, &mut |b| {
                    found |= !b.is_empty();
                    Ok(!found)
                })?;
                Ok((Value::Bool(found ^ negated), Vec::new()))
            }
            Kind::Scalar(_) => {
                let mut out: Option<Value> = None;
                let mut rows = 0usize;
                self.plan.for_each(env, storage, &mut |b| {
                    if b.is_empty() {
                        return Ok(true);
                    }
                    width(&b, "scalar subquery")?;
                    rows += b.len();
                    if rows > 1 {
                        return Err(Error::CardinalityViolation {
                            message: "more than one row returned by a subquery used as an \
                                      expression"
                                .to_owned(),
                        });
                    }
                    out = Some(b.columns()[0].get(0));
                    Ok(true)
                })?;
                Ok((out.unwrap_or(Value::Null), Vec::new()))
            }
            Kind::In(_) | Kind::Array => {
                let mut vals = Vec::new();
                let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
                self.plan.for_each(env, storage, &mut |b| {
                    if b.is_empty() {
                        return Ok(true);
                    }
                    let what = if matches!(self.kind, Kind::In(_)) {
                        "IN subquery"
                    } else {
                        "subquery"
                    };
                    width(&b, what)?;
                    let col = &b.columns()[0];
                    for i in 0..b.len() {
                        let v = col.get(i);
                        held.grow(rizzdb_core::query_memory::value_bytes(&v) + 16)?;
                        vals.push(v);
                    }
                    Ok(true)
                })?;
                if matches!(self.kind, Kind::Array) {
                    let elem = rizzdb_core::ArrayElemType::from_data_type(self.column)
                        .unwrap_or(rizzdb_core::ArrayElemType::Text);
                    let v = crate::funcs::build_pg_array_values(env.rc, elem, &vals)?;
                    return Ok((v, Vec::new()));
                }
                Ok((Value::Null, vals))
            }
        }
    }
}

impl Statement {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Plan(p) => p.calls(names),
            Self::WithSubqueries { subs, probe, .. } => {
                probe.calls(names) || subs.iter().any(|s| s.plan.calls(names))
            }
            Self::Apply(a) => {
                a.input.calls(names) || a.subs.iter().any(|c| c.sub.plan.calls(names))
            }
            Self::CorrelatedLeftJoin(j) => {
                j.left.calls(names)
                    || j.right.calls(names)
                    || j.plain_on
                        .iter()
                        .any(|e| crate::select::calls_expr(e, names))
                    || j.corr_on
                        .iter()
                        .any(|e| crate::select::calls_expr(e, names))
                    || j.subs.iter().any(|c| c.sub.plan.calls(names))
            }
            Self::TableFunc(f) => f.args.iter().any(|e| crate::select::calls_expr(e, names)),
            Self::CteScan { .. } => false,
            Self::WithRecursive { ctes, body } => {
                ctes.iter()
                    .any(|c| c.anchor.calls(names) || c.step.calls(names))
                    || body.calls(names)
            }
        }
    }

    /// Numbers the table scans with parameter ranges from `next` on (`Env::scans`).
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        match self {
            Self::Plan(p) => p.number_scans(next),
            Self::WithSubqueries { subs, probe, .. } => {
                probe.number_scans(next);
                subs.iter_mut().for_each(|s| s.plan.number_scans(next));
            }
            Self::Apply(a) => {
                a.input.number_scans(next);
                a.subs
                    .iter_mut()
                    .for_each(|c| c.sub.plan.number_scans(next));
            }
            Self::CorrelatedLeftJoin(j) => {
                j.left.number_scans(next);
                j.right.number_scans(next);
                j.subs
                    .iter_mut()
                    .for_each(|c| c.sub.plan.number_scans(next));
            }
            Self::TableFunc(_) | Self::CteScan { .. } => {}
            Self::WithRecursive { ctes, body } => {
                for c in ctes {
                    c.anchor.number_scans(next);
                    c.step.number_scans(next);
                }
                body.number_scans(next);
            }
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        match self {
            Self::Plan(p) => p.limit_without_order(),
            Self::WithSubqueries { probe, .. } => probe.limit_without_order(),
            Self::Apply(a) => a.input.limit_without_order(),
            Self::CorrelatedLeftJoin(j) => {
                j.left.limit_without_order() || j.right.limit_without_order()
            }
            Self::TableFunc(_) | Self::CteScan { .. } => false,
            Self::WithRecursive { body, .. } => body.limit_without_order(),
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Plan(p) => p.tables(),
            Self::WithSubqueries { subs, probe, .. } => Box::new(
                probe
                    .tables()
                    .chain(subs.iter().flat_map(|s| s.plan.tables())),
            ),
            Self::Apply(a) => Box::new(
                a.input
                    .tables()
                    .chain(a.subs.iter().flat_map(|c| c.sub.plan.tables())),
            ),
            Self::CorrelatedLeftJoin(j) => Box::new(
                j.left
                    .tables()
                    .chain(j.right.tables())
                    .chain(j.subs.iter().flat_map(|c| c.sub.plan.tables())),
            ),
            Self::TableFunc(_) | Self::CteScan { .. } => Box::new(std::iter::empty()),
            Self::WithRecursive { ctes, body } => Box::new(
                ctes.iter()
                    .flat_map(|c| c.anchor.tables().chain(c.step.tables()))
                    .chain(body.tables()),
            ),
        }
    }

    /// Hands each output batch to `f` until it answers `false`.
    fn for_each(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        f: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Self::Plan(p) => {
                for b in p.run(env, storage)? {
                    if !f(b?)? {
                        break;
                    }
                }
                Ok(())
            }
            Self::WithRecursive { ctes, body } => {
                let (tables, _held) = eval_recursive_ctes(ctes, env, storage)?;
                let body_env = Env {
                    cte_tables: Some(&tables),
                    ..env
                };
                body.for_each(body_env, storage, f)
            }
            Self::WithSubqueries { .. }
            | Self::Apply(_)
            | Self::CorrelatedLeftJoin(_)
            | Self::TableFunc(_)
            | Self::CteScan { .. } => {
                for b in self.run(env, storage)? {
                    if !f(b?)? {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    /// The output batches, pulled one at a time.
    /// Pushes the `EXPLAIN` lines of the statement run with `env`'s parameters to `out`
    /// (ADR-0086): a statement with subqueries run once is explained with their values,
    /// which are run for it, each subquery's plan under a `SubPlan` line.
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        names: Option<&[String]>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        match self {
            Self::Plan(p) => p.explain(env, storage, names, out),
            Self::TableFunc(f) => {
                out.push(format!("TableFunction {}", f.name.to_lowercase()));
                Ok(())
            }
            Self::CteScan { name } => {
                out.push(format!("CTE Scan {name}"));
                Ok(())
            }
            Self::WithRecursive { ctes, body } => {
                for c in ctes {
                    out.push(format!(
                        "RecursiveCTE {} ({})",
                        c.name,
                        if c.union_all { "UNION ALL" } else { "UNION" }
                    ));
                    out.nest(|out| {
                        c.anchor.explain(env, storage, None, out)?;
                        c.step.explain(env, storage, None, out)
                    })?;
                }
                body.explain(env, storage, names, out)
            }
            Self::Apply(a) => {
                a.input.explain(env, storage, names, out)?;
                for c in &a.subs {
                    out.push("SubPlan (per row)");
                    out.nest(|out| c.sub.plan.explain(env, storage, None, out))?;
                }
                Ok(())
            }
            Self::CorrelatedLeftJoin(j) => {
                out.push("NestedLoop Left Join");
                out.nest(|out| {
                    j.left.explain(env, storage, None, out)?;
                    j.right.explain(env, storage, None, out)?;
                    for c in &j.subs {
                        out.push("SubPlan (per row)");
                        out.nest(|out| c.sub.plan.explain(env, storage, None, out))?;
                    }
                    Ok(())
                })
            }
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => {
                let mut values = Vec::with_capacity(subs.len());
                let mut sets = Vec::with_capacity(subs.len());
                for sub in subs {
                    env.rc.check_cancel()?;
                    let (v, set) = sub.value(*env, storage)?;
                    values.push(v);
                    sets.push(set);
                }
                let bound = substitute(select, subs, &values, &sets)?;
                let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
                    message: "a statement with its subqueries' values did not plan".into(),
                })?;
                plan.explain(env, storage, names, out)?;
                for sub in subs {
                    out.push("SubPlan (once)");
                    out.nest(|out| sub.plan.explain(env, storage, None, out))?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let (select, columns, subs) = match self {
            Self::Plan(p) => return p.run(env, storage),
            Self::Apply(a) => return a.run(env, storage),
            Self::CorrelatedLeftJoin(j) => return j.run(env, storage),
            Self::TableFunc(f) => return f.run(env),
            Self::CteScan { name } => {
                let Some(batches) = env.cte_tables.and_then(|m| m.get(name)).cloned() else {
                    return Ok(Box::new(std::iter::empty()));
                };
                let mut idx = 0usize;
                return Ok(Box::new(std::iter::from_fn(move || {
                    let b = batches.get(idx)?.clone();
                    idx += 1;
                    Some(Ok(b))
                })));
            }
            Self::WithRecursive { ctes, body } => {
                let (tables, _cte_held) = eval_recursive_ctes(ctes, env, storage)?;
                let body_env = Env {
                    cte_tables: Some(&tables),
                    ..env
                };
                let mut out_held = rizzdb_core::ctx::Reservation::new(env.rc);
                let mut out = Vec::new();
                body.for_each(body_env, storage, &mut |b| {
                    env.rc.check_cancel()?;
                    out_held.grow(rizzdb_core::query_memory::columns_bytes(
                        b.columns(),
                        b.len(),
                    ))?;
                    out.push(b);
                    Ok(true)
                })?;
                drop(out_held);
                return Ok(Box::new(out.into_iter().map(Ok)));
            }
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => (select, columns, subs),
        };
        let mut values = Vec::with_capacity(subs.len());
        let mut sets = Vec::with_capacity(subs.len());
        for sub in subs {
            env.rc.check_cancel()?;
            let (v, set) = sub.value(env, storage)?;
            values.push(v);
            sets.push(set);
        }
        let bound = substitute(select, subs, &values, &sets)?;
        let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
            message: "a statement with its subqueries' values did not plan".into(),
        })?;
        // The plan lives for this execution only: its output is collected, held against the
        // statement's memory until the caller has taken it.
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut out = Vec::new();
        for b in plan.run(env, storage)? {
            let b = b?;
            held.grow(rizzdb_core::query_memory::columns_bytes(
                b.columns(),
                b.len(),
            ))?;
            out.push(b);
        }
        drop(held);
        Ok(Box::new(out.into_iter().map(Ok)))
    }
}

const RECURSIVE_CTE_COALESCE_ROWS: usize = 1024;

fn cte_batch_overhead(cols: &[Column]) -> usize {
    std::mem::size_of::<ResultBatch>()
        + cols
            .len()
            .saturating_mul(std::mem::size_of::<Column>() + 64)
}

/// Coalesces small recursive-CTE batches into `RECURSIVE_CTE_COALESCE_ROWS`-row chunks so
/// single-row recursive steps do not accumulate hundreds of thousands of `ResultBatch` headers.
struct CoalescedBatches {
    batches: Vec<ResultBatch>,
    pending: Option<Vec<Column>>,
    pending_len: usize,
}

impl CoalescedBatches {
    fn new() -> Self {
        Self {
            batches: Vec::new(),
            pending: None,
            pending_len: 0,
        }
    }

    fn flush_pending(&mut self) {
        if let Some(cols) = self.pending.take()
            && self.pending_len > 0
        {
            self.batches.push(ResultBatch::new(cols));
        }
        self.pending_len = 0;
    }

    fn push(
        &mut self,
        b: &ResultBatch,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<()> {
        if b.is_empty() {
            return Ok(());
        }
        let data_bytes = rizzdb_core::query_memory::columns_bytes(b.columns(), b.len());
        if b.len() >= RECURSIVE_CTE_COALESCE_ROWS {
            self.flush_pending();
            held.grow(data_bytes.saturating_add(cte_batch_overhead(b.columns())))?;
            self.batches.push(b.clone());
            return Ok(());
        }
        let schema_matches = self.pending.as_ref().is_some_and(|cols| {
            cols.len() == b.columns().len()
                && cols
                    .iter()
                    .zip(b.columns())
                    .all(|(a, x)| a.data_type() == x.data_type())
        });
        if !schema_matches
            || (self.pending_len > 0
                && self.pending_len.saturating_add(b.len()) > RECURSIVE_CTE_COALESCE_ROWS)
        {
            self.flush_pending();
        }
        if self.pending.is_none() {
            held.grow(data_bytes.saturating_add(cte_batch_overhead(b.columns())))?;
            self.pending = Some(
                b.columns()
                    .iter()
                    .map(|c| Column::empty(c.data_type()))
                    .collect(),
            );
        } else {
            held.grow(data_bytes)?;
        }
        if let Some(cols) = self.pending.as_mut() {
            for (dst, src) in cols.iter_mut().zip(b.columns()) {
                dst.append(src, 0..b.len());
            }
            self.pending_len += b.len();
        }
        if self.pending_len >= RECURSIVE_CTE_COALESCE_ROWS {
            self.flush_pending();
        }
        Ok(())
    }

    fn finish(mut self) -> Vec<ResultBatch> {
        self.flush_pending();
        self.batches
    }
}

/// Evaluates a list of recursive CTEs in declaration order via semi-naive fixpoint, charging
/// total table memory to `env.rc` and checking cancellation on every iteration/batch.
#[allow(clippy::type_complexity)]
fn eval_recursive_ctes<'a>(
    ctes: &[RecursiveCte],
    env: Env<'a>,
    storage: &dyn Storage,
) -> Result<(
    HashMap<String, std::sync::Arc<Vec<ResultBatch>>>,
    rizzdb_core::ctx::Reservation<'a>,
)> {
    let mut tables: HashMap<String, std::sync::Arc<Vec<ResultBatch>>> =
        env.cte_tables.cloned().unwrap_or_default();
    let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
    for rc in ctes {
        let mut seen: std::collections::HashSet<Vec<rizzdb_core::SqlSetKey>> =
            std::collections::HashSet::new();
        let collect_step = |stmt: &Statement,
                            step_env: Env<'_>,
                            seen: &mut std::collections::HashSet<Vec<rizzdb_core::SqlSetKey>>,
                            seen_held: &mut rizzdb_core::ctx::Reservation<'_>,
                            step_held: &mut rizzdb_core::ctx::Reservation<'_>|
         -> Result<Vec<ResultBatch>> {
            let mut out = Vec::new();
            stmt.for_each(step_env, storage, &mut |b| {
                env.rc.check_cancel()?;
                if b.is_empty() {
                    return Ok(true);
                }
                let kept = if rc.union_all {
                    b
                } else {
                    let mut keep = Vec::new();
                    for r in 0..b.len() {
                        let key: Vec<rizzdb_core::SqlSetKey> = b
                            .columns()
                            .iter()
                            .map(|c| rizzdb_core::SqlSetKey(c.get(r)))
                            .collect();
                        if !seen.contains(&key) {
                            let bytes = key
                                .iter()
                                .map(|k| rizzdb_core::query_memory::value_bytes(&k.0))
                                .sum::<usize>()
                                .saturating_add(64);
                            seen_held.grow(bytes)?;
                            seen.insert(key);
                            keep.push(r);
                        }
                    }
                    if keep.is_empty() {
                        return Ok(true);
                    }
                    let cols: Vec<Column> = b.columns().iter().map(|c| c.gather(&keep)).collect();
                    ResultBatch::new(cols)
                };
                step_held.grow(
                    rizzdb_core::query_memory::columns_bytes(kept.columns(), kept.len())
                        .saturating_add(cte_batch_overhead(kept.columns())),
                )?;
                out.push(kept);
                Ok(true)
            })?;
            Ok(out)
        };

        let mut total = CoalescedBatches::new();
        let anchor_env = Env {
            cte_tables: Some(&tables),
            ..env
        };
        let mut working_held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut working = collect_step(
            &rc.anchor,
            anchor_env,
            &mut seen,
            &mut held,
            &mut working_held,
        )?;
        for b in &working {
            total.push(b, &mut held)?;
        }
        while working.iter().any(|b| !b.is_empty()) {
            env.rc.check_cancel()?;
            tables.insert(rc.name.clone(), std::sync::Arc::new(working));
            let step_env = Env {
                cte_tables: Some(&tables),
                ..env
            };
            let mut next_held = rizzdb_core::ctx::Reservation::new(env.rc);
            let next_working =
                collect_step(&rc.step, step_env, &mut seen, &mut held, &mut next_held)?;
            for b in &next_working {
                total.push(b, &mut held)?;
            }
            working = next_working;
            working_held = next_held;
        }
        drop(working);
        drop(working_held);
        tables.insert(rc.name.clone(), std::sync::Arc::new(total.finish()));
    }
    Ok((tables, held))
}

/// Whether a clause of `s` holds a subquery that reads `s`'s row.
fn correlated_in(s: &BoundSelect) -> bool {
    let mut found = false;
    for_each_expr(s, &mut |e| found |= has_correlated(e));
    found
}

fn has_correlated(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= is_correlated(n));
    found
}

/// Whether `e` holds a correlated subquery outside every aggregate's argument.
fn outside_aggregates(e: &TypedExpr) -> bool {
    if is_correlated(e) {
        return true;
    }
    let aggregate = match e {
        TypedExpr::Agg { .. } => true,
        TypedExpr::Func { name, .. } => rizzdb_sql::grouping::is_agg_func(name),
        _ => false,
    };
    let mut found = false;
    if !aggregate {
        e.for_each_child(|c| found |= outside_aggregates(c));
    }
    found
}

fn is_correlated(e: &TypedExpr) -> bool {
    subquery_of(e).is_some_and(|q| !q.outer_refs.is_empty())
}

/// `s` as the derived table of its `FROM` columns through its `WHERE` conjuncts without a
/// correlated subquery, followed by a column per correlated subquery, read by `s`'s clauses in
/// their place.
fn split_correlated(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    if !s.unions.is_empty()
        || s.group_by.iter().any(has_correlated)
        || s.limit_expr
            .iter()
            .chain(s.offset_expr.iter())
            .any(has_correlated)
        || s.joins.iter().any(|j| {
            matches!(
                j.kind,
                JoinKind::Semi | JoinKind::Anti | JoinKind::Right | JoinKind::Full
            ) && j.on.as_ref().is_some_and(has_correlated)
        })
    {
        return None;
    }
    // If a `LEFT JOIN` carries a correlated subquery in its `ON` clause, isolate the prefix up to
    // that join as a derived table (`CorrelatedLeftJoin`). If an earlier `INNER JOIN` also has a
    // correlated `ON`, isolate the prefix before the `LEFT JOIN` first so it turns into `Apply`.
    if let Some(left_idx) = s
        .joins
        .iter()
        .position(|j| j.kind == JoinKind::Left && j.on.as_ref().is_some_and(has_correlated))
    {
        // scope: planner bail-out, not a scoping rule (derived prefix renames slots to c0..).
        if s.joins[left_idx + 1..].iter().any(|j| j.natural) {
            return None;
        }
        let split_len = if s.joins[..left_idx]
            .iter()
            .any(|j| j.on.as_ref().is_some_and(has_correlated))
        {
            left_idx
        } else {
            left_idx + 1
        };
        let mut s0 = s.clone();
        s0.joins.truncate(split_len);
        s0.filter = None;
        s0.group_by.clear();
        s0.having = None;
        s0.order_by.clear();
        s0.limit = None;
        s0.offset = None;
        s0.limit_expr = None;
        s0.offset_expr = None;
        s0.distinct = false;
        s0.wildcard = false;
        let prefix_types = crate::decorrelate::slot_types(&s0)?;
        let projections: Vec<BoundProjection> = prefix_types
            .iter()
            .enumerate()
            .map(|(i, &data_type)| BoundProjection {
                name: format!("c{i}"),
                expr: TypedExpr::Column(ColumnBinding {
                    scope: ScopeId(0),
                    slot: SlotId(i),
                    depth: 0,
                    data_type,
                }),
                data_type,
            })
            .collect();
        let derived_columns: Vec<(String, DataType)> = projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        s0.projections = projections;
        s0.output_schema = derived_columns.clone();
        let mut s1 = s.clone();
        s1.from = Some(BoundFrom::Subquery {
            query: Box::new(s0),
            qualifier: "\u{0}ljoin".into(),
            columns: derived_columns,
        });
        s1.joins = s.joins[split_len..].to_vec();
        return Some((s1, columns.to_vec()));
    }
    let types = crate::decorrelate::slot_types(s)?;
    let width = types.len();
    let aggregates = crate::aggregate::aggregates(s);
    let mut s0 = s.clone();
    let mut s1 = s.clone();
    let mut pulled: Vec<(TypedExpr, DataType)> = Vec::new();
    let mut ok = true;
    let mut pull = |e: &mut TypedExpr, ok: &mut bool| pull_correlated(e, width, &mut pulled, ok);
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    // For INNER JOINs, correlated conjuncts in `ON` are equivalent to `WHERE` predicates.
    for j in &mut s0.joins {
        if j.kind == JoinKind::Inner
            && j.on.as_ref().is_some_and(has_correlated)
            && let Some(on_expr) = j.on.take()
        {
            let mut parts = Vec::new();
            crate::decorrelate::conjuncts(on_expr, &mut parts);
            let mut plain_on = Vec::new();
            for mut c in parts {
                if has_correlated(&c) {
                    pull(&mut c, &mut ok);
                    outer.push(c);
                } else {
                    plain_on.push(c);
                }
            }
            j.on = rizzdb_sql::combine_typed_conjuncts(plain_on);
        }
    }
    if let Some(f) = s1.filter.take() {
        let mut parts = Vec::new();
        crate::decorrelate::conjuncts(f, &mut parts);
        for mut c in parts {
            if has_correlated(&c) {
                pull(&mut c, &mut ok);
                outer.push(c);
            } else {
                inner.push(c);
            }
        }
    }
    let pulled_row_filter = !outer.is_empty();
    s1.filter = rizzdb_sql::combine_typed_conjuncts(outer);
    let in_select = s1.projections.iter().any(|p| has_correlated(&p.expr))
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => has_correlated(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    let in_having = s.having.as_ref().is_some_and(has_correlated);
    // A correlated subquery inside an aggregate's argument reads the rows the statement
    // aggregates: it is pulled below the aggregation like any row's subquery. One outside an
    // aggregate reads the statement's groups.
    let per_group = s1.projections.iter().any(|p| outside_aggregates(&p.expr))
        || s1.having.as_ref().is_some_and(outside_aggregates)
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => outside_aggregates(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    if (in_select || in_having) && aggregates && per_group {
        if !pulled_row_filter {
            return split_aggregate(s, columns);
        }
        if !ok || pulled.is_empty() {
            return None;
        }
        // Isolate the correlated row-level `WHERE` (and `INNER JOIN ON`) into a derived table so
        // the outer aggregating query sees plain filtered rows and can then run `split_aggregate`.
        let base_projections: Vec<BoundProjection> = types
            .iter()
            .enumerate()
            .map(|(i, &data_type)| BoundProjection {
                name: format!("c{i}"),
                expr: TypedExpr::Column(ColumnBinding {
                    scope: ScopeId(0),
                    slot: SlotId(i),
                    depth: 0,
                    data_type,
                }),
                data_type,
            })
            .collect();
        let base_columns: Vec<(String, DataType)> = base_projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        let mut s0_projections = base_projections.clone();
        for (e, data_type) in pulled {
            s0_projections.push(BoundProjection {
                name: format!("c{}", s0_projections.len()),
                expr: e,
                data_type,
            });
        }
        let s0_columns: Vec<(String, DataType)> = s0_projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        s0.filter = rizzdb_sql::combine_typed_conjuncts(inner);
        s0.group_by.clear();
        s0.having = None;
        s0.projections = s0_projections;
        s0.order_by.clear();
        s0.limit = None;
        s0.offset = None;
        s0.limit_expr = None;
        s0.offset_expr = None;
        s0.distinct = false;
        s0.wildcard = false;
        s0.output_schema = s0_columns.clone();

        let mut s_mid = s0.clone();
        s_mid.from = Some(BoundFrom::Subquery {
            query: Box::new(s0),
            qualifier: "\u{0}apply".into(),
            columns: s0_columns,
        });
        s_mid.joins.clear();
        s_mid.filter = s1.filter.take();
        s_mid.projections = base_projections;
        s_mid.output_schema = base_columns.clone();

        s1.from = Some(BoundFrom::Subquery {
            query: Box::new(s_mid),
            qualifier: "\u{0}wfilt".into(),
            columns: base_columns,
        });
        s1.joins.clear();
        return Some((s1, columns.to_vec()));
    }
    for p in &mut s1.projections {
        pull(&mut p.expr, &mut ok);
    }
    if let Some(h) = &mut s1.having {
        pull(h, &mut ok);
    }
    for o in &mut s1.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            pull(e, &mut ok);
        }
    }
    if !ok || pulled.is_empty() {
        return None;
    }
    let mut projections: Vec<BoundProjection> = types
        .iter()
        .enumerate()
        .map(|(i, &data_type)| BoundProjection {
            name: format!("c{i}"),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type,
            }),
            data_type,
        })
        .collect();
    for (e, data_type) in pulled {
        projections.push(BoundProjection {
            name: format!("c{}", projections.len()),
            expr: e,
            data_type,
        });
    }
    let derived_columns: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    s0.filter = rizzdb_sql::combine_typed_conjuncts(inner);
    s0.group_by.clear();
    s0.having = None;
    s0.projections = projections;
    s0.order_by.clear();
    s0.limit = None;
    s0.offset = None;
    s0.limit_expr = None;
    s0.offset_expr = None;
    s0.distinct = false;
    s0.wildcard = false;
    s0.output_schema = derived_columns.clone();
    s1.from = Some(BoundFrom::Subquery {
        query: Box::new(s0),
        qualifier: "\u{0}apply".into(),
        columns: derived_columns,
    });
    s1.joins.clear();
    Some((s1, columns.to_vec()))
}

/// `s`, which aggregates, as its aggregation (a derived table of its other outputs and the
/// grouped columns its correlated subqueries read) followed by the subqueries over its rows.
fn split_aggregate(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    let mut agg = s.clone();
    agg.projections = Vec::new();
    agg.order_by = Vec::new();
    agg.limit = None;
    agg.offset = None;
    agg.limit_expr = None;
    agg.offset_expr = None;
    agg.distinct = false;
    agg.wildcard = false;
    let column = |slot: usize, data_type: DataType| {
        TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        })
    };
    // The aggregation's output that carries `e`.
    let carry = |agg: &mut BoundSelect, e: TypedExpr, data_type: DataType| -> TypedExpr {
        let at = agg.projections.len();
        agg.projections.push(BoundProjection {
            name: format!("c{at}"),
            expr: e,
            data_type,
        });
        column(at, data_type)
    };
    let mut carried: Vec<(usize, usize)> = Vec::new();
    // `e` with its reads of the statement's grouped columns read from the aggregation.
    let rebind_subquery = |agg: &mut BoundSelect,
                           carried: &mut Vec<(usize, usize)>,
                           e: &TypedExpr|
     -> Option<TypedExpr> {
        let mut e = e.clone();
        let body = subquery_mut(&mut e)?;
        let mut reads = Vec::new();
        visit_at(body, 0, &mut |q, n| {
            for_each_expr_mut(q, &mut |x| {
                crate::select::walk(x, |c| {
                    if let TypedExpr::Column(b) = c
                        && b.depth == n + 1
                    {
                        reads.push((b.slot.0, b.data_type));
                    }
                });
            });
        });
        for (slot, data_type) in reads {
            if carried.iter().any(|&(s, _)| s == slot) {
                continue;
            }
            let grouped = s
                .group_by
                .iter()
                .any(|g| matches!(g, TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == slot));
            if !grouped {
                return None;
            }
            let at = agg.projections.len();
            carry(agg, column(slot, data_type), data_type);
            carried.push((slot, at));
        }
        visit_at(body, 0, &mut |q, n| {
            for_each_expr_mut(q, &mut |x| move_slots(x, n + 1, carried));
            q.outer_refs.iter_mut().for_each(|b| {
                if b.depth == n + 1
                    && let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == b.slot.0)
                {
                    b.slot = SlotId(at);
                }
            });
        });
        Some(e)
    };
    let rebind_expr =
        |agg: &mut BoundSelect, carried: &mut Vec<(usize, usize)>, e: &mut TypedExpr| -> bool {
            let mut ok = true;
            rebind_group_expr(
                e,
                agg,
                carried,
                &|agg, carried, sub| rebind_subquery(agg, carried, sub),
                &mut ok,
            );
            ok
        };
    // `HAVING` conjuncts with a correlated subquery filter the aggregation's rows.
    let mut having = Vec::new();
    let mut after = Vec::new();
    if let Some(h) = agg.having.take() {
        let mut parts = Vec::new();
        crate::decorrelate::conjuncts(h, &mut parts);
        for mut c in parts {
            if !has_correlated(&c) {
                having.push(c);
                continue;
            }
            if !rebind_expr(&mut agg, &mut carried, &mut c) {
                return None;
            }
            after.push(c);
        }
    }
    agg.having = rizzdb_sql::combine_typed_conjuncts(having);
    let mut projections = Vec::with_capacity(s.projections.len());
    for p in &s.projections {
        let expr = if has_correlated(&p.expr) {
            let mut e = p.expr.clone();
            if !rebind_expr(&mut agg, &mut carried, &mut e) {
                return None;
            }
            e
        } else if let TypedExpr::Column(b) = &p.expr
            && b.depth == 0
            && let Some(&(_, at)) = carried.iter().find(|&&(slot, _)| slot == b.slot.0)
        {
            column(at, p.data_type)
        } else {
            let at = agg.projections.len();
            let c = carry(&mut agg, p.expr.clone(), p.data_type);
            if let TypedExpr::Column(b) = &p.expr
                && b.depth == 0
            {
                carried.push((b.slot.0, at));
            }
            c
        };
        projections.push(BoundProjection {
            name: p.name.clone(),
            expr,
            data_type: p.data_type,
        });
    }
    let mut order_by = Vec::with_capacity(s.order_by.len());
    for o in &s.order_by {
        let target = match &o.target {
            BoundOrderTarget::OutputSlot(k) => BoundOrderTarget::OutputSlot(*k),
            BoundOrderTarget::Expr(e) if has_correlated(e) => {
                let mut e = e.clone();
                if !rebind_expr(&mut agg, &mut carried, &mut e) {
                    return None;
                }
                BoundOrderTarget::Expr(e)
            }
            BoundOrderTarget::Expr(e) => {
                let data_type = e.data_type().unwrap_or(DataType::Int64);
                BoundOrderTarget::Expr(carry(&mut agg, e.clone(), data_type))
            }
        };
        order_by.push(rizzdb_sql::BoundOrderItem {
            target,
            order: o.order,
        });
    }
    let derived_columns: Vec<(String, DataType)> = agg
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    agg.output_schema = derived_columns.clone();
    let mut s2 = s.clone();
    s2.from = Some(BoundFrom::Subquery {
        query: Box::new(agg),
        qualifier: "\u{0}group".into(),
        columns: derived_columns,
    });
    s2.joins.clear();
    s2.filter = rizzdb_sql::combine_typed_conjuncts(after);
    s2.group_by.clear();
    s2.having = None;
    s2.projections = projections;
    s2.order_by = order_by;
    Some((s2, columns.to_vec()))
}

/// Whether `e` reads any current-scope column (`depth == 0`) or aggregate expression.
fn reads_group_state(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| match n {
        TypedExpr::Column(b) if b.depth == 0 => found = true,
        TypedExpr::Agg { .. } => found = true,
        TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => found = true,
        _ => {}
    });
    found
}

/// Rewrites `e` to run over the output of `agg`: correlated subqueries are rebound to `agg`'s
/// carried group columns, and non-correlated subexpressions reading `depth == 0` columns or
/// aggregates are carried out of `agg`.
fn rebind_group_expr<F>(
    e: &mut TypedExpr,
    agg: &mut BoundSelect,
    carried: &mut Vec<(usize, usize)>,
    rebind_sub: &F,
    ok: &mut bool,
) where
    F: Fn(&mut BoundSelect, &mut Vec<(usize, usize)>, &TypedExpr) -> Option<TypedExpr>,
{
    if !*ok {
        return;
    }
    if is_correlated(e) {
        match rebind_sub(agg, carried, e) {
            Some(r) => *e = r,
            None => *ok = false,
        }
        return;
    }
    if !has_correlated(e) {
        if !reads_group_state(e) {
            return;
        }
        if let TypedExpr::Column(b) = e
            && b.depth == 0
        {
            let (slot, dt) = (b.slot.0, b.data_type);
            if let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == slot) {
                *e = TypedExpr::Column(ColumnBinding {
                    scope: ScopeId(0),
                    slot: SlotId(at),
                    depth: 0,
                    data_type: dt,
                });
                return;
            }
            let at = agg.projections.len();
            agg.projections.push(BoundProjection {
                name: format!("c{at}"),
                expr: e.clone(),
                data_type: dt,
            });
            carried.push((slot, at));
            *e = TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(at),
                depth: 0,
                data_type: dt,
            });
            return;
        }
        let Some(dt) = e.data_type() else {
            *ok = false;
            return;
        };
        let at = agg.projections.len();
        agg.projections.push(BoundProjection {
            name: format!("c{at}"),
            expr: e.clone(),
            data_type: dt,
        });
        *e = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(at),
            depth: 0,
            data_type: dt,
        });
        return;
    }
    match e {
        TypedExpr::Agg { .. } | TypedExpr::Window { .. } => {
            *ok = false;
            return;
        }
        TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => {
            *ok = false;
            return;
        }
        _ => {}
    }
    if subquery_of(e).is_some() {
        *ok = false;
        return;
    }
    e.for_each_child_mut(|c| rebind_group_expr(c, agg, carried, rebind_sub, ok));
}

/// `e` with each read at `depth` of a carried slot read from its aggregation column.
fn move_slots(e: &mut TypedExpr, depth: u16, carried: &[(usize, usize)]) {
    if let TypedExpr::Column(b) = e
        && b.depth == depth
        && let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == b.slot.0)
    {
        b.slot = SlotId(at);
    }
    e.for_each_child_mut(|c| move_slots(c, depth, carried));
}

/// Replaces each correlated subquery in `e` by a read of the column after the `FROM` columns
/// and the ones pulled before it.
fn pull_correlated(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    ok: &mut bool,
) {
    pull_guarded(e, width, pulled, Some(&[]), ok);
}

/// `pull_correlated` under `guard`: the conditions, all true, under which `e` is evaluated
/// (`None` when one of them holds a subquery itself and so cannot be a guard). A subquery under
/// `CASE`, `AND` or `OR` runs only where its branch is taken, as the evaluator's short circuit
/// runs it, so it is pulled as `CASE WHEN <guard> THEN <subquery> END`.
fn pull_guarded(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    guard: Option<&[TypedExpr]>,
    ok: &mut bool,
) {
    if !*ok || !has_correlated(e) {
        return;
    }
    if is_correlated(e) {
        let (Some(data_type), Some(guard)) = (correlated_type(e), guard) else {
            *ok = false;
            return;
        };
        let slot = width + pulled.len();
        let column = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        });
        let sub = std::mem::replace(e, column);
        let value = match guard
            .iter()
            .cloned()
            .reduce(|x, y| TypedExpr::And(Box::new(x), Box::new(y)))
        {
            None => sub,
            Some(g) => TypedExpr::Case {
                operand: None,
                branches: vec![(g, sub)],
                else_expr: None,
                ty: ExprType::Known(data_type),
            },
        };
        pulled.push((value, data_type));
        return;
    }
    match e {
        TypedExpr::And(a, b) => {
            pull_guarded(a, width, pulled, guard, ok);
            let inner = extend(guard, taken_unless(a, false));
            pull_guarded(b, width, pulled, inner.as_deref(), ok);
        }
        TypedExpr::Or(a, b) => {
            pull_guarded(a, width, pulled, guard, ok);
            let inner = extend(guard, taken_unless(a, true));
            pull_guarded(b, width, pulled, inner.as_deref(), ok);
        }
        TypedExpr::Case {
            operand: None,
            branches,
            else_expr,
            ..
        } => {
            // The path to the next condition: every earlier condition not true.
            let mut path = guard.map(<[TypedExpr]>::to_vec);
            for (cond, result) in branches.iter_mut() {
                pull_guarded(cond, width, pulled, path.as_deref(), ok);
                let then = extend(path.as_deref(), guard_condition(cond));
                pull_guarded(result, width, pulled, then.as_deref(), ok);
                path = extend(path.as_deref(), taken_unless(cond, true));
            }
            if let Some(x) = else_expr {
                pull_guarded(x, width, pulled, path.as_deref(), ok);
            }
        }
        TypedExpr::Case {
            operand: Some(operand),
            branches,
            else_expr,
            ..
        } => {
            // `CASE x WHEN v THEN r` takes the first branch where `x = v` is true; the `WHEN`
            // values are read only when `x` is not `NULL`.
            pull_guarded(operand, width, pulled, guard, ok);
            let not_null = guard_condition(operand)
                .map(|x| TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(x)))));
            let mut path = guard.map(<[TypedExpr]>::to_vec);
            for (value, result) in branches.iter_mut() {
                let compared = extend(path.as_deref(), not_null.clone());
                pull_guarded(value, width, pulled, compared.as_deref(), ok);
                let cond = TypedExpr::Cmp {
                    op: rizzdb_core::ast::CmpOp::Eq,
                    lhs: Box::new(operand.as_ref().clone()),
                    rhs: Box::new(value.clone()),
                };
                let then = extend(path.as_deref(), guard_condition(&cond));
                pull_guarded(result, width, pulled, then.as_deref(), ok);
                path = extend(path.as_deref(), taken_unless(&cond, true));
            }
            if let Some(x) = else_expr {
                pull_guarded(x, width, pulled, path.as_deref(), ok);
            }
        }
        _ => e.for_each_child_mut(|c| pull_guarded(c, width, pulled, guard, ok)),
    }
}

/// `guard` and `cond`, or `None` when either is not a guard.
fn extend(guard: Option<&[TypedExpr]>, cond: Option<TypedExpr>) -> Option<Vec<TypedExpr>> {
    let mut g = guard?.to_vec();
    g.push(cond?);
    Some(g)
}

/// `cond` as a guard: `None` when it holds a subquery. A subquery pulled before is a column by
/// now, which the apply computes before the subqueries after it.
fn guard_condition(cond: &TypedExpr) -> Option<TypedExpr> {
    let mut sub = false;
    crate::select::walk(cond, |n| sub |= subquery_of(n).is_some());
    (!sub).then(|| cond.clone())
}

/// True where `a` is not `value` (true where it is `NULL`): the condition under which `AND`
/// (`value` false) or `OR` (`value` true) evaluates its right operand.
fn taken_unless(a: &TypedExpr, value: bool) -> Option<TypedExpr> {
    let a = guard_condition(a)?;
    let not_value = if value {
        TypedExpr::Not(Box::new(a.clone()))
    } else {
        a.clone()
    };
    Some(TypedExpr::Or(
        Box::new(not_value),
        Box::new(TypedExpr::IsNull(Box::new(a))),
    ))
}

/// The type of a correlated subquery's value; `None` for one the apply does not run.
fn correlated_type(e: &TypedExpr) -> Option<DataType> {
    match e {
        TypedExpr::Exists { .. } | TypedExpr::InSubquery { .. } => Some(DataType::Bool),
        TypedExpr::ArraySubquery { ty, .. } => Some(*ty),
        TypedExpr::ScalarSubquery { subquery, ty } => match ty {
            ExprType::Known(dt) => Some(*dt),
            _ => subquery.projections.first().map(|p| p.data_type),
        },
        _ => None,
    }
}

/// Whether `s` is its `FROM` columns followed by correlated subqueries and nothing else.
fn apply_shaped(s: &BoundSelect) -> bool {
    if s.filter.as_ref().is_some_and(has_correlated)
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.distinct
        || !s.unions.is_empty()
    {
        return false;
    }
    let Some(width) = crate::decorrelate::slot_types(s).map(|t| t.len()) else {
        return false;
    };
    s.projections.len() > width
        && s.projections
            .iter()
            .enumerate()
            .all(|(i, p)| match &p.expr {
                TypedExpr::Column(b) => i < width && b.depth == 0 && b.slot.0 == i,
                e => i >= width && guarded(e).is_some(),
            })
}

/// `s` as an apply when it is its `FROM` columns followed by correlated subqueries and nothing
/// else.
fn apply_of(s: &BoundSelect) -> Option<Apply> {
    if s.filter.as_ref().is_some_and(has_correlated)
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.distinct
        || !s.unions.is_empty()
    {
        return None;
    }
    let types = crate::decorrelate::slot_types(s)?;
    let width = types.len();
    if s.projections.len() <= width {
        return None;
    }
    for (i, p) in s.projections[..width].iter().enumerate() {
        match &p.expr {
            TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == i => {}
            _ => return None,
        }
    }
    let mut subs = Vec::new();
    for p in &s.projections[width..] {
        let (guard, e) = guarded(&p.expr)?;
        let mut c = correlated_of(e)?;
        c.guard = guard.cloned();
        subs.push(c);
    }
    let mut base = s.clone();
    base.projections.truncate(width);
    base.output_schema.truncate(width);
    let columns: Vec<(String, DataType)> = base
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    Some(Apply {
        input: select::plan(&base, &columns)?,
        subs,
    })
}

/// A pulled subquery: `e` itself, or `CASE WHEN <guard> THEN <subquery> END`.
fn guarded(e: &TypedExpr) -> Option<(Option<&TypedExpr>, &TypedExpr)> {
    match e {
        TypedExpr::Case {
            operand: None,
            branches,
            else_expr: None,
            ..
        } if branches.len() == 1
            && is_correlated(&branches[0].1)
            && !has_correlated(&branches[0].0) =>
        {
            Some((Some(&branches[0].0), &branches[0].1))
        }
        e if is_correlated(e) => Some((None, e)),
        _ => None,
    }
}

fn correlated_of(e: &TypedExpr) -> Option<Correlated> {
    let column = correlated_type(e)?;
    let mut e = e.clone();
    // An aggregate of outer columns only is refused at prepare (`check_outer_aggregates`); one
    // that also reads the subquery's own rows aggregates them with the outer values as
    // parameters.
    let body = subquery_mut(&mut e)?;
    let own_params = max_param(body);
    let mut outer = Vec::new();
    let mut ok = true;
    bind_outer(body, 0, own_params, &mut outer, &mut ok);
    if !ok {
        return None;
    }
    let kind = match &e {
        TypedExpr::ScalarSubquery { .. } => Kind::Scalar(ExprType::Known(column)),
        TypedExpr::Exists { negated, .. } => Kind::Exists(*negated),
        TypedExpr::ArraySubquery { .. } => Kind::Array,
        TypedExpr::InSubquery { negated, .. } => Kind::In(*negated),
        _ => return None,
    };
    // `IN`'s left operand reads the input row: no subquery, no outer column.
    let lhs = match &e {
        TypedExpr::InSubquery { expr, .. } => {
            let mut outer = false;
            crate::select::walk(expr, |n| {
                outer |= matches!(n, TypedExpr::Column(b) if b.depth > 0);
            });
            if outer {
                return None;
            }
            Some(guard_condition(expr)?)
        }
        _ => None,
    };
    let body = subquery_of(&e)?;
    let body_columns: Vec<(String, DataType)> = body
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let sub_column = body_columns.first().map_or(DataType::Int64, |c| c.1);
    Some(Correlated {
        sub: Sub {
            kind,
            plan: Box::new(plan(body, &body_columns)?),
            column: sub_column,
        },
        outer,
        own_params,
        guard: None,
        lhs,
    })
}

/// The largest parameter index `s` reads, at any depth.
fn max_param(s: &BoundSelect) -> usize {
    let mut s = s.clone();
    let mut max = 0;
    visit_selects(&mut s, &mut |q, _| {
        for_each_expr_mut(q, &mut |e| {
            crate::select::walk(e, |n| {
                if let TypedExpr::Param { index, .. } = n {
                    max = max.max(*index);
                }
            });
        });
    });
    max
}

/// Calls `f` on `s` and every statement nested in it, with its nesting below `s`.
fn visit_selects(s: &mut BoundSelect, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    visit_at(s, 0, f);
}

fn visit_at(s: &mut BoundSelect, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    f(s, n);
    // A derived table sees no peer `FROM` item: its outer rows start one level further out.
    // A `UNION` arm reads them at the statement's depth.
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        visit_at(query, n + 1, f);
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            visit_at(query, n + 1, f);
        }
    }
    for u in &mut s.unions {
        visit_at(&mut u.select, n, f);
    }
    for_each_expr_mut(s, &mut |e| nested_selects(e, n + 1, f));
}

fn nested_selects(e: &mut TypedExpr, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    if let Some(q) = subquery_mut(e) {
        visit_at(q, n, f);
    }
    e.for_each_child_mut(|c| nested_selects(c, n, f));
}

/// Replaces each read of the applying statement's row in `s` (nesting `n` below the
/// subquery) by a parameter after `own`; `outer` collects the slots read. Clears `ok` on a read
/// further out.
fn bind_outer(s: &mut BoundSelect, n: u16, own: usize, outer: &mut Vec<usize>, ok: &mut bool) {
    visit_at(s, n, &mut |q, n| {
        for_each_expr_mut(q, &mut |e| bind_expr(e, n, own, outer, ok));
        let items = q
            .from
            .iter_mut()
            .chain(q.joins.iter_mut().map(|j| &mut j.right));
        for f in items {
            if let BoundFrom::TableFunc { args, .. } = f {
                for a in args {
                    bind_expr(a, n, own, outer, ok);
                }
            }
        }
        q.outer_refs.retain(|b| b.depth != n + 1);
        if q.outer_refs.iter().any(|b| b.depth > n + 1) {
            *ok = false;
        }
    });
}

fn bind_expr(e: &mut TypedExpr, n: u16, own: usize, outer: &mut Vec<usize>, ok: &mut bool) {
    if let TypedExpr::Column(b) = e {
        if b.depth == n + 1 {
            let slot = b.slot.0;
            let k = match outer.iter().position(|&s| s == slot) {
                Some(k) => k,
                None => {
                    outer.push(slot);
                    outer.len() - 1
                }
            };
            *e = TypedExpr::Param {
                index: own + k + 1,
                ty: ExprType::Known(b.data_type),
            };
        } else if b.depth > n + 1 {
            *ok = false;
        }
        return;
    }
    // Subquery bodies are visited as statements of their own.
    e.for_each_child_mut(|c| bind_expr(c, n, own, outer, ok));
}

/// What a correlated subquery yields for one set of outer values: its value, or for `IN` the
/// membership test of its rows.
#[derive(Clone)]
enum Memo {
    Value(Value),
    In(TypedExpr),
}

impl Apply {
    fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let input = self.input.run(env, storage)?;
        let mut memo: Vec<HashMap<Vec<Value>, Memo>> = vec![HashMap::new(); self.subs.len()];
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        Ok(Box::new(input.map(move |b| {
            let b = b?;
            let n = b.len();
            let mut cols = b.into_columns();
            // Each subquery's column joins the row as soon as it is computed: a later one's
            // guard may read it (a `CASE` branch under a condition that is a subquery).
            for (c, memo) in self.subs.iter().zip(memo.iter_mut()) {
                let mut out = Column::with_capacity(c.sub_type(), n);
                for i in 0..n {
                    let row = || -> Vec<Value> { cols.iter().map(|col| col.get(i)).collect() };
                    if let Some(g) = &c.guard {
                        let taken = crate::expr::eval_row(g, &row(), &[], &env)?;
                        if !crate::expr::expect_bool_condition(taken, "CASE WHEN")? {
                            out.try_push(&Value::Null)
                                .map_err(|message| Error::InvalidQuery { message })?;
                            continue;
                        }
                    }
                    let key: Vec<Value> = c.outer.iter().map(|&s| cols[s].get(i)).collect();
                    let m = match memo.get(&key) {
                        Some(m) => m.clone(),
                        None => {
                            env.rc.check_cancel()?;
                            let mut params: Vec<Value> = env.params.to_vec();
                            params.resize(c.own_params, Value::Null);
                            params.extend(key.iter().cloned());
                            let inner = Env {
                                params: &params,
                                scans: &[],
                                ..env
                            };
                            let (v, set) = c.sub.value(inner, storage)?;
                            let bytes: usize = key
                                .iter()
                                .chain(std::iter::once(&v))
                                .chain(set.iter())
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum();
                            held.grow(bytes + 64 + 16 * set.len())?;
                            let m = match (&c.lhs, &c.sub.kind) {
                                (Some(lhs), Kind::In(negated)) => Memo::In(TypedExpr::in_values(
                                    lhs.clone(),
                                    set,
                                    c.sub.column,
                                    *negated,
                                )),
                                _ => Memo::Value(v),
                            };
                            memo.insert(key, m.clone());
                            m
                        }
                    };
                    let v = match m {
                        Memo::Value(v) => v,
                        Memo::In(test) => crate::expr::eval_row(&test, &row(), &[], &env)?,
                    };
                    out.try_push(&v)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
                cols.push(out);
            }
            Ok(ResultBatch::new(cols))
        })))
    }
}

impl Correlated {
    fn sub_type(&self) -> DataType {
        match self.sub.kind {
            Kind::Exists(_) | Kind::In(_) => DataType::Bool,
            Kind::Array => DataType::Array(
                rizzdb_core::ArrayElemType::from_data_type(self.sub.column)
                    .unwrap_or(rizzdb_core::ArrayElemType::Text),
            ),
            Kind::Scalar(ExprType::Known(dt)) => dt,
            _ => self.sub.column,
        }
    }

    fn eval_row(
        &self,
        memo: &mut HashMap<Vec<Value>, Memo>,
        row: &[Value],
        env: Env<'_>,
        storage: &dyn Storage,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        if let Some(g) = &self.guard {
            let taken = crate::expr::eval_row(g, row, &[], &env)?;
            if !crate::expr::expect_bool_condition(taken, "CASE WHEN")? {
                return Ok(Value::Null);
            }
        }
        let key: Vec<Value> = self.outer.iter().map(|&s| row[s].clone()).collect();
        let m = match memo.get(&key) {
            Some(m) => m.clone(),
            None => {
                env.rc.check_cancel()?;
                let mut params: Vec<Value> = env.params.to_vec();
                params.resize(self.own_params, Value::Null);
                params.extend(key.iter().cloned());
                let inner = Env {
                    params: &params,
                    scans: &[],
                    ..env
                };
                let (v, set) = self.sub.value(inner, storage)?;
                let bytes: usize = key
                    .iter()
                    .chain(std::iter::once(&v))
                    .chain(set.iter())
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum();
                held.grow(bytes + 64 + 16 * set.len())?;
                let m = match (&self.lhs, &self.sub.kind) {
                    (Some(lhs), Kind::In(negated)) => Memo::In(TypedExpr::in_values(
                        lhs.clone(),
                        set,
                        self.sub.column,
                        *negated,
                    )),
                    _ => Memo::Value(v),
                };
                memo.insert(key, m.clone());
                m
            }
        };
        match m {
            Memo::Value(v) => Ok(v),
            Memo::In(test) => crate::expr::eval_row(&test, row, &[], &env),
        }
    }
}

/// A `LEFT JOIN` whose `ON` clause contains one or more correlated subqueries reading left, right,
/// or both sides of the join.
#[derive(Clone, Debug)]
pub(crate) struct CorrelatedLeftJoin {
    left: Box<Statement>,
    right: Box<Statement>,
    plain_on: Vec<TypedExpr>,
    corr_on: Vec<TypedExpr>,
    subs: Vec<Correlated>,
    types: Vec<DataType>,
    left_width: usize,
    right_width: usize,
}

/// Whether `s` is a bare `LEFT JOIN` prefix whose final join has a correlated `ON` clause and
/// projects all `FROM`+`JOIN` slots in positional order.
fn left_join_apply_shaped(s: &BoundSelect) -> bool {
    let Some((last, earlier)) = s.joins.split_last() else {
        return false;
    };
    if last.kind != JoinKind::Left
        // scope: planner bail-out, not a scoping rule (SQL forbids NATURAL JOIN with ON).
        || last.natural
        || !last.on.as_ref().is_some_and(has_correlated)
        || earlier
            .iter()
            .any(|j| j.on.as_ref().is_some_and(has_correlated))
        || s.filter.is_some()
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.distinct
        || !s.unions.is_empty()
    {
        return false;
    }
    let Some(width) = crate::decorrelate::slot_types(s).map(|t| t.len()) else {
        return false;
    };
    s.projections.len() == width
        && s.projections
            .iter()
            .enumerate()
            .all(|(i, p)| matches!(&p.expr, TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == i))
}

fn identity_projections(types: &[DataType]) -> (Vec<BoundProjection>, Vec<(String, DataType)>) {
    let projections: Vec<BoundProjection> = types
        .iter()
        .enumerate()
        .map(|(i, &data_type)| BoundProjection {
            name: format!("c{i}"),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type,
            }),
            data_type,
        })
        .collect();
    let cols: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    (projections, cols)
}

fn left_join_apply_of(s: &BoundSelect) -> Option<CorrelatedLeftJoin> {
    if !left_join_apply_shaped(s) {
        return None;
    }
    let mut left_select = s.clone();
    let last = left_select.joins.pop()?;
    let left_types = crate::decorrelate::slot_types(&left_select)?;
    let left_width = left_types.len();
    let (left_proj, left_cols) = identity_projections(&left_types);
    left_select.projections = left_proj;
    left_select.output_schema = left_cols.clone();
    let left = Box::new(plan(&left_select, &left_cols)?);

    let mut right_select = left_select.clone();
    right_select.from = Some(last.right);
    right_select.joins.clear();
    right_select.locking.clear();
    right_select.outer_refs.clear();
    let right_types = crate::decorrelate::slot_types(&right_select)?;
    let right_width = right_types.len();
    let (right_proj, right_cols) = identity_projections(&right_types);
    right_select.projections = right_proj;
    right_select.output_schema = right_cols.clone();
    let right = Box::new(plan(&right_select, &right_cols)?);

    let total_width = left_width + right_width;
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(last.on?, &mut parts);
    let mut plain_on = Vec::new();
    let mut corr_on = Vec::new();
    let mut pulled: Vec<(TypedExpr, DataType)> = Vec::new();
    let mut ok = true;
    for mut c in parts {
        if has_correlated(&c) {
            pull_correlated(&mut c, total_width, &mut pulled, &mut ok);
            corr_on.push(c);
        } else {
            plain_on.push(c);
        }
    }
    if !ok || pulled.is_empty() {
        return None;
    }
    let mut subs = Vec::with_capacity(pulled.len());
    for (e, _) in &pulled {
        let (guard, inner) = guarded(e)?;
        let mut c = correlated_of(inner)?;
        c.guard = guard.cloned();
        subs.push(c);
    }
    let mut types = left_types;
    types.extend(right_types);
    Some(CorrelatedLeftJoin {
        left,
        right,
        plain_on,
        corr_on,
        subs,
        types,
        left_width,
        right_width,
    })
}

impl CorrelatedLeftJoin {
    fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut right_rows: Vec<Vec<Value>> = Vec::new();
        for b in self.right.run(env, storage)? {
            let b = b?;
            let cols = b.columns();
            for i in 0..b.len() {
                env.rc.check_cancel()?;
                let row: Vec<Value> = cols.iter().map(|c| c.get(i)).collect();
                let bytes: usize = row.iter().map(rizzdb_core::query_memory::value_bytes).sum();
                held.grow(bytes + 32)?;
                right_rows.push(row);
            }
        }
        let mut left_iter = self.left.run(env, storage)?;
        let mut memo: Vec<HashMap<Vec<Value>, Memo>> = vec![HashMap::new(); self.subs.len()];
        let mut done = false;
        Ok(Box::new(std::iter::from_fn(move || {
            if done {
                return None;
            }
            let next_batch = match left_iter.next() {
                Some(Ok(b)) => b,
                Some(Err(e)) => {
                    done = true;
                    return Some(Err(e));
                }
                None => {
                    done = true;
                    return None;
                }
            };
            let n = next_batch.len();
            let lcols = next_batch.columns();
            let mut out_cols: Vec<Column> = self
                .types
                .iter()
                .map(|&dt| Column::with_capacity(dt, n))
                .collect();
            let mut combined =
                Vec::with_capacity(self.left_width + self.right_width + self.subs.len());
            for i in 0..n {
                if let Err(e) = env.rc.check_cancel() {
                    done = true;
                    return Some(Err(e));
                }
                let mut matched = false;
                for rrow in &right_rows {
                    combined.clear();
                    for lc in lcols {
                        combined.push(lc.get(i));
                    }
                    combined.extend(rrow.iter().cloned());
                    let mut plain_ok = true;
                    for p in &self.plain_on {
                        match crate::expr::eval_row(p, &combined, &[], &env)
                            .and_then(|v| crate::expr::expect_bool_condition(v, "JOIN ON"))
                        {
                            Ok(true) => {}
                            Ok(false) => {
                                plain_ok = false;
                                break;
                            }
                            Err(e) => {
                                done = true;
                                return Some(Err(e));
                            }
                        }
                    }
                    if !plain_ok {
                        continue;
                    }
                    for (c, m) in self.subs.iter().zip(memo.iter_mut()) {
                        match c.eval_row(m, &combined, env, storage, &mut held) {
                            Ok(v) => combined.push(v),
                            Err(e) => {
                                done = true;
                                return Some(Err(e));
                            }
                        }
                    }
                    let mut corr_ok = true;
                    for p in &self.corr_on {
                        match crate::expr::eval_row(p, &combined, &[], &env)
                            .and_then(|v| crate::expr::expect_bool_condition(v, "JOIN ON"))
                        {
                            Ok(true) => {}
                            Ok(false) => {
                                corr_ok = false;
                                break;
                            }
                            Err(e) => {
                                done = true;
                                return Some(Err(e));
                            }
                        }
                    }
                    if corr_ok {
                        matched = true;
                        for (col, val) in out_cols
                            .iter_mut()
                            .zip(&combined[..self.left_width + self.right_width])
                        {
                            if let Err(message) = col.try_push(val) {
                                done = true;
                                return Some(Err(Error::InvalidQuery { message }));
                            }
                        }
                    }
                }
                if !matched {
                    for (idx, col) in out_cols.iter_mut().enumerate() {
                        let val = if idx < self.left_width {
                            lcols[idx].get(i)
                        } else {
                            Value::Null
                        };
                        if let Err(message) = col.try_push(&val) {
                            done = true;
                            return Some(Err(Error::InvalidQuery { message }));
                        }
                    }
                }
            }
            Some(Ok(ResultBatch::new(out_cols)))
        })))
    }
}

/// A compiled row expression for DML clauses (`VALUES`, `UPDATE SET`, `ON CONFLICT`, `RETURNING`)
/// that may contain zero or more scalar, `EXISTS`, `IN`, or `ARRAY` subqueries (uncorrelated or
/// correlated against `0..input_len`).
#[derive(Clone, Debug)]
pub(crate) struct RowExprPlan {
    expr: TypedExpr,
    subs: Vec<Correlated>,
}

impl RowExprPlan {
    /// Plans `expr` over a row of `input_len` slots, returning `None` if `expr` or any nested
    /// subquery uses an unsupported shape.
    pub(crate) fn of(expr: &TypedExpr, input_len: usize) -> Option<Self> {
        let mut has_sub = false;
        crate::select::walk(expr, |n| {
            has_sub |= subquery_of(n).is_some();
        });
        if !has_sub {
            return crate::select::covered(expr).then(|| Self {
                expr: expr.clone(),
                subs: Vec::new(),
            });
        }
        let mut rewritten = expr.clone();
        let mut subs = Vec::new();
        if !extract_row_subs(&mut rewritten, input_len, &mut subs) {
            return None;
        }
        crate::select::covered(&rewritten).then_some(Self {
            expr: rewritten,
            subs,
        })
    }

    pub(crate) fn has_subqueries(&self) -> bool {
        !self.subs.is_empty()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        crate::select::calls_expr(&self.expr, names)
            || self.subs.iter().any(|s| s.sub.plan.calls(names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        for s in &mut self.subs {
            s.sub.plan.number_scans(next);
        }
    }

    pub(crate) fn tables(&self) -> Vec<TableId> {
        self.subs.iter().flat_map(|s| s.sub.plan.tables()).collect()
    }

    pub(crate) fn eval_pure(&self, input: &[Value], env: &Env<'_>) -> Result<Value> {
        debug_assert!(self.subs.is_empty());
        crate::expr::eval_row(&self.expr, input, &[], env)
    }

    pub(crate) fn eval(
        &self,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Value> {
        if self.subs.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut memos: Vec<HashMap<Vec<Value>, Memo>> = vec![HashMap::new(); self.subs.len()];
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        self.eval_cached(input, env, storage, &mut memos, &mut held)
    }

    fn eval_cached(
        &self,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
        memos: &mut [HashMap<Vec<Value>, Memo>],
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        if self.subs.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut row = Vec::with_capacity(input.len() + self.subs.len());
        row.extend_from_slice(input);
        for (sub, memo) in self.subs.iter().zip(memos.iter_mut()) {
            let v = sub.eval_row(memo, &row, *env, storage, held)?;
            row.push(v);
        }
        crate::expr::eval_row(&self.expr, &row, &[], env)
    }
}

/// Evaluates a slice of [`RowExprPlan`]s with per-subquery memoization across rows of a DML
/// statement (`UPDATE`, `INSERT VALUES`, `RETURNING`).
pub(crate) struct RowExprMemos(Vec<Vec<HashMap<Vec<Value>, Memo>>>);

impl RowExprMemos {
    pub(crate) fn new<'a>(plans: impl IntoIterator<Item = &'a RowExprPlan>) -> Self {
        Self(
            plans
                .into_iter()
                .map(|p| vec![HashMap::new(); p.subs.len()])
                .collect(),
        )
    }

    pub(crate) fn eval(
        &mut self,
        idx: usize,
        plan: &RowExprPlan,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        plan.eval_cached(input, env, storage, &mut self.0[idx], held)
    }
}

/// Bottom-up extraction of subquery nodes inside a DML row expression, replacing each with a
/// synthetic slot `input_len + k` on the row tuple.
fn extract_row_subs(e: &mut TypedExpr, input_len: usize, subs: &mut Vec<Correlated>) -> bool {
    if let TypedExpr::InSubquery { expr, .. } = e
        && !extract_row_subs(expr, input_len, subs)
    {
        return false;
    }
    if subquery_of(e).is_some() {
        let Some(data_type) = correlated_type(e) else {
            return false;
        };
        let mut sub_node = std::mem::replace(e, TypedExpr::Literal(Value::Null, ExprType::Null));
        if let Some(q) = subquery_mut(&mut sub_node) {
            let Some(inlined) = inline_ctes(q) else {
                return false;
            };
            *q = inlined;
            flatten_derived(q);
            crate::decorrelate::decorrelate(q);
        }
        let Some(c) = correlated_of(&sub_node) else {
            return false;
        };
        let slot = input_len + subs.len();
        subs.push(c);
        *e = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        });
        return true;
    }
    let mut ok = true;
    e.for_each_child_mut(|c| {
        if ok {
            ok = extract_row_subs(c, input_len, subs);
        }
    });
    ok
}
