//! The old engine's vectorized single-table scan driver over the shared columnar evaluator
//! (`rizzdb_exec::vector`).

use rizzdb_core::profile::{self, Phase};
use rizzdb_core::{Column, DataType, Result, ResultBatch, Value};
pub(super) use rizzdb_exec::vector::{CompiledExpr, compile_typed_expr};

use crate::ResultSet;
use crate::reader::Reader;

/// [`rizzdb_exec::vector::eval_column`] under the statement's budget and catalog functions.
pub(super) fn eval_column(expr: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    super::expr_eval::with_env(|env| rizzdb_exec::vector::eval_column(expr, batch, env))
}

/// [`rizzdb_exec::vector::filter_batch`] under the statement's budget and catalog functions.
pub(super) fn filter_batch(batch: ResultBatch, pred: &CompiledExpr) -> Result<Option<ResultBatch>> {
    super::expr_eval::with_env(|env| rizzdb_exec::vector::filter_batch(batch, pred, env))
}

/// An `ORDER BY` key: an output column (as the binder resolved it) or an expression over the
/// scan's input.
enum OrderKey {
    Out(usize),
    Expr(CompiledExpr),
}

struct CompiledVecScan {
    plan: super::PlainPlan,
    compiled_filter: Option<CompiledExpr>,
    compiled_items: Vec<CompiledExpr>,
    out_meta: Vec<(String, DataType)>,
    /// `Some` when `ORDER BY` / `DISTINCT` / `LIMIT` / `OFFSET` run after the scan.
    post_ops: Option<Vec<OrderKey>>,
}

