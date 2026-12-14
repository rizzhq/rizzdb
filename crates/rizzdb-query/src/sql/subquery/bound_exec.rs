//! Correlated statements run from their one bound statement (`ADR-0074`).
//!
//! The statement is bound once; an expression subquery that reads an outer row is a bound
//! [`BoundSelect`] whose outer references are `depth > 0` column bindings. A statement runs as:
//! its input rows (one base table scanned with the conjuncts the plain plan evaluates, outer
//! values standing in as literals so key and index reads apply; any other `FROM` read once),
//! then the remaining `WHERE`, the grouping, `HAVING`, the items, `DISTINCT`, `ORDER BY`,
//! `OFFSET` and `LIMIT` over those rows, evaluated as [`TypedExpr`]. A subquery runs once per
//! distinct value of the outer columns it reads. No statement is rewritten per outer row.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rizzdb_core::ast::BoundExpr;
use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_sql::{
    AggregatePlan, BindMode, BoundFrom, BoundOrderTarget, BoundSelect, ColRef, ExprType,
    InValueSet, PlanAgg, ScopeId, SelectItem, SelectStmt, SqlExpr, TypedExpr,
};

use super::super::expr_eval::{
    ExprAggState, SqlSetValue, cmp_order_val, eval_typed_expr, expect_bool_condition,
    format_pg_array_values, reconcile_sort_keys, rows_to_result_set,
};
use super::super::parser::{JoinClause, TableRef};
use super::virtual_reader::VirtualReader;
use crate::ResultSet;
use crate::reader::Reader;

type Rows = Vec<Vec<Value>>;

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Runs `select` (its `WITH` and derived tables already in `vreader`; its `FROM` item and joins
/// `from` / `joins`) when an expression subquery in it reads the outer row. `Ok(None)` when
/// none does.
pub(super) fn exec_correlated<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
    from: &TableRef,
    joins: &[JoinClause],
) -> Result<Option<ResultSet>> {
    let stmt = SelectStmt {
        ctes: Vec::new(),
        from: Some(from.clone()),
        joins: joins.to_vec(),
        ..select.clone()
    };
    let bound = rizzdb_sql::bind_and_coerce_select(
        &super::super::ReaderCatalog(vreader),
        &stmt,
        BindMode::Strict,
        &mut [],
    )?;
    if !statement_exprs(&bound).any(has_correlated_subquery) {
        return Ok(None);
    }
    check_outer_aggregates(&bound)?;
    if let Some(rs) = super::decorrelate::try_exec_decorrelated(vreader, select, from, joins)? {
        return Ok(Some(rs));
    }
    let mut exec = BoundExec {
        src: vreader,
        memo: HashMap::new(),
        inputs: HashMap::new(),
        guard: crate::budget::BudgetGuard::new(),
        work: crate::budget::BudgetGuard::new(),
        registrations: Vec::new(),
        next_registration: 1,
    };
    let rows = exec.run(&bound, Some(&stmt), &[])?;
    let meta = bound
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    rows_to_result_set(meta, rows).map(Some)
}

/// Runs `select` row by row from its one bound statement `bound`: what the vectorized operators
/// do not compile (a function or type they lack) evaluates here as [`TypedExpr`].
pub(in crate::sql) fn exec_bound_with<R: Reader>(
    reader: &R,
    bound: &BoundSelect,
) -> Result<ResultSet> {
    let mut direct = Direct(reader);
    let mut exec = BoundExec {
        src: &mut direct,
        memo: HashMap::new(),
        inputs: HashMap::new(),
        guard: crate::budget::BudgetGuard::new(),
        work: crate::budget::BudgetGuard::new(),
        registrations: Vec::new(),
        next_registration: 1,
    };
    let rows = exec.run(bound, None, &[])?;
    let meta = bound
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    rows_to_result_set(meta, rows)
}

/// The expressions a statement evaluates over its own rows (not its `FROM`).
fn statement_exprs(b: &BoundSelect) -> impl Iterator<Item = &TypedExpr> {
    b.filter
        .iter()
        .chain(&b.group_by)
        .chain(&b.having)
        .chain(b.projections.iter().map(|p| &p.expr))
        .chain(b.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
}

fn subquery_of(e: &TypedExpr) -> Option<&BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery } => Some(subquery),
        _ => None,
    }
}

fn has_subquery(e: &TypedExpr) -> bool {
    if subquery_of(e).is_some() {
        return true;
    }
    let mut hit = false;
    e.for_each_child(|c| hit |= has_subquery(c));
    hit
}

fn has_correlated_subquery(e: &TypedExpr) -> bool {
    if let Some(sub) = subquery_of(e)
        && !sub.outer_refs.is_empty()
    {
        return true;
    }
    let mut hit = false;
    e.for_each_child(|c| hit |= has_correlated_subquery(c));
    hit
}

/// Rejects an aggregate in a subquery whose argument reads outer columns only: it would
/// aggregate over the outer query, which is not supported.
fn check_outer_aggregates(b: &BoundSelect) -> Result<()> {
    fn reads(e: &TypedExpr, local: &mut bool, outer: &mut bool) {
        match e {
            TypedExpr::Column(c) if c.depth == 0 => *local = true,
            TypedExpr::Column(_) => *outer = true,
            _ if subquery_of(e).is_some() => {}
            _ => e.for_each_child(|c| reads(c, local, outer)),
        }
    }
    fn walk(e: &TypedExpr, in_sub: bool) -> Result<()> {
        if let Some(sub) = subquery_of(e) {
            if let TypedExpr::InSubquery { expr, .. } = e {
                walk(expr, in_sub)?;
            }
            return statement_exprs(sub).try_for_each(|x| walk(x, true));
        }
        let arg = match e {
            TypedExpr::Agg { arg: Some(arg), .. } => Some(&**arg),
            TypedExpr::Func { name, args, .. } if rizzdb_sql::grouping::is_agg_func(name) => {
                args.first()
            }
            _ => None,
        };
        if in_sub && let Some(arg) = arg {
            let (mut local, mut outer) = (false, false);
            reads(arg, &mut local, &mut outer);
            if outer && !local {
                return Err(Error::Unsupported {
                    message: "aggregate function over outer query columns in correlated \
                              subquery is not supported"
                        .to_owned(),
                });
            }
        }
        let mut res = Ok(());
        e.for_each_child(|c| {
            if res.is_ok() {
                res = walk(c, in_sub);
            }
        });
        res
    }
    statement_exprs(b).try_for_each(|e| walk(e, false))
}

