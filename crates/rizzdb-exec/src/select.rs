//! A `SELECT` over at most one base table: its plan (source with an access path, filter,
//! projection, distinct, sort, offset and limit) and the pipeline that runs it (ADR-0078).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    Batch, Column, ColumnId, DataType, Error, Result, ResultBatch, RowId, SqlSetKey, TableDef,
    TableId, Value,
};
use rizzdb_sql::{BoundFrom, BoundOrderTarget, BoundSelect, ExprType, SlotId, TypedExpr};

use crate::access::{Facts, PkKey, Points, Read, Target, choose, choose_with_base};
use crate::aggregate::{self, Aggregate};
use crate::expr::{Env, eval_row};
use crate::fts::{self, Fts, TopK};
use crate::join::JoinPlan;
use crate::storage::{Batches, Storage};
use crate::vector::{CompiledExpr, compile_typed_expr, eval_column, filter_batch};

/// Rows handed out per output batch of a blocking operator.
pub(crate) const OUT_BATCH_ROWS: usize = 1024;

/// A planned single-table `SELECT`.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct SelectPlan {
    source: Source,
    filter: Option<TypedExpr>,
    /// The select list, then the `ORDER BY` expressions not in it.
    outputs: Vec<TypedExpr>,
    /// Output types of `outputs`.
    types: Vec<DataType>,
    visible: usize,
    sort: Vec<(usize, Order)>,
    distinct: bool,
    offset: Count,
    limit: Option<Count>,
    /// The compiled filter and outputs, each parameter `NULL`.
    compiled: Arc<Compiled>,
    /// Whether a parameter is in the filter, then in each output: those are compiled again
    /// with the values at each run.
    with_params: Vec<bool>,
    /// The point read that answers the whole statement, when it has that shape.
    point: Option<PointGet>,
    /// Row-locking targets (`FOR UPDATE | FOR SHARE ...`; ADR-0082).
    locking: Vec<rizzdb_sql::BoundRowLock>,
}

#[derive(Clone, Debug)]
enum Count {
    Const(usize),
    Expr(TypedExpr),
}

/// Conditional-count aggregate specification referencing positions in [`SelectPlan::outputs`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum CondAggSpec {
    /// Plain `COUNT(*)`.
    CountStar,
    /// `COUNT(*) FILTER (WHERE outputs[pos])`.
    CountFilter(usize),
    /// `COUNT(CASE WHEN pred THEN <non-null> [ELSE NULL] END)` at `outputs[pos]`.
    CountCase(usize),
    /// `SUM(CASE WHEN pred THEN 1 [ELSE 0 | ELSE NULL] END)` at `outputs[pos]`.
    SumCase(usize),
}

#[derive(Clone, Debug)]
pub(crate) enum Source {
    /// One empty row (`SELECT` without `FROM`).
    OneRow,
    Table(Box<TableSource>),
    /// The rows of an aggregation.
    Aggregate(Box<Aggregate>),
    /// The rows of a window operator.
    Window(Box<crate::window::Window>),
    /// The rows of a target-list set-returning function (`ProjectSet`) operator.
    ProjectSet(Box<crate::project_set::ProjectSet>),
    /// The rows of joined tables, `WHERE` applied.
    Join(Box<JoinPlan>),
    /// The output rows of a derived table.
    Derived(Box<crate::subquery::Statement>),
    /// The rows of `UNION` arms: those up to the last arm without `ALL` distinct among
    /// themselves, the later ones appended.
    Union(Box<Union>),
}

#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Union {
    arms: Vec<crate::subquery::Statement>,
    /// Set operator and `ALL` flag for each arm after the first (`ops.len() + 1 == arms.len()`).
    ops: Vec<(rizzdb_sql::SetOp, bool)>,
    /// When every op is `Union`, how many arms from the first are made distinct together.
    distinct_arms: usize,
}

#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct TableSource {
    table: TableId,
    def: Arc<TableDef>,
    /// The table's live columns, slot `i` reading `slots[i]`.
    slots: Vec<ColumnId>,
    /// The primary key, for key reads.
    pk: Option<PkKey>,
    /// The columns the plan reads, in slot order.
    columns: Vec<ColumnId>,
    /// Whether the outputs read any of `columns` (else only the filter does).
    outputs_read: bool,
    facts: Facts,
    /// The conjuncts a table scan applies, and whether they are all of the filter's once the
    /// parameter ranges apply too.
    scan: crate::storage::ScanFilters,
    scanned_exact: bool,
    /// The comparisons with a parameter the scan adds to `scan` once their values are known,
    /// and the scan's number in [`Env::scans`] when there are any.
    params: Vec<crate::access::ParamRange>,
    scan_number: Option<usize>,
    /// The full-text calls, computed as the columns after `columns`.
    fts: Option<Fts>,
    /// The columns a read other than the scan reads: `columns`, then the JSON columns the
    /// scan's `projs` read that `columns` lack.
    fetch: Vec<ColumnId>,
    /// The position in `fetch` of each of the scan's `projs`' JSON column.
    sources: Vec<usize>,
}

impl TableSource {
    /// Total projected columns read from storage: table columns plus shredded JSON subcolumns.
    fn projected_cols(&self) -> usize {
        self.columns.len() + self.scan.projs.len()
    }

    /// Builds a planner [`Target`] for this table. Shredded JSON projections (`scan.projs`) are
    /// gathered directly by both `TableColumnsScan` and columnar `multi_get`/`bitmap_scan`.
    fn target(&self, read_cols: usize, filters: bool) -> Target<'_> {
        Target {
            def: &self.def,
            slots: &self.slots,
            read_cols,
            fetch_cols: read_cols,
            pk: self.pk.as_ref(),
            filters,
        }
    }

    /// Whether the scan's filters are the whole filter and the storage keeps only the rows
    /// that pass them.
    fn scan_answers(&self, env: &Env<'_>, storage: &dyn Storage) -> bool {
        self.scanned_exact
            && (self.params.is_empty()
                || self.scan_number.is_some_and(|i| i < env.scans.len())
                    && crate::access::param_ranges_apply(&self.params, env))
            && storage.scan_filters_rows(self.table)
    }

    /// The filters a table scan applies under `env`: with the parameter ranges where `env`
    /// holds the statement's parameters.
    fn scan_filters<'a>(&'a self, env: &Env<'a>) -> &'a crate::storage::ScanFilters {
        match self.scan_number.and_then(|i| env.scans.get(i)) {
            Some(cell) => cell.get_or_init(|| {
                let mut scan = crate::access::with_param_ranges(&self.scan, &self.params, env);
                if !scan.text.is_empty() {
                    let statement = env.rc.statement();
                    for f in &mut scan.text {
                        f.statement = statement.clone();
                    }
                }
                scan
            }),
            None => &self.scan,
        }
    }
}

/// Plans `s`, or `None` when its shape is outside the engine's slices.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    if !s.unions.is_empty() && s.ctes.is_empty() && s.outer_refs.is_empty() {
        return plan_union(s, columns);
    }
    if !s.ctes.is_empty() || !s.unions.is_empty() || !s.outer_refs.is_empty() {
        return None;
    }
    if crate::window::has_windows(s) {
        return crate::window::plan(s, columns);
    }
    if crate::project_set::has_srfs(s) {
        return crate::project_set::plan(s, columns);
    }
    if aggregate::aggregates(s) {
        return plan_aggregate(s, columns);
    }
    plan_rows(s, columns)
}

/// Plans `s` with `UNION` arms: the first arm is `s` without them and its `ORDER BY`, `OFFSET`
/// and `LIMIT`, which order and cut the union's rows (by output columns only).
fn plan_union(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let mut first = s.clone();
    first.unions.clear();
    first.order_by.clear();
    (
        first.limit,
        first.offset,
        first.limit_expr,
        first.offset_expr,
    ) = (None, None, None, None);
    let mut arms = vec![crate::subquery::plan(&first, columns)?];
    let mut ops = Vec::with_capacity(s.unions.len());
    for u in &s.unions {
        arms.push(crate::subquery::plan(&u.select, columns)?);
        ops.push((u.op, u.all));
    }
    let distinct_arms = if ops.iter().all(|(op, _)| *op == rizzdb_sql::SetOp::Union) {
        s.unions.iter().rposition(|u| !u.all).map_or(0, |i| i + 2)
    } else {
        0
    };
    let mut sort = Vec::new();
    for o in &s.order_by {
        match &o.target {
            BoundOrderTarget::OutputSlot(slot) => sort.push((slot.0, o.order)),
            BoundOrderTarget::Expr(_) => return None,
        }
    }
    let outputs: Vec<TypedExpr> = columns
        .iter()
        .enumerate()
        .map(|(i, (_, t))| {
            TypedExpr::Column(rizzdb_sql::ColumnBinding {
                scope: rizzdb_sql::ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type: *t,
            })
        })
        .collect();
    let mut shape = s.clone();
    shape.distinct = false;
    let exprs: Vec<&TypedExpr> = s.limit_expr.iter().chain(s.offset_expr.iter()).collect();
    if !exprs.iter().all(|e| covered(e)) {
        return None;
    }
    finish(
        Source::Union(Box::new(Union {
            arms,
            ops,
            distinct_arms,
        })),
        &shape,
        columns,
        None,
        outputs,
        sort,
        None,
    )
}

/// Plans the aggregating `s`: its rows are the aggregation's.
fn plan_aggregate(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let (agg, outputs, having) = aggregate::plan(s)?;
    let visible = columns.len();
    let mut sort = Vec::new();
    let mut extra = visible;
    for o in &s.order_by {
        match &o.target {
            BoundOrderTarget::OutputSlot(slot) => sort.push((slot.0, o.order)),
            BoundOrderTarget::Expr(_) => {
                sort.push((extra, o.order));
                extra += 1;
            }
        }
    }
    let mut exprs: Vec<&TypedExpr> = outputs.iter().chain(having.iter()).collect();
    exprs.extend(s.limit_expr.iter().chain(s.offset_expr.iter()));
    if !exprs.iter().all(|e| covered(e)) || has_fts_any(&exprs) {
        return None;
    }
    finish(
        Source::Aggregate(Box::new(agg)),
        s,
        columns,
        having,
        outputs,
        sort,
        None,
    )
}

fn has_fts_any(exprs: &[&TypedExpr]) -> bool {
    exprs.iter().any(|e| has_fts(e))
}

/// Plans `s`, which does not aggregate, or `None` when its shape is outside this slice.
pub(crate) fn plan_rows(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    if !s.ctes.is_empty()
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.unions.is_empty()
        || !s.outer_refs.is_empty()
    {
        return None;
    }
    let mut outputs: Vec<TypedExpr> = s.projections.iter().map(|p| p.expr.clone()).collect();
    let mut sort = Vec::new();
    for o in &s.order_by {
        let pos = match &o.target {
            BoundOrderTarget::OutputSlot(slot) => slot.0,
            BoundOrderTarget::Expr(e) => {
                outputs.push(e.clone());
                outputs.len() - 1
            }
        };
        sort.push((pos, o.order));
    }
    if !s.joins.is_empty() {
        return plan_join(s, columns, outputs, sort);
    }
    let mut filter = s.filter.clone();
    // Scalar JSON-path reads of the table become columns read after the table's, followed by
    // any full-text calls.
    let mut projs = Vec::new();
    if let Some(BoundFrom::Table { def, .. }) = &s.from {
        let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        for e in outputs.iter_mut().chain(filter.iter_mut()) {
            json_projs(e, slots.len(), &slots, &mut projs);
        }
    }
    let has_fts = outputs.iter().chain(filter.iter()).any(has_fts);
    let mut calls = Vec::new();
    if has_fts {
        let Some(BoundFrom::Table { def, .. }) = &s.from else {
            return None;
        };
        let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        let fts_base = slots.len() + projs.len();
        for e in outputs.iter_mut().chain(filter.iter_mut()) {
            if !fts::extract(e, fts_base, &slots, &mut calls) {
                return None;
            }
        }
    }
    let all = outputs.iter().chain(filter.iter());
    let mut exprs: Vec<&TypedExpr> = all.collect();
    exprs.extend(s.limit_expr.iter().chain(s.offset_expr.iter()));
    if outputs.is_empty() || !exprs.iter().all(|e| covered(e)) {
        return None;
    }
    let source = match &s.from {
        None => Source::OneRow,
        Some(BoundFrom::Table { table_id, def, .. }) => {
            let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
            let base = slots.len();
            let mut read = Vec::new();
            for e in &outputs {
                collect_slots(e, &mut read);
            }
            // Outputs that read no column (a count) need no read once the read answers the
            // filter.
            let outputs_read = !read.is_empty();
            if let Some(e) = &filter {
                collect_slots(e, &mut read);
            }
            read.sort_unstable();
            read.dedup();
            let order: Option<Vec<(usize, Order)>> = sort
                .iter()
                .map(|(pos, o)| match &outputs[*pos] {
                    TypedExpr::Column(b) if b.depth == 0 && b.slot.0 < base => Some((b.slot.0, *o)),
                    _ => None,
                })
                .collect();
            let limited = !s.distinct && (s.limit.is_some() || s.limit_expr.is_some());
            let facts = Facts::new(s.filter.as_ref(), order.clone(), limited);
            let columns: Vec<ColumnId> = read
                .iter()
                .filter(|s| **s < base)
                .map(|s| slots[*s])
                .collect();
            let (mut scan, scanned_exact, params) = facts.scan_filters(def, &slots);
            let mut fetch: Vec<ColumnId> = columns.clone();
            let sources = projs
                .iter()
                .map(|p: &rizzdb_core::JsonPathProj| {
                    fetch
                        .iter()
                        .position(|c| *c == p.column)
                        .unwrap_or_else(|| {
                            fetch.push(p.column);
                            fetch.len() - 1
                        })
                })
                .collect();
            let fts_base = base + projs.len();
            scan.projs = projs;
            let mut fts = has_fts.then(|| {
                fts_of(
                    s,
                    calls,
                    filter.as_ref(),
                    &outputs,
                    &sort,
                    fts_base,
                    order,
                    limited,
                )
            });
            for e in outputs.iter_mut().chain(filter.iter_mut()) {
                remap(e, &read);
            }
            if let Some(f) = &mut fts
                && let Some(nf) = &mut f.non_fts_filter
            {
                remap(nf, &read);
            }
            Source::Table(Box::new(TableSource {
                table: *table_id,
                def: def.clone(),
                pk: PkKey::of(def, &slots),
                slots,
                columns,
                outputs_read,
                facts,
                scan,
                scanned_exact,
                params,
                scan_number: None,
                fts,
                fetch,
                sources,
            }))
        }
        Some(BoundFrom::Subquery {
            query,
            columns: cols,
            ..
        }) => Source::Derived(Box::new(crate::subquery::plan(query, cols)?)),
        Some(f @ BoundFrom::TableFunc { .. }) => {
            Source::Derived(Box::new(crate::subquery::table_func(f)?))
        }
        Some(BoundFrom::CteRef { cte_name, .. }) => {
            Source::Derived(Box::new(crate::subquery::Statement::CteScan {
                name: cte_name.clone(),
            }))
        }
        Some(_) => return None,
    };
    let point = match &source {
        Source::Table(t) if t.fts.is_none() => {
            PointGet::of(t, &outputs, s.distinct || !sort.is_empty())
        }
        _ => None,
    }
    .filter(|_| matches!(s.offset, None | Some(0)) && s.offset_expr.is_none())
    .filter(|_| s.limit.is_none() && s.limit_expr.is_none());
    finish(source, s, columns, filter, outputs, sort, point)
}

/// Plans `s`, whose `FROM` joins tables: the join produces the columns the outputs read.
fn plan_join(
    s: &BoundSelect,
    columns: &[(String, DataType)],
    mut outputs: Vec<TypedExpr>,
    sort: Vec<(usize, Order)>,
) -> Option<SelectPlan> {
    let mut exprs: Vec<&TypedExpr> = outputs.iter().chain(s.filter.iter()).collect();
    exprs.extend(s.limit_expr.iter().chain(s.offset_expr.iter()));
    for j in &s.joins {
        exprs.extend(j.on.iter());
    }
    if outputs.is_empty() || !exprs.iter().all(|e| covered(e)) || has_fts_any(&exprs) {
        return None;
    }
    let mut read = Vec::new();
    for e in &outputs {
        collect_slots(e, &mut read);
    }
    read.sort_unstable();
    read.dedup();
    // `ORDER BY` plain columns with a constant limit: the rows the window wants.
    let order: Option<Vec<(usize, Order)>> = sort
        .iter()
        .map(|(pos, o)| match &outputs[*pos] {
            TypedExpr::Column(b) if b.depth == 0 => Some((b.slot.0, *o)),
            _ => None,
        })
        .collect();
    let window = match (order, s.limit) {
        (Some(order), Some(limit))
            if !order.is_empty() && !s.distinct && s.offset_expr.is_none() =>
        {
            Some((order, s.offset.unwrap_or(0).saturating_add(limit)))
        }
        _ => None,
    };
    let join = JoinPlan::new(s, &read, window)?;
    for e in &mut outputs {
        remap(e, &read);
    }
    finish(
        Source::Join(Box::new(join)),
        s,
        columns,
        None,
        outputs,
        sort,
        None,
    )
}