/// Compiles a single-table, non-aggregate `select` from its one bound statement: the `WHERE`
/// conjuncts the plain plan evaluates and the columns the rest reads lower to the scan's
/// [`LogicalPlan`] (with `ORDER BY` and `LIMIT` when every key is a column and nothing filters
/// after the scan); the remaining conjuncts, the items and the other sort keys compile over the
/// scanned columns. `None` when something does not compile (the row interpreter runs it).
fn compile_vec_scan(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
) -> Option<CompiledVecScan> {
    use rizzdb_sql::{BoundFrom, BoundOrderTarget, TypedExpr};
    if !bound.joins.is_empty()
        || !bound.unions.is_empty()
        || !bound.ctes.is_empty()
        || !bound.group_by.is_empty()
        || bound.having.is_some()
        || !bound.outer_refs.is_empty()
    {
        return None;
    }
    let Some(BoundFrom::Table { table_id, def, .. }) = &bound.from else {
        return None;
    };
    // The conjuncts the plan filters by, and those evaluated after the scan.
    let mut conjuncts = Vec::new();
    if let Some(f) = &bound.filter {
        typed_conjuncts(f, &mut conjuncts);
    }
    let mut pushed = Vec::new();
    let mut post = Vec::new();
    for c in conjuncts {
        match rizzdb_sql::lower_table_predicate(c, def) {
            Ok(p) => pushed.push(p),
            Err(_) => post.push(c),
        }
    }
    // Sort keys over one input column each, when the plan can sort.
    let key_slot = |t: &BoundOrderTarget| match t {
        BoundOrderTarget::OutputSlot(s) => typed_input_slot(&bound.projections.get(s.0)?.expr),
        BoundOrderTarget::Expr(e) => typed_input_slot(e),
    };
    let plan_orders = post.is_empty()
        && !bound.distinct
        && (!bound.order_by.is_empty() || bound.limit.is_some() || bound.offset.is_some())
        && bound
            .order_by
            .iter()
            .all(|o| key_slot(&o.target).is_some_and(|(_, dt)| dt.is_orderable()));
    let post_keys = !plan_orders && !bound.order_by.is_empty();
    // The scanned columns: every input column read after the scan.
    let width = bound.input_scope.entries.len();
    let mut kept: Vec<usize> = if bound.wildcard {
        (0..width).collect()
    } else {
        let mut slots = Vec::new();
        for p in &bound.projections {
            typed_input_slots(&p.expr, &mut slots);
        }
        for c in &post {
            typed_input_slots(c, &mut slots);
        }
        for o in &bound.order_by {
            if let BoundOrderTarget::Expr(e) = &o.target {
                typed_input_slots(e, &mut slots);
            }
        }
        slots.sort_unstable();
        slots.dedup();
        slots
    };
    if kept.is_empty() {
        // A constant select list still reads one column to keep the row count.
        kept.push(0);
    }
    let live: Vec<(rizzdb_core::ColumnId, &rizzdb_core::ColumnDef)> = def.live_columns().collect();
    let base_schema: Vec<(String, DataType)> = kept
        .iter()
        .map(|&s| live.get(s).map(|(_, c)| (c.name.clone(), c.data_type)))
        .collect::<Option<_>>()?;
    let mut logical = rizzdb_sql::LogicalPlan::TableScan {
        table: *table_id,
        def: def.clone(),
        projection: None,
        filters: Vec::new(),
        force: None,
    };
    if let Some(predicate) = rizzdb_sql::combine_conjuncts(pushed.into_iter().collect()) {
        logical = rizzdb_sql::LogicalPlan::Filter {
            predicate,
            input: Box::new(logical),
        };
    }
    logical = rizzdb_sql::LogicalPlan::Project {
        columns: kept.iter().map(|&s| live[s].0).collect(),
        schema: base_schema.clone(),
        input: Box::new(logical),
    };
    let (offset, limit) = if plan_orders {
        let keys = bound
            .order_by
            .iter()
            .map(|o| {
                let (slot, _) = key_slot(&o.target)?;
                Some((kept.iter().position(|&k| k == slot)?, o.order))
            })
            .collect::<Option<Vec<_>>>()?;
        if !keys.is_empty() {
            logical = rizzdb_sql::LogicalPlan::Sort {
                keys,
                input: Box::new(logical),
            };
        }
        if let Some(count) = bound.limit {
            logical = rizzdb_sql::LogicalPlan::Limit {
                count: count.saturating_add(bound.offset.unwrap_or(0)),
                input: Box::new(logical),
            };
        }
        (bound.offset.unwrap_or(0), bound.limit)
    } else {
        (0, None)
    };
    // Input slots read after the scan become positions among the scanned columns.
    let over_scan = |e: &TypedExpr| -> Option<CompiledExpr> {
        let mut e = e.clone();
        let mut ok = true;
        remap_input_slots(&mut e, &kept, &mut ok);
        if ok { compile_typed_expr(&e) } else { None }
    };
    let compiled_filter =
        match rizzdb_sql::combine_typed_conjuncts(post.into_iter().cloned().collect()) {
            Some(f) => match over_scan(&f) {
                Some(c) if c.data_type() == DataType::Bool => Some(c),
                _ => return None,
            },
            None => None,
        };
    let mut compiled_items = Vec::with_capacity(bound.projections.len());
    let mut out_meta: Vec<(String, DataType)> = Vec::with_capacity(bound.projections.len());
    if rizzdb_sql::Limit::Columns.max() < bound.projections.len() {
        return None;
    }
    for p in &bound.projections {
        if typed_contains_agg(&p.expr) {
            return None;
        }
        let expr = over_scan(&p.expr)?;
        out_meta.push((p.name.clone(), expr.data_type()));
        compiled_items.push(expr);
    }
    let needs_post_ops = !plan_orders
        && (post_keys || bound.distinct || bound.offset.unwrap_or(0) > 0 || bound.limit.is_some());
    let post_ops = if needs_post_ops {
        let mut keys = Vec::with_capacity(bound.order_by.len());
        for o in &bound.order_by {
            keys.push(match &o.target {
                BoundOrderTarget::OutputSlot(s) => OrderKey::Out(s.0),
                BoundOrderTarget::Expr(e) => {
                    if typed_contains_agg(e) {
                        return None;
                    }
                    OrderKey::Expr(over_scan(e)?)
                }
            });
        }
        Some(keys)
    } else {
        None
    };
    let plan = super::PlainPlan::from_logical(reader, logical, false, offset, limit).ok()?;
    Some(CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        post_ops,
    })
}