/// A literal for `v` of the type `e` has.
fn literal(v: Value, e: &TypedExpr) -> TypedExpr {
    let ty = match e.expr_type() {
        ExprType::Known(dt) => ExprType::Known(dt),
        _ => ExprType::of_value(&v),
    };
    TypedExpr::Literal(v, ty)
}

fn value_literal(v: Value) -> TypedExpr {
    let ty = ExprType::of_value(&v);
    TypedExpr::Literal(v, ty)
}

/// `e` with each outer column (`depth > 0`) replaced by its value in `outer`; `None` when `e`
/// holds a subquery.
fn with_outer_values(e: &TypedExpr, outer: &[&[Value]]) -> Option<TypedExpr> {
    fn walk(e: &mut TypedExpr, outer: &[&[Value]], ok: &mut bool) {
        if subquery_of(e).is_some() {
            *ok = false;
            return;
        }
        if let TypedExpr::Column(b) = e
            && b.depth > 0
        {
            match outer
                .get(usize::from(b.depth - 1))
                .and_then(|r| r.get(b.slot.0))
            {
                Some(v) => *e = TypedExpr::Literal(v.clone(), ExprType::Known(b.data_type)),
                None => *ok = false,
            }
            return;
        }
        e.for_each_child_mut(|c| walk(c, outer, ok));
    }
    let mut out = e.clone();
    let mut ok = true;
    walk(&mut out, outer, &mut ok);
    if ok {
        fold_arithmetic(&mut out);
    }
    ok.then_some(out)
}

/// Replaces arithmetic, negation and casts over literals by their value, so that an outer value
/// in `key = outer + 1` reaches the plan as a key literal. A node whose evaluation fails stays
/// as written and fails where the statement evaluates it.
fn fold_arithmetic(e: &mut TypedExpr) {
    e.for_each_child_mut(fold_arithmetic);
    if !matches!(
        e,
        TypedExpr::BinOp { .. } | TypedExpr::Neg { .. } | TypedExpr::Cast { .. }
    ) {
        return;
    }
    let mut literal_children = true;
    e.for_each_child(|c| literal_children &= matches!(c, TypedExpr::Literal(..)));
    if !literal_children {
        return;
    }
    if let Ok(v) = eval_typed_expr(e, &[], &[]) {
        let ty = match e.expr_type() {
            ExprType::Known(dt) => ExprType::Known(dt),
            _ => ExprType::of_value(&v),
        };
        *e = TypedExpr::Literal(v, ty);
    }
}

fn conjuncts<'a>(e: &'a TypedExpr, out: &mut Vec<&'a TypedExpr>) {
    match e {
        TypedExpr::And(a, b) => {
            conjuncts(a, out);
            conjuncts(b, out);
        }
        _ => out.push(e),
    }
}

/// Where a bound statement reads its relations: the reader, and (for statements whose `WITH`
/// items or derived tables are materialized here) the virtual tables over it.
trait Relations {
    type Rd: Reader;
    fn reader(&self) -> &Self::Rd;
    /// Runs a statement over these relations.
    fn exec(&mut self, stmt: &SelectStmt) -> Result<ResultSet>;
    /// Runs a bound statement of tables over these relations.
    fn exec_bound(&mut self, b: &BoundSelect) -> Result<ResultSet>;
    /// What [`Relations::restore`] returns to: the virtual tables registered so far.
    fn checkpoint(&self) -> Checkpoint;
    fn restore(&mut self, at: Checkpoint);
    fn register(&mut self, name: &str, cols: Option<&[String]>, rs: ResultSet) -> Result<()>;
    fn register_derived(
        &mut self,
        display: &str,
        cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<String>;
    /// `tr`, a derived table or table function, materialized and registered.
    fn materialize(&mut self, tr: &TableRef) -> Result<TableRef>;
}

#[derive(Default)]
struct Checkpoint {
    next_id: u32,
    by_name: std::collections::BTreeMap<String, rizzdb_core::TableId>,
}

impl<R: Reader> Relations for VirtualReader<'_, R> {
    type Rd = Self;
    fn reader(&self) -> &Self {
        self
    }
    fn exec(&mut self, stmt: &SelectStmt) -> Result<ResultSet> {
        super::exec_in_virtual(self, stmt)
    }
    fn exec_bound(&mut self, b: &BoundSelect) -> Result<ResultSet> {
        super::super::exec_bound_unpushed(self, b)
    }
    fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            next_id: self.next_id,
            by_name: self.by_name.clone(),
        }
    }
    fn restore(&mut self, at: Checkpoint) {
        self.prune_since(at.next_id);
        self.by_name = at.by_name;
    }
    fn register(&mut self, name: &str, cols: Option<&[String]>, rs: ResultSet) -> Result<()> {
        VirtualReader::register(self, name, cols, rs)
    }
    fn register_derived(
        &mut self,
        display: &str,
        cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<String> {
        VirtualReader::register_derived(self, display, cols, rs)
    }
    fn materialize(&mut self, tr: &TableRef) -> Result<TableRef> {
        super::materialize_table_ref(self, tr)
    }
}

/// The relations of a statement with no `WITH` item, derived table or subquery left to
/// materialize (the operators' row fallback): the reader itself.
struct Direct<'a, R: Reader>(&'a R);

