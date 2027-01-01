//! A `SELECT` over at most one base table: its plan (source with an access path, filter,
//! projection, distinct, sort, offset and limit) and the pipeline that runs it (ADR-0078).

use rizzdb_core::FoldSet;
use std::cmp::Ordering;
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

mod exec;
mod fast_paths;
mod iter;
mod unique_on;
mod with_ties;

pub(crate) use iter::*;
use unique_on::UniqueOnIter;
use with_ties::{WithTiesIter, capture_sort_key, sort_keys_equal};

/// Rows handed out per output batch of a blocking operator.
pub(crate) const OUT_BATCH_ROWS: usize = 1024;

/// A planned single-table `SELECT`.
#[derive(Clone, Debug)]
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
    /// Output positions (`0..outputs.len()`) compared by [`UniqueOnIter`] for `DISTINCT ON`.
    distinct_on: Vec<usize>,
    offset: Count,
    limit: Option<Count>,
    /// Whether `FETCH FIRST ... WITH TIES` was specified.
    fetch_with_ties: bool,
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
pub(super) enum Count {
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
pub(crate) struct Union {
    arms: Vec<crate::subquery::Statement>,
    /// Set operator and `ALL` flag for each arm after the first (`ops.len() + 1 == arms.len()`).
    ops: Vec<(rizzdb_sql::SetOp, bool)>,
    /// When every op is `Union`, how many arms from the first are made distinct together.
    distinct_arms: usize,
}

#[derive(Clone, Debug)]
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
    /// When `true`, appends `Column::Int64(row_ids)` after `columns` for joined DML row tracking.
    pub(super) emit_row_id: bool,
}

impl TableSource {
    /// Total projected columns read from storage: table columns plus shredded JSON subcolumns
    /// (plus the trailing `RowId` column when `emit_row_id` is set).
    pub(super) fn projected_cols(&self) -> usize {
        self.columns.len() + self.scan.projs.len() + usize::from(self.emit_row_id)
    }

    /// Builds a planner [`Target`] for this table. Shredded JSON projections (`scan.projs`) are
    /// gathered directly by both `TableColumnsScan` and columnar `multi_get`/`bitmap_scan`.
    pub(super) fn target(&self, read_cols: usize, filters: bool) -> Target<'_> {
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
    pub(super) fn scan_answers(&self, env: &Env<'_>, storage: &dyn Storage) -> bool {
        self.scanned_exact
            && (self.params.is_empty()
                || self.scan_number.is_some_and(|i| i < env.scans.len())
                    && crate::access::param_ranges_apply(&self.params, env))
            && storage.scan_filters_rows(self.table)
    }