/// The scan of a bound single-table statement: its `WHERE` conjuncts the plain plan evaluates
/// filter the plan, which reads the input slots `reads` and the remaining conjuncts read.
pub(super) struct BoundTableScan {
    /// Scan, filter and projection of the kept columns.
    pub(super) logical: rizzdb_sql::LogicalPlan,
    /// The input slots the scan returns, in its column order.
    pub(super) kept: Vec<usize>,
    /// The `WHERE` conjuncts left for after the scan, over the kept columns.
    pub(super) post: Option<CompiledExpr>,
}

/// The base-table scan of `bound` filtered by its `WHERE` conjuncts the plain plan evaluates;
/// `None` when it reads no base table or no conjunct lowers.
pub(super) fn pushed_filter_scan(
    bound: &rizzdb_sql::BoundSelect,
) -> Option<rizzdb_sql::LogicalPlan> {
    let Some(rizzdb_sql::BoundFrom::Table { table_id, def, .. }) = &bound.from else {
        return None;
    };
    if !bound.joins.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    if let Some(f) = &bound.filter {
        typed_conjuncts(f, &mut conjuncts);
    }
    let predicate = rizzdb_sql::combine_conjuncts(
        conjuncts
            .into_iter()
            .filter_map(|c| rizzdb_sql::lower_table_predicate(c, def).ok())
            .collect(),
    )?;
    Some(rizzdb_sql::LogicalPlan::Filter {
        predicate,
        input: Box::new(rizzdb_sql::LogicalPlan::TableScan {
            table: *table_id,
            def: def.clone(),
            projection: None,
            filters: Vec::new(),
            force: None,
        }),
    })
}

impl BoundTableScan {
    /// `None` when `bound` is not one base table, or a remaining conjunct does not compile.
    pub(super) fn plan(
        bound: &rizzdb_sql::BoundSelect,
        reads: &[&rizzdb_sql::TypedExpr],
    ) -> Option<Self> {
        use rizzdb_sql::BoundFrom;
        if !bound.joins.is_empty() || !bound.ctes.is_empty() || !bound.unions.is_empty() {
            return None;
        }
        let Some(BoundFrom::Table { table_id, def, .. }) = &bound.from else {
            return None;
        };
        let mut conjuncts = Vec::new();
        if let Some(f) = &bound.filter {
            typed_conjuncts(f, &mut conjuncts);
        }
        let mut pushed = Vec::new();
        let mut post = Vec::new();
        for c in conjuncts {
            match rizzdb_sql::lower_table_predicate(c, def) {
                Ok(p) => pushed.push(p),
                Err(_) => post.push(c),
            }
        }
        let mut kept = Vec::new();
        for e in reads.iter().copied().chain(post.iter().copied()) {
            typed_input_slots(e, &mut kept);
        }
        kept.sort_unstable();
        kept.dedup();
        if kept.is_empty() {
            // Reading no column still reads one, to keep the row count.
            kept.push(0);
        }
        let live: Vec<(rizzdb_core::ColumnId, &rizzdb_core::ColumnDef)> =
            def.live_columns().collect();
        let schema: Vec<(String, DataType)> = kept
            .iter()
            .map(|&s| live.get(s).map(|(_, c)| (c.name.clone(), c.data_type)))
            .collect::<Option<_>>()?;
        let mut logical = rizzdb_sql::LogicalPlan::TableScan {
            table: *table_id,
            def: def.clone(),
            projection: None,
            filters: Vec::new(),
            force: None,
        };
        if let Some(predicate) = rizzdb_sql::combine_conjuncts(pushed.into_iter().collect()) {
            logical = rizzdb_sql::LogicalPlan::Filter {
                predicate,
                input: Box::new(logical),
            };
        }
        logical = rizzdb_sql::LogicalPlan::Project {
            columns: kept.iter().map(|&s| live[s].0).collect(),
            schema,
            input: Box::new(logical),
        };
        let post = match rizzdb_sql::combine_typed_conjuncts(post.into_iter().cloned().collect()) {
            Some(f) => {
                let mut f = f;
                let mut ok = true;
                remap_input_slots(&mut f, &kept, &mut ok);
                match ok.then(|| compile_typed_expr(&f)).flatten() {
                    Some(c) if c.data_type() == DataType::Bool => Some(c),
                    _ => return None,
                }
            }
            None => None,
        };
        Some(Self {
            logical,
            kept,
            post,
        })
    }