/// The plan of `source`'s rows through `filter`, `outputs`, `s`'s `DISTINCT`, `sort`,
/// offset and limit.
pub(crate) fn finish(
    source: Source,
    s: &BoundSelect,
    columns: &[(String, DataType)],
    filter: Option<TypedExpr>,
    outputs: Vec<TypedExpr>,
    sort: Vec<(usize, Order)>,
    point: Option<PointGet>,
) -> Option<SelectPlan> {
    let visible = columns.len();
    let mut types: Vec<DataType> = columns.iter().map(|(_, t)| *t).collect();
    types.extend(outputs[visible..].iter().map(expr_type));
    let count = |c: Option<usize>, e: &Option<TypedExpr>| match (c, e) {
        (_, Some(e)) => Some(Count::Expr(e.clone())),
        (Some(n), None) => Some(Count::Const(n)),
        (None, None) => None,
    };
    // A failed compile refuses the plan.
    let compiled = Compiled::new(filter.as_ref(), &outputs).ok()??;
    let mut with_params = vec![filter.as_ref().is_some_and(has_params)];
    with_params.extend(outputs.iter().map(has_params));
    Some(SelectPlan {
        source,
        compiled: Arc::new(compiled),
        with_params,
        point,
        filter,
        outputs,
        types,
        visible,
        sort,
        distinct: s.distinct,
        offset: count(s.offset, &s.offset_expr).unwrap_or(Count::Const(0)),
        limit: count(s.limit, &s.limit_expr),
        locking: s.locking.clone(),
    })
}

/// The full-text read of `s`, whose calls `calls` are the columns from slot `fts_base` of the
/// rewritten `filter` and `outputs`.
#[allow(clippy::too_many_arguments)]
fn fts_of(
    s: &BoundSelect,
    calls: Vec<fts::Call>,
    filter: Option<&TypedExpr>,
    outputs: &[TypedExpr],
    sort: &[(usize, Order)],
    fts_base: usize,
    order: Option<Vec<(usize, Order)>>,
    limited: bool,
) -> Fts {
    let call_at = |e: &TypedExpr| match e {
        TypedExpr::Column(b) if b.depth == 0 && b.slot.0 >= fts_base => Some(b.slot.0 - fts_base),
        _ => None,
    };
    let mut conjuncts = Vec::new();
    if let Some(f) = filter {
        split_and(f, &mut conjuncts);
    }
    let mut orig_conjuncts = Vec::new();
    if let Some(f) = s.filter.as_ref() {
        split_and(f, &mut orig_conjuncts);
    }
    let mut wheres = Vec::new();
    let mut non_fts_rewritten: Vec<&TypedExpr> = Vec::new();
    let mut non_fts_orig: Vec<&TypedExpr> = Vec::new();
    for (idx, c) in conjuncts.iter().enumerate() {
        if let Some(k) = call_at(c).filter(|k| calls[*k].is_match()) {
            wheres.push(k);
        } else {
            non_fts_rewritten.push(*c);
            if let Some(oc) = orig_conjuncts.get(idx) {
                non_fts_orig.push(*oc);
            }
        }
    }
    let combine_and = |items: &[&TypedExpr]| -> Option<TypedExpr> {
        items
            .iter()
            .copied()
            .cloned()
            .reduce(|a, b| TypedExpr::And(Box::new(a), Box::new(b)))
    };
    let non_fts_filter = combine_and(&non_fts_rewritten);
    let non_fts_orig_expr = combine_and(&non_fts_orig);
    let non_fts_facts = Facts::new(non_fts_orig_expr.as_ref(), order, limited);
    let reads_call = |e: &TypedExpr| {
        let mut found = false;
        walk(e, |n| found |= call_at(n).is_some());
        found
    };
    let non_fts_filter_has_fts = non_fts_filter.as_ref().is_some_and(reads_call);
    let top_k = match (sort.split_first(), s.limit, s.offset_expr.is_none()) {
        (Some(((pos, order), rest)), Some(limit), true)
            if !wheres.is_empty()
                && !non_fts_filter_has_fts
                && !s.distinct
                && s.limit_expr.is_none()
                && order.is_desc() =>
        {
            let bm25 = call_at(&outputs[*pos]).filter(|k| !calls[*k].is_match());
            let ties_ok = rest.iter().all(|(p, _)| {
                let e = &outputs[*p];
                !reads_call(e)
                    && !matches!(e, TypedExpr::Column(b) if b.data_type == DataType::Json)
            });
            let ask = s.offset.unwrap_or(0).saturating_add(limit);
            bm25.filter(|_| ties_ok)
                .and_then(|k| TopK::of(k, !rest.is_empty(), ask))
        }
        _ => None,
    };
    Fts {
        calls,
        wheres,
        top_k,
        non_fts_facts,
        non_fts_filter,
        non_fts_filter_has_fts,
    }
}

fn split_and<'e>(e: &'e TypedExpr, out: &mut Vec<&'e TypedExpr>) {
    if let TypedExpr::And(a, b) = e {
        split_and(a, out);
        split_and(b, out);
    } else {
        out.push(e);
    }
}

fn has_fts(e: &TypedExpr) -> bool {
    let mut found = false;
    walk(e, |n| {
        found |= matches!(n, TypedExpr::Func { name, .. } if fts::is_fts(name));
    });
    found
}

fn expr_type(e: &TypedExpr) -> DataType {
    e.data_type().unwrap_or(DataType::Text)
}

/// Whether the evaluator runs `e` here: no aggregate, subquery, correlated or unresolved
/// column, and only functions of `funcs` (not the full-text ones, which the full-text path
/// computes, nor those reading the system catalog).
pub(crate) fn covered(e: &TypedExpr) -> bool {
    let mut ok = true;
    walk(e, |n| match n {
        TypedExpr::Agg { .. }
        | TypedExpr::Window { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::UnresolvedColumn(_) => ok = false,
        TypedExpr::Column(b) if b.depth != 0 => ok = false,
        TypedExpr::Func { name, .. }
            if name != "COALESCE"
                && !crate::funcs::is_scalar(name)
                && !crate::funcs::CATALOG_FUNCTIONS.contains(&name.as_str()) =>
        {
            ok = false;
        }
        _ => {}
    });
    ok
}

/// Calls `f` on `e` and every expression below it, subquery bodies aside; iterative, so a
/// deep tree cannot overflow the stack.
pub(crate) fn walk<'e>(e: &'e TypedExpr, mut f: impl FnMut(&'e TypedExpr)) {
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        f(n);
        n.for_each_child(|c| stack.push(c));
    }
}

fn collect_slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

/// The functions that read the statement time.
pub(crate) const CLOCK_FUNCTIONS: [&str; 3] = ["NOW", "CURRENT_TIMESTAMP", "CURRENT_DATE"];

/// Whether `e` calls one of the functions `names`.
pub(crate) fn calls_expr(e: &TypedExpr, names: &[&str]) -> bool {
    let mut found = false;
    walk(e, |n| {
        if let TypedExpr::Func { name, .. } = n
            && names.contains(&name.as_str())
        {
            found = true;
        }
    });
    found
}