    /// The filters a table scan applies under `env`: with the parameter ranges where `env`
    /// holds the statement's parameters.
    pub(super) fn scan_filters<'a>(&'a self, env: &'a Env<'_>) -> &'a crate::storage::ScanFilters {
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
pub(super) fn plan_union(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let mut first = s.clone();
    first.unions.clear();
    first.order_by.clear();
    if !first.distinct_on.is_empty() {
        for t in &first.distinct_on {
            first.order_by.push(rizzdb_sql::BoundOrderItem {
                target: t.clone(),
                order: Order::AscNullsLast,
            });
        }
    }
    (
        first.limit,
        first.offset,
        first.limit_expr,
        first.offset_expr,
        first.fetch_with_ties,
    ) = (None, None, None, None, false);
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
    shape.distinct_on.clear();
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
pub(super) fn plan_aggregate(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<SelectPlan> {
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

pub(super) fn has_fts_any(exprs: &[&TypedExpr]) -> bool {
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
    if let Some(BoundFrom::Table {
        def,
        emit_row_id: false,
        ..
    }) = &s.from
    {
        let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        for e in outputs.iter_mut().chain(filter.iter_mut()) {
            json_projs(e, slots.len(), &slots, &mut projs);
        }
    }
    let has_fts = outputs.iter().chain(filter.iter()).any(has_fts);
    let mut calls = Vec::new();
    if has_fts {
        let Some(BoundFrom::Table {
            def, emit_row_id, ..
        }) = &s.from
        else {
            return None;
        };
        let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        let fts_base = slots.len() + usize::from(*emit_row_id) + projs.len();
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
        Some(BoundFrom::Table {
            table_id,
            def,
            emit_row_id,
            ..
        }) => {
            let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
            let base = slots.len();
            let mut read = Vec::new();
            for e in &outputs {
                collect_slots(e, &mut read);
            }
            // Outputs that read no column (a count) need no read once the read answers the
            // filter, unless an output references a lazy InitPlan that must fire on live rows.
            let outputs_read =
                !read.is_empty() || outputs.iter().any(crate::subquery::has_init_plan);
            if let Some(e) = &filter {
                collect_slots(e, &mut read);
            }
            read.sort_unstable();
            read.dedup();
            let emit_row_id_col = *emit_row_id && read.contains(&base);
            let order: Option<Vec<(usize, Order)>> = sort
                .iter()
                .map(|(pos, o)| match &outputs[*pos] {
                    TypedExpr::Column(b) if b.depth == 0 && b.slot.0 < base => Some((b.slot.0, *o)),
                    _ => None,
                })
                .collect();
            let order_exprs: Vec<(TypedExpr, Order)> = sort
                .iter()
                .map(|(pos, o)| (outputs[*pos].clone(), *o))
                .collect();
            let limited = !s.distinct
                && s.distinct_on.is_empty()
                && !s.fetch_with_ties
                && (s.limit.is_some() || s.limit_expr.is_some());
            let facts = Facts::new(s.filter.as_ref(), order.clone(), order_exprs, limited);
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
            let fts_base = base + usize::from(*emit_row_id) + projs.len();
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
                emit_row_id: emit_row_id_col,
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
        Source::Table(t) if t.fts.is_none() && !t.emit_row_id => PointGet::of(
            t,
            &outputs,
            s.distinct || !s.distinct_on.is_empty() || s.fetch_with_ties || !sort.is_empty(),
        ),
        _ => None,
    }
    .filter(|_| matches!(s.offset, None | Some(0)) && s.offset_expr.is_none())
    .filter(|_| s.limit.is_none() && s.limit_expr.is_none());
    finish(source, s, columns, filter, outputs, sort, point)
}

/// Plans `s`, whose `FROM` joins tables: the join produces the columns the outputs read.
pub(super) fn plan_join(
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
            if !order.is_empty()
                && !s.distinct
                && s.distinct_on.is_empty()
                && !s.fetch_with_ties
                && s.offset_expr.is_none() =>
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
    let mut distinct_on = Vec::with_capacity(s.distinct_on.len());
    for target in &s.distinct_on {
        let pos = match target {
            BoundOrderTarget::OutputSlot(slot) => slot.0,
            BoundOrderTarget::Expr(_) => {
                let idx = s.order_by.iter().position(|o| o.target == *target)?;
                sort.get(idx)?.0
            }
        };
        distinct_on.push(pos);
    }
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
        distinct_on,
        offset: count(s.offset, &s.offset_expr).unwrap_or(Count::Const(0)),
        limit: count(s.limit, &s.limit_expr),
        fetch_with_ties: s.fetch_with_ties,
        locking: s.locking.clone(),
    })
}

/// The full-text read of `s`, whose calls `calls` are the columns from slot `fts_base` of the
/// rewritten `filter` and `outputs`.
#[allow(clippy::too_many_arguments)]
pub(super) fn fts_of(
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
    let non_fts_facts = Facts::new(non_fts_orig_expr.as_ref(), order, Vec::new(), limited);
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
                && s.distinct_on.is_empty()
                && !s.fetch_with_ties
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

pub(super) fn split_and<'e>(e: &'e TypedExpr, out: &mut Vec<&'e TypedExpr>) {
    if let TypedExpr::And(a, b) = e {
        split_and(a, out);
        split_and(b, out);
    } else {
        out.push(e);
    }
}

pub(super) fn has_fts(e: &TypedExpr) -> bool {
    let mut found = false;
    walk(e, |n| {
        found |= matches!(n, TypedExpr::Func { name, .. } if fts::is_fts(name));
    });
    found
}

pub(super) fn expr_type(e: &TypedExpr) -> DataType {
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
        | TypedExpr::RowInSubquery { .. }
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

pub(super) fn collect_slots(e: &TypedExpr, out: &mut Vec<usize>) {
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
            && names.iter().any(|cand| name.eq_ignore_ascii_case(cand))
        {
            found = true;
        }
    });
    found
}