    /// `e` over the scanned columns, compiled. `None` when it reads a slot the scan does not
    /// return or does not compile.
    pub(super) fn compile(&self, e: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
        let mut e = e.clone();
        let mut ok = true;
        remap_input_slots(&mut e, &self.kept, &mut ok);
        if ok { compile_typed_expr(&e) } else { None }
    }
}

fn typed_conjuncts<'a>(e: &'a rizzdb_sql::TypedExpr, out: &mut Vec<&'a rizzdb_sql::TypedExpr>) {
    match e {
        rizzdb_sql::TypedExpr::And(a, b) => {
            typed_conjuncts(a, out);
            typed_conjuncts(b, out);
        }
        _ => out.push(e),
    }
}

/// The input slot a bare local column reads.
fn typed_input_slot(e: &rizzdb_sql::TypedExpr) -> Option<(usize, DataType)> {
    match e {
        rizzdb_sql::TypedExpr::Column(b) if b.depth == 0 => Some((b.slot.0, b.data_type)),
        _ => None,
    }
}

/// The input slots `e` reads (subqueries read their own scopes).
fn typed_input_slots(e: &rizzdb_sql::TypedExpr, out: &mut Vec<usize>) {
    match e {
        rizzdb_sql::TypedExpr::Column(b) if b.depth == 0 => out.push(b.slot.0),
        _ => e.for_each_child(|c| typed_input_slots(c, out)),
    }
}

fn typed_contains_agg(e: &rizzdb_sql::TypedExpr) -> bool {
    match e {
        rizzdb_sql::TypedExpr::Agg { .. } => true,
        rizzdb_sql::TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => true,
        _ => {
            let mut hit = false;
            e.for_each_child(|c| hit |= typed_contains_agg(c));
            hit
        }
    }
}

/// Rewrites each local column of `e` to its position in `kept`; clears `ok` when one is not
/// kept.
fn remap_input_slots(e: &mut rizzdb_sql::TypedExpr, kept: &[usize], ok: &mut bool) {
    match e {
        rizzdb_sql::TypedExpr::Column(b) if b.depth == 0 => {
            match kept.iter().position(|&k| k == b.slot.0) {
                Some(p) => b.slot = rizzdb_sql::SlotId(p),
                None => *ok = false,
            }
        }
        _ => e.for_each_child_mut(|c| remap_input_slots(c, kept, ok)),
    }
}

/// Runs the scan, then `ORDER BY` (keys evaluated per batch), `DISTINCT`, `OFFSET` and `LIMIT`
/// over the collected rows.
fn exec_scan_post_ops(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
    plan: super::PlainPlan,
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledExpr],
    mut meta: Vec<(String, DataType)>,
    keys: &[OrderKey],
) -> Result<ResultSet> {
    let width = meta.len();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut guard = crate::budget::BudgetGuard::new();
    plan.stream(reader, |batch| {
        let Some((out, input)) =
            eval_vec_scan_input(compiled_filter, compiled_items, width, batch)?
        else {
            return Ok(());
        };
        let key_cols: Vec<Column> = keys
            .iter()
            .map(|k| match k {
                OrderKey::Out(i) => Ok(out.columns()[*i].clone()),
                OrderKey::Expr(e) => eval_column(e, &input),
            })
            .collect::<Result<_>>()?;
        let start = rows.len();
        rows.extend(batch_rows(&out));
        sort_keys.extend((0..out.len()).map(|i| key_cols.iter().map(|c| c.get(i)).collect()));
        if guard.metered() {
            let bytes: usize = rows[start..]
                .iter()
                .chain(&sort_keys[start..])
                .map(|r| crate::budget::row_values_bytes(r))
                .sum();
            guard.reserve(bytes)?;
        }
        Ok(())
    })?;
    super::expr_eval::apply_post_ops_with_keys(
        &mut rows,
        sort_keys,
        &mut meta,
        &super::expr_eval::orders(&bound.order_by),
        bound.distinct,
        bound.offset.unwrap_or(0),
        bound.limit,
    )?;
    super::expr_eval::rows_to_result_set(meta, rows)
}