impl SelectPlan {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.outputs
            .iter()
            .chain(self.filter.iter())
            .any(|e| calls_expr(e, names))
            || match &self.source {
                Source::Aggregate(a) => a.calls(names),
                Source::Window(w) => w.calls(names),
                Source::ProjectSet(p) => p.calls(names),
                Source::Join(j) => j.calls(names),
                Source::Derived(d) => d.calls(names),
                Source::Union(u) => u.arms.iter().any(|p| p.calls(names)),
                _ => false,
            }
    }

    /// Numbers the table scans with parameter ranges from `next` on ([`Env::scans`]).
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        match &mut self.source {
            Source::Table(t) => {
                // A scan with parameter ranges or `LIKE` tests builds its filters per execution:
                // the ranges take the parameters' values, the tests the statement (ADR-0080).
                if !t.params.is_empty() || !t.scan.text.is_empty() {
                    t.scan_number = Some(*next);
                    *next += 1;
                }
            }
            Source::OneRow => {}
            Source::Aggregate(a) => a.number_scans(next),
            Source::Window(w) => w.number_scans(next),
            Source::ProjectSet(p) => p.number_scans(next),
            Source::Join(j) => j.number_scans(next),
            Source::Derived(d) => d.number_scans(next),
            Source::Union(u) => u.arms.iter_mut().for_each(|p| p.number_scans(next)),
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.sort.is_empty() && (self.limit.is_some() || !matches!(self.offset, Count::Const(0)))
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match &self.source {
            Source::Table(t) => Box::new(std::iter::once(t.table)),
            Source::OneRow => Box::new(std::iter::empty()),
            Source::Aggregate(a) => Box::new(a.tables()),
            Source::Window(w) => Box::new(w.tables()),
            Source::ProjectSet(p) => Box::new(p.tables()),
            Source::Join(j) => Box::new(j.tables()),
            Source::Derived(d) => d.tables(),
            Source::Union(u) => {
                Box::new(u.arms.iter().flat_map(crate::subquery::Statement::tables))
            }
        }
    }

    /// The output batches, pulled one at a time.
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if !self.locking.is_empty() {
            return self.run_locking(env, storage);
        }
        if let (Some(p), Source::Table(t)) = (&self.point, &self.source)
            && let Some(keys) = p.points.values(p.dt, &env)?
        {
            env.rc.check_cancel()?;
            let types = &self.types[..self.visible];
            let out = match keys.as_slice() {
                [] => None,
                [key] => match storage.pk_point(t.table, key, &p.read)? {
                    Some(row) => Some(p.emit_row(&row, types)?),
                    None => None,
                },
                _ => p.emit(storage.pk_points(t.table, &keys, &p.read)?, types)?,
            };
            return Ok(Box::new(out.map(Ok).into_iter()));
        }
        let offset = self.count(&self.offset, &env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, &env, "LIMIT")?,
            None => None,
        };
        let keep = limit.map(|n| n.saturating_add(offset));
        if let Some(k) = keep
            && let Some(rows) = self.try_run_late_top_n(env, storage, offset, k, limit)?
        {
            return Ok(rows);
        }
        let rows = self.filtered(env, storage, keep, None)?;
        let rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> = if self.sort.is_empty() {
            Box::new(rows)
        } else {
            Box::new(Sorted::new(rows, self, keep, storage)?)
        };
        Ok(Box::new(Emit {
            rows,
            skip: offset,
            left: limit,
            types: &self.types[..self.visible],
        }))
    }

    /// Executes a `SELECT ... FOR UPDATE | FOR SHARE` statement (`ADR-0082`).
    ///
    /// Rejects read-only transactions immediately (`25006`), locks every surviving row after
    /// filtering (and after sorting when `ORDER BY` is present), skips `SKIP LOCKED` rows before
    /// counting `OFFSET`/`LIMIT`, and stops once `LIMIT` locked rows are collected.
    fn run_locking<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if storage.is_read_only() {
            return Err(Error::ReadOnlyTransaction);
        }
        let offset = self.count(&self.offset, &env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, &env, "LIMIT")?,
            None => None,
        };
        let Source::Table(t) = &self.source else {
            return Err(Error::InvalidQuery {
                message: "FOR UPDATE/SHARE is currently supported on base-table SELECT queries"
                    .into(),
            });
        };
        let lock = self
            .locking
            .iter()
            .find(|l| l.table == t.table)
            .copied()
            .unwrap_or(self.locking[0]);

        let (input, exact) = self.open(&env, storage, None, None)?;
        let Input::Table(batches) = input else {
            return Err(Error::InvalidQuery {
                message: "FOR UPDATE/SHARE is currently supported on base-table SELECT queries"
                    .into(),
            });
        };
        let compiled = self.compiled_for(&env, exact)?;
        let visible_types = &self.types[..self.visible];

        if !self.sort.is_empty() {
            let mut sorter = crate::spill::RunSorter::new(self.sort.clone(), env.rc, storage);
            let mut max_batch_bytes = 0usize;
            for batch in batches {
                env.rc.check_cancel()?;
                let Batch { row_ids, columns } = batch?;
                if row_ids.is_empty() {
                    continue;
                }
                let input_rb = if columns.is_empty() {
                    nulls(row_ids.len())
                } else {
                    ResultBatch::new(columns)
                };
                max_batch_bytes =
                    max_batch_bytes.max(columns_bytes(input_rb.columns(), input_rb.len()));
                let (filtered_rb, filtered_ids) = match compiled.filter.as_deref() {
                    Some(f) => match crate::vector::filter_selection(&input_rb, f, &env)? {
                        None => (input_rb, row_ids),
                        Some(sel) if sel.is_empty() => continue,
                        Some(sel) => (
                            ResultBatch::new(
                                input_rb.columns().iter().map(|c| c.gather(&sel)).collect(),
                            ),
                            sel.iter().map(|&i| row_ids[i]).collect(),
                        ),
                    },
                    None => (input_rb, row_ids),
                };
                let proj = project(&compiled, filtered_rb, &env)?;
                for (i, &row_id) in filtered_ids.iter().enumerate() {
                    let mut row: Vec<Value> = proj.columns().iter().map(|c| c.get(i)).collect();
                    // Append the RowId sequence as the trailing slot (outside `self.sort` and
                    // `self.visible`) so external merge sort carries it without changing sort keys.
                    row.push(Value::Int64(row_id.sequence as i64));
                    sorter.push(row)?;
                }
                sorter.ensure_headroom(
                    max_batch_bytes
                        .max(env.rc.scan_batch_headroom())
                        .saturating_add(8192),
                )?;
            }
            let sorted = sorter.finish()?;
            let mut held = Reservation::new(env.rc);
            let mut cols: Vec<Column> = visible_types
                .iter()
                .map(|dt| Column::with_capacity(*dt, OUT_BATCH_ROWS))
                .collect();
            let mut skipped_offset = 0usize;
            let mut emitted = 0usize;
            for item in sorted {
                if limit.is_some_and(|l| emitted >= l) {
                    break;
                }
                let mut row = item?;
                let seq = match row.pop() {
                    Some(Value::Int64(v)) => v as u64,
                    _ => unreachable!("RowId sequence appended above"),
                };
                let row_id = RowId::new(seq);
                env.rc.check_cancel()?;
                match storage.lock_row(lock.table, row_id, lock.mode, lock.wait)? {
                    rizzdb_core::LockOutcome::Skipped => continue,
                    rizzdb_core::LockOutcome::Acquired => {
                        if skipped_offset < offset {
                            skipped_offset += 1;
                            continue;
                        }
                        if env.rc.metered() {
                            let row_b: usize = row
                                .iter()
                                .take(self.visible)
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum();
                            held.grow(row_b.max(8))?;
                        }
                        for (c, v) in cols.iter_mut().zip(row.iter().take(self.visible)) {
                            c.push(v);
                        }
                        emitted += 1;
                    }
                }
            }
            let out: Vec<ResultBatch> = if emitted == 0 {
                Vec::new()
            } else {
                vec![ResultBatch::new(cols)]
            };
            return Ok(Box::new(HeldLockingBatches {
                rows: out.into_iter(),
                _held: held,
            }));
        }

        // Unsorted streaming locking scan: filter each batch, lock rows in scan order, apply
        // SKIP LOCKED / OFFSET / LIMIT, and emit projected visible columns.
        let mut out_batches: Vec<ResultBatch> = Vec::new();
        let mut held = Reservation::new(env.rc);
        let mut skipped_offset = 0usize;
        let mut emitted = 0usize;
        'batches: for batch in batches {
            env.rc.check_cancel()?;
            let Batch { row_ids, columns } = batch?;
            if row_ids.is_empty() {
                continue;
            }
            let input_rb = if columns.is_empty() {
                nulls(row_ids.len())
            } else {
                ResultBatch::new(columns)
            };
            let (filtered_rb, filtered_ids) = match compiled.filter.as_deref() {
                Some(f) => match crate::vector::filter_selection(&input_rb, f, &env)? {
                    None => (input_rb, row_ids),
                    Some(sel) if sel.is_empty() => continue,
                    Some(sel) => (
                        ResultBatch::new(
                            input_rb.columns().iter().map(|c| c.gather(&sel)).collect(),
                        ),
                        sel.iter().map(|&i| row_ids[i]).collect(),
                    ),
                },
                None => (input_rb, row_ids),
            };
            let mut keep_idx: Vec<usize> = Vec::with_capacity(filtered_ids.len());
            for (i, &row_id) in filtered_ids.iter().enumerate() {
                if limit.is_some_and(|l| emitted >= l) {
                    break;
                }
                env.rc.check_cancel()?;
                match storage.lock_row(lock.table, row_id, lock.mode, lock.wait)? {
                    rizzdb_core::LockOutcome::Skipped => continue,
                    rizzdb_core::LockOutcome::Acquired => {
                        if skipped_offset < offset {
                            skipped_offset += 1;
                            continue;
                        }
                        keep_idx.push(i);
                        emitted += 1;
                    }
                }
            }
            if !keep_idx.is_empty() {
                let kept = ResultBatch::new(
                    filtered_rb
                        .columns()
                        .iter()
                        .map(|c| c.gather(&keep_idx))
                        .collect(),
                );
                let proj = project(&compiled, kept, &env)?;
                let mut cols: Vec<Column> = proj.into_columns();
                cols.truncate(self.visible);
                let rb = ResultBatch::new(cols);
                held.grow(columns_bytes(rb.columns(), rb.len()))?;
                out_batches.push(rb);
            }
            if limit.is_some_and(|l| emitted >= l) {
                break 'batches;
            }
        }
        Ok(Box::new(HeldLockingBatches {
            rows: out_batches.into_iter(),
            _held: held,
        }))
    }

    /// The filtered and projected rows of the source, before sort, offset and limit (in the
    /// types the expressions give); `keep` is how many rows the limit and offset take.
    fn filtered<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keep: Option<usize>,
        keys: Option<(usize, Vec<Value>)>,
    ) -> Result<Rows<'a>> {
        let (input, exact) = self.open(&env, storage, keep, keys)?;
        let compiled = self.compiled_for(&env, exact)?;
        Ok(Rows {
            visible: self.visible,
            distinct: self.distinct,
            compiled,
            env,
            storage,
            input,
            seen: HashSet::new(),
            held: Reservation::new(env.rc),
            max_batch_bytes: 0,
            spilled: None,
        })
    }

    /// The compiled filter and outputs of a run with `env`'s parameters, the filter dropped
    /// when the read answers it (`exact`).
    fn compiled_for(&self, env: &Env<'_>, exact: bool) -> Result<Arc<Compiled>> {
        let filter = self.filter.is_some() && !exact;
        Ok(
            if self.with_params.contains(&true) || (self.filter.is_some() && exact) {
                Arc::new(self.bind(env.params, filter)?)
            } else {
                Arc::clone(&self.compiled)
            },
        )
    }

    /// The output rows of a plan that reads one table's stored rows and keeps or drops each
    /// (no sort, `DISTINCT`, offset, limit or full-text calls), with the row id of each: the
    /// target rows of a write. `None` for any other plan.
    pub(crate) fn rows_with_ids<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        held: &mut Reservation<'_>,
    ) -> Option<Result<(Vec<ResultBatch>, Vec<RowId>)>> {
        let t = match &self.source {
            Source::Table(t) if t.fts.is_none() => t,
            _ => return None,
        };
        if let Some(p) = &self.point {
            return Some((|| {
                let Some(keys) = p.points.values(p.dt, &env)? else {
                    return self.ids_of_table(env, storage, held);
                };
                env.rc.check_cancel()?;
                let batch = storage.pk_points(t.table, &keys, &p.read)?;
                let ids = batch.row_ids.clone();
                let out: Vec<ResultBatch> = p
                    .emit(batch, &self.types[..self.visible])?
                    .into_iter()
                    .collect();
                for b in &out {
                    held.grow(columns_bytes(b.columns(), b.len()))?;
                }
                Ok((out, ids))
            })());
        }
        if self.distinct
            || !self.sort.is_empty()
            || !matches!(self.offset, Count::Const(0))
            || self.limit.is_some()
        {
            return None;
        }
        Some(self.ids_of_table(env, storage, held))
    }

    /// Streams matching `RowId`s of a single-table scan/filter directly to `sink` without
    /// buffering rows in memory (`ADR-0081`, used by bulk `UPDATE`).
    pub(crate) fn for_each_id<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        mut sink: impl FnMut(&[RowId]) -> Result<()>,
    ) -> Option<Result<()>> {
        let t = match &self.source {
            Source::Table(t) if t.fts.is_none() => t,
            _ => return None,
        };
        if self.distinct
            || !self.sort.is_empty()
            || !matches!(self.offset, Count::Const(0))
            || self.limit.is_some()
        {
            return None;
        }
        if let Some(p) = &self.point {
            return Some((|| {
                let Some(keys) = p.points.values(p.dt, &env)? else {
                    return self.stream_table_ids(env, storage, &mut sink);
                };
                env.rc.check_cancel()?;
                let batch = storage.pk_points(t.table, &keys, &p.read)?;
                if !batch.row_ids.is_empty() {
                    sink(&batch.row_ids)?;
                }
                Ok(())
            })());
        }
        Some(self.stream_table_ids(env, storage, &mut sink))
    }

    fn stream_table_ids<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        sink: &mut impl FnMut(&[RowId]) -> Result<()>,
    ) -> Result<()> {
        let (input, exact) = self.open(&env, storage, None, None)?;
        let Input::Table(batches) = input else {
            unreachable!("a table source opens its stored rows");
        };
        let compiled = self.compiled_for(&env, exact)?;
        for batch in batches {
            env.rc.check_cancel()?;
            let Batch { row_ids, columns } = batch?;
            if row_ids.is_empty() {
                continue;
            }
            let input = if columns.is_empty() {
                nulls(row_ids.len())
            } else {
                ResultBatch::new(columns)
            };
            let kept = match compiled.filter.as_deref() {
                Some(f) => match crate::vector::filter_selection(&input, f, &env)? {
                    None => row_ids,
                    Some(sel) if sel.is_empty() => continue,
                    Some(sel) => sel.iter().map(|&i| row_ids[i]).collect(),
                },
                None => row_ids,
            };
            if !kept.is_empty() {
                sink(&kept)?;
            }
        }
        Ok(())
    }

    /// The filtered, projected rows of a table source with the row id of each, their bytes
    /// reserved in `held` as each batch is kept.
    fn ids_of_table<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        held: &mut Reservation<'_>,
    ) -> Result<(Vec<ResultBatch>, Vec<RowId>)> {
        (|| {
            let (input, exact) = self.open(&env, storage, None, None)?;
            let Input::Table(batches) = input else {
                unreachable!("a table source opens its stored rows");
            };
            let compiled = self.compiled_for(&env, exact)?;
            let mut out = Vec::new();
            let mut ids = Vec::new();
            for batch in batches {
                env.rc.check_cancel()?;
                let Batch { row_ids, columns } = batch?;
                if row_ids.is_empty() {
                    continue;
                }
                let input = if columns.is_empty() {
                    nulls(row_ids.len())
                } else {
                    ResultBatch::new(columns)
                };
                let (input, kept) = match compiled.filter.as_deref() {
                    Some(f) => match crate::vector::filter_selection(&input, f, &env)? {
                        None => (input, row_ids),
                        Some(sel) if sel.is_empty() => continue,
                        Some(sel) => (
                            ResultBatch::new(
                                input.columns().iter().map(|c| c.gather(&sel)).collect(),
                            ),
                            sel.iter().map(|&i| row_ids[i]).collect(),
                        ),
                    },
                    None => (input, row_ids),
                };
                let b = project(&compiled, input, &env)?;
                held.grow(columns_bytes(b.columns(), b.len()))?;
                out.push(b);
                ids.extend(kept);
            }
            Ok((out, ids))
        })()
    }

    /// Every row of a plan without sort, offset or limit, in the types its expressions give.
    pub(crate) fn rows<'a>(&'a self, env: Env<'a>, storage: &'a dyn Storage) -> Result<Rows<'a>> {
        self.filtered(env, storage, None, None)
    }

    /// [`SelectPlan::rows`] of a table plan read by the values `keys` of table slot `slot`:
    /// at least every row whose `slot` is among them (a read the keys do not narrow hands out
    /// the others too).
    pub(crate) fn rows_keyed<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        slot: usize,
        keys: Vec<Value>,
    ) -> Result<Rows<'a>> {
        self.filtered(env, storage, None, Some((slot, keys)))
    }

    /// The output of the plan with its limit `limit` (its own offset none).
    pub(crate) fn run_limited<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        limit: usize,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let rows = self.filtered(env, storage, Some(limit), None)?;
        let rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> = if self.sort.is_empty() {
            Box::new(rows)
        } else {
            Box::new(Sorted::new(rows, self, Some(limit), storage)?)
        };
        Ok(Box::new(Emit {
            rows,
            skip: 0,
            left: Some(limit),
            types: &self.types[..self.visible],
        }))
    }

    /// The compiled expressions with `params` bound: those holding a parameter compiled again,
    /// the others shared; without the filter unless `filter`.
    fn bind(&self, params: &[Value], filter: bool) -> Result<Compiled> {
        let compile = |e: &TypedExpr| -> Result<Arc<CompiledExpr>> {
            let mut e = e.clone();
            bind_params(&mut e, Some(params))?;
            compile_typed_expr(&e)
                .map(Arc::new)
                .ok_or_else(|| Error::InvalidQuery {
                    message: "expression outside the evaluator".into(),
                })
        };
        let filter = match (&self.filter, &self.compiled.filter) {
            _ if !filter => None,
            (Some(f), _) if self.with_params[0] => Some(compile(f)?),
            (_, c) => c.clone(),
        };
        let mut outputs = Vec::with_capacity(self.outputs.len());
        for ((e, c), p) in self
            .outputs
            .iter()
            .zip(&self.compiled.outputs)
            .zip(&self.with_params[1..])
        {
            outputs.push(if *p { compile(e)? } else { Arc::clone(c) });
        }
        Ok(Compiled { filter, outputs })
    }

    /// Pushes the `EXPLAIN` lines of the plan run with `env`'s parameters to `out`
    /// (ADR-0086); `names` names its visible outputs, when the statement gives them.
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        names: Option<&[String]>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let slot_name = |i: usize| self.slot_name(i);
        let output = |i: usize| match names.and_then(|n| n.get(i)) {
            Some(n) => n.clone(),
            None => crate::explain::expr(&self.outputs[i], &slot_name),
        };
        let offset = self.count(&self.offset, env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, env, "LIMIT")?,
            None => None,
        };
        if let Some(n) = limit {
            out.push(format!("Limit {n}"));
        }
        if offset > 0 {
            out.push(format!("Offset {offset}"));
        }
        if !self.sort.is_empty() {
            let keys: Vec<String> = self
                .sort
                .iter()
                .map(|(i, o)| format!("{} {}", output(*i), o.label()))
                .collect();
            out.push(format!("Sort [{}]", keys.join(", ")));
        }
        if self.distinct {
            out.push("Distinct");
        }
        if let Source::Aggregate(a) = &self.source
            && self.filter.is_none()
        {
            return a.explain(env, storage, out);
        }
        let cols: Vec<String> = (0..self.visible).map(output).collect();
        out.push(format!("Project [{}]", cols.join(", ")));
        self.explain_input(env, storage, limit.map(|n| n.saturating_add(offset)), out)
    }

    /// How many outputs the plan computes.
    pub(crate) fn output_count(&self) -> usize {
        self.outputs.len()
    }

    /// Output `i` as `EXPLAIN` prints it.
    pub(crate) fn output_text(&self, i: usize) -> String {
        crate::explain::expr(&self.outputs[i], &|s| self.slot_name(s))
    }

    /// Pushes the `EXPLAIN` lines of the plan's filter and source to `out`; `keep` is how
    /// many rows the limit and offset take.
    pub(crate) fn explain_input(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        keep: Option<usize>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let slot_name = |i: usize| self.slot_name(i);
        let filter = |out: &mut crate::explain::Lines| {
            if let Some(f) = &self.filter {
                out.push(format!("Filter {}", crate::explain::expr(f, &slot_name)));
            }
        };
        let t = match &self.source {
            Source::OneRow => return Ok(()),
            Source::Table(t) => t,
            Source::Aggregate(a) => {
                filter(out);
                return out.nest(|out| a.explain(env, storage, out));
            }
            Source::Window(w) => {
                filter(out);
                return out.nest(|out| w.explain(env, storage, out));
            }
            Source::ProjectSet(p) => {
                filter(out);
                return out.nest(|out| p.explain(env, storage, out));
            }
            Source::Join(j) => {
                filter(out);
                return out.nest(|out| j.explain(env, storage, out));
            }
            Source::Derived(d) => {
                filter(out);
                return out.nest(|out| d.explain(env, storage, None, out));
            }
            Source::Union(u) => {
                filter(out);
                if u.ops.iter().all(|(op, _)| *op == rizzdb_sql::SetOp::Union) {
                    let all = if u.distinct_arms == 0 { " all" } else { "" };
                    out.push(format!("Union{all} arms={}", u.arms.len()));
                } else {
                    out.push(format!("SetOp arms={}", u.arms.len()));
                }
                return out.nest(|out| {
                    u.arms
                        .iter()
                        .try_for_each(|arm| arm.explain(env, storage, None, out))
                });
            }
        };
        let point = match &self.point {
            Some(p) => p.points.values(p.dt, env)?,
            None => None,
        };
        let (read, exact) = match point {
            Some(keys) => (Read::Points(keys), true),
            None => {
                let target = t.target(t.projected_cols(), t.fts.is_none() && self.filter.is_some());
                choose(&t.facts, &target, keep, env, storage)?
            }
        };
        let full = matches!(read, Read::Full);
        let exact = exact || (full && t.scan_answers(env, storage));
        if !exact {
            filter(out);
        }
        let mut line = crate::explain::read(&read, &t.def, &storage.indexes_of(t.table));
        if full
            && (!t.scan.ranges.is_empty()
                || !t.scan.text.is_empty()
                || !t.scan.json.is_empty()
                || !t.scan.projs.is_empty())
        {
            line.push_str(&crate::explain::pushdown(&t.scan, &t.def));
        }
        match &t.fts {
            Some(f) => {
                out.push(f.line(&t.def.name, self.sort.len().saturating_sub(1)));
                if f.wheres.is_empty() {
                    out.nest(|out| out.push(line));
                } else if f.top_k.is_none()
                    && !f.non_fts_filter_has_fts
                    && let Ok(Some(cands)) =
                        fts::resolve_where_candidates(f, t.table, &t.def, env, storage)
                {
                    let target = t.target(t.projected_cols(), true);
                    if let Ok((fts_read, _)) = choose_with_base(
                        &f.non_fts_facts,
                        &target,
                        keep,
                        Some(&cands),
                        env,
                        storage,
                    ) && !matches!(fts_read, Read::Rows(..))
                    {
                        let sub =
                            crate::explain::read(&fts_read, &t.def, &storage.indexes_of(t.table));
                        out.nest(|out| out.push(sub));
                    }
                }
            }
            None => out.push(line),
        }
        Ok(())
    }

    /// The name `EXPLAIN` gives slot `i` of the plan's input.
    fn slot_name(&self, i: usize) -> String {
        match &self.source {
            // The plan's expressions read the columns it reads, in order, then its JSON-path
            // projections, then its full-text calls.
            Source::Table(t) => match t.columns.get(i) {
                Some(c) => t.def.columns[c.index()].name.clone(),
                None => {
                    let off = i - t.columns.len();
                    if let Some(p) = t.scan.projs.get(off) {
                        crate::explain::json_path_text(p, &t.def)
                    } else if let Some(f) = &t.fts
                        && let Some(c) = f.calls.get(off - t.scan.projs.len())
                    {
                        c.label()
                    } else {
                        format!("${i}")
                    }
                }
            },
            Source::Join(j) => j.output_slot_name(i),
            _ => format!("${i}"),
        }
    }

    fn count(&self, c: &Count, env: &Env<'_>, clause: &str) -> Result<Option<usize>> {
        match c {
            Count::Const(n) => Ok(Some(*n)),
            Count::Expr(e) => match eval_row(e, &[], &[], env)? {
                Value::Null => Ok(None),
                v if v.as_i64().is_some() => {
                    let n = v.as_i64().expect("checked integer");
                    usize::try_from(n)
                        .map(Some)
                        .map_err(|_| Error::InvalidQuery {
                            message: format!("{clause} must not be negative (got {n})"),
                        })
                }
                other => Err(Error::InvalidQuery {
                    message: format!("{clause} expression must evaluate to integer, got {other:?}"),
                }),
            },
        }
    }

    /// The ends that answer `MIN` or `MAX` (`true`) of each output of `wanted` (an output
    /// position each, which must be a column of the plan's one table), when the plan keeps every
    /// row its filter keeps and the ends answer that filter (ADR-0086: `IndexExtremes`).
    pub(crate) fn extremes(
        &self,
        wanted: &[(usize, bool)],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<(TableId, Vec<crate::access::Extreme>)>> {
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.fts.is_some()
            || self.distinct
            || !self.sort.is_empty()
            || self.limit.is_some()
            || !matches!(self.offset, Count::Const(0))
        {
            return Ok(None);
        }
        let mut cols = Vec::with_capacity(wanted.len());
        for &(pos, max) in wanted {
            let Some(TypedExpr::Column(b)) = self.outputs.get(pos) else {
                return Ok(None);
            };
            let Some(&c) = t.columns.get(b.slot.0).filter(|_| b.depth == 0) else {
                return Ok(None);
            };
            cols.push((c, max));
        }
        let target = t.target(t.columns.len(), false);
        Ok(crate::access::extremes(&t.facts, &target, &cols, env, storage)?.map(|e| (t.table, e)))
    }

    /// The read a table plan without outputs is counted from, when it answers the whole
    /// filter without reading rows: an ordered index's ranges, an exact scalar bitmap scan, the
    /// rows a JSON-path bitmap gives, or nothing; else `None`.
    fn count_read(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<(&TableSource, Read)>> {
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.fts.is_some() || t.outputs_read || self.distinct {
            return Ok(None);
        }
        let target = t.target(0, false);
        let (read, exact) = choose(&t.facts, &target, None, env, storage)?;
        Ok((exact
            && matches!(
                read,
                Read::Index(_, _, rizzdb_txn::IndexKeep::All)
                    | Read::Bitmap(..)
                    | Read::Rows(..)
                    | Read::Nothing
            ))
        .then_some((t, read)))
    }

    /// The `EXPLAIN` line of the read [`Self::count_read`] (or a live-count / banded-bitmap count)
    /// gives, if any.
    pub(crate) fn count_read_line(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        if let Some((t, read)) = self.count_read(env, storage)? {
            return Ok(Some(crate::explain::read(
                &read,
                &t.def,
                &storage.indexes_of(t.table),
            )));
        }
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.outputs_read || self.distinct {
            return Ok(None);
        }
        if let Some(f) = &t.fts {
            if f.wheres.is_empty() {
                return Ok(None);
            }
            let target = t.target(0, false);
            if f.non_fts_facts.conjuncts == 0 {
                return Ok(Some(format!("FtsIndexScan {}", t.def.name)));
            }
            let indexes = storage.indexes_of(t.table);
            if crate::access::can_exact_bitmap_filter(
                &f.non_fts_facts,
                &target,
                &indexes,
                false,
                env,
                storage,
            )? {
                return Ok(Some(format!("FtsIndexScan {} + BitmapScan", t.def.name)));
            }
            return crate::access::banded_bitmap_explain(&f.non_fts_facts, &target, env, storage);
        }
        if t.facts.conjuncts == 0 && storage.table_row_count(t.table)?.is_some() {
            return Ok(Some(format!("BitmapLiveCount {}", t.def.name)));
        }
        let target = t.target(0, false);
        crate::access::banded_bitmap_explain(&t.facts, &target, env, storage)
    }

    /// How many rows a table plan without outputs reads, when an index, live bitmap, banded
    /// bitmap, or FTS candidate intersection answers the count without scanning the full table;
    /// else `None`.
    pub(crate) fn count_in_index(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<u64>> {
        if let Some((_, read)) = self.count_read(env, storage)? {
            match read {
                Read::Index(i, ranges, rizzdb_txn::IndexKeep::All) => {
                    let mut n = 0u64;
                    for r in &ranges {
                        env.rc.check_cancel()?;
                        if !r.is_empty() {
                            match storage.index_range_count(i, r) {
                                Ok(c) => n = n.saturating_add(c),
                                // An index that stopped covering the snapshot: the rows are read instead.
                                Err(Error::NotCovered { .. }) => return Ok(None),
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    return Ok(Some(n));
                }
                Read::Bitmap(scan) => return Ok(storage.bitmap_rows(&scan)?.map(|c| c.len())),
                Read::Rows(ids, _) => return Ok(Some(ids.len() as u64)),
                Read::Nothing => return Ok(Some(0)),
                _ => {}
            }
        }
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.outputs_read || self.distinct {
            return Ok(None);
        }
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            if fts_cands.is_empty() {
                return Ok(Some(0));
            }
            if f.non_fts_facts.conjuncts == 0 {
                return Ok(Some(fts_cands.len()));
            }
            let target = t.target(0, false);
            let indexes = storage.indexes_of(t.table);
            if let Some(res) = crate::access::exact_bitmap_filter_rows_with_base(
                &f.non_fts_facts,
                &target,
                &indexes,
                Some(&fts_cands),
                env,
                storage,
            )? {
                return Ok(Some(match res {
                    Ok(bm) => bm.len(),
                    Err(()) => 0,
                }));
            }
            return Ok(None);
        }
        if t.facts.conjuncts == 0
            && let Some(n) = storage.table_row_count(t.table)?
        {
            return Ok(Some(n));
        }
        let target = t.target(0, false);
        crate::access::banded_bitmap_count(&t.facts, &target, None, env, storage)
    }

    /// Resolves output position `pos` to a single-column scalar or JSON-path bitmap grouping
    /// target on a single-table source without `DISTINCT`.
    fn bitmap_group_target(
        &self,
        pos: usize,
    ) -> Option<(&TableSource, crate::access::BitmapGroupTarget)> {
        let Source::Table(t) = &self.source else {
            return None;
        };
        if self.distinct {
            return None;
        }
        if let Some(f) = &t.fts
            && f.wheres.is_empty()
        {
            return None;
        }
        let TypedExpr::Column(b) = self.outputs.get(pos)? else {
            return None;
        };
        if b.depth != 0 {
            return None;
        }
        if let Some(&col) = t.columns.get(b.slot.0) {
            return Some((t, crate::access::BitmapGroupTarget::Scalar(col)));
        }
        let proj = t.scan.projs.get(b.slot.0.checked_sub(t.columns.len())?)?;
        Some((
            t,
            crate::access::BitmapGroupTarget::Json {
                column: proj.column,
                path: proj.path.clone(),
                target: proj.target_type,
            },
        ))
    }

    /// Returns the `EXPLAIN` operator line for a bitmap-backed `GROUP BY` count, if applicable.
    pub(crate) fn bitmap_group_explain(
        &self,
        pos: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        let Some((t, group)) = self.bitmap_group_target(pos) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        let facts = t.fts.as_ref().map_or(&t.facts, |f| &f.non_fts_facts);
        let Some(mut line) =
            crate::access::bitmap_group_explain(facts, &target, &group, env, storage)?
        else {
            return Ok(None);
        };
        if t.fts.is_some() {
            line.push_str(" + FtsIndexScan");
        }
        Ok(Some(line))
    }

    /// Computes exact `(group_value, count)` pairs for `GROUP BY` output `pos` via bitmap /
    /// JSON-path bitmap indexes (optionally intersected with FTS candidates); `None` when not
    /// eligible or not covered.
    pub(crate) fn bitmap_group_counts(
        &self,
        pos: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        let Some((t, group)) = self.bitmap_group_target(pos) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            return crate::access::bitmap_group_counts(
                &f.non_fts_facts,
                &target,
                &group,
                Some(&fts_cands),
                env,
                storage,
            );
        }
        crate::access::bitmap_group_counts(&t.facts, &target, &group, None, env, storage)
    }

    /// Resolves conditional-count aggregate specs against a single-table source's `outputs`.
    fn resolve_bitmap_cond_aggs<'a>(
        &'a self,
        specs: &[CondAggSpec],
    ) -> Option<(&'a TableSource, Vec<crate::access::BitmapCondAgg<'a>>)> {
        let Source::Table(t) = &self.source else {
            return None;
        };
        if self.distinct {
            return None;
        }
        if let Some(f) = &t.fts
            && f.wheres.is_empty()
        {
            return None;
        }
        let unwrap_int_const = |mut e: &TypedExpr| -> Option<i64> {
            loop {
                match e {
                    TypedExpr::Literal(Value::Int16(n), _) => return Some(i64::from(*n)),
                    TypedExpr::Literal(Value::Int32(n), _) => return Some(i64::from(*n)),
                    TypedExpr::Literal(Value::Int64(n), _) => return Some(*n),
                    TypedExpr::Cast {
                        expr,
                        target:
                            rizzdb_core::CastTarget::Scalar {
                                data_type: DataType::Int16 | DataType::Int32 | DataType::Int64,
                                ..
                            },
                    } => e = expr,
                    _ => return None,
                }
            }
        };
        let is_null_const = |mut e: &TypedExpr| -> bool {
            loop {
                match e {
                    TypedExpr::Literal(Value::Null, _) => return true,
                    TypedExpr::Cast { expr, .. } => e = expr,
                    _ => return false,
                }
            }
        };
        let is_non_null_const = |mut e: &TypedExpr| -> bool {
            loop {
                match e {
                    TypedExpr::Literal(v, _) => return *v != Value::Null,
                    TypedExpr::Cast { expr, .. } => e = expr,
                    _ => return false,
                }
            }
        };
        let single_scalar_slot = |pred: &TypedExpr| -> Option<(ColumnId, usize)> {
            const VOLATILE_OR_FTS: &[&str] = &[
                "NEXTVAL",
                "SETVAL",
                "CURRVAL",
                "LASTVAL",
                "RANDOM",
                "GEN_RANDOM_UUID",
            ];
            let mut bad = false;
            let mut slot_found: Option<usize> = None;
            walk(pred, |n| match n {
                TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
                | TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::Window { .. } => bad = true,
                TypedExpr::Func { name, .. }
                    if crate::fts::is_fts(name)
                        || VOLATILE_OR_FTS.iter().any(|v| name.eq_ignore_ascii_case(v)) =>
                {
                    bad = true;
                }
                TypedExpr::Column(b) => {
                    if b.depth != 0 {
                        bad = true;
                    } else {
                        match slot_found {
                            None => slot_found = Some(b.slot.0),
                            Some(prev) if prev == b.slot.0 => {}
                            Some(_) => bad = true,
                        }
                    }
                }
                _ => {}
            });
            if bad {
                return None;
            }
            let slot = slot_found?;
            let &col = t.columns.get(slot)?;
            Some((col, slot))
        };

        let mut items = Vec::with_capacity(specs.len());
        for spec in specs {
            match *spec {
                CondAggSpec::CountStar => items.push(crate::access::BitmapCondAgg::CountStar),
                CondAggSpec::CountFilter(pos) => {
                    let pred = self.outputs.get(pos)?;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::CountCond { col, slot, pred });
                }
                CondAggSpec::CountCase(pos) => {
                    let TypedExpr::Case {
                        operand: None,
                        branches,
                        else_expr,
                        ..
                    } = self.outputs.get(pos)?
                    else {
                        return None;
                    };
                    if branches.len() != 1
                        || !is_non_null_const(&branches[0].1)
                        || !else_expr.as_deref().is_none_or(is_null_const)
                    {
                        return None;
                    }
                    let pred = &branches[0].0;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::CountCond { col, slot, pred });
                }
                CondAggSpec::SumCase(pos) => {
                    let TypedExpr::Case {
                        operand: None,
                        branches,
                        else_expr,
                        ..
                    } = self.outputs.get(pos)?
                    else {
                        return None;
                    };
                    if branches.len() != 1 || unwrap_int_const(&branches[0].1) != Some(1) {
                        return None;
                    }
                    let else_zero = match else_expr.as_deref() {
                        None => false,
                        Some(e) if is_null_const(e) => false,
                        Some(e) if unwrap_int_const(e) == Some(0) => true,
                        _ => return None,
                    };
                    let pred = &branches[0].0;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::SumCond {
                        col,
                        slot,
                        pred,
                        else_zero,
                    });
                }
            }
        }
        Some((t, items))
    }

    /// Returns the `EXPLAIN` operator line for bitmap-backed conditional counts, if applicable.
    pub(crate) fn bitmap_conditional_explain(
        &self,
        specs: &[CondAggSpec],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        let Some((t, items)) = self.resolve_bitmap_cond_aggs(specs) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        let facts = t.fts.as_ref().map_or(&t.facts, |f| &f.non_fts_facts);
        let Some(mut line) =
            crate::access::bitmap_conditional_explain(facts, &target, &items, env, storage)?
        else {
            return Ok(None);
        };
        if t.fts.is_some() {
            line.push_str(" + FtsIndexScan");
        }
        Ok(Some(line))
    }

    /// Evaluates ungrouped conditional-count aggregates directly over bitmap histograms.
    pub(crate) fn bitmap_conditional_counts(
        &self,
        specs: &[CondAggSpec],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<Vec<Value>>> {
        let Some((t, items)) = self.resolve_bitmap_cond_aggs(specs) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            return crate::access::bitmap_conditional_counts(
                &f.non_fts_facts,
                &target,
                &items,
                Some(&fts_cands),
                env,
                storage,
            );
        }
        crate::access::bitmap_conditional_counts(&t.facts, &target, &items, None, env, storage)
    }

    /// The source's batches of input rows, and whether its read answers the whole filter;
    /// `keep` is how many rows the limit and offset take.
    fn open<'a>(
        &'a self,
        env: &Env<'a>,
        storage: &'a dyn Storage,
        keep: Option<usize>,
        keys: Option<(usize, Vec<Value>)>,
    ) -> Result<(Input<'a>, bool)> {
        let t = match &self.source {
            Source::Table(t) => t,
            Source::OneRow => return Ok((Input::OneRow(true), false)),
            Source::Join(j) => return Ok((Input::Join(Box::new(j.open(*env, storage)?)), false)),
            Source::Derived(d) => return Ok((Input::Derived(d.run(*env, storage)?), false)),
            Source::Union(u) => {
                if u.ops.iter().all(|(op, _)| *op == rizzdb_sql::SetOp::Union) {
                    let rows = UnionRows {
                        arms: &u.arms,
                        distinct_arms: u.distinct_arms,
                        next: 0,
                        current: None,
                        env: *env,
                        storage,
                        seen: HashSet::new(),
                        held: Reservation::new(env.rc),
                        max_batch_bytes: 0,
                        spilled: None,
                    };
                    return Ok((Input::Derived(Box::new(rows)), false));
                }
                let rows = open_set_op_rows(&u.arms, &u.ops, *env, storage)?;
                return Ok((Input::Derived(rows), false));
            }
            Source::Aggregate(a) => {
                return Ok((Input::Derived(a.fold(*env, storage)?), false));
            }
            Source::Window(w) => {
                return Ok((Input::Derived(w.run(*env, storage)?), false));
            }
            Source::ProjectSet(p) => {
                return Ok((Input::Derived(p.run(*env, storage)?), false));
            }
        };
        let columns: &'a [ColumnId] = &t.columns;
        let mut target = t.target(t.projected_cols(), false);
        if let Some(f) = &t.fts {
            let (within_top_k, top_k_empty) = if f.top_k.is_some() && f.non_fts_facts.conjuncts > 0
            {
                let indexes = storage.indexes_of(t.table);
                match crate::access::exact_bitmap_filter_rows(
                    &f.non_fts_facts,
                    &target,
                    &indexes,
                    env,
                    storage,
                )? {
                    Some(Ok(c)) => (Some(c), false),
                    Some(Err(())) => (None, true),
                    None => (None, false),
                }
            } else {
                (None, false)
            };
            let fetch_ids = |ids: &[RowId]| -> Result<Batch> {
                if t.scan.projs.is_empty() {
                    storage.rows_by_id(t.table, ids, columns)
                } else {
                    storage.rows_by_id_with_json(t.table, ids, columns, &t.scan.projs)
                }
            };
            let read_matched = |matched: &rizzdb_txn::Candidates| -> Result<Batches<'a>> {
                let matched_target = t.target(t.projected_cols(), !f.non_fts_filter_has_fts);
                let (read, _) = choose_with_base(
                    &f.non_fts_facts,
                    &matched_target,
                    keep,
                    Some(matched),
                    env,
                    storage,
                )?;
                Self::read(t, read, columns, f.non_fts_filter.as_ref(), env, storage)
            };
            let batches = fts::open(
                f,
                t.table,
                &t.def,
                within_top_k.as_ref(),
                top_k_empty,
                env,
                storage,
                fetch_ids,
                read_matched,
                || {
                    let (read, _) = choose(&t.facts, &target, keep, env, storage)?;
                    Self::read(t, read, columns, None, env, storage)
                },
            )?;
            return Ok((Input::Table(charged(batches, env.rc)), false));
        }
        target.filters = self.filter.is_some();
        let keyed = keys.map(|(slot, values)| t.facts.with_in(slot, values));
        let facts = keyed.as_ref().unwrap_or(&t.facts);
        let (read, exact) = choose(facts, &target, keep, env, storage)?;
        let exact = exact
            || (matches!(read, Read::Full) && keyed.is_none() && t.scan_answers(env, storage));
        // A read that answers the filter reads no column the outputs do not.
        let columns = if exact && !t.outputs_read && !matches!(read, Read::Full) {
            &[]
        } else {
            columns
        };
        let batches = Self::read(t, read, columns, self.filter.as_ref(), env, storage)?;
        Ok((Input::Table(charged(batches, env.rc)), exact))
    }

    /// The batches of `read`; `filter`, over `t`'s columns, is what a [`Read::Stop`] keeps
    /// rows by. A read of the plan's columns carries the scan's JSON-path reads after them,
    /// pushed directly into shredded columnar `multi_get` / `bitmap_scan` where supported.
    fn read<'a>(
        t: &'a TableSource,
        read: Read,
        columns: &'a [ColumnId],
        filter: Option<&TypedExpr>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Batches<'a>> {
        let projs: &'a [rizzdb_core::JsonPathProj] =
            if !t.scan.projs.is_empty() && columns.len() == t.columns.len() {
                &t.scan.projs
            } else {
                &[]
            };
        Ok(match read {
            Read::Stop(index, ranges, stop) => {
                let prefilter_exact = matches!(
                    stop.prefilter,
                    Some(
                        crate::access::Prefilter::Bitmap(_, true)
                            | crate::access::Prefilter::Rows(_, _, true)
                    )
                );
                // Without the filter (and without an exact prefilter), the scan's rows.
                if filter.is_none() && !prefilter_exact {
                    return storage.scan(t.table, columns, t.scan_filters(env));
                }
                let stop_cols = if projs.is_empty() { columns } else { &t.fetch };
                if let Some(batches) =
                    stop_read(t, index, &ranges, &stop, stop_cols, filter, env, storage)?
                {
                    if projs.is_empty() {
                        Box::new(batches.into_iter().map(Ok))
                    } else {
                        let keep = columns.len();
                        Box::new(batches.into_iter().map(move |b| {
                            Ok(crate::storage::project_json(b, keep, projs, &t.sources))
                        }))
                    }
                } else if let Some(fallback) = stop.fallback {
                    return Self::read(t, *fallback, columns, filter, env, storage);
                } else if let Some(crate::access::Prefilter::Rows(set, _, _)) = &stop.prefilter {
                    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
                    let mut held = Reservation::new(env.rc);
                    held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    crate::storage::rows_by_ids_with_json(
                        storage,
                        t.table,
                        columns,
                        projs,
                        ids,
                        Some(held),
                    )
                } else {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
            }
            Read::Full => storage.scan(t.table, columns, t.scan_filters(env))?,
            Read::Nothing => Box::new(std::iter::empty()),
            Read::Bitmap(scan) => {
                let res = if projs.is_empty() {
                    storage.bitmap_scan(&scan, columns)
                } else {
                    storage.bitmap_scan_with_json(&scan, columns, projs)
                };
                match res {
                    Err(Error::NotCovered { .. }) => {
                        storage.scan(t.table, columns, t.scan_filters(env))?
                    }
                    other => Box::new(std::iter::once(other)),
                }
            }
            Read::Rows(ids, _) => {
                let mut held = Reservation::new(env.rc);
                held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                crate::storage::rows_by_ids_with_json(
                    storage,
                    t.table,
                    columns,
                    projs,
                    ids,
                    Some(held),
                )
            }
            other @ (Read::Points(_) | Read::Index(..)) => {
                if projs.is_empty() {
                    Self::read_rows(t, other, columns, filter, env, storage)?
                } else {
                    let batches = Self::read_rows(t, other, &t.fetch, filter, env, storage)?;
                    let keep = columns.len();
                    Box::new(batches.map(move |b| {
                        b.map(|b| crate::storage::project_json(b, keep, projs, &t.sources))
                    }))
                }
            }
        })
    }

    fn read_rows<'a>(
        t: &'a TableSource,
        read: Read,
        columns: &'a [ColumnId],
        filter: Option<&TypedExpr>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Batches<'a>> {
        Ok(match read {
            Read::Stop(index, ranges, stop) => {
                let prefilter_exact = matches!(
                    stop.prefilter,
                    Some(
                        crate::access::Prefilter::Bitmap(_, true)
                            | crate::access::Prefilter::Rows(_, _, true)
                    )
                );
                // Without the filter (and without an exact prefilter), the scan's rows.
                if filter.is_none() && !prefilter_exact {
                    return storage.scan(t.table, columns, t.scan_filters(env));
                }
                if let Some(batches) =
                    stop_read(t, index, &ranges, &stop, columns, filter, env, storage)?
                {
                    Box::new(batches.into_iter().map(Ok))
                } else if let Some(fallback) = stop.fallback {
                    return Self::read_rows(t, *fallback, columns, filter, env, storage);
                } else if let Some(crate::access::Prefilter::Rows(set, _, _)) = &stop.prefilter {
                    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
                    let mut held = Reservation::new(env.rc);
                    held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    crate::storage::rows_by_ids(storage, t.table, columns, ids, Some(held))
                } else {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
            }
            Read::Full => storage.scan(t.table, columns, t.scan_filters(env))?,
            Read::Nothing => Box::new(std::iter::empty()),
            Read::Points(keys) => {
                Box::new(std::iter::once(storage.pk_points(t.table, &keys, columns)))
            }
            Read::Index(i, ranges, keep) => storage.index_ranges(i, &ranges, &keep, columns)?,
            // An index that stopped covering the snapshot since the choice: the scan reads
            // the same rows.
            Read::Bitmap(scan) => match storage.bitmap_scan(&scan, columns) {
                Err(Error::NotCovered { .. }) => {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
                other => Box::new(std::iter::once(other)),
            },
            Read::Rows(ids, _) => {
                let mut held = Reservation::new(env.rc);
                held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                crate::storage::rows_by_ids(storage, t.table, columns, ids, Some(held))
            }
        })
    }

    /// Two-phase late materialization for bounded single-table Top-N (`ORDER BY ... LIMIT k`).
    ///
    /// Stage 1 reads only the columns required for filtering and sorting into a bounded Top-N
    /// max-heap of `(sort_keys, seq, RowId)`. Stage 2 fetches full payload columns, JSON
    /// projections, and FTS BM25 scores strictly for the `<= limit` winning `RowId`s.
    ///
    /// Also avoids scoring all FTS matches when `choose_with_base` selects `Read::Stop` over an
    /// ordered index: runs `stop_read` first and decorates only the `<= k` returned rows with
    /// `fts::decorate_batch`.
    ///
    /// Once `choose` / `choose_with_base` has been invoked, any fallback reuses the already-chosen
    /// `Read` directly rather than re-running index/JSON candidate resolution.
    fn try_run_late_top_n<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        offset: usize,
        k: usize,
        limit: Option<usize>,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        const LATE_TOP_N_MAX_KEEP: usize = 4_096;
        const LATE_MIN_ROWS: usize = 256;
        const VOLATILE: &[&str] = &[
            "NEXTVAL",
            "SETVAL",
            "CURRVAL",
            "LASTVAL",
            "RANDOM",
            "GEN_RANDOM_UUID",
        ];
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if self.distinct || self.sort.is_empty() || k == 0 || k > LATE_TOP_N_MAX_KEEP {
            return Ok(None);
        }
        let has_unsafe = |e: &TypedExpr| -> bool {
            let mut bad = false;
            walk(e, |n| match n {
                TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
                | TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::Window { .. } => bad = true,
                TypedExpr::Func { name, .. }
                    if VOLATILE.iter().any(|v| name.eq_ignore_ascii_case(v)) =>
                {
                    bad = true;
                }
                _ => {}
            });
            bad
        };
        if self.outputs.iter().any(has_unsafe) || self.filter.iter().any(has_unsafe) {
            return Ok(None);
        }

        let base_cols = t.columns.len();
        let proj_end = base_cols + t.scan.projs.len();
        let skips_fts_bm25 = t.fts.as_ref().is_some_and(Fts::has_bm25);

        // Two-phase late materialization for `ORDER BY bm25(...) DESC, <tie_keys...> LIMIT k`:
        // when many rows tie at the k-th BM25 score, fetch only the tie-breaker columns for the
        // tied rows into a bounded heap and materialize payload columns strictly for the `<= k`
        // winners.
        if let Some(f) = &t.fts
            && let Some(tk) = &f.top_k
            && tk.ties
            && self.sort.len() >= 2
            && let Some(iter) = self.try_late_fts_top_k_ties(t, f, offset, k, env, storage)?
        {
            return Ok(Some(iter));
        }

        // Quick static check BEFORE calling `choose`: even in the best case (`exact == true`,
        // where only `ORDER BY` slots are needed in Stage 1), verify late materialization would
        // skip meaningful payload work (or FTS BM25 scoring).
        let mut sort_only_slots: Vec<usize> = Vec::new();
        for &(out_pos, _) in &self.sort {
            collect_slots(&self.outputs[out_pos], &mut sort_only_slots);
        }
        sort_only_slots.sort_unstable();
        sort_only_slots.dedup();
        if sort_only_slots.iter().any(|&s| s >= proj_end) {
            return Ok(None);
        }
        let payload_worth_skipping = |col_slots: &[usize], proj_slots: &[usize]| -> bool {
            let skipped_cols = base_cols.saturating_sub(col_slots.len());
            let skips_var_col = (0..base_cols).filter(|i| !col_slots.contains(i)).any(|i| {
                matches!(
                    t.def.columns[t.columns[i].index()].data_type,
                    DataType::Text | DataType::Json | DataType::Bytes | DataType::Array(_)
                )
            });
            let skips_projs = proj_slots.len() < t.scan.projs.len();
            skips_projs || skips_fts_bm25 || skipped_cols >= 2 || skips_var_col
        };
        {
            let best_cols: Vec<usize> = sort_only_slots
                .iter()
                .copied()
                .filter(|&s| s < base_cols)
                .collect();
            let best_projs: Vec<usize> = sort_only_slots
                .iter()
                .copied()
                .filter(|&s| s >= base_cols)
                .map(|s| s - base_cols)
                .collect();
            if !payload_worth_skipping(&best_cols, &best_projs) {
                return Ok(None);
            }
        }
        if let Some(f) = &t.fts
            && (f.top_k.is_some() || f.wheres.is_empty() || f.non_fts_filter_has_fts)
        {
            return Ok(None);
        }

        let (read, exact, active_filter) = if let Some(f) = &t.fts {
            let Some(matched) = fts::resolve_where_candidates(f, t.table, &t.def, &env, storage)?
            else {
                return Ok(None);
            };
            if matched.is_empty() {
                return Ok(Some(Box::new(std::iter::empty())));
            }
            let matched_target = t.target(t.projected_cols(), true);
            let (read, exact) = choose_with_base(
                &f.non_fts_facts,
                &matched_target,
                Some(k),
                Some(&matched),
                &env,
                storage,
            )?;
            if let Read::Stop(index, ranges, stop) = read {
                let stop_cols: &[ColumnId] = if t.scan.projs.is_empty() {
                    &t.columns
                } else {
                    &t.fetch
                };
                if let Some(batches) = stop_read(
                    t,
                    index,
                    &ranges,
                    &stop,
                    stop_cols,
                    f.non_fts_filter.as_ref(),
                    &env,
                    storage,
                )? {
                    return self
                        .finish_fts_stop_batches(t, f, batches, offset, k, env, storage)
                        .map(Some);
                }
                let ids: Vec<RowId> = matched.iter().map(RowId::new).collect();
                (
                    Read::Rows(ids, Vec::new()),
                    false,
                    f.non_fts_filter.as_ref(),
                )
            } else {
                (read, exact, f.non_fts_filter.as_ref())
            }
        } else {
            let target = t.target(t.projected_cols(), self.filter.is_some());
            let (read, exact) = choose(&t.facts, &target, Some(k), &env, storage)?;
            let exact = exact || (matches!(read, Read::Full) && t.scan_answers(&env, storage));
            (read, exact, self.filter.as_ref())
        };

        if matches!(read, Read::Nothing) {
            return Ok(Some(Box::new(std::iter::empty())));
        }

        // Helper to execute the already-chosen `Read` via the standard `Sorted` + `Emit` pipeline
        // without re-running `choose` / `json_read` / `fts_matched`.
        let fallback_with_read =
            |chosen: Read,
             chosen_exact: bool|
             -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
                if let Some(f) = &t.fts {
                    let batches = Self::read(
                        t,
                        chosen,
                        &t.columns,
                        f.non_fts_filter.as_ref(),
                        &env,
                        storage,
                    )?;
                    let mut decorated = Vec::new();
                    for b in charged(batches, env.rc) {
                        let b = b?;
                        if b.row_ids.is_empty() {
                            continue;
                        }
                        decorated.push(Ok(fts::decorate_batch(
                            f, t.table, &t.def, b, &env, storage,
                        )?));
                    }
                    let input = Input::Table(Box::new(decorated.into_iter()));
                    let compiled = self.compiled_for(&env, false)?;
                    let rows = Rows {
                        visible: self.visible,
                        distinct: self.distinct,
                        compiled,
                        env,
                        storage,
                        input,
                        seen: HashSet::new(),
                        held: Reservation::new(env.rc),
                        max_batch_bytes: 0,
                        spilled: None,
                    };
                    let sorted = Sorted::new(rows, self, Some(k), storage)?;
                    return Ok(Some(Box::new(Emit {
                        rows: Box::new(sorted),
                        skip: offset,
                        left: limit,
                        types: &self.types[..self.visible],
                    })));
                }
                let cols: &'a [ColumnId] =
                    if chosen_exact && !t.outputs_read && !matches!(chosen, Read::Full) {
                        &[]
                    } else {
                        &t.columns
                    };
                let batches = Self::read(t, chosen, cols, self.filter.as_ref(), &env, storage)?;
                let compiled = self.compiled_for(&env, chosen_exact)?;
                let rows = Rows {
                    visible: self.visible,
                    distinct: self.distinct,
                    compiled,
                    env,
                    storage,
                    input: Input::Table(charged(batches, env.rc)),
                    seen: HashSet::new(),
                    held: Reservation::new(env.rc),
                    max_batch_bytes: 0,
                    spilled: None,
                };
                let sorted = Sorted::new(rows, self, Some(k), storage)?;
                Ok(Some(Box::new(Emit {
                    rows: Box::new(sorted),
                    skip: offset,
                    left: limit,
                    types: &self.types[..self.visible],
                })))
            };

        if !matches!(
            read,
            Read::Full
                | Read::Bitmap(..)
                | Read::Rows(..)
                | Read::Index(_, _, rizzdb_txn::IndexKeep::All)
        ) {
            return fallback_with_read(read, exact);
        }

        // Collect all input slots referenced by the active residual filter and ORDER BY expressions.
        let mut needed_slots = sort_only_slots;
        if !exact && let Some(flt) = active_filter {
            collect_slots(flt, &mut needed_slots);
            needed_slots.sort_unstable();
            needed_slots.dedup();
        }
        if needed_slots.iter().any(|&s| s >= proj_end) {
            return fallback_with_read(read, exact);
        }

        let mut p1_col_slots: Vec<usize> = Vec::new();
        let mut p1_proj_slots: Vec<usize> = Vec::new();
        for &s in &needed_slots {
            if s < base_cols {
                p1_col_slots.push(s);
            } else {
                p1_proj_slots.push(s - base_cols);
            }
        }
        if !payload_worth_skipping(&p1_col_slots, &p1_proj_slots) {
            return fallback_with_read(read, exact);
        }
        let min_cands = k.saturating_mul(4).max(LATE_MIN_ROWS);
        let enough_rows = match &read {
            Read::Rows(ids, _) => {
                if skips_fts_bm25 {
                    ids.len() > k
                } else {
                    ids.len() >= min_cands
                }
            }
            _ if !skips_fts_bm25 => storage
                .table_rows_estimate(t.table)
                .is_none_or(|n| n >= min_cands as u64),
            _ => true,
        };
        if !enough_rows
            || (matches!(&read, Read::Full) && p1_col_slots.is_empty() && p1_proj_slots.is_empty())
        {
            return fallback_with_read(read, exact);
        }

        let p1_cols: Vec<ColumnId> = p1_col_slots.iter().map(|&i| t.columns[i]).collect();
        let p1_projs: Vec<rizzdb_core::JsonPathProj> = p1_proj_slots
            .iter()
            .map(|&i| t.scan.projs[i].clone())
            .collect();
        let mut slot_map: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::with_capacity(needed_slots.len());
        for (compact, &orig) in p1_col_slots.iter().enumerate() {
            slot_map.insert(orig, compact);
        }
        for (j, &proj_i) in p1_proj_slots.iter().enumerate() {
            slot_map.insert(base_cols + proj_i, p1_cols.len() + j);
        }

        let compile_p1 = |expr: &TypedExpr| -> Result<Arc<CompiledExpr>> {
            let mut e = expr.clone();
            remap_slot_map(&mut e, &slot_map);
            bind_params(&mut e, Some(env.params))?;
            compile_typed_expr(&e)
                .map(Arc::new)
                .ok_or_else(|| Error::InvalidQuery {
                    message: "expression outside the evaluator".into(),
                })
        };
        let p1_filter = if !exact {
            active_filter.map(compile_p1).transpose()?
        } else {
            None
        };
        let mut p1_sort_exprs: Vec<Arc<CompiledExpr>> = Vec::with_capacity(self.sort.len());
        for &(out_pos, _) in &self.sort {
            p1_sort_exprs.push(compile_p1(&self.outputs[out_pos])?);
        }

        // Open Phase-1 batches over minimal columns (+ minimal JSON projections if needed).
        let mut p1_scan = t.scan_filters(&env).clone();
        let mut p1_fetch = p1_cols.clone();
        let mut p1_sources = Vec::with_capacity(p1_projs.len());
        for p in &p1_projs {
            let pos = p1_fetch
                .iter()
                .position(|c| *c == p.column)
                .unwrap_or_else(|| {
                    p1_fetch.push(p.column);
                    p1_fetch.len() - 1
                });
            p1_sources.push(pos);
        }
        let p1_batches: Batches<'_> = match read {
            Read::Full => {
                p1_scan.projs = p1_projs;
                storage.scan(t.table, &p1_cols, &p1_scan)?
            }
            Read::Bitmap(scan) if !p1_projs.is_empty() => {
                match storage.bitmap_scan_with_json(&scan, &p1_cols, &p1_projs) {
                    Err(Error::NotCovered { .. }) => {
                        p1_scan.projs = p1_projs;
                        storage.scan(t.table, &p1_cols, &p1_scan)?
                    }
                    other => Box::new(std::iter::once(other)),
                }
            }
            Read::Rows(ids, _) if !p1_projs.is_empty() => {
                let mut held_ids = Reservation::new(env.rc);
                held_ids.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                crate::storage::rows_by_ids_with_json(
                    storage,
                    t.table,
                    &p1_cols,
                    &p1_projs,
                    ids,
                    Some(held_ids),
                )
            }
            other => {
                if p1_projs.is_empty() {
                    Self::read_rows(t, other, &p1_cols, None, &env, storage)?
                } else {
                    let keep_n = p1_cols.len();
                    let raw = Self::read_rows(t, other, &p1_fetch, None, &env, storage)?;
                    Box::new(raw.map(move |b| {
                        b.map(|b| crate::storage::project_json(b, keep_n, &p1_projs, &p1_sources))
                    }))
                }
            }
        };

        let orders: Arc<[Order]> = self.sort.iter().map(|&(_, o)| o).collect();
        let mut heap: std::collections::BinaryHeap<LateTopEntry> =
            std::collections::BinaryHeap::with_capacity(k.min(256));
        let mut held = Reservation::new(env.rc);
        let mut next_seq = 0u64;

        for batch in charged(p1_batches, env.rc) {
            env.rc.check_cancel()?;
            let Batch { row_ids, columns } = batch?;
            if row_ids.is_empty() {
                continue;
            }
            let input_rb = if columns.is_empty() {
                nulls(row_ids.len())
            } else {
                ResultBatch::new(columns)
            };
            let (filtered_rb, filtered_ids) = match p1_filter.as_deref() {
                Some(f) => match crate::vector::filter_selection(&input_rb, f, &env)? {
                    None => (input_rb, row_ids),
                    Some(sel) if sel.is_empty() => continue,
                    Some(sel) => (
                        ResultBatch::new(
                            input_rb.columns().iter().map(|c| c.gather(&sel)).collect(),
                        ),
                        sel.iter().map(|&i| row_ids[i]).collect(),
                    ),
                },
                None => (input_rb, row_ids),
            };
            let mut sort_cols: Vec<Column> = Vec::with_capacity(p1_sort_exprs.len());
            for expr in &p1_sort_exprs {
                sort_cols.push(eval_column(expr, &filtered_rb, &env)?);
            }
            for (i, &row_id) in filtered_ids.iter().enumerate() {
                let seq = next_seq;
                next_seq += 1;
                if heap.len() == k {
                    let worst = heap.peek().expect("heap non-empty");
                    let mut better = false;
                    for (col, (w_val, &ord)) in
                        sort_cols.iter().zip(worst.keys.iter().zip(orders.iter()))
                    {
                        match cmp_order(&col.get(i), w_val, ord) {
                            Ordering::Less => {
                                better = true;
                                break;
                            }
                            Ordering::Greater => break,
                            Ordering::Equal => {}
                        }
                    }
                    if !better {
                        continue;
                    }
                }
                let keys: Vec<Value> = sort_cols.iter().map(|c| c.get(i)).collect();
                let entry_bytes =
                    64usize.saturating_add(keys.iter().map(value_bytes).sum::<usize>());
                if heap.len() < k {
                    if !held.try_grow(entry_bytes)? {
                        return Ok(None);
                    }
                    heap.push(LateTopEntry {
                        keys,
                        seq,
                        row_id,
                        orders: Arc::clone(&orders),
                        bytes: entry_bytes,
                    });
                } else {
                    let popped = heap.pop().expect("heap non-empty");
                    if entry_bytes > popped.bytes {
                        if !held.try_grow(entry_bytes - popped.bytes)? {
                            return Ok(None);
                        }
                    } else if popped.bytes > entry_bytes {
                        held.shrink(popped.bytes - entry_bytes);
                    }
                    heap.push(LateTopEntry {
                        keys,
                        seq,
                        row_id,
                        orders: Arc::clone(&orders),
                        bytes: entry_bytes,
                    });
                }
            }
        }

        let mut winners = heap.into_vec();
        winners.sort();
        drop(held);
        if winners.len() <= offset {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        let order: Vec<RowId> = winners.into_iter().skip(offset).map(|e| e.row_id).collect();
        let compiled = self.compiled_for(&env, true)?;
        let mut order_held = Reservation::new(env.rc);
        order_held.grow(order.len().saturating_mul(std::mem::size_of::<RowId>()))?;
        Ok(Some(Box::new(LateMaterializeIter {
            plan: self,
            table: t,
            compiled,
            env,
            storage,
            order,
            pos: 0,
            _order_held: order_held,
        })))
    }

    /// Two-phase late materialization for `ORDER BY bm25(...) DESC, <tie_keys...> LIMIT k`.
    ///
    /// Evaluates the BM25 Top-K candidate page (with ties) from the FTS index, keeps all rows
    /// strictly above the k-th cutoff score, resolves the tied cutoff group by fetching only the
    /// tie-breaker sort columns into a bounded heap of size `k - strict.len()`, and then fetches
    /// full payload columns strictly for the `<= k` winning `RowId`s.
    #[allow(clippy::too_many_arguments)]
    fn try_late_fts_top_k_ties<'a>(
        &'a self,
        t: &'a TableSource,
        f: &'a Fts,
        offset: usize,
        k: usize,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        let base_cols = t.columns.len();
        let proj_end = base_cols + t.scan.projs.len();
        let tie_sort = &self.sort[1..];
        let mut tie_slots: Vec<usize> = Vec::new();
        for &(out_pos, _) in tie_sort {
            collect_slots(&self.outputs[out_pos], &mut tie_slots);
        }
        tie_slots.sort_unstable();
        tie_slots.dedup();
        if tie_slots.iter().any(|&s| s >= proj_end) {
            return Ok(None);
        }
        let mut p1_col_slots: Vec<usize> = Vec::new();
        let mut p1_proj_slots: Vec<usize> = Vec::new();
        for &s in &tie_slots {
            if s < base_cols {
                p1_col_slots.push(s);
            } else {
                p1_proj_slots.push(s - base_cols);
            }
        }
        let skipped_cols = base_cols.saturating_sub(p1_col_slots.len());
        let skips_var_col = (0..base_cols)
            .filter(|i| !p1_col_slots.contains(i))
            .any(|i| {
                matches!(
                    t.def.columns[t.columns[i].index()].data_type,
                    DataType::Text | DataType::Json | DataType::Bytes | DataType::Array(_)
                )
            });
        let skips_projs = p1_proj_slots.len() < t.scan.projs.len();
        if !(skips_projs || skipped_cols >= 2 || skips_var_col) {
            return Ok(None);
        }

        let target = t.target(t.projected_cols(), false);
        let (within_top_k, top_k_empty) = if f.non_fts_facts.conjuncts > 0 {
            let indexes = storage.indexes_of(t.table);
            match crate::access::exact_bitmap_filter_rows(
                &f.non_fts_facts,
                &target,
                &indexes,
                &env,
                storage,
            )? {
                Some(Ok(c)) => (Some(c), false),
                Some(Err(())) => (None, true),
                None => (None, false),
            }
        } else {
            (None, false)
        };
        let Some(page) = fts::rank_top_k_page(
            f,
            t.table,
            &t.def,
            within_top_k.as_ref(),
            top_k_empty,
            &env,
            storage,
        )?
        else {
            return Ok(None);
        };

        let mut seen = rizzdb_txn::Candidates::new();
        let mut deduped: Vec<(RowId, f32)> = Vec::with_capacity(page.len());
        for (id, score) in page {
            if seen.insert(id.sequence) {
                deduped.push((id, score));
            }
        }
        if deduped.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }

        let mut winners: Vec<RowId> = Vec::with_capacity(k.min(deduped.len()));
        if deduped.len() <= k {
            winners.extend(deduped.into_iter().map(|(id, _)| id));
        } else {
            let cutoff = deduped[k - 1].1;
            let cutoff_bits = cutoff.to_bits();
            let mut tied_ids: Vec<RowId> = Vec::new();
            for (id, score) in deduped {
                if score.to_bits() == cutoff_bits {
                    tied_ids.push(id);
                } else if score > cutoff {
                    winners.push(id);
                }
            }
            let need = k.saturating_sub(winners.len());
            if need > 0 {
                if tied_ids.len() <= need || (p1_col_slots.is_empty() && p1_proj_slots.is_empty()) {
                    winners.extend(tied_ids.into_iter().take(need));
                } else {
                    tied_ids.sort_unstable();
                    let p1_cols: Vec<ColumnId> =
                        p1_col_slots.iter().map(|&i| t.columns[i]).collect();
                    let p1_projs: Vec<rizzdb_core::JsonPathProj> = p1_proj_slots
                        .iter()
                        .map(|&i| t.scan.projs[i].clone())
                        .collect();
                    let mut slot_map: std::collections::HashMap<usize, usize> =
                        std::collections::HashMap::with_capacity(tie_slots.len());
                    for (compact, &orig) in p1_col_slots.iter().enumerate() {
                        slot_map.insert(orig, compact);
                    }
                    for (j, &proj_i) in p1_proj_slots.iter().enumerate() {
                        slot_map.insert(base_cols + proj_i, p1_cols.len() + j);
                    }
                    let mut p1_sort_exprs: Vec<Arc<CompiledExpr>> =
                        Vec::with_capacity(tie_sort.len());
                    for &(out_pos, _) in tie_sort {
                        let mut e = self.outputs[out_pos].clone();
                        remap_slot_map(&mut e, &slot_map);
                        bind_params(&mut e, Some(env.params))?;
                        let compiled =
                            compile_typed_expr(&e).ok_or_else(|| Error::InvalidQuery {
                                message: "expression outside the evaluator".into(),
                            })?;
                        p1_sort_exprs.push(Arc::new(compiled));
                    }
                    let mut held_ids = Reservation::new(env.rc);
                    held_ids.grow(tied_ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    let p1_batches: Batches<'_> = if p1_projs.is_empty() {
                        crate::storage::rows_by_ids(
                            storage,
                            t.table,
                            &p1_cols,
                            tied_ids,
                            Some(held_ids),
                        )
                    } else {
                        crate::storage::rows_by_ids_with_json(
                            storage,
                            t.table,
                            &p1_cols,
                            &p1_projs,
                            tied_ids,
                            Some(held_ids),
                        )
                    };
                    let orders: Arc<[Order]> = tie_sort.iter().map(|&(_, o)| o).collect();
                    let mut heap: std::collections::BinaryHeap<LateTopEntry> =
                        std::collections::BinaryHeap::with_capacity(need.min(256));
                    let mut held = Reservation::new(env.rc);
                    let mut next_seq = 0u64;
                    for batch in charged(p1_batches, env.rc) {
                        env.rc.check_cancel()?;
                        let Batch { row_ids, columns } = batch?;
                        if row_ids.is_empty() {
                            continue;
                        }
                        let input_rb = if columns.is_empty() {
                            nulls(row_ids.len())
                        } else {
                            ResultBatch::new(columns)
                        };
                        let mut sort_cols: Vec<Column> = Vec::with_capacity(p1_sort_exprs.len());
                        for expr in &p1_sort_exprs {
                            sort_cols.push(eval_column(expr, &input_rb, &env)?);
                        }
                        for (i, &row_id) in row_ids.iter().enumerate() {
                            let seq = next_seq;
                            next_seq += 1;
                            if heap.len() == need {
                                let worst = heap.peek().expect("heap non-empty");
                                let mut better = false;
                                for (col, (w_val, &ord)) in
                                    sort_cols.iter().zip(worst.keys.iter().zip(orders.iter()))
                                {
                                    match cmp_order(&col.get(i), w_val, ord) {
                                        Ordering::Less => {
                                            better = true;
                                            break;
                                        }
                                        Ordering::Greater => break,
                                        Ordering::Equal => {}
                                    }
                                }
                                if !better {
                                    continue;
                                }
                            }
                            let keys: Vec<Value> = sort_cols.iter().map(|c| c.get(i)).collect();
                            let entry_bytes =
                                64usize.saturating_add(keys.iter().map(value_bytes).sum::<usize>());
                            if heap.len() < need {
                                if !held.try_grow(entry_bytes)? {
                                    return Ok(None);
                                }
                                heap.push(LateTopEntry {
                                    keys,
                                    seq,
                                    row_id,
                                    orders: Arc::clone(&orders),
                                    bytes: entry_bytes,
                                });
                            } else {
                                let old_bytes = heap.peek().expect("heap non-empty").bytes;
                                if entry_bytes > old_bytes
                                    && !held.try_grow(entry_bytes - old_bytes)?
                                {
                                    return Ok(None);
                                }
                                let _ = heap.pop();
                                if old_bytes > entry_bytes {
                                    held.shrink(old_bytes - entry_bytes);
                                }
                                heap.push(LateTopEntry {
                                    keys,
                                    seq,
                                    row_id,
                                    orders: Arc::clone(&orders),
                                    bytes: entry_bytes,
                                });
                            }
                        }
                    }
                    winners.extend(heap.into_iter().map(|e| e.row_id));
                }
            }
        }

        if winners.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        winners.sort_unstable();
        let fetch_cols: &[ColumnId] = if t.scan.projs.is_empty() {
            &t.columns
        } else {
            &t.fetch
        };
        let batch = storage.rows_by_id(t.table, &winners, fetch_cols)?;
        self.finish_fts_stop_batches(t, f, vec![batch], offset, k, env, storage)
            .map(Some)
    }

    /// Finishes an FTS `Read::Stop` fast path by decorating only the `<= k` returned rows with
    /// `fts::decorate_batch` (avoiding BM25 scoring of all FTS matches), sorting for ties /
    /// multi-range inputs, and applying `offset` + `limit`.
    #[allow(clippy::too_many_arguments)]
    fn finish_fts_stop_batches<'a>(
        &'a self,
        t: &'a TableSource,
        f: &'a Fts,
        batches: Vec<Batch>,
        offset: usize,
        k: usize,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut decorated = Vec::with_capacity(batches.len());
        for mut b in batches {
            if b.row_ids.is_empty() {
                continue;
            }
            if !t.scan.projs.is_empty() {
                b = crate::storage::project_json(b, t.columns.len(), &t.scan.projs, &t.sources);
            }
            let b = fts::decorate_batch(f, t.table, &t.def, b, &env, storage)?;
            decorated.push(Ok(b));
        }
        let input = Input::Table(charged(Box::new(decorated.into_iter()), env.rc));
        let compiled = self.compiled_for(&env, true)?;
        let rows = Rows {
            visible: self.visible,
            distinct: self.distinct,
            compiled,
            env,
            storage,
            input,
            seen: HashSet::new(),
            held: Reservation::new(env.rc),
            max_batch_bytes: 0,
            spilled: None,
        };
        let sorted = Sorted::new(rows, self, Some(k), storage)?;
        let limit = k.saturating_sub(offset);
        Ok(Box::new(Emit {
            rows: Box::new(sorted),
            skip: offset,
            left: Some(limit),
            types: &self.types[..self.visible],
        }))
    }
}