impl<R: Reader> Relations for Direct<'_, R> {
    type Rd = R;
    fn reader(&self) -> &R {
        self.0
    }
    fn exec(&mut self, _: &SelectStmt) -> Result<ResultSet> {
        Err(unmaterialized())
    }
    fn exec_bound(&mut self, b: &BoundSelect) -> Result<ResultSet> {
        // The statements run here read plain columns of tables: the plain plan or the join
        // tree, never a pushdown (which would wrap the reader again).
        super::super::exec_bound_unpushed(self.0, b)
    }
    fn checkpoint(&self) -> Checkpoint {
        Checkpoint::default()
    }
    fn restore(&mut self, _: Checkpoint) {}
    fn register(&mut self, _: &str, _: Option<&[String]>, _: ResultSet) -> Result<()> {
        Err(unmaterialized())
    }
    fn register_derived(&mut self, _: &str, _: Option<&[String]>, _: ResultSet) -> Result<String> {
        Err(unmaterialized())
    }
    fn materialize(&mut self, _: &TableRef) -> Result<TableRef> {
        Err(unmaterialized())
    }
}

/// Whether every `FROM` item of `b` is a base table.
fn from_is_tables(b: &BoundSelect) -> bool {
    std::iter::once(b.from.as_ref())
        .flatten()
        .chain(b.joins.iter().map(|j| &j.right))
        .all(|f| matches!(f, BoundFrom::Table { .. }))
}

/// The statement that reads `b`'s input: every column of its `FROM` items and joins, in input
/// slot order.
fn input_statement(b: &BoundSelect) -> BoundSelect {
    let projections: Vec<rizzdb_sql::BoundProjection> = b
        .input_scope
        .entries
        .iter()
        .map(|e| rizzdb_sql::BoundProjection {
            name: e.name.clone(),
            expr: TypedExpr::Column(e.binding),
            data_type: e.binding.data_type,
        })
        .collect();
    BoundSelect {
        input_scope: b.input_scope.clone(),
        ctes: Vec::new(),
        distinct: false,
        from: b.from.clone(),
        joins: b.joins.clone(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        output_schema: projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect(),
        projections,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        outer_refs: Vec::new(),
        wildcard: false,
        original: None,
    }
}

fn unmaterialized() -> Error {
    invalid("a WITH item or derived table reached the row executor unmaterialized")
}

struct BoundExec<'a, S: Relations> {
    src: &'a mut S,
    /// Rows of a subquery by its scope (a statement's identity in its bound tree, which a
    /// clone keeps), the `WITH` registration it ran under, and the values of the outer
    /// columns it reads.
    memo: HashMap<(ScopeId, u64, Vec<SqlSetValue>), Rc<Rows>>,
    /// Input rows of a statement whose input reads no outer column, by its scope and the
    /// `WITH` registration it ran under.
    inputs: HashMap<(ScopeId, u64), Rc<Rows>>,
    /// What the caches keep (the memo and the inputs read once).
    guard: crate::budget::BudgetGuard,
    /// What a running statement holds while it runs (its input, joined rows, groups, output
    /// rows, `DISTINCT` keys), charged as it is made and released when the statement returns.
    work: crate::budget::BudgetGuard,
    /// The `WITH` registrations this executor made and has not dropped yet, innermost last:
    /// what a statement reads under one is kept for that registration only.
    registrations: Vec<u64>,
    next_registration: u64,
}