fn has_row_item(items: &[CompiledExpr]) -> bool {
    items.iter().any(CompiledExpr::is_row)
}

fn eval_vec_scan_batch(
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledExpr],
    width: usize,
    batch: ResultBatch,
) -> Result<Option<ResultBatch>> {
    Ok(eval_vec_scan_input(compiled_filter, compiled_items, width, batch)?.map(|(out, _)| out))
}

/// [`eval_vec_scan_batch`], also returning the filtered input batch (for `ORDER BY` keys).
fn eval_vec_scan_input(
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledExpr],
    width: usize,
    batch: ResultBatch,
) -> Result<Option<(ResultBatch, ResultBatch)>> {
    let _t = profile::timer(Phase::FilterProject);
    let batch = match compiled_filter {
        Some(pf) => match filter_batch(batch, pf)? {
            Some(b) => b,
            None => return Ok(None),
        },
        None => batch,
    };
    if batch.is_empty() {
        return Ok(None);
    }
    let mut cols = Vec::with_capacity(width);
    for expr in compiled_items {
        cols.push(eval_column(expr, &batch)?);
    }
    Ok(Some((ResultBatch::new(cols), batch)))
}

fn batch_rows(b: &ResultBatch) -> impl Iterator<Item = Vec<Value>> + '_ {
    (0..b.len()).map(move |i| b.columns().iter().map(|c| c.get(i)).collect())
}

/// returns `Ok(None)` to fall back to the row interpreter.
pub(super) fn try_exec_scan_vectorized(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<Option<ResultSet>> {
    let Some(compiled) = compile_vec_scan(reader, bound) else {
        return Ok(None);
    };
    let CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        post_ops,
    } = compiled;
    let width = out_meta.len();
    if let Some(keys) = post_ops {
        return exec_scan_post_ops(
            reader,
            bound,
            plan,
            compiled_filter.as_ref(),
            &compiled_items,
            out_meta,
            &keys,
        )
        .map(Some);
    }
    let mut out_batches: Vec<ResultBatch> = Vec::new();
    plan.stream(reader, |batch| {
        if let Some(rb) =
            eval_vec_scan_batch(compiled_filter.as_ref(), &compiled_items, width, batch)?
        {
            crate::budget::charge_result(&rb);
            crate::budget::check()?;
            out_batches.push(rb);
        }
        Ok(())
    })?;
    if has_row_item(&compiled_items) {
        // Per-row columns are typed per batch: reconcile the result's columns once.
        let rows: Vec<Vec<Value>> = out_batches.iter().flat_map(batch_rows).collect();
        return super::expr_eval::rows_to_result_set(out_meta, rows).map(Some);
    }
    Ok(Some(ResultSet::new(out_meta, out_batches)))
}

/// Streaming variant of [`try_exec_scan_vectorized`] that emits column metadata followed by each
/// evaluated [`ResultBatch`] directly into `sink` without accumulating output batches in memory.
pub(super) fn try_stream_scan_vectorized(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
    sink: &mut impl FnMut(super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let Some(compiled) = compile_vec_scan(reader, bound) else {
        return Ok(None);
    };
    if !compiled.plan.can_stream()
        || has_row_item(&compiled.compiled_items)
        || compiled.post_ops.is_some()
    {
        return Ok(None);
    }
    let CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        ..
    } = compiled;
    sink(super::StreamItem::Columns(&out_meta))?;
    let width = out_meta.len();
    let mut total = 0usize;
    plan.stream(reader, |batch| {
        if let Some(rb) =
            eval_vec_scan_batch(compiled_filter.as_ref(), &compiled_items, width, batch)?
        {
            crate::budget::check()?;
            total += rb.len();
            sink(super::StreamItem::Batch(rb))?;
        }
        Ok(())
    })?;
    Ok(Some(total))
}