/// A read of primary-key points that is the whole statement: the filter only pins the
/// single-column key, and the outputs are read columns.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct PointGet {
    points: Points,
    /// The key's type.
    dt: DataType,
    /// The columns the outputs read, each once: the filter is the key, so it reads none.
    read: Vec<ColumnId>,
    /// The position in `read` of each output.
    outputs: Vec<usize>,
}

impl PointGet {
    /// The point read of `t` for `outputs` (columns remapped to read positions), unless a
    /// sort or `DISTINCT` (`ordered`) applies.
    fn of(t: &TableSource, outputs: &[TypedExpr], ordered: bool) -> Option<Self> {
        let def = &t.def;
        if ordered || t.pk.is_none() || def.primary_key.len() != 1 || !t.scan.projs.is_empty() {
            return None;
        }
        let slot = t.slots.iter().position(|c| *c == def.primary_key[0])?;
        let points = t.facts.only_points(slot)?;
        let mut read = Vec::new();
        let outputs = outputs
            .iter()
            .map(|e| match e {
                TypedExpr::Column(b) if b.depth == 0 => {
                    let c = t.columns[b.slot.0];
                    Some(read.iter().position(|r| *r == c).unwrap_or_else(|| {
                        read.push(c);
                        read.len() - 1
                    }))
                }
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(Self {
            points,
            dt: def.columns[def.primary_key[0].index()].data_type,
            read,
            outputs,
        })
    }

    /// The output batch of the rows read, `None` when there is none.
    /// The output row of the read columns' values `row`.
    fn emit_row(&self, row: &[Value], types: &[DataType]) -> Result<ResultBatch> {
        let mut cols = Vec::with_capacity(self.outputs.len());
        for (pos, t) in self.outputs.iter().zip(types) {
            let mut c = Column::with_capacity(*t, 1);
            c.try_push(&row[*pos])
                .map_err(|message| Error::InvalidQuery { message })?;
            cols.push(c);
        }
        Ok(ResultBatch::new(cols))
    }

    fn emit(&self, batch: Batch, types: &[DataType]) -> Result<Option<ResultBatch>> {
        if batch.row_ids.is_empty() {
            return Ok(None);
        }
        let mut input = batch.columns;
        if self.outputs.iter().copied().eq(0..input.len()) {
            // Each column read, once and in order: the batch is the output.
            return input
                .into_iter()
                .zip(types)
                .map(|(c, t)| declared(c, *t))
                .collect::<Result<_>>()
                .map(|cols| Some(ResultBatch::new(cols)));
        }
        let mut cols = Vec::with_capacity(self.outputs.len());
        for (i, (pos, t)) in self.outputs.iter().zip(types).enumerate() {
            // Moved out at its last use, else copied.
            let c = if self.outputs[i + 1..].contains(pos) {
                input[*pos].clone()
            } else {
                std::mem::replace(&mut input[*pos], Column::empty(DataType::Bool))
            };
            cols.push(declared(c, *t)?);
        }
        Ok(Some(ResultBatch::new(cols)))
    }
}

/// The compiled filter and outputs of a plan.
#[derive(Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct Compiled {
    filter: Option<Arc<CompiledExpr>>,
    outputs: Vec<Arc<CompiledExpr>>,
}

impl Compiled {
    /// Compiles with each parameter `NULL`, or `None` when an expression has no compiled form.
    fn new(filter: Option<&TypedExpr>, outputs: &[TypedExpr]) -> Result<Option<Self>> {
        let compile = |e: &TypedExpr| -> Result<Option<Arc<CompiledExpr>>> {
            if has_params(e) {
                let mut e = e.clone();
                bind_params(&mut e, None)?;
                Ok(compile_typed_expr(&e).map(Arc::new))
            } else {
                Ok(compile_typed_expr(e).map(Arc::new))
            }
        };
        let filter = match filter {
            Some(f) => match compile(f)? {
                Some(c) => Some(c),
                None => return Ok(None),
            },
            None => None,
        };
        let mut out = Vec::with_capacity(outputs.len());
        for e in outputs {
            match compile(e)? {
                Some(c) => out.push(c),
                None => return Ok(None),
            }
        }
        Ok(Some(Self {
            filter,
            outputs: out,
        }))
    }
}

fn has_params(e: &TypedExpr) -> bool {
    let mut found = false;
    walk(e, |n| found |= matches!(n, TypedExpr::Param { .. }));
    found
}

/// Replaces each parameter (numbered from 1) by its value, or by `NULL` without `params`.
pub(crate) fn bind_params(e: &mut TypedExpr, params: Option<&[Value]>) -> Result<()> {
    if let TypedExpr::Param { index, ty } = e {
        let v = match params {
            None => Value::Null,
            Some(p) => {
                p.get(index.wrapping_sub(1))
                    .cloned()
                    .ok_or_else(|| Error::InvalidQuery {
                        message: format!("no value for parameter ${index}"),
                    })?
            }
        };
        let ty = match DataType::of_literal(&v) {
            Some(dt) => ExprType::Known(dt),
            None => *ty,
        };
        *e = TypedExpr::Literal(v, ty);
        return Ok(());
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = bind_params(c, params);
        }
    });
    res
}