impl<S: Relations> BoundExec<'_, S> {
    fn registration(&self) -> u64 {
        self.registrations.last().copied().unwrap_or(0)
    }

    /// Charges `bytes` a running statement now holds to the work it releases when it returns.
    fn hold(&mut self, bytes: usize) -> Result<()> {
        if self.work.metered() {
            self.work.reserve(bytes)?;
        }
        Ok(())
    }

    fn hold_rows(&mut self, rows: &Rows) -> Result<()> {
        if self.work.metered() {
            let bytes = rows
                .iter()
                .map(|r| crate::budget::row_values_bytes(r))
                .sum();
            self.work.reserve(bytes)?;
        }
        Ok(())
    }

    fn charge(&mut self, rows: &Rows) -> Result<()> {
        if self.guard.metered() {
            let bytes = rows
                .iter()
                .map(|r| crate::budget::row_values_bytes(r))
                .sum();
            self.guard.reserve(bytes)?;
        }
        Ok(())
    }

    /// The rows of statement `b` (parsed as `ast`) under the outer rows `outer` (innermost
    /// first).
    fn run(
        &mut self,
        b: &BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<Rows> {
        let mark = self.work.reserved();
        let rows = self.run_scoped(b, ast, outer);
        // What the statement held while it ran is released; the caller holds its rows.
        self.work.release(self.work.reserved().saturating_sub(mark));
        let rows = rows?;
        self.hold_rows(&rows)?;
        Ok(rows)
    }

    fn run_scoped(
        &mut self,
        b: &BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<Rows> {
        let saved = self.enter_ctes(b, ast, outer)?;
        let rows = self.run_registered(b, ast, outer);
        if let Some((next_id, by_name)) = saved {
            self.registrations.pop();
            self.src.restore(Checkpoint { next_id, by_name });
        }
        rows
    }

    /// Registers the `WITH` items of `b` in the reader (each under the outer rows of its own
    /// scope), returning what restores the reader.
    #[allow(clippy::type_complexity)]
    fn enter_ctes(
        &mut self,
        b: &BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<
        Option<(
            u32,
            std::collections::BTreeMap<String, rizzdb_core::TableId>,
        )>,
    > {
        if b.ctes.is_empty() {
            return Ok(None);
        }
        let ast = ast.ok_or_else(unmaterialized)?;
        let saved = self.src.checkpoint();
        let saved = (saved.next_id, saved.by_name);
        // Each `WITH` item already reads under this registration: a later item reads an
        // earlier one.
        self.registrations.push(self.next_registration);
        self.next_registration += 1;
        let empty: &[Value] = &[];
        let mut stack = vec![empty];
        stack.extend_from_slice(outer);
        let mut register = || -> Result<()> {
            for ((name, cte), def) in b.ctes.iter().zip(&ast.ctes) {
                let rows = self.run(cte, Some(&def.query), &stack)?;
                let rs = rows_to_result_set(cte.output_schema.clone(), rows)?;
                self.src.register(name, def.columns.as_deref(), rs)?;
            }
            Ok(())
        };
        if let Err(e) = register() {
            self.registrations.pop();
            self.src.restore(Checkpoint {
                next_id: saved.0,
                by_name: saved.1,
            });
            return Err(e);
        }
        Ok(Some(saved))
    }

    fn run_registered(
        &mut self,
        b: &BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<Rows> {
        if b.unions.is_empty() {
            let rows = self.body(b, ast, outer)?;
            return self.shape(b, rows, outer);
        }
        // Each arm yields its rows; the first arm's ORDER BY / LIMIT shape the union.
        let mut rows: Rows = Vec::new();
        let mut seen: HashMap<Vec<SqlSetValue>, ()> = HashMap::new();
        let first = self.body(b, ast, outer)?.into_iter().map(|(out, _)| out);
        let mut add = |rows: &mut Rows, distinct: bool, arm: Vec<Vec<Value>>| {
            for r in arm {
                if distinct {
                    let key: Vec<SqlSetValue> = r.iter().cloned().map(SqlSetValue).collect();
                    if seen.insert(key, ()).is_some() {
                        continue;
                    }
                }
                rows.push(r);
            }
        };
        let all_distinct = b.unions.iter().any(|u| !u.all);
        add(&mut rows, all_distinct, first.collect());
        for u in &b.unions {
            let Some(arm_ast) = u.select.original.as_deref() else {
                return Err(invalid("a UNION arm keeps its parsed statement"));
            };
            let arm = self.run(&u.select, Some(arm_ast), outer)?;
            add(&mut rows, !u.all, arm);
        }
        let keyed = rows
            .into_iter()
            .map(|r| {
                let keys = b
                    .order_by
                    .iter()
                    .map(|o| match &o.target {
                        BoundOrderTarget::OutputSlot(s) => {
                            Ok(r.get(s.0).cloned().unwrap_or(Value::Null))
                        }
                        BoundOrderTarget::Expr(_) => {
                            Err(invalid("ORDER BY of a UNION names output columns"))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok((r, keys))
            })
            .collect::<Result<Vec<_>>>()?;
        let plain = BoundSelect {
            distinct: false,
            ..b.clone()
        };
        self.post_ops(&plain, keyed, outer)
    }

    /// The statement's output rows, each with its `ORDER BY` key, before `DISTINCT`, sorting,
    /// `OFFSET` and `LIMIT`.
    #[allow(clippy::type_complexity)]
    fn body(
        &mut self,
        b: &BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<Vec<(Vec<Value>, Vec<Value>)>> {
        let (input, residual) = self.input(b, ast, outer)?;
        let mut rows = Vec::new();
        for (i, row) in input.iter().enumerate() {
            if i & 63 == 0 {
                crate::budget::check_cancel()?;
            }
            let mut keep = true;
            for c in &residual {
                if !expect_bool_condition(self.eval(c, row, row, outer)?, "WHERE")? {
                    keep = false;
                    break;
                }
            }
            if keep {
                rows.push(row);
            }
        }
        if is_aggregate(b) {
            return self.aggregate(b, &rows, outer);
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let items = b
                .projections
                .iter()
                .map(|p| self.eval(&p.expr, row, row, outer))
                .collect::<Result<Vec<_>>>()?;
            let keys = b
                .order_by
                .iter()
                .map(|o| match &o.target {
                    BoundOrderTarget::OutputSlot(s) => Ok(items[s.0].clone()),
                    BoundOrderTarget::Expr(e) => self.eval(e, row, row, outer),
                })
                .collect::<Result<Vec<_>>>()?;
            self.hold(
                crate::budget::row_values_bytes(&items) + crate::budget::row_values_bytes(&keys),
            )?;
            out.push((items, keys));
        }
        Ok(out)
    }

    fn shape(
        &mut self,
        b: &BoundSelect,
        rows: Vec<(Vec<Value>, Vec<Value>)>,
        outer: &[&[Value]],
    ) -> Result<Rows> {
        self.post_ops(b, rows, outer)
    }

    /// `DISTINCT`, `ORDER BY`, `OFFSET` and `LIMIT`.
    fn post_ops(
        &mut self,
        b: &BoundSelect,
        rows: Vec<(Vec<Value>, Vec<Value>)>,
        outer: &[&[Value]],
    ) -> Result<Rows> {
        let mut count = |e: &Option<TypedExpr>, fixed: Option<usize>, what: &str| match e {
            None => Ok(fixed),
            Some(e) => match self.eval(e, &[], &[], outer)? {
                Value::Null => Ok(None),
                Value::Int64(n) => usize::try_from(n)
                    .map(Some)
                    .map_err(|_| invalid(format!("{what} must not be negative"))),
                other => Err(invalid(format!("{what} must be an integer, got {other:?}"))),
            },
        };
        let limit = count(&b.limit_expr, b.limit, "LIMIT")?;
        let offset = count(&b.offset_expr, b.offset, "OFFSET")?;
        let mut rows = rows;
        if b.distinct {
            if b.order_by.iter().any(|o| match &o.target {
                BoundOrderTarget::OutputSlot(_) => false,
                BoundOrderTarget::Expr(e) => !b.projections.iter().any(|p| p.expr == *e),
            }) {
                return Err(invalid(
                    "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                ));
            }
            let mut seen: HashMap<Vec<SqlSetValue>, ()> = HashMap::new();
            let mut kept = Vec::with_capacity(rows.len());
            for (r, k) in rows {
                let key: Vec<SqlSetValue> = r.iter().cloned().map(SqlSetValue).collect();
                if seen.contains_key(&key) {
                    continue;
                }
                self.hold(crate::budget::row_values_bytes(&r))?;
                seen.insert(key, ());
                kept.push((r, k));
            }
            rows = kept;
        }
        if !b.order_by.is_empty() {
            let mut keys: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
            let mut outs: Rows = Vec::with_capacity(rows.len());
            for (r, k) in rows {
                if k.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(invalid("ORDER BY on Json"));
                }
                outs.push(r);
                keys.push(k);
            }
            reconcile_sort_keys(&mut keys, b.order_by.len())?;
            let mut idx: Vec<usize> = (0..outs.len()).collect();
            idx.sort_by(|&x, &y| {
                for (i, o) in b.order_by.iter().enumerate() {
                    let ord = cmp_order_val(&keys[x][i], &keys[y][i], o.order);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            });
            let mut slots: Vec<Option<Vec<Value>>> = outs.into_iter().map(Some).collect();
            rows = idx
                .into_iter()
                .filter_map(|i| slots[i].take().map(|r| (r, Vec::new())))
                .collect();
        }
        Ok(rows
            .into_iter()
            .skip(offset.unwrap_or(0))
            .take(limit.unwrap_or(usize::MAX))
            .map(|(r, _)| r)
            .collect())
    }

    #[allow(clippy::type_complexity)]
    fn aggregate(
        &mut self,
        b: &BoundSelect,
        rows: &[&Vec<Value>],
        outer: &[&[Value]],
    ) -> Result<Vec<(Vec<Value>, Vec<Value>)>> {
        let plan = AggregatePlan::from_bound(b)?;
        let mut index: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
        // Per group: its key, its aggregate states, and one of its input rows (what a subquery
        // in an output item reads as the outer row: grouped columns only).
        let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>, Vec<Value>)> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if i & 63 == 0 {
                crate::budget::check_cancel()?;
            }
            let key = plan
                .groups
                .iter()
                .map(|g| self.eval(g, row, row, outer))
                .collect::<Result<Vec<_>>>()?;
            if key.iter().any(|v| matches!(v, Value::Json(_))) {
                return Err(invalid("GROUP BY on Json"));
            }
            let set: Vec<SqlSetValue> = key.iter().cloned().map(SqlSetValue).collect();
            let gid = match index.get(&set) {
                Some(&g) => g,
                None => {
                    self.hold(
                        2 * crate::budget::row_values_bytes(&key)
                            + crate::budget::row_values_bytes(row)
                            + plan.aggs.len() * std::mem::size_of::<ExprAggState>(),
                    )?;
                    index.insert(set, groups.len());
                    let states = plan.aggs.iter().map(ExprAggState::for_plan).collect();
                    groups.push((key, states, (*row).clone()));
                    groups.len() - 1
                }
            };
            for (k, agg) in plan.aggs.iter().enumerate() {
                match agg {
                    PlanAgg::Std(_, None) => groups[gid].1[k].push_star(),
                    PlanAgg::Std(_, Some(e)) => {
                        let v = self.eval(e, row, row, outer)?;
                        groups[gid].1[k].push(v)?;
                    }
                    PlanAgg::StringAgg { expr, delim, .. } => {
                        let v = self.eval(expr, row, row, outer)?;
                        let d = self.eval(delim, row, row, outer)?;
                        groups[gid].1[k].push_string_agg(v, d)?;
                    }
                }
            }
        }
        if groups.is_empty() && plan.groups.is_empty() {
            let states = plan.aggs.iter().map(ExprAggState::for_plan).collect();
            groups.push((Vec::new(), states, Vec::new()));
        }
        let mut out = Vec::with_capacity(groups.len());
        for (key, states, rep) in groups {
            let mut agg_row = key;
            for s in states {
                agg_row.push(s.finish()?);
            }
            if let Some(h) = &plan.having
                && !expect_bool_condition(self.eval(h, &agg_row, &rep, outer)?, "HAVING")?
            {
                continue;
            }
            let items = plan
                .items
                .iter()
                .map(|(_, e)| self.eval(e, &agg_row, &rep, outer))
                .collect::<Result<Vec<_>>>()?;
            let keys = plan
                .order_by
                .iter()
                .map(|o| match &o.target {
                    BoundOrderTarget::OutputSlot(s) => Ok(items[s.0].clone()),
                    BoundOrderTarget::Expr(e) => self.eval(e, &agg_row, &rep, outer),
                })
                .collect::<Result<Vec<_>>>()?;
            self.hold(
                crate::budget::row_values_bytes(&items) + crate::budget::row_values_bytes(&keys),
            )?;
            out.push((items, keys));
        }
        Ok(out)
    }

    /// The input rows of `b` in its input slot order, and the `WHERE` conjuncts still to
    /// evaluate over them.
    fn input<'e>(
        &mut self,
        b: &'e BoundSelect,
        ast: Option<&SelectStmt>,
        outer: &[&[Value]],
    ) -> Result<(Rc<Rows>, Vec<&'e TypedExpr>)> {
        let mut all = Vec::new();
        if let Some(f) = &b.filter {
            conjuncts(f, &mut all);
        }
        if let (Some(BoundFrom::Table { table_id, def, .. }), true) = (&b.from, b.joins.is_empty())
        {
            // One base table: the conjuncts the plain plan evaluates (outer columns as their
            // values) filter the scan.
            let mut pushed: Vec<BoundExpr> = Vec::new();
            let mut residual = Vec::new();
            for c in all {
                match with_outer_values(c, outer)
                    .and_then(|e| rizzdb_sql::lower_table_predicate(&e, def).ok())
                {
                    Some(p) => pushed.push(p),
                    None => residual.push(c),
                }
            }
            let live: Vec<_> = def.live_columns().collect();
            let mut logical = rizzdb_sql::LogicalPlan::TableScan {
                table: *table_id,
                def: def.clone(),
                projection: None,
                filters: Vec::new(),
                force: None,
            };
            if let Some(predicate) = pushed
                .into_iter()
                .reduce(|a, c| BoundExpr::And(Box::new(a), Box::new(c)))
            {
                logical = rizzdb_sql::LogicalPlan::Filter {
                    predicate,
                    input: Box::new(logical),
                };
            }
            // Only the columns the statement reads are scanned; the others stay NULL in their
            // slots.
            let read = read_slots(b, live.len());
            let mut kept: Vec<usize> = (0..live.len()).filter(|&i| read[i]).collect();
            if kept.is_empty() && !live.is_empty() {
                kept.push(0);
            }
            logical = rizzdb_sql::LogicalPlan::Project {
                columns: kept.iter().map(|&i| live[i].0).collect(),
                schema: kept
                    .iter()
                    .map(|&i| (live[i].1.name.clone(), live[i].1.data_type))
                    .collect(),
                input: Box::new(logical),
            };
            let scanned = super::super::run_logical(self.src.reader(), logical)?.to_rows();
            let rows: Rows = if kept.len() == live.len() {
                scanned
            } else {
                scanned
                    .into_iter()
                    .map(|r| {
                        let mut full = vec![Value::Null; live.len()];
                        for (&slot, v) in kept.iter().zip(r) {
                            full[slot] = v;
                        }
                        full
                    })
                    .collect()
            };
            self.hold_rows(&rows)?;
            return Ok((Rc::new(rows), residual));
        }
        // Any other FROM: its derived tables and table functions that read the outer row run
        // under it; the rest runs as a statement, once when nothing in it reads the outer row.
        let reads_outer = from_reads_outer(b);
        let once = !reads_outer && b.ctes.is_empty();
        let at = (b.input_scope.scope_id, self.registration());
        if once && let Some(rows) = self.inputs.get(&at) {
            return Ok((Rc::clone(rows), all));
        }
        if !reads_outer && from_is_tables(b) {
            // Tables only: the bound input statement runs on the join tree or the plain plan.
            let rows = if b.from.is_none() {
                vec![Vec::new()]
            } else {
                self.src.exec_bound(&input_statement(b))?.to_rows()
            };
            if once {
                self.charge(&rows)?;
            } else {
                self.hold_rows(&rows)?;
            }
            let rows = Rc::new(rows);
            if once {
                self.inputs.insert(at, Rc::clone(&rows));
            }
            return Ok((rows, all));
        }
        let ast = ast.ok_or_else(unmaterialized)?;
        let saved_next = self.src.checkpoint();
        let mut from = ast.from.clone();
        let mut joins = ast.joins.clone();
        if reads_outer {
            if let (Some(tr), Some(bf)) = (from.as_mut(), b.from.as_ref()) {
                *tr = self.relation_under_outer(tr, bf, outer)?;
            }
            for (jc, bj) in joins.iter_mut().zip(&b.joins) {
                jc.table = self.relation_under_outer(&jc.table, &bj.right, outer)?;
            }
            if b.joins
                .iter()
                .any(|j| j.on.as_ref().is_some_and(reads_column_outer))
                && let Some(tr) = &from
            {
                let rows = self.join_under_outer(b, tr, &joins, outer);
                self.src.restore(saved_next);
                return Ok((Rc::new(rows?), all));
            }
        }
        let items = b
            .input_scope
            .entries
            .iter()
            .map(|e| SelectItem::Column {
                col: ColRef {
                    table: e.qualifier.clone(),
                    column: e.name.clone(),
                },
                alias: None,
            })
            .collect();
        let base = SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items,
            from,
            joins,
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };
        let rows = if base.from.is_none() {
            Ok(vec![Vec::new()])
        } else {
            self.src.exec(&base).map(|rs| rs.to_rows())
        };
        if reads_outer {
            self.src.restore(saved_next);
        }
        let rows = rows?;
        if once {
            self.charge(&rows)?;
        } else {
            self.hold_rows(&rows)?;
        }
        let rows = Rc::new(rows);
        if once {
            self.inputs.insert(at, Rc::clone(&rows));
        }
        Ok((rows, all))
    }

    /// The joined input of `b` when a join condition reads the outer row: each relation is read
    /// whole and joined here, slot by slot as the binder lays the joined scope out (left
    /// columns, then the right ones; none of the right ones after a semi or anti join).
    fn join_under_outer(
        &mut self,
        b: &BoundSelect,
        from: &TableRef,
        joins: &[JoinClause],
        outer: &[&[Value]],
    ) -> Result<Rows> {
        let (mut rows, cols) = self.relation_rows(from)?;
        // The joined scope, laid out by the binder's own join rules.
        let mut scope = rizzdb_sql::BindScope::new(rizzdb_sql::ScopeId(0));
        scope.push_item(Some(from.qualifier()), cols)?;
        for (jc, bj) in joins.iter().zip(&b.joins) {
            let (right, right_cols) = self.relation_rows(&jc.table)?;
            let width = right_cols.len();
            let joined = scope.push_join(Some(jc.table.qualifier()), right_cols, bj.natural)?;
            scope.close_join(bj.kind, &joined);
            let pairs = joined.natural_pairs;
            let semi = matches!(
                bj.kind,
                rizzdb_sql::JoinKind::Semi | rizzdb_sql::JoinKind::Anti
            );
            let mut out = Vec::new();
            for (i, l) in rows.into_iter().enumerate() {
                if i & 63 == 0 {
                    crate::budget::check_cancel()?;
                }
                let mut matched = false;
                for r in &right {
                    let mut row = l.clone();
                    row.extend(r.iter().cloned());
                    let mut hit = true;
                    for &(a, z) in &pairs {
                        let eq = TypedExpr::Cmp {
                            op: rizzdb_core::ast::CmpOp::Eq,
                            lhs: Box::new(value_literal(row[a].clone())),
                            rhs: Box::new(value_literal(row[z].clone())),
                        };
                        if eval_typed_expr(&eq, &row, outer)? != Value::Bool(true) {
                            hit = false;
                            break;
                        }
                    }
                    if hit && let Some(on) = &bj.on {
                        hit = expect_bool_condition(self.eval(on, &row, &row, outer)?, "JOIN ON")?;
                    }
                    if !hit {
                        continue;
                    }
                    matched = true;
                    if semi {
                        break;
                    }
                    self.hold(crate::budget::row_values_bytes(&row))?;
                    out.push(row);
                }
                match bj.kind {
                    rizzdb_sql::JoinKind::Semi if matched => out.push(l),
                    rizzdb_sql::JoinKind::Anti if !matched => out.push(l),
                    rizzdb_sql::JoinKind::Left if !matched => {
                        let mut row = l;
                        row.resize(row.len() + width, Value::Null);
                        self.hold(crate::budget::row_values_bytes(&row))?;
                        out.push(row);
                    }
                    _ => {}
                }
            }
            rows = out;
        }
        Ok(rows)
    }

    /// Every row and column of one relation of the reader.
    #[allow(clippy::type_complexity)]
    fn relation_rows(&mut self, tr: &TableRef) -> Result<(Rows, Vec<(String, DataType)>)> {
        let stmt = SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items: vec![SelectItem::QualifiedWildcard(tr.qualifier())],
            from: Some(tr.clone()),
            joins: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };
        let rs = self.src.exec(&stmt)?;
        let names = rs.columns().to_vec();
        let rows = rs.to_rows();
        self.hold_rows(&rows)?;
        Ok((rows, names))
    }

    /// `tr` (bound as `bf`) as a relation of the reader: a derived table or table function that
    /// reads the outer row runs under it and is registered; any other stays as written.
    fn relation_under_outer(
        &mut self,
        tr: &TableRef,
        bf: &BoundFrom,
        outer: &[&[Value]],
    ) -> Result<TableRef> {
        match bf {
            BoundFrom::Subquery { query, .. } if !query.outer_refs.is_empty() => {
                let Some(sub_ast) = tr.subquery.as_deref() else {
                    return Ok(tr.clone());
                };
                let empty: &[Value] = &[];
                let mut stack = vec![empty];
                stack.extend_from_slice(outer);
                let rows = self.run(query, Some(sub_ast), &stack)?;
                let rs = rows_to_result_set(query.output_schema.clone(), rows)?;
                let renames = super::resolve_table_column_aliases(tr, rs.columns())?;
                let exposed = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
                let synth = self
                    .src
                    .register_derived(&exposed, renames.as_deref(), rs)?;
                Ok(TableRef {
                    name: synth,
                    alias: Some(exposed),
                    subquery: None,
                    table_func: None,
                    with_ordinality: false,
                    column_aliases: Vec::new(),
                })
            }
            BoundFrom::TableFunc { args, .. } if args.iter().any(reads_column_outer) => {
                let Some((name, _)) = &tr.table_func else {
                    return Ok(tr.clone());
                };
                let values = args
                    .iter()
                    .map(|a| self.eval(a, &[], &[], outer).map(SqlExpr::Literal))
                    .collect::<Result<Vec<_>>>()?;
                let literal = TableRef {
                    table_func: Some((name.clone(), values)),
                    ..tr.clone()
                };
                self.src.materialize(&literal)
            }
            _ => Ok(tr.clone()),
        }
    }

    /// The rows of subquery `sub` for the outer rows `[row, outer...]`.
    fn sub_rows(
        &mut self,
        sub: &BoundSelect,
        row: &[Value],
        outer: &[&[Value]],
    ) -> Result<Rc<Rows>> {
        let mut stack: Vec<&[Value]> = Vec::with_capacity(outer.len() + 1);
        stack.push(row);
        stack.extend_from_slice(outer);
        let key = sub
            .outer_refs
            .iter()
            .map(|b| {
                stack
                    .get(usize::from(b.depth - 1))
                    .and_then(|r| r.get(b.slot.0))
                    .cloned()
                    .map(SqlSetValue)
                    .ok_or_else(|| invalid("correlated outer column out of scope"))
            })
            .collect::<Result<Vec<_>>>()?;
        let at = (sub.input_scope.scope_id, self.registration(), key);
        if let Some(rows) = self.memo.get(&at) {
            return Ok(Rc::clone(rows));
        }
        let Some(ast) = sub.original.as_deref() else {
            return Err(invalid("a subquery keeps its parsed statement"));
        };
        let mark = self.work.reserved();
        let rows = self.run(sub, Some(ast), &stack)?;
        // The memo keeps the rows: they move from the work to the cache charge.
        self.work.release(self.work.reserved().saturating_sub(mark));
        self.charge(&rows)?;
        let rows = Rc::new(rows);
        self.memo.insert(at, Rc::clone(&rows));
        Ok(rows)
    }

    /// Evaluates `e` over `row`; a subquery in it reads `sub_row` as its outer row (the input
    /// row, or a group's input row over an aggregate row). `CASE`, `AND`, `OR` and `COALESCE`
    /// run a subquery only when its branch is reached.
    fn eval(
        &mut self,
        e: &TypedExpr,
        row: &[Value],
        sub_row: &[Value],
        outer: &[&[Value]],
    ) -> Result<Value> {
        if !has_subquery(e) {
            return eval_typed_expr(e, row, outer);
        }
        crate::budget::check_cancel()?;
        match e {
            TypedExpr::Exists { subquery, negated } => {
                let rows = self.sub_rows(subquery, sub_row, outer)?;
                Ok(Value::Bool(rows.is_empty() == *negated))
            }
            TypedExpr::ScalarSubquery { subquery, .. } => {
                let rows = self.sub_rows(subquery, sub_row, outer)?;
                match rows.as_slice() {
                    [] => Ok(Value::Null),
                    [r] => match r.as_slice() {
                        [v] => Ok(v.clone()),
                        _ => Err(invalid(format!(
                            "scalar subquery must return 1 column, got {}",
                            r.len()
                        ))),
                    },
                    _ => Err(Error::CardinalityViolation {
                        message: "more than one row returned by a subquery used as an expression"
                            .to_owned(),
                    }),
                }
            }
            TypedExpr::ArraySubquery { subquery } => {
                let rows = self.sub_rows(subquery, sub_row, outer)?;
                let vals = rows
                    .iter()
                    .map(|r| match r.as_slice() {
                        [v] => Ok(v.clone()),
                        _ => Err(invalid(format!(
                            "subquery must return only one column, got {}",
                            r.len()
                        ))),
                    })
                    .collect::<Result<Vec<_>>>()?;
                format_pg_array_values(&vals)
            }
            TypedExpr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let lhs = self.eval(expr, row, sub_row, outer)?;
                let rows = self.sub_rows(subquery, sub_row, outer)?;
                let mut set = InValueSet::new(None);
                for r in rows.iter() {
                    match r.as_slice() {
                        [v] => {
                            set.insert(v.clone());
                        }
                        _ => {
                            return Err(invalid(format!(
                                "IN subquery must return 1 column, got {}",
                                r.len()
                            )));
                        }
                    }
                }
                let test = TypedExpr::InSet {
                    expr: Box::new(literal(lhs, expr)),
                    values: Arc::new(set),
                    negated: *negated,
                };
                eval_typed_expr(&test, row, outer)
            }
            TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
                let is_and = matches!(e, TypedExpr::And(..));
                let av = self.eval(a, row, sub_row, outer)?;
                if av == Value::Bool(!is_and) {
                    return Ok(av);
                }
                let bv = self.eval(b, row, sub_row, outer)?;
                let (x, y) = (
                    Box::new(TypedExpr::Literal(av, ExprType::Known(DataType::Bool))),
                    Box::new(TypedExpr::Literal(bv, ExprType::Known(DataType::Bool))),
                );
                let node = if is_and {
                    TypedExpr::And(x, y)
                } else {
                    TypedExpr::Or(x, y)
                };
                eval_typed_expr(&node, row, outer)
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                let op = match operand {
                    Some(o) => Some((self.eval(o, row, sub_row, outer)?, o)),
                    None => None,
                };
                for (w, t) in branches {
                    let wv = self.eval(w, row, sub_row, outer)?;
                    let hit = match &op {
                        Some((ov, o)) => {
                            let eq = TypedExpr::Cmp {
                                op: rizzdb_core::ast::CmpOp::Eq,
                                lhs: Box::new(literal(ov.clone(), o)),
                                rhs: Box::new(literal(wv, w)),
                            };
                            eval_typed_expr(&eq, row, outer)? == Value::Bool(true)
                        }
                        None => wv == Value::Bool(true),
                    };
                    if hit {
                        return self.eval(t, row, sub_row, outer);
                    }
                }
                match else_expr {
                    Some(x) => self.eval(x, row, sub_row, outer),
                    None => Ok(Value::Null),
                }
            }
            TypedExpr::Func { name, args, .. } if name == "COALESCE" => {
                for a in args {
                    let v = self.eval(a, row, sub_row, outer)?;
                    if v != Value::Null {
                        return Ok(v);
                    }
                }
                Ok(Value::Null)
            }
            _ => {
                // The node itself evaluates over its children's values.
                let mut kids = Vec::new();
                e.for_each_child(|c| kids.push(c));
                let mut vals = Vec::with_capacity(kids.len());
                for k in &kids {
                    vals.push(literal(self.eval(k, row, sub_row, outer)?, k));
                }
                let mut node = e.clone();
                let mut it = vals.into_iter();
                node.for_each_child_mut(|c| {
                    if let Some(v) = it.next() {
                        *c = v;
                    }
                });
                eval_typed_expr(&node, row, outer)
            }
        }
    }
}

/// Which of the `width` input slots of `b` its own clauses or its subqueries read.
fn read_slots(b: &BoundSelect, width: usize) -> Vec<bool> {
    fn walk(e: &TypedExpr, read: &mut [bool]) {
        match e {
            TypedExpr::Column(c) if c.depth == 0 => {
                if let Some(r) = read.get_mut(c.slot.0) {
                    *r = true;
                }
            }
            _ => {
                if let Some(sub) = subquery_of(e) {
                    for c in sub.outer_refs.iter().filter(|c| c.depth == 1) {
                        if let Some(r) = read.get_mut(c.slot.0) {
                            *r = true;
                        }
                    }
                }
                e.for_each_child(|c| walk(c, read));
            }
        }
    }
    let mut read = vec![false; width];
    statement_exprs(b).for_each(|e| walk(e, &mut read));
    read
}

/// Whether `e` reads a column of an enclosing statement (`depth > 0`), here or in a subquery.
fn reads_column_outer(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Column(b) => b.depth > 0,
        _ => {
            if let Some(sub) = subquery_of(e)
                && sub.outer_refs.iter().any(|b| b.depth > 1)
            {
                return true;
            }
            let mut hit = false;
            e.for_each_child(|c| hit |= reads_column_outer(c));
            hit
        }
    }
}

/// Whether a derived table, table function or join condition of `b`'s `FROM` reads the
/// outer row.
fn from_reads_outer(b: &BoundSelect) -> bool {
    let rel = |bf: &BoundFrom| match bf {
        BoundFrom::Subquery { query, .. } => !query.outer_refs.is_empty(),
        BoundFrom::TableFunc { args, .. } => args.iter().any(reads_column_outer),
        _ => false,
    };
    b.from.as_ref().is_some_and(rel)
        || b.joins
            .iter()
            .any(|j| rel(&j.right) || j.on.as_ref().is_some_and(reads_column_outer))
}

fn is_aggregate(b: &BoundSelect) -> bool {
    fn agg(e: &TypedExpr) -> bool {
        match e {
            TypedExpr::Agg { .. } => true,
            TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => true,
            _ if subquery_of(e).is_some() => false,
            _ => {
                let mut hit = false;
                e.for_each_child(|c| hit |= agg(c));
                hit
            }
        }
    }
    !b.group_by.is_empty()
        || b.having.is_some()
        || b.projections.iter().any(|p| agg(&p.expr))
        || b.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => agg(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}