/// Points column references at their position among the `read` slots.
/// Replaces each scalar JSON-path read of a table column in `e` by a column at slot
/// `base + k`, `k` the read's position in `projs` (added when new).
fn json_projs(
    e: &mut TypedExpr,
    base: usize,
    slots: &[ColumnId],
    projs: &mut Vec<rizzdb_core::JsonPathProj>,
) {
    if let Some((slot, path, target)) = crate::access::json_path(e)
        && let Some(&column) = slots.get(slot)
    {
        let proj = rizzdb_core::JsonPathProj {
            column,
            path,
            target_type: target,
        };
        let k = match projs
            .iter()
            .position(|p| p.column == proj.column && p.path == proj.path && p.target_type == target)
        {
            Some(k) => k,
            None => {
                projs.push(proj);
                projs.len() - 1
            }
        };
        *e = TypedExpr::Column(rizzdb_sql::ColumnBinding {
            scope: rizzdb_sql::ScopeId(0),
            slot: SlotId(base + k),
            depth: 0,
            data_type: target,
        });
        return;
    }
    e.for_each_child_mut(|c| json_projs(c, base, slots, projs));
}

fn remap(e: &mut TypedExpr, read: &[usize]) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
        && let Ok(pos) = read.binary_search(&b.slot.0)
    {
        b.slot = SlotId(pos);
    }
    e.for_each_child_mut(|c| remap(c, read));
}

enum Input<'a> {
    OneRow(bool),
    Table(Batches<'a>),
    Join(Box<crate::join::Joined<'a>>),
    /// Batches of output rows of another plan.
    Derived(Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>),
}

impl Iterator for Input<'_> {
    type Item = Result<ResultBatch>;

    /// The next non-empty batch of the read columns (one `NULL` column when none is read).
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Input::OneRow(left) => std::mem::take(left).then(|| Ok(nulls(1))),
            Input::Join(j) => j.next(),
            Input::Derived(d) => loop {
                match d.next()? {
                    Ok(b) if b.is_empty() => {}
                    other => return Some(other),
                }
            },
            Input::Table(batches) => loop {
                let batch: Batch = match batches.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                let n = batch.row_ids.len();
                if n == 0 {
                    continue;
                }
                if batch.columns.is_empty() {
                    return Some(Ok(nulls(n)));
                }
                return Some(Ok(ResultBatch::new(batch.columns)));
            },
        }
    }
}

/// The rows of a union's arms, one arm after the other.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct UnionRows<'a> {
    arms: &'a [crate::subquery::Statement],
    distinct_arms: usize,
    next: usize,
    current: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    seen: HashSet<Vec<SqlSetKey>>,
    held: Reservation<'a>,
    max_batch_bytes: usize,
    spilled: Option<crate::spill::SpilledDistinctIter<'a>>,
}

/// Evaluates a left-to-right chain of `UNION | INTERSECT | EXCEPT [ALL]` arms via the spilling
/// set-op executor in [`crate::set_op`].
fn open_set_op_rows<'a>(
    arms: &'a [crate::subquery::Statement],
    ops: &'a [(rizzdb_sql::SetOp, bool)],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
    crate::set_op::open_set_op_rows(arms, ops, env, storage)
}

impl Iterator for UnionRows<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sp) = &mut self.spilled {
                match sp.next() {
                    Some(item) => return Some(item),
                    None => {
                        self.spilled = None;
                        continue;
                    }
                }
            }
            if self.current.is_none() {
                let arm = self.arms.get(self.next)?;
                self.next += 1;
                match arm.run(self.env, self.storage) {
                    Ok(rows) => self.current = Some(rows),
                    Err(e) => return Some(Err(e)),
                }
            }
            let batch = match self.current.as_mut().and_then(Iterator::next) {
                Some(Ok(b)) => b,
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    self.current = None;
                    continue;
                }
            };
            if self.next > self.distinct_arms {
                return Some(Ok(batch));
            }
            match self.distinct(batch) {
                Ok(Some(b)) => return Some(Ok(b)),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl UnionRows<'_> {
    fn start_spill(
        &mut self,
        types: Vec<DataType>,
        buffered_batch: Option<(&ResultBatch, usize)>,
    ) -> Result<()> {
        let visible = types.len();
        let emitted_keys = std::mem::take(&mut self.seen);
        self.held.clear();

        // Drain remaining batches of the distinct arms (leaving trailing UNION ALL arms
        // intact for normal streaming once `spilled` finishes).
        let arms = self.arms;
        let distinct_arms = self.distinct_arms;
        let env = self.env;
        let storage = self.storage;
        let next_arm = &mut self.next;
        let current_arm = &mut self.current;
        let mut remaining = std::iter::from_fn(|| {
            loop {
                if current_arm.is_none() {
                    if *next_arm >= distinct_arms {
                        return None;
                    }
                    let arm = &arms[*next_arm];
                    *next_arm += 1;
                    match arm.run(env, storage) {
                        Ok(rows) => *current_arm = Some(rows),
                        Err(e) => return Some(Err(e)),
                    }
                }
                match current_arm.as_mut().and_then(Iterator::next) {
                    Some(item) => return Some(item),
                    None => *current_arm = None,
                }
            }
        });
        let sp = crate::spill::SpilledDistinctIter::new(
            visible,
            types,
            emitted_keys,
            buffered_batch,
            &mut remaining,
            self.env.rc,
            self.storage,
        )?;
        self.spilled = Some(sp);
        Ok(())
    }

    /// The rows of `batch` not seen before, spilling to partitioned hash distinct if `seen`
    /// exceeds the query memory budget.
    fn distinct(&mut self, batch: ResultBatch) -> Result<Option<ResultBatch>> {
        self.max_batch_bytes = self
            .max_batch_bytes
            .max(columns_bytes(batch.columns(), batch.len()));
        let mut new = Vec::new();
        for i in 0..batch.len() {
            let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
            let key: Vec<SqlSetKey> = row.iter().cloned().map(SqlSetKey).collect();
            if self.seen.contains(&key) {
                continue;
            }
            let bytes = row_bytes(&row);
            if self.held.try_grow(bytes)? {
                self.seen.insert(key);
                new.push(i);
                continue;
            }
            if !self.seen.is_empty() && self.storage.create_spill_file().is_some() {
                let types: Vec<DataType> = batch.columns().iter().map(Column::data_type).collect();
                self.start_spill(types, Some((&batch, i)))?;
                break;
            }
            self.held.grow(bytes)?;
            self.seen.insert(key);
            new.push(i);
        }
        if self.spilled.is_none()
            && !self.seen.is_empty()
            && self.storage.create_spill_file().is_some()
            && self.env.rc.remaining_bytes().is_some_and(|rem| {
                rem < self
                    .max_batch_bytes
                    .max(self.env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            let types: Vec<DataType> = batch.columns().iter().map(Column::data_type).collect();
            self.start_spill(types, None)?;
        }
        Ok(match new.len() {
            0 => None,
            n if n == batch.len() => Some(batch),
            _ => Some(ResultBatch::new(
                batch.columns().iter().map(|c| c.gather(&new)).collect(),
            )),
        })
    }
}

fn nulls(n: usize) -> ResultBatch {
    let mut c = Column::with_capacity(DataType::Bool, n);
    for _ in 0..n {
        c.push_null();
    }
    ResultBatch::new(vec![c])
}

/// Filtered and projected batches, distinct when the plan asks, in input order.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct Rows<'a> {
    visible: usize,
    distinct: bool,
    compiled: Arc<Compiled>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    input: Input<'a>,
    seen: HashSet<Vec<SqlSetKey>>,
    held: Reservation<'a>,
    max_batch_bytes: usize,
    spilled: Option<crate::spill::SpilledDistinctIter<'a>>,
}

impl Iterator for Rows<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sp) = &mut self.spilled {
                return sp.next();
            }
            let input = match self.input.next()? {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            match self.project(input) {
                Ok(None) => {}
                Ok(Some(b)) => return Some(Ok(b)),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl Rows<'_> {
    fn start_spill(
        &mut self,
        types: Vec<DataType>,
        buffered_batch: Option<(&ResultBatch, usize)>,
    ) -> Result<()> {
        let emitted_keys = std::mem::take(&mut self.seen);
        self.held.clear();

        let compiled = Arc::clone(&self.compiled);
        let env = self.env;
        let input_iter = &mut self.input;
        let mut remaining = std::iter::from_fn(|| {
            loop {
                let raw = match input_iter.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                if let Err(e) = env.rc.check_cancel() {
                    return Some(Err(e));
                }
                let filtered = match compiled.filter.as_deref() {
                    Some(f) => match filter_batch(raw, f, &env) {
                        Ok(Some(b)) => b,
                        Ok(None) => continue,
                        Err(e) => return Some(Err(e)),
                    },
                    None => raw,
                };
                return Some(project(&compiled, filtered, &env));
            }
        });
        let sp = crate::spill::SpilledDistinctIter::new(
            self.visible,
            types,
            emitted_keys,
            buffered_batch,
            &mut remaining,
            self.env.rc,
            self.storage,
        )?;
        self.spilled = Some(sp);
        Ok(())
    }

    fn project(&mut self, input: ResultBatch) -> Result<Option<ResultBatch>> {
        self.env.rc.check_cancel()?;
        self.max_batch_bytes = self
            .max_batch_bytes
            .max(columns_bytes(input.columns(), input.len()));
        let c = &*self.compiled;
        let batch = match c.filter.as_deref() {
            Some(f) => match filter_batch(input, f, &self.env)? {
                Some(b) => b,
                None => return Ok(None),
            },
            None => input,
        };
        let out = project(c, batch, &self.env)?;
        if !self.distinct {
            return Ok(Some(out));
        }
        let mut new = Vec::new();
        for i in 0..out.len() {
            let row: Vec<Value> = out.columns()[..self.visible]
                .iter()
                .map(|c| c.get(i))
                .collect();
            let key: Vec<SqlSetKey> = row.iter().cloned().map(SqlSetKey).collect();
            if self.seen.contains(&key) {
                continue;
            }
            let bytes = row_bytes(&row);
            if self.held.try_grow(bytes)? {
                self.seen.insert(key);
                new.push(i);
                continue;
            }
            if !self.seen.is_empty() && self.storage.create_spill_file().is_some() {
                let types: Vec<DataType> = out.columns().iter().map(Column::data_type).collect();
                self.start_spill(types, Some((&out, i)))?;
                break;
            }
            self.held.grow(bytes)?;
            self.seen.insert(key);
            new.push(i);
        }
        if self.spilled.is_none()
            && !self.seen.is_empty()
            && self.storage.create_spill_file().is_some()
            && self.env.rc.remaining_bytes().is_some_and(|rem| {
                rem < self
                    .max_batch_bytes
                    .max(self.env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            let types: Vec<DataType> = out.columns().iter().map(Column::data_type).collect();
            self.start_spill(types, None)?;
        }
        Ok(match new.len() {
            0 => None,
            n if n == out.len() => Some(out),
            _ => Some(ResultBatch::new(
                out.columns().iter().map(|c| c.gather(&new)).collect(),
            )),
        })
    }
}

/// The compiled outputs `c` of the input rows `batch`.
fn project(c: &Compiled, batch: ResultBatch, env: &Env<'_>) -> Result<ResultBatch> {
    let mut cols = Vec::with_capacity(c.outputs.len());
    for e in &c.outputs {
        cols.push(match &**e {
            // Taken from the input below.
            CompiledExpr::Col { dt, .. } => Column::empty(*dt),
            e => eval_column(e, &batch, env)?,
        });
    }
    // A column the outputs name is moved out of the input at its last use, else copied.
    let mut input = batch.into_columns();
    for (i, e) in c.outputs.iter().enumerate() {
        if let CompiledExpr::Col { idx, .. } = &**e {
            let later = c.outputs[i + 1..]
                .iter()
                .any(|l| matches!(&**l, CompiledExpr::Col { idx: j, .. } if j == idx));
            cols[i] = if later {
                input[*idx].clone()
            } else {
                std::mem::replace(&mut input[*idx], Column::empty(DataType::Bool))
            };
        }
    }
    Ok(ResultBatch::new(cols))
}

fn row_bytes(row: &[Value]) -> usize {
    row.iter().map(value_bytes).sum::<usize>() + 24
}

/// Every row of its input, sorted by the plan's keys (a stable sort keeps input order among
/// equal keys, spilling sorted runs to disk when exceeding the memory budget; ADR-0080), in
/// batches of the visible columns.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct Sorted<'a> {
    rows: crate::spill::SortedRowIter<'a>,
    types: Vec<DataType>,
}

impl<'a> Sorted<'a> {
    fn new(
        input: Rows<'a>,
        plan: &'a SelectPlan,
        keep: Option<usize>,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let rc = input.env.rc;
        let mut sorter = crate::spill::RunSorter::new_bounded(plan.sort.clone(), keep, rc, storage);
        let mut types = Vec::new();
        let mut max_batch_bytes = 0usize;
        for batch in input {
            let batch = batch?;
            max_batch_bytes = max_batch_bytes.max(columns_bytes(batch.columns(), batch.len()));
            if types.is_empty() {
                types = batch.columns()[..plan.visible]
                    .iter()
                    .map(Column::data_type)
                    .collect();
            }
            sorter.push_batch(&batch)?;
            drop(batch);
            sorter.ensure_headroom(
                max_batch_bytes
                    .saturating_mul(3)
                    .max(rc.scan_batch_headroom().saturating_mul(2))
                    .saturating_add(64 * 1024),
            )?;
        }
        let rows = sorter.finish()?;
        Ok(Self { rows, types })
    }
}

impl Iterator for Sorted<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut cols: Vec<Column> = self
            .types
            .iter()
            .map(|t| Column::with_capacity(*t, 16))
            .collect();
        let mut count = 0usize;
        let mut batch_bytes = 0usize;
        while count < OUT_BATCH_ROWS && batch_bytes < crate::spill::OUT_BATCH_BYTES {
            match self.rows.next() {
                Some(Ok(r)) => {
                    for (c, v) in cols.iter_mut().zip(&r) {
                        batch_bytes =
                            batch_bytes.saturating_add(rizzdb_core::query_memory::value_bytes(v));
                        c.push(v);
                    }
                    count += 1;
                }
                Some(Err(e)) => return Some(Err(e)),
                None => break,
            }
        }
        if count == 0 {
            return None;
        }
        Some(Ok(ResultBatch::new(cols)))
    }
}

/// The order of two values of one sort key: `NULL` by the key's `NULLS` placement, others
/// by SQL comparison.
pub(crate) fn cmp_order(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) if order.nulls_first() => Ordering::Less,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) if order.nulls_first() => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (x, y) => {
            let ord = x.sql_cmp_mixed(y).ok().flatten().unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
    }
}

/// The visible columns, in their declared types, of the rows after the offset, up to the
/// limit.
struct Emit<'a> {
    rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    skip: usize,
    left: Option<usize>,
    types: &'a [DataType],
}

impl Iterator for Emit<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.left == Some(0) {
                return None;
            }
            let batch = match self.rows.next()? {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            let n = batch.len();
            let from = self.skip.min(n);
            self.skip -= from;
            let to = match &mut self.left {
                Some(left) => {
                    let to = n.min(from + *left);
                    *left -= to - from;
                    to
                }
                None => n,
            };
            if from == to {
                continue;
            }
            let keep: Option<Vec<usize>> = (from > 0 || to < n).then(|| (from..to).collect());
            let mut cols = Vec::with_capacity(self.types.len());
            for (c, t) in batch.into_columns().into_iter().zip(self.types) {
                let c = match &keep {
                    Some(k) => c.gather(k),
                    None => c,
                };
                match declared(c, *t) {
                    Ok(c) => cols.push(c),
                    Err(e) => return Some(Err(e)),
                }
            }
            return Some(Ok(ResultBatch::new(cols)));
        }
    }
}

/// `c` as a column of type `t`.
fn declared(c: Column, t: DataType) -> Result<Column> {
    if c.data_type() == t {
        return Ok(c);
    }
    let mut out = Column::with_capacity(t, c.len());
    for i in 0..c.len() {
        out.try_push(&c.get(i))
            .map_err(|message| Error::InvalidQuery { message })?;
    }
    Ok(out)
}

/// The batches of an ordered read of `t` that keeps the rows `filter` holds for, one per
/// range of `ranges` (of the primary key, or of ordered index `index`).
#[allow(clippy::too_many_arguments)]
fn stop_read(
    t: &TableSource,
    index: rizzdb_core::IndexId,
    ranges: &[rizzdb_core::KeyRange],
    stop: &crate::access::Stop,
    columns: &[ColumnId],
    filter: Option<&TypedExpr>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<Batch>>> {
    // The columns the filter reads, at their positions among `t.columns` and then the scan's
    // JSON-path reads.
    let base = t.columns.len();
    let mut used = vec![false; base + t.scan.projs.len()];
    if let Some(filter) = filter {
        walk(filter, |n| {
            if let TypedExpr::Column(b) = n
                && b.depth == 0
                && let Some(u) = used.get_mut(b.slot.0)
            {
                *u = true;
            }
        });
    }
    let mut predicate_columns: Vec<ColumnId> = t
        .columns
        .iter()
        .zip(&used)
        .filter(|(_, u)| **u)
        .map(|(c, _)| *c)
        .collect();
    for (p, _) in t.scan.projs.iter().zip(&used[base..]).filter(|(_, u)| **u) {
        if !predicate_columns.contains(&p.column) {
            predicate_columns.push(p.column);
        }
    }
    let fallback_safe = filter.is_some()
        || ranges.iter().all(|r| {
            matches!(r.lower, std::ops::Bound::Unbounded)
                && matches!(r.upper, std::ops::Bound::Unbounded)
        });
    let max_walk = if !fallback_safe {
        None
    } else {
        match &stop.prefilter {
            Some(crate::access::Prefilter::Rows(set, _, _)) => Some(
                usize::try_from(set.len())
                    .unwrap_or(usize::MAX)
                    .saturating_mul(2)
                    .max(65_536),
            ),
            Some(crate::access::Prefilter::Bitmap(..)) => {
                Some(stop.n.saturating_mul(64).max(65_536))
            }
            None => Some(stop.n.saturating_mul(32).max(4_096)),
        }
    };
    let cut = crate::storage::Cut {
        reverse: stop.reverse,
        n: stop.n,
        tie: stop.tie.clone(),
        prefilter: stop.prefilter.as_ref().map(|p| match p {
            crate::access::Prefilter::Bitmap(s, _) => rizzdb_txn::Prefilter::Bitmap(s),
            crate::access::Prefilter::Rows(set, _, _) => rizzdb_txn::Prefilter::Rows(set),
        }),
        exact: matches!(
            stop.prefilter,
            Some(
                crate::access::Prefilter::Bitmap(_, true)
                    | crate::access::Prefilter::Rows(_, _, true)
            )
        ),
        max_walk,
    };
    let failed = std::cell::Cell::new(None);
    let mut values = vec![Value::Null; used.len()];
    let mut predicate = |row: &rizzdb_core::Row| {
        let Some(filter) = filter else {
            return true;
        };
        // After an error (a cancel among them), every row passes: the read reaches its count
        // and ends, and the error is returned in place of its rows.
        if let Some(e) = failed.take() {
            failed.set(Some(e));
            return true;
        }
        for (i, c) in t.columns.iter().enumerate() {
            if used[i] {
                values[i] = row.slot(&t.def, *c).clone();
            }
        }
        for (k, p) in t.scan.projs.iter().enumerate() {
            if used[base + k] {
                values[base + k] = p.eval(row.slot(&t.def, p.column)).unwrap_or(Value::Null);
            }
        }
        match crate::expr::eval_row(filter, &values, &[], env) {
            Ok(v) => matches!(v, Value::Bool(true)),
            Err(e) => {
                failed.set(Some(e));
                true
            }
        }
    };
    let mut out = Vec::with_capacity(ranges.len());
    for range in ranges {
        env.rc.check_cancel()?;
        if range.is_empty() {
            continue;
        }
        let Some(batch) = storage.ordered_filter_limit(
            t.table,
            index,
            range,
            &cut,
            &predicate_columns,
            columns,
            &mut predicate,
        )?
        else {
            if let Some(e) = failed.take() {
                return Err(e);
            }
            return Ok(None);
        };
        if let Some(e) = failed.take() {
            return Err(e);
        }
        out.push(batch);
    }
    Ok(Some(out))
}

/// `batches`, each charged to `rc`'s memory pool while it is handed out: a read whose batch
/// does not fit fails, though the filter may keep none of its rows.
fn charged<'a>(batches: Batches<'a>, rc: &'a dyn rizzdb_core::ctx::Resources) -> Batches<'a> {
    Box::new(batches.map(move |b| {
        let b = b?;
        let bytes = rizzdb_core::query_memory::batch_bytes(&b);
        let rows = b.len();
        if rows > 0 {
            // A dictionary-encoded run batch omits `VALUE_OVERHEAD` per row, while a later
            // memtable batch of the same table uses plain `Text`; include that expansion in the
            // headroom estimate so blocking operators spill before switching sources.
            let dict_cols = b
                .columns
                .iter()
                .filter(|c| matches!(c.data(), rizzdb_core::ColumnVec::Dict(_)))
                .count();
            let worst = bytes.saturating_add(
                rows.saturating_mul(dict_cols)
                    .saturating_mul(rizzdb_core::query_memory::VALUE_OVERHEAD + 32),
            );
            let full = worst.saturating_mul(1024).div_ceil(rows).max(worst);
            rc.observe_scan_batch(full);
        }
        Reservation::new(rc).grow(bytes)?;
        Ok(b)
    }))
}

/// Iterator over materialized `SELECT ... FOR UPDATE/SHARE` or late-materialized Top-N batches
/// that keeps its `QueryMemoryPool` reservation alive until the batches are consumed.
struct HeldLockingBatches<'a> {
    rows: std::vec::IntoIter<ResultBatch>,
    _held: Reservation<'a>,
}

impl Iterator for HeldLockingBatches<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(Ok)
    }
}

/// Bounded max-heap entry for two-phase Top-N late materialization: compares by `(keys, seq)`
/// using [`cmp_order`], so `BinaryHeap::peek` holds the worst row currently in the top `k`.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct LateTopEntry {
    keys: Vec<Value>,
    seq: u64,
    row_id: RowId,
    orders: Arc<[Order]>,
    bytes: usize,
}

impl PartialEq for LateTopEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for LateTopEntry {}

impl PartialOrd for LateTopEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LateTopEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((a, b), &ord) in self.keys.iter().zip(&other.keys).zip(self.orders.iter()) {
            let c = cmp_order(a, b, ord);
            if c != Ordering::Equal {
                return c;
            }
        }
        self.seq.cmp(&other.seq)
    }
}

/// Reorders a `RowId`-sorted `Batch` into the exact sequence of `order`.
fn in_order_batch(batch: Batch, order: &[RowId]) -> Batch {
    let at: std::collections::HashMap<RowId, usize> = batch
        .row_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i))
        .collect();
    let rows: Vec<usize> = order.iter().filter_map(|id| at.get(id).copied()).collect();
    Batch {
        row_ids: rows.iter().map(|&r| batch.row_ids[r]).collect(),
        columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
    }
}

/// Remaps depth-0 input column slots in `e` according to `slot_map` (for Phase-1 projection).
fn remap_slot_map(e: &mut TypedExpr, slot_map: &std::collections::HashMap<usize, usize>) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
        && let Some(&mapped) = slot_map.get(&b.slot.0)
    {
        b.slot = SlotId(mapped);
    }
    e.for_each_child_mut(|c| remap_slot_map(c, slot_map));
}

/// Phase-2 streaming iterator for two-phase Top-N late materialization: fetches full columns,
/// JSON projections, and FTS columns in bounded `RowId` chunks (`LATE_FETCH_CHUNK`) so wide-row
/// high-`LIMIT` queries stay within tight query memory budgets.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct LateMaterializeIter<'a> {
    plan: &'a SelectPlan,
    table: &'a TableSource,
    compiled: Arc<Compiled>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    order: Vec<RowId>,
    pos: usize,
    _order_held: Reservation<'a>,
}

impl Iterator for LateMaterializeIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        const LATE_FETCH_CHUNK: usize = 256;
        while self.pos < self.order.len() {
            let end = (self.pos + LATE_FETCH_CHUNK).min(self.order.len());
            let chunk_order = &self.order[self.pos..end];
            self.pos = end;
            let res: Result<Option<ResultBatch>> = (|| {
                self.env.rc.check_cancel()?;
                let mut sorted_ids = chunk_order.to_vec();
                sorted_ids.sort_unstable();
                let t = self.table;
                let fetched = if t.scan.projs.is_empty() {
                    self.storage.rows_by_id(t.table, &sorted_ids, &t.columns)?
                } else {
                    self.storage.rows_by_id_with_json(
                        t.table,
                        &sorted_ids,
                        &t.columns,
                        &t.scan.projs,
                    )?
                };
                let mut batch = in_order_batch(fetched, chunk_order);
                if let Some(f) = &t.fts {
                    batch =
                        fts::decorate_batch(f, t.table, &t.def, batch, &self.env, self.storage)?;
                }
                if batch.row_ids.is_empty() {
                    return Ok(None);
                }
                let input_rb = if batch.columns.is_empty() {
                    nulls(batch.row_ids.len())
                } else {
                    ResultBatch::new(batch.columns)
                };
                let proj = project(&self.compiled, input_rb, &self.env)?;
                let mut cols = proj.into_columns();
                cols.truncate(self.plan.visible);
                let mut out_cols = Vec::with_capacity(self.plan.visible.min(cols.len()));
                for (c, &dt) in cols.into_iter().zip(&self.plan.types[..self.plan.visible]) {
                    out_cols.push(declared(c, dt)?);
                }
                let out_rb = ResultBatch::new(out_cols);
                Reservation::new(self.env.rc)
                    .grow(columns_bytes(out_rb.columns(), out_rb.len()))?;
                Ok(Some(out_rb))
            })();
            match res {
                Ok(Some(rb)) => return Some(Ok(rb)),
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
        None
    }
}
