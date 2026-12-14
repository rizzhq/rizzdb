//! Hash join and general [`LogicalPlan`] execution.
//!
//! Executes arbitrary composed [`LogicalPlan`] trees — including multi-way joins
//! (`Inner`, `Left`, `Semi`, `Anti`) and `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`
//! above joins — while delegating pure single-table subtrees to the physical planner
//! (`plan_bound` + `run`) so base scans keep full index/columnar pushdown and cost-based
//! access-path selection.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hash, Hasher};

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, Column, ColumnId, ColumnVec, DataType, Error, Result, ResultBatch, RowId, TableDef,
    TableId, Value,
};

use crate::exec::{Aggregator, emit, order_rows, run};
use crate::kernels::{FxHasher, Layout, select};
use crate::logical::{JoinKind, LogicalPlan, Schema};
use crate::plan::plan_bound;
use crate::reader::Reader;
use crate::rewrite::{combine_conjuncts, optimize};
use crate::{BoundExpr, BoundQuery, Order, ResultSet};

mod lookup;
mod stream;

/// Default hash-join build-side memory budget (64 MiB).
pub const DEFAULT_JOIN_MEMORY_BUDGET: usize = 64 * 1024 * 1024;

/// Execution configuration for [`execute_logical_with_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecConfig {
    /// Maximum estimated bytes allowed for a hash join's build side (rows + hash table).
    pub join_memory_budget: usize,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            join_memory_budget: DEFAULT_JOIN_MEMORY_BUDGET,
        }
    }
}

/// Optimizes and executes an arbitrary [`LogicalPlan`] with the default [`ExecConfig`].
pub fn execute_logical(reader: &impl Reader, plan: &LogicalPlan) -> Result<ResultSet> {
    execute_logical_with_config(reader, plan, ExecConfig::default())
}

/// Optimizes and executes an arbitrary [`LogicalPlan`] under `config`.
pub fn execute_logical_with_config(
    reader: &impl Reader,
    plan: &LogicalPlan,
    config: ExecConfig,
) -> Result<ResultSet> {
    let opt = optimize(plan.clone());
    crate::budget::check_cancel()?;
    eval_node(reader, &opt, config)
}

/// Hashable equijoin key tuple (exact SQL equality: NULLs are filtered out before insertion).
#[derive(Clone, Debug, PartialEq, Eq)]
struct JoinKey(Vec<Value>);

impl Hash for JoinKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        use rizzdb_core::Physical;
        self.0.len().hash(state);
        for v in &self.0 {
            std::mem::discriminant(v).hash(state);
            match v.physical() {
                Physical::Null => {}
                Physical::I64(x) => x.hash(state),
                Physical::I128(x) => x.hash(state),
                Physical::F64(x) => x.get().to_bits().hash(state),
                Physical::Bool(b) => b.hash(state),
                Physical::Text(s) => s.hash(state),
                Physical::Json(j) => j.hash(state),
                Physical::Bytes(b) => b.hash(state),
            }
        }
    }
}

type JoinMap = HashMap<JoinKey, Vec<usize>, BuildHasherDefault<FxHasher>>;

/// Conservative heap + inline byte estimate for one build-side row.
fn estimate_row_bytes(row: &[Value]) -> usize {
    let mut bytes = std::mem::size_of::<Vec<Value>>() + std::mem::size_of_val(row);
    for v in row {
        match v {
            Value::Text(s) => bytes += s.len(),
            Value::Json(j) => bytes += j.as_str().len(),
            Value::Bytes(b) => bytes += b.len(),
            _ => {}
        }
    }
    bytes
}

/// Effective standalone memory cap for a join operator:
/// - When a [`crate::QueryMemoryPool`] is active and `memory_budget` is the default
///   [`DEFAULT_JOIN_MEMORY_BUDGET`], returns `None` so `QueryMemoryPool` is the single
///   source of truth (avoiding a 64 MiB split-brain cap).
/// - Otherwise (unmetered caller or explicit custom `ExecConfig::join_memory_budget`),
///   enforces `Some(memory_budget)`.
pub(super) fn effective_join_cap(memory_budget: usize) -> Option<usize> {
    if crate::budget::metered() && memory_budget == DEFAULT_JOIN_MEMORY_BUDGET {
        None
    } else {
        Some(memory_budget)
    }
}

/// Incremental memory tracker for join build tables and probe/cross-join outputs.
///
/// Charges `QueryMemoryPool` via a [`crate::budget::BudgetGuard`] (refunding transient working
/// memory on drop), honors explicit `ExecConfig::join_memory_budget` when set or unmetered,
/// and polls cooperative cancellation in chunked 64 KiB steps.
struct JoinBudget {
    explicit_cap: Option<usize>,
    guard: crate::budget::BudgetGuard,
    local_used: usize,
    pending: usize,
}

impl JoinBudget {
    fn new(memory_budget: usize) -> Self {
        Self {
            explicit_cap: effective_join_cap(memory_budget),
            guard: crate::budget::BudgetGuard::new(),
            local_used: 0,
            pending: 0,
        }
    }

    fn add(&mut self, bytes: usize) -> Result<()> {
        self.local_used = self.local_used.saturating_add(bytes);
        if let Some(cap) = self.explicit_cap
            && self.local_used > cap
        {
            return Err(Error::MemoryBudgetExceeded {
                used: self.local_used,
                budget: cap,
            });
        }
        self.pending = self.pending.saturating_add(bytes);
        if self.pending >= 64 * 1024 {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let p = std::mem::take(&mut self.pending);
        self.guard.reserve(p)
    }
}

/// Evaluates a bound expression on a single row with a caller-provided column resolver.
fn eval_expr_with<'a>(e: &BoundExpr, get_col: &impl Fn(ColumnId) -> &'a Value) -> Value {
    match e {
        BoundExpr::Column(c, _) => get_col(*c).clone(),
        BoundExpr::Literal(v) => v.clone(),
        BoundExpr::Cmp(op, a, b) => {
            match eval_expr_with(a, get_col).sql_cmp(&eval_expr_with(b, get_col)) {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            }
        }
        BoundExpr::And(a, b) => match (eval_expr_with(a, get_col), eval_expr_with(b, get_col)) {
            (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
            (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
            _ => Value::Null,
        },
        BoundExpr::Or(a, b) => match (eval_expr_with(a, get_col), eval_expr_with(b, get_col)) {
            (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
            (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
            _ => Value::Null,
        },
        BoundExpr::Not(a) => match eval_expr_with(a, get_col) {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        BoundExpr::IsNull(a) => Value::Bool(eval_expr_with(a, get_col) == Value::Null),
        BoundExpr::InList(list) => list.eval(get_col(list.column())),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => crate::ast::eval_like(
            &eval_expr_with(expr, get_col),
            &eval_expr_with(pattern, get_col),
            *negated,
        ),
    }
}

/// Evaluates a bound expression on a single combined row (positional `ColumnId`).
fn eval_row_expr(e: &BoundExpr, row: &[Value]) -> Result<Value> {
    let val = eval_expr_with(e, &|c| &row[c.index()]);
    crate::budget::check_cancel()?;
    Ok(val)
}

/// Returns `true` when every predicate in `filters` evaluates to `Value::Bool(true)` on a
/// projected row whose values correspond positionally to `cols`.
pub(super) fn row_matches_filters(
    filters: &[BoundExpr],
    cols: &[ColumnId],
    vals: &[Value],
) -> Result<bool> {
    for f in filters {
        let ok = eval_expr_with(f, &|c| {
            let idx = cols
                .iter()
                .position(|&id| id == c)
                .expect("filter column fetched in projection");
            &vals[idx]
        }) == Value::Bool(true);
        crate::budget::check_cancel()?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Charges `rs`, a materialized intermediate result, to the query memory pool.
fn charged(rs: ResultSet) -> Result<ResultSet> {
    for b in rs.batches() {
        crate::budget::charge_result(b);
    }
    crate::budget::check()?;
    Ok(rs)
}

fn eval_node(reader: &impl Reader, node: &LogicalPlan, config: ExecConfig) -> Result<ResultSet> {
    // Time the node's own work as its phase (a child's phases are taken out of it).
    let _t = match node {
        LogicalPlan::Empty { .. } | LogicalPlan::TableScan { .. } => None,
        LogicalPlan::Filter { .. } | LogicalPlan::Project { .. } => {
            Some(profile::timer(Phase::FilterProject))
        }
        LogicalPlan::Aggregate { .. } => Some(profile::timer(Phase::Aggregate)),
        LogicalPlan::Sort { .. } | LogicalPlan::Limit { .. } => Some(profile::timer(Phase::Sort)),
        LogicalPlan::Join { .. } => Some(profile::timer(Phase::JoinProbe)),
    };
    match node {
        LogicalPlan::Empty { schema } => Ok(ResultSet::new(schema.clone(), Vec::new())),
        LogicalPlan::TableScan { .. } => {
            let physical = scan_plan(reader, node)?.expect("a table scan");
            run(reader, &physical)
        }
        LogicalPlan::Filter { predicate, input } => {
            let child = eval_node(reader, input, config)?;
            let schema = child.columns().to_vec();
            let needed: Vec<ColumnId> = (0..schema.len())
                .map(|i| ColumnId::new(u16::try_from(i).expect("columns fit in u16")))
                .collect();
            let layout = Layout(&needed);
            let positions: Vec<usize> = (0..schema.len()).collect();
            let mut out_batches = Vec::new();
            for rb in child.batches() {
                let batch = Batch {
                    row_ids: (0..rb.len() as u64).map(RowId::new).collect(),
                    columns: rb.columns().to_vec(),
                };
                let sel = select(Some(predicate), &batch, &layout)?;
                let len = batch.len();
                if let (Some(filtered), _) = emit(batch.columns, len, &positions, &sel) {
                    out_batches.push(filtered);
                }
            }
            Ok(ResultSet::new(schema, out_batches))
        }
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => {
            if let LogicalPlan::Join {
                kind,
                left,
                right,
                on,
                filter: None,
                schema: join_schema,
            } = input.as_ref()
            {
                let needed_pos: Vec<usize> = columns.iter().map(|c| c.index()).collect();
                let child = eval_join_projected(
                    reader,
                    *kind,
                    left,
                    right,
                    on,
                    join_schema,
                    &needed_pos,
                    config,
                )?;
                let mut out_schema = schema.clone();
                for ((_, dt), (_, child_dt)) in out_schema.iter_mut().zip(child.columns()) {
                    *dt = *child_dt;
                }
                return charged(ResultSet::new(out_schema, child.into_batches()));
            }
            // If input is a TableScan, map table ColumnIds to its output positions.
            let pos_map = resolve_column_positions(input, columns);
            let child = eval_node(reader, input, config)?;
            let mut out_schema = schema.clone();
            for ((_, dt), &p) in out_schema.iter_mut().zip(&pos_map) {
                *dt = child.columns()[p].1;
            }
            let mut out_batches = Vec::new();
            for rb in child.batches() {
                if rb.is_empty() {
                    continue;
                }
                let cols: Vec<Column> = pos_map.iter().map(|&p| rb.columns()[p].clone()).collect();
                out_batches.push(ResultBatch::new(cols));
            }
            Ok(ResultSet::new(out_schema, out_batches))
        }
        LogicalPlan::Aggregate { .. } => eval_aggregate(reader, node, config, &[], None),
        LogicalPlan::Sort { keys, input } => {
            if matches!(input.as_ref(), LogicalPlan::Aggregate { .. }) {
                let _t = profile::timer(Phase::Aggregate);
                return eval_aggregate(reader, input, config, keys, None);
            }
            let child = eval_node(reader, input, config)?;
            sort_result_set(child, keys, None)
        }
        LogicalPlan::Limit { count, input } => {
            if let LogicalPlan::Sort {
                keys,
                input: sort_input,
            } = input.as_ref()
            {
                if matches!(sort_input.as_ref(), LogicalPlan::Aggregate { .. }) {
                    let _t = profile::timer(Phase::Aggregate);
                    return eval_aggregate(reader, sort_input, config, keys, Some(*count));
                }
                if let Some(rs) =
                    lookup::try_eval_limit_pk_lookup_join(reader, *count, keys, sort_input)?
                {
                    return Ok(rs);
                }
                let child = eval_node(reader, sort_input, config)?;
                return sort_result_set(child, keys, Some(*count));
            }
            if let Some(rs) = lookup::try_eval_limit_pk_lookup_join(reader, *count, &[], input)? {
                return Ok(rs);
            }
            let child = eval_node(reader, input, config)?;
            let schema = child.columns().to_vec();
            let mut remaining = *count;
            let mut out = Vec::new();
            for rb in child.batches() {
                if remaining == 0 {
                    break;
                }
                if rb.len() <= remaining {
                    remaining -= rb.len();
                    out.push(rb.clone());
                } else {
                    let sel: Vec<usize> = (0..remaining).collect();
                    let positions: Vec<usize> = (0..schema.len()).collect();
                    if let (Some(sliced), _) =
                        emit(rb.columns().to_vec(), rb.len(), &positions, &sel)
                    {
                        out.push(sliced);
                    }
                    remaining = 0;
                }
            }
            Ok(ResultSet::new(schema, out))
        }
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
            filter,
            schema,
        } => {
            let all_left: Vec<usize> = (0..left.schema().len()).collect();
            let all_right: Vec<usize> = (0..right.schema().len()).collect();
            let ((left_rs, _), (right_rs, _)) = eval_join_inputs(
                reader, *kind, left, right, on, &all_left, &all_right, config,
            )?;
            charged(hash_join(
                *kind,
                &left_rs,
                &right_rs,
                on,
                filter.as_ref(),
                schema,
                config.join_memory_budget,
            )?)
        }
    }
}

/// The physical plan of a `TableScan` node (`None` for any other node).
fn scan_plan(reader: &impl Reader, node: &LogicalPlan) -> Result<Option<crate::plan::Plan>> {
    let LogicalPlan::TableScan {
        table,
        def,
        projection,
        filters,
        force,
    } = node
    else {
        return Ok(None);
    };
    let select_cols: Vec<ColumnId> = match projection {
        Some(cols) if !cols.is_empty() => cols.clone(),
        Some(_) => def.live_columns().take(1).map(|(c, _)| c).collect(),
        None => def.live_columns().map(|(c, _)| c).collect(),
    };
    let output: Schema = select_cols
        .iter()
        .map(|c| {
            let col = &def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let bound = BoundQuery {
        filter: combine_conjuncts(filters.clone()),
        select: select_cols,
        group_by: Vec::new(),
        aggs: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        output,
    };
    let physical = plan_bound(reader, *table, def.clone(), bound, *force)?;
    Ok(Some(physical))
}

/// Resolves a `ColumnId` to its positional index in `input.schema()`.
///
/// When `input` is a `TableScan` with a `projection` (or dropped columns), `ColumnId` is a
/// table column ID, so we locate it in the scan's output column list. Above any other node
/// (`Project`, `Aggregate`, `Join`, etc.), `ColumnId::index()` is already the positional index.
fn resolve_one_position(input: &LogicalPlan, c: ColumnId) -> usize {
    match input {
        LogicalPlan::TableScan {
            def, projection, ..
        } => match projection {
            Some(cols) => cols
                .iter()
                .position(|x| *x == c)
                .expect("projected column present in TableScan"),
            None => def
                .live_columns()
                .position(|(id, _)| id == c)
                .expect("live column present in TableScan"),
        },
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => resolve_one_position(input, c),
        _ => c.index(),
    }
}

fn resolve_column_positions(input: &LogicalPlan, cols: &[ColumnId]) -> Vec<usize> {
    cols.iter()
        .map(|c| resolve_one_position(input, *c))
        .collect()
}

/// An `Aggregate` node's groups, in the order of `order_by` (positions of its output; ties
/// and no keys: group-key order) and at most `limit` of them: the aggregate orders its own
/// groups, the first `limit` by selection, so a sort node above it has nothing to do.
fn eval_aggregate(
    reader: &impl Reader,
    node: &LogicalPlan,
    config: ExecConfig,
    order_by: &[(usize, Order)],
    limit: Option<usize>,
) -> Result<ResultSet> {
    let LogicalPlan::Aggregate {
        group_by,
        aggs,
        schema,
        input,
    } = node
    else {
        unreachable!("an aggregate node")
    };
    let join_input = match input.as_ref() {
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
            filter: None,
            schema: join_schema,
        } => Some((*kind, left, right, on, join_schema)),
        _ => None,
    };
    let (needed_pos, mapped_group, mapped_aggs) = if let Some((.., join_schema)) = join_input {
        let mut needed_pos: Vec<usize> = Vec::new();
        for c in group_by
            .iter()
            .chain(aggs.iter().filter_map(|a| a.column.as_ref()))
        {
            let p = c.index();
            if !needed_pos.contains(&p) {
                needed_pos.push(p);
            }
        }
        // For COUNT(*) with no group_by / agg columns, keep column 0 so row count is preserved.
        if needed_pos.is_empty() && !join_schema.is_empty() {
            needed_pos.push(0);
        }
        let remap = |c: ColumnId| {
            let new_pos = needed_pos
                .iter()
                .position(|&p| p == c.index())
                .expect("agg column present in needed_pos");
            ColumnId::new(u16::try_from(new_pos).expect("fits in u16"))
        };
        let mg = group_by.iter().map(|c| remap(*c)).collect();
        let ma = aggs
            .iter()
            .map(|a| crate::BoundAgg {
                func: a.func,
                column: a.column.map(remap),
                input: a.input,
            })
            .collect();
        (needed_pos, mg, ma)
    } else {
        let col_pos = |c: ColumnId| resolve_one_position(input, c);
        let mg = group_by
            .iter()
            .map(|c| ColumnId::new(u16::try_from(col_pos(*c)).expect("fits in u16")))
            .collect();
        let ma = aggs
            .iter()
            .map(|a| crate::BoundAgg {
                func: a.func,
                column: a
                    .column
                    .map(|c| ColumnId::new(u16::try_from(col_pos(c)).expect("fits in u16"))),
                input: a.input,
            })
            .collect();
        ((0..input.schema().len()).collect(), mg, ma)
    };
    let bound = BoundQuery {
        filter: None,
        select: Vec::new(),
        group_by: mapped_group,
        aggs: mapped_aggs,
        order_by: order_by.to_vec(),
        limit,
        output: schema.clone(),
    };
    let needed: Vec<ColumnId> = (0..needed_pos.len())
        .map(|i| ColumnId::new(u16::try_from(i).expect("fits in u16")))
        .collect();
    let layout = Layout(&needed);
    let mut agg = Aggregator::new(&bound);
    let mut fold = |columns: Vec<Column>, len: usize| -> Result<()> {
        if len > 0 {
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, len as u64);
            let batch = Batch {
                row_ids: (0..len as u64).map(RowId::new).collect(),
                columns,
            };
            agg.fold_all(&layout, &batch);
        }
        crate::budget::check()
    };
    // Stream the join's probe side into the aggregate.
    let streamed = match join_input {
        Some((kind, left, right, on, _)) => stream::stream_join(
            reader,
            kind,
            left,
            right,
            on,
            &needed_pos,
            config,
            &mut fold,
        )?,
        None => false,
    };
    if !streamed {
        let child = match join_input {
            Some((kind, left, right, on, join_schema)) => eval_join_projected(
                reader,
                kind,
                left,
                right,
                on,
                join_schema,
                &needed_pos,
                config,
            )?,
            None => eval_node(reader, input, config)?,
        };
        let child = charged(child)?;
        for rb in child.batches() {
            fold(rb.columns().to_vec(), rb.len())?;
        }
    }
    let (out, _) = agg.finish()?;
    let mut out_schema = schema.clone();
    if let Some(first) = out.as_ref() {
        for ((_, dt), col) in out_schema.iter_mut().zip(first.columns()) {
            *dt = col.data_type();
        }
    }
    Ok(ResultSet::new(out_schema, out.into_iter().collect()))
}

/// Consolidates batches of `rs`, sorts by `keys`, optionally truncates to `limit`.
fn sort_result_set(
    rs: ResultSet,
    keys: &[(usize, Order)],
    limit: Option<usize>,
) -> Result<ResultSet> {
    let _t = profile::timer(Phase::Sort);
    profile::count(Counter::SortRows, rs.row_count() as u64);
    let schema = rs.columns().to_vec();
    let total = rs.row_count();
    if total == 0 || limit == Some(0) {
        return Ok(ResultSet::new(schema, Vec::new()));
    }
    let mut sort_guard = crate::budget::BudgetGuard::new();
    if crate::budget::metered() {
        let mut bytes = total * std::mem::size_of::<usize>();
        for rb in rs.batches() {
            bytes += crate::budget::columns_bytes(rb.columns(), rb.len());
        }
        sort_guard.reserve(bytes)?;
    } else {
        crate::budget::check_cancel()?;
    }
    let mut columns: Vec<Column> = schema
        .iter()
        .map(|(_, dt)| Column::with_capacity(*dt, total))
        .collect();
    for rb in rs.batches() {
        crate::budget::check_cancel()?;
        for (dst, src) in columns.iter_mut().zip(rb.columns()) {
            dst.append(src, 0..rb.len());
        }
    }
    let sel: Vec<usize> = (0..total).collect();
    let order = {
        let refs: Vec<&Column> = columns.iter().collect();
        match limit {
            // The first `n` rows of the order by selection; ties keep their order, as the
            // stable sort keeps them.
            Some(n) if n < total && !keys.is_empty() => {
                crate::exec::top_rows_by(&refs, keys, sel, n, Ord::cmp)
            }
            _ => {
                let mut order = order_rows(&refs, keys, sel);
                if let Some(n) = limit {
                    order.truncate(n);
                }
                order
            }
        }
    };
    let positions: Vec<usize> = (0..columns.len()).collect();
    let (out, _) = emit(columns, total, &positions, &order);
    drop(sort_guard);
    Ok(ResultSet::new(schema, out.into_iter().collect()))
}

/// Evaluates a `Join` while pushing down `needed_out` column positions into `TableScan`
/// children and skipping unused columns during columnar gather.
#[allow(clippy::too_many_arguments)]
fn eval_join_projected(
    reader: &impl Reader,
    kind: JoinKind,
    left: &LogicalPlan,
    right: &LogicalPlan,
    on: &[(usize, usize)],
    join_schema: &Schema,
    needed_out: &[usize],
    config: ExecConfig,
) -> Result<ResultSet> {
    let left_width = left.schema().len();
    let emit_right = matches!(kind, JoinKind::Inner | JoinKind::Left);

    let mut left_needed: Vec<usize> = Vec::new();
    let mut right_needed: Vec<usize> = Vec::new();
    for &(l_pos, r_pos) in on {
        if !left_needed.contains(&l_pos) {
            left_needed.push(l_pos);
        }
        if !right_needed.contains(&r_pos) {
            right_needed.push(r_pos);
        }
    }
    for &pos in needed_out {
        if pos < left_width {
            if !left_needed.contains(&pos) {
                left_needed.push(pos);
            }
        } else if emit_right {
            let r_pos = pos - left_width;
            if !right_needed.contains(&r_pos) {
                right_needed.push(r_pos);
            }
        }
    }

    let ((left_rs, left_map), (right_rs, right_map)) = eval_join_inputs(
        reader,
        kind,
        left,
        right,
        on,
        &left_needed,
        &right_needed,
        config,
    )?;

    let remapped_on: Vec<(usize, usize)> = on
        .iter()
        .map(|&(l, r)| (left_map[l], right_map[r]))
        .collect();
    let out_sources: Vec<(bool, usize)> = needed_out
        .iter()
        .map(|&pos| {
            if pos < left_width {
                (false, left_map[pos])
            } else {
                (true, right_map[pos - left_width])
            }
        })
        .collect();
    let out_schema: Schema = needed_out
        .iter()
        .map(|&pos| join_schema[pos].clone())
        .collect();

    if let Some(rs) = try_hash_join_i64_columnar(
        kind,
        &left_rs,
        &right_rs,
        &remapped_on,
        &out_schema,
        Some(&out_sources),
        config.join_memory_budget,
    )? {
        return Ok(rs);
    }

    // Fallback to general row-based hash join on the pruned inputs, then project `out_sources`.
    let mut pruned_schema = left_rs.columns().to_vec();
    if emit_right {
        pruned_schema.extend(right_rs.columns().iter().cloned());
    }
    let joined = hash_join(
        kind,
        &left_rs,
        &right_rs,
        &remapped_on,
        None,
        &pruned_schema,
        config.join_memory_budget,
    )?;
    let pruned_left_w = left_rs.columns().len();
    let pos_map: Vec<usize> = out_sources
        .iter()
        .map(|&(is_right, p)| if is_right { pruned_left_w + p } else { p })
        .collect();
    let mut out_batches = Vec::with_capacity(joined.batches().len());
    for rb in joined.batches() {
        if rb.is_empty() {
            continue;
        }
        let cols: Vec<Column> = pos_map.iter().map(|&p| rb.columns()[p].clone()).collect();
        out_batches.push(ResultBatch::new(cols));
    }
    let mut out_schema = out_schema;
    for ((_, dt), &p) in out_schema.iter_mut().zip(&pos_map) {
        *dt = joined.columns()[p].1;
    }
    Ok(ResultSet::new(out_schema, out_batches))
}

/// Evaluates `child`, pruning its projection if it is an unprojected `TableScan`.
///
/// Returns `(result_set, old_pos_to_new_pos)` where `old_pos_to_new_pos[p]` is valid for every
/// `p` in `needed`.
/// A join side read by primary key takes at most this many keys from the
/// other side; above it the side is scanned as usual.
const KEY_LOOKUP_MAX_KEYS: usize = 1024;

/// One join input's result and its position map (see [`eval_child_pruned`]).
type JoinInput = (ResultSet, Vec<usize>);

/// Evaluates both join inputs, each pruned to its `needed` positions.
///
/// When exactly one side is a plain table scan (no filter) joined, with the
/// join's only key pair, on its one-column primary key, the other side is evaluated first; if it has at most
/// [`KEY_LOOKUP_MAX_KEYS`] rows, the scan side becomes point reads of those keys instead of a
/// scan of the whole table (the analytics "top 10 products" joined 10 rows with 1M products by
/// materializing all of them: +142 MiB, 350 ms). The hash join then runs on the read rows, so
/// its result is the same. For a `Left`, `Semi` or `Anti` join only the right side is read by
/// key (every left row must stay).
#[allow(clippy::too_many_arguments)]
fn eval_join_inputs(
    reader: &impl Reader,
    kind: JoinKind,
    left: &LogicalPlan,
    right: &LogicalPlan,
    on: &[(usize, usize)],
    left_needed: &[usize],
    right_needed: &[usize],
    config: ExecConfig,
) -> Result<(JoinInput, JoinInput)> {
    if let [(l_pos, r_pos)] = on {
        // Only one side may be the key-read one: the other is evaluated first (a `WITH` query
        // is a materialized virtual table here, so its scan is the small side). When both sides
        // are PK scans and only one is filtered, drive from the filtered side so the unfiltered
        // side is read by key.
        let left_target = pk_lookup_target(left, *l_pos);
        let right_target = pk_lookup_target(right, *r_pos);
        let left_unfiltered = left_target.as_ref().is_some_and(|t| t.filters.is_empty());
        let right_unfiltered = right_target.as_ref().is_some_and(|t| t.filters.is_empty());
        if let Some(target) = right_target.as_ref()
            && (left_target.is_none() || (right_unfiltered && !left_unfiltered))
        {
            let (left_rs, left_map) = eval_child_pruned(reader, left, left_needed, config)?;
            let right_in = if left_rs.row_count() <= KEY_LOOKUP_MAX_KEYS {
                lookup_by_keys(reader, target, right_needed, &left_rs, left_map[*l_pos])?
            } else {
                None
            };
            let right_in = match right_in {
                Some(r) => r,
                None => eval_child_pruned(reader, right, right_needed, config)?,
            };
            return Ok(((left_rs, left_map), right_in));
        }
        if kind == JoinKind::Inner
            && let Some(target) = left_target
            && (right_target.is_none() || (left_unfiltered && !right_unfiltered))
        {
            let (right_rs, right_map) = eval_child_pruned(reader, right, right_needed, config)?;
            let left_in = if right_rs.row_count() <= KEY_LOOKUP_MAX_KEYS {
                lookup_by_keys(reader, &target, left_needed, &right_rs, right_map[*r_pos])?
            } else {
                None
            };
            let left_in = match left_in {
                Some(l) => l,
                None => eval_child_pruned(reader, left, left_needed, config)?,
            };
            return Ok((left_in, (right_rs, right_map)));
        }
    }
    Ok((
        eval_child_pruned(reader, left, left_needed, config)?,
        eval_child_pruned(reader, right, right_needed, config)?,
    ))
}

/// A join side read by primary key: its table, definition, output columns and pushed-down filters.
struct PkLookup<'p> {
    table: TableId,
    def: &'p TableDef,
    columns: Vec<ColumnId>,
    filters: &'p [BoundExpr],
}

/// `side` as a [`PkLookup`] when it is a table scan (no forced path) whose output column at `pos`
/// is its one-column primary key.
fn pk_lookup_target(side: &LogicalPlan, pos: usize) -> Option<PkLookup<'_>> {
    let LogicalPlan::TableScan {
        table,
        def,
        projection,
        filters,
        force: None,
    } = side
    else {
        return None;
    };
    if def.primary_key.len() != 1 {
        return None;
    }
    let columns: Vec<ColumnId> = match projection {
        Some(cols) if !cols.is_empty() => cols.clone(),
        Some(_) => return None,
        None => def.live_columns().map(|(c, _)| c).collect(),
    };
    (columns.get(pos) == Some(&def.primary_key[0])).then_some(PkLookup {
        table: *table,
        def,
        columns,
        filters,
    })
}

/// The rows of `target` whose primary key is a value of column `key_pos` of `keys`, projected to
/// the `needed` positions of the side's output, with the position map of [`eval_child_pruned`].
/// `None` when the key column's type is not the primary key's (the caller scans instead).
fn lookup_by_keys(
    reader: &impl Reader,
    target: &PkLookup<'_>,
    needed: &[usize],
    keys: &ResultSet,
    key_pos: usize,
) -> Result<Option<JoinInput>> {
    let pk = target.def.primary_key[0];
    let pk_type = target.def.columns[pk.index()].data_type;
    if keys.columns().get(key_pos).map(|(_, t)| *t) != Some(pk_type) {
        return Ok(None);
    }
    let proj: Vec<ColumnId> = needed.iter().map(|&p| target.columns[p]).collect();
    let mut fetch_cols = proj.clone();
    let mut filter_cols = Vec::new();
    for f in target.filters {
        f.columns(&mut filter_cols);
    }
    for c in filter_cols {
        if !fetch_cols.contains(&c) {
            fetch_cols.push(c);
        }
    }
    if fetch_cols.is_empty() {
        fetch_cols.push(pk);
    }
    let mut map = vec![0usize; target.columns.len()];
    for (new_idx, &old_pos) in needed.iter().enumerate() {
        map[old_pos] = new_idx;
    }
    let schema: Schema = proj
        .iter()
        .map(|c| {
            let col = &target.def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let mut seen: std::collections::BTreeSet<Value> = std::collections::BTreeSet::new();
    let mut distinct: Vec<Value> = Vec::new();
    for rb in keys.batches() {
        let key_col = &rb.columns()[key_pos];
        for r in 0..rb.len() {
            let key = key_col.get(r);
            if key != Value::Null && seen.insert(key.clone()) {
                distinct.push(key);
            }
        }
    }
    // Fetch keys in bounded chunks so wide projected rows respect QueryMemoryPool even when
    // post-fetch filters discard most or all rows.
    const PK_LOOKUP_CHUNK: usize = 256;
    let metered = crate::budget::metered();
    let mut rows_guard = crate::budget::BudgetGuard::new();
    let mut rows = Vec::new();
    for key_chunk in distinct.chunks(PK_LOOKUP_CHUNK) {
        crate::budget::check_cancel()?;
        let fetched = reader.get_many_by_pk_projected(target.table, key_chunk, &fetch_cols)?;
        let mut chunk_guard = crate::budget::BudgetGuard::new();
        if metered {
            let chunk_bytes: usize = fetched
                .iter()
                .filter_map(|x| x.as_ref())
                .map(|(_, vals)| crate::budget::row_values_bytes(vals))
                .sum();
            chunk_guard.reserve(chunk_bytes)?;
        }
        for (_, mut values) in fetched.into_iter().flatten() {
            if !row_matches_filters(target.filters, &fetch_cols, &values)? {
                continue;
            }
            values.truncate(proj.len());
            if metered {
                rows_guard.reserve(crate::budget::row_values_bytes(&values))?;
            }
            rows.push(values);
        }
    }
    let rs = rows_to_result_set(&schema, &rows);
    drop(rows);
    drop(rows_guard);
    Ok(Some((charged(rs)?, map)))
}

fn eval_child_pruned(
    reader: &impl Reader,
    child: &LogicalPlan,
    needed: &[usize],
    config: ExecConfig,
) -> Result<(ResultSet, Vec<usize>)> {
    if let Some((pruned_scan, map)) = prune_scan(child, needed) {
        let rs = eval_node(reader, &pruned_scan, config)?;
        return Ok((rs, map));
    }
    let rs = eval_node(reader, child, config)?;
    let identity: Vec<usize> = (0..child.schema().len()).collect();
    Ok((rs, identity))
}

/// `child` with its projection narrowed to the `needed` positions (at `0..needed.len()`, then
/// the filters' columns) when it is an unprojected `TableScan` that reads more than those,
/// with `old_pos_to_new_pos` (valid for every `p` in `needed`).
fn prune_scan(child: &LogicalPlan, needed: &[usize]) -> Option<(LogicalPlan, Vec<usize>)> {
    let orig_width = child.schema().len();
    let LogicalPlan::TableScan {
        table,
        def,
        projection: None,
        filters,
        force,
    } = child
    else {
        return None;
    };
    if needed.is_empty() || needed.len() >= orig_width {
        return None;
    }
    let live_cols: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let mut proj: Vec<ColumnId> = needed.iter().map(|&p| live_cols[p]).collect();
    for f in filters {
        f.columns(&mut proj);
    }
    // Deduplicate while keeping `needed` columns at positions `0..needed.len()`.
    let mut dedup: Vec<ColumnId> = Vec::with_capacity(proj.len());
    for c in proj {
        if !dedup.contains(&c) {
            dedup.push(c);
        }
    }
    let mut map = vec![0usize; orig_width];
    for (new_idx, &old_pos) in needed.iter().enumerate() {
        map[old_pos] = new_idx;
    }
    let pruned_scan = LogicalPlan::TableScan {
        table: *table,
        def: def.clone(),
        projection: Some(dedup),
        filters: filters.clone(),
        force: *force,
    };
    Some((pruned_scan, map))
}

/// Consolidates a [`ResultSet`]'s batches into one flat `Vec<Column>` without boxing `Value`s.
fn consolidate_columns(rs: &ResultSet) -> (Vec<Column>, usize) {
    let total = rs.row_count();
    let schema = rs.columns();
    if total == 0 {
        return (schema.iter().map(|(_, dt)| Column::empty(*dt)).collect(), 0);
    }
    if rs.batches().len() == 1 {
        return (rs.batches()[0].columns().to_vec(), total);
    }
    let mut cols: Vec<Column> = schema
        .iter()
        .map(|(_, dt)| Column::with_capacity(*dt, total))
        .collect();
    for rb in rs.batches() {
        let n = rb.len();
        if n == 0 {
            continue;
        }
        for (dst, src) in cols.iter_mut().zip(rb.columns()) {
            dst.append(src, 0..n);
        }
    }
    (cols, total)
}

/// Estimates memory bytes of one build-side row stored in columnar form.
fn estimate_columnar_build_bytes(cols: &[Column], rows: usize) -> usize {
    let mut bytes = rows * (cols.len() * std::mem::size_of::<i64>() + std::mem::size_of::<usize>());
    for col in cols {
        match col.data() {
            ColumnVec::Text(v) => {
                for s in v {
                    bytes += s.len();
                }
            }
            ColumnVec::Dict(d) => {
                for s in d.dict.iter().chain(d.extra().iter()) {
                    bytes += s.len();
                }
            }
            ColumnVec::Json(v) => {
                for j in v {
                    bytes += j.as_str().len();
                }
            }
            ColumnVec::Bytes(v) => {
                for b in v {
                    bytes += b.len();
                }
            }
            _ => {}
        }
    }
    bytes
}

/// Gathers `col` by optional row indices (`None` emits `NULL`), used for `LEFT JOIN`.
fn gather_column_opt(col: &Column, rows: &[Option<usize>]) -> Column {
    let mut out = Column::with_capacity(col.data_type(), rows.len());
    for opt in rows {
        match opt {
            Some(idx) => out.push_from(col, *idx),
            None => out.push(&Value::Null),
        }
    }
    out
}

/// Columnar fast path for single-key `Int64`-backed equijoins (`Int64`, `Date`, `Timestamp`,
/// `Decimal` with matching `DataType`) without residual `filter`.
///
/// Returns `Ok(None)` when the join does not qualify so the caller falls back to the general
/// row-based hash join.
fn try_hash_join_i64_columnar(
    kind: JoinKind,
    left_rs: &ResultSet,
    right_rs: &ResultSet,
    on: &[(usize, usize)],
    out_schema: &Schema,
    out_sources: Option<&[(bool, usize)]>,
    memory_budget: usize,
) -> Result<Option<ResultSet>> {
    let _t = profile::timer(Phase::JoinProbe);
    let joined = hash_join_i64_columnar(
        kind,
        left_rs,
        right_rs,
        on,
        out_schema,
        out_sources,
        memory_budget,
    )?;
    if joined.is_some() {
        profile::count(Counter::JoinProbeRows, left_rs.row_count() as u64);
        profile::count(Counter::JoinBuildRows, right_rs.row_count() as u64);
    }
    Ok(joined)
}

/// [`try_hash_join_i64_columnar`], untimed.
fn hash_join_i64_columnar(
    kind: JoinKind,
    left_rs: &ResultSet,
    right_rs: &ResultSet,
    on: &[(usize, usize)],
    out_schema: &Schema,
    out_sources: Option<&[(bool, usize)]>,
    memory_budget: usize,
) -> Result<Option<ResultSet>> {
    if on.len() != 1 {
        return Ok(None);
    }
    let (l_key_pos, r_key_pos) = on[0];
    let l_dt = left_rs.columns()[l_key_pos].1;
    let r_dt = right_rs.columns()[r_key_pos].1;
    if l_dt != r_dt || l_dt.physical() != rizzdb_core::PhysicalType::I64 {
        return Ok(None);
    }

    let (left_cols, left_len) = consolidate_columns(left_rs);
    let (right_cols, right_len) = consolidate_columns(right_rs);
    if left_len == 0 {
        return Ok(Some(ResultSet::new(out_schema.clone(), Vec::new())));
    }

    let build_sources = |out_src: Option<&[(bool, usize)]>| -> Vec<(bool, usize)> {
        if let Some(s) = out_src {
            s.to_vec()
        } else {
            let mut v: Vec<(bool, usize)> = (0..left_cols.len()).map(|i| (false, i)).collect();
            if matches!(kind, JoinKind::Inner | JoinKind::Left) {
                v.extend((0..right_cols.len()).map(|i| (true, i)));
            }
            v
        }
    };

    if right_len == 0 {
        return match kind {
            JoinKind::Inner | JoinKind::Semi => {
                Ok(Some(ResultSet::new(out_schema.clone(), Vec::new())))
            }
            JoinKind::Anti => {
                let srcs = build_sources(out_sources);
                let cols: Vec<Column> = srcs.iter().map(|&(_, p)| left_cols[p].clone()).collect();
                Ok(Some(ResultSet::new(
                    out_schema.clone(),
                    vec![ResultBatch::new(cols)],
                )))
            }
            JoinKind::Left => {
                let srcs = build_sources(out_sources);
                let nulls: Vec<Option<usize>> = vec![None; left_len];
                let cols: Vec<Column> = srcs
                    .iter()
                    .map(|&(is_right, p)| {
                        if is_right {
                            gather_column_opt(&right_cols[p], &nulls)
                        } else {
                            left_cols[p].clone()
                        }
                    })
                    .collect();
                Ok(Some(ResultSet::new(
                    out_schema.clone(),
                    vec![ResultBatch::new(cols)],
                )))
            }
        };
    }

    let (ColumnVec::Int64(l_keys), ColumnVec::Int64(r_keys)) =
        (left_cols[l_key_pos].data(), right_cols[r_key_pos].data())
    else {
        return Ok(None);
    };
    let l_val = left_cols[l_key_pos].validity();
    let r_val = right_cols[r_key_pos].validity();

    let srcs = build_sources(out_sources);

    match kind {
        JoinKind::Inner => {
            let swap_inner = left_len < right_len;
            let (build_cols, build_keys, build_val, build_len, probe_keys, probe_val, probe_len) =
                if swap_inner {
                    (
                        &left_cols, l_keys, l_val, left_len, r_keys, r_val, right_len,
                    )
                } else {
                    (
                        &right_cols,
                        r_keys,
                        r_val,
                        right_len,
                        l_keys,
                        l_val,
                        left_len,
                    )
                };

            let mut build_budget = JoinBudget::new(memory_budget);
            build_budget.add(estimate_columnar_build_bytes(build_cols, build_len))?;
            build_budget.flush()?;

            let mut table: HashMap<i64, Vec<usize>, BuildHasherDefault<FxHasher>> =
                HashMap::with_capacity_and_hasher(
                    build_len,
                    BuildHasherDefault::<FxHasher>::default(),
                );
            for idx in 0..build_len {
                if idx & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                if !build_val[idx] {
                    continue;
                }
                let entry = table.entry(build_keys[idx]);
                let mut delta = std::mem::size_of::<usize>();
                if matches!(entry, std::collections::hash_map::Entry::Vacant(_)) {
                    delta += std::mem::size_of::<i64>() + std::mem::size_of::<Vec<usize>>();
                }
                entry.or_default().push(idx);
                build_budget.add(delta)?;
            }
            build_budget.flush()?;

            let mut probe_budget = JoinBudget::new(memory_budget);
            let out_row_est =
                srcs.len().max(1) * std::mem::size_of::<i64>() + 2 * std::mem::size_of::<usize>();
            let mut left_idx = Vec::with_capacity(probe_len.min(4096));
            let mut right_idx = Vec::with_capacity(probe_len.min(4096));
            let mut probe_ops = 0usize;
            for p_idx in 0..probe_len {
                if p_idx & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                if !probe_val[p_idx] {
                    continue;
                }
                if let Some(matches) = table.get(&probe_keys[p_idx]) {
                    probe_budget.add(matches.len().saturating_mul(out_row_est))?;
                    for &b_idx in matches {
                        probe_ops = probe_ops.wrapping_add(1);
                        if probe_ops & 0x3f == 0 {
                            crate::budget::check_cancel()?;
                        }
                        if swap_inner {
                            left_idx.push(b_idx);
                            right_idx.push(p_idx);
                        } else {
                            left_idx.push(p_idx);
                            right_idx.push(b_idx);
                        }
                    }
                }
            }
            probe_budget.flush()?;
            drop(table);
            drop(build_budget);
            crate::budget::check_cancel_now()?;

            if left_idx.is_empty() {
                return Ok(Some(ResultSet::new(out_schema.clone(), Vec::new())));
            }
            let mut out_cols = Vec::with_capacity(srcs.len());
            for &(is_right, p) in &srcs {
                crate::budget::check_cancel_now()?;
                out_cols.push(if is_right {
                    right_cols[p].gather(&right_idx)
                } else {
                    left_cols[p].gather(&left_idx)
                });
            }
            drop(left_idx);
            drop(right_idx);
            drop(probe_budget);
            let batch = ResultBatch::new(out_cols);
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            Ok(Some(ResultSet::new(out_schema.clone(), vec![batch])))
        }
        JoinKind::Left => {
            let mut build_budget = JoinBudget::new(memory_budget);
            build_budget.add(estimate_columnar_build_bytes(&right_cols, right_len))?;
            build_budget.flush()?;
            let mut table: HashMap<i64, Vec<usize>, BuildHasherDefault<FxHasher>> =
                HashMap::with_capacity_and_hasher(
                    right_len,
                    BuildHasherDefault::<FxHasher>::default(),
                );
            for idx in 0..right_len {
                if idx & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                if !r_val[idx] {
                    continue;
                }
                let entry = table.entry(r_keys[idx]);
                let mut delta = std::mem::size_of::<usize>();
                if matches!(entry, std::collections::hash_map::Entry::Vacant(_)) {
                    delta += std::mem::size_of::<i64>() + std::mem::size_of::<Vec<usize>>();
                }
                entry.or_default().push(idx);
                build_budget.add(delta)?;
            }
            build_budget.flush()?;

            let mut probe_budget = JoinBudget::new(memory_budget);
            let out_row_est = srcs.len().max(1) * std::mem::size_of::<i64>()
                + 2 * std::mem::size_of::<Option<usize>>();
            let mut left_idx = Vec::with_capacity(left_len.min(4096));
            let mut right_opt = Vec::with_capacity(left_len.min(4096));
            let mut any_null = false;
            let mut probe_ops = 0usize;
            for l_idx in 0..left_len {
                if l_idx & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                if l_val[l_idx]
                    && let Some(matches) = table.get(&l_keys[l_idx])
                {
                    probe_budget.add(matches.len().saturating_mul(out_row_est))?;
                    for &r_idx in matches {
                        probe_ops = probe_ops.wrapping_add(1);
                        if probe_ops & 0x3f == 0 {
                            crate::budget::check_cancel()?;
                        }
                        left_idx.push(l_idx);
                        right_opt.push(Some(r_idx));
                    }
                } else {
                    probe_budget.add(out_row_est)?;
                    left_idx.push(l_idx);
                    right_opt.push(None);
                    any_null = true;
                }
            }
            probe_budget.flush()?;
            drop(table);
            drop(build_budget);
            crate::budget::check_cancel_now()?;

            let right_dense: Vec<usize> = if any_null {
                Vec::new()
            } else {
                right_opt.iter().map(|o| o.expect("no nulls")).collect()
            };
            let out_cols: Vec<Column> = srcs
                .iter()
                .map(|&(is_right, p)| {
                    if !is_right {
                        left_cols[p].gather(&left_idx)
                    } else if !any_null {
                        right_cols[p].gather(&right_dense)
                    } else {
                        gather_column_opt(&right_cols[p], &right_opt)
                    }
                })
                .collect();
            drop(left_idx);
            drop(right_opt);
            drop(right_dense);
            drop(probe_budget);
            let batch = ResultBatch::new(out_cols);
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            Ok(Some(ResultSet::new(out_schema.clone(), vec![batch])))
        }
        JoinKind::Semi | JoinKind::Anti => {
            let mut build_budget = JoinBudget::new(memory_budget);
            build_budget.add(estimate_columnar_build_bytes(&right_cols, right_len))?;
            build_budget.flush()?;
            let mut set: HashSet<i64, BuildHasherDefault<FxHasher>> =
                HashSet::with_capacity_and_hasher(
                    right_len,
                    BuildHasherDefault::<FxHasher>::default(),
                );
            for idx in 0..right_len {
                if idx & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                if r_val[idx] && set.insert(r_keys[idx]) {
                    build_budget.add(std::mem::size_of::<i64>())?;
                }
            }
            build_budget.flush()?;
            let want_match = kind == JoinKind::Semi;
            let mut left_idx = Vec::new();
            for l_idx in 0..left_len {
                if l_idx & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let matched = l_val[l_idx] && set.contains(&l_keys[l_idx]);
                if matched == want_match {
                    left_idx.push(l_idx);
                }
            }
            drop(set);
            drop(build_budget);
            if left_idx.is_empty() {
                return Ok(Some(ResultSet::new(out_schema.clone(), Vec::new())));
            }
            let out_cols: Vec<Column> = srcs
                .iter()
                .map(|&(_, p)| left_cols[p].gather(&left_idx))
                .collect();
            let batch = ResultBatch::new(out_cols);
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            Ok(Some(ResultSet::new(out_schema.clone(), vec![batch])))
        }
    }
}

/// Converts a slice of output rows into a [`ResultSet`] with `schema`.
fn rows_to_result_set(schema: &Schema, rows: &[Vec<Value>]) -> ResultSet {
    if rows.is_empty() {
        return ResultSet::new(schema.clone(), Vec::new());
    }
    let mut columns: Vec<Column> = schema
        .iter()
        .map(|(_, dt): &(String, DataType)| Column::with_capacity(*dt, rows.len()))
        .collect();
    for row in rows {
        for (col, val) in columns.iter_mut().zip(row) {
            col.push(val);
        }
    }
    ResultSet::new(schema.clone(), vec![ResultBatch::new(columns)])
}

/// Executes a hash join (`Inner`, `Left`, `Semi`, `Anti`) under `memory_budget`.
///
/// For `Inner`, builds the hash table on the smaller input while preserving output column
/// order (`left ++ right`). For `Left`, `Semi`, and `Anti`, builds on `right` and probes with
/// `left`.
fn hash_join(
    kind: JoinKind,
    left_rs: &ResultSet,
    right_rs: &ResultSet,
    on: &[(usize, usize)],
    filter: Option<&BoundExpr>,
    schema: &Schema,
    memory_budget: usize,
) -> Result<ResultSet> {
    if filter.is_none()
        && let Some(rs) =
            try_hash_join_i64_columnar(kind, left_rs, right_rs, on, schema, None, memory_budget)?
    {
        return Ok(rs);
    }
    let _t = profile::timer(Phase::JoinProbe);
    profile::count(Counter::JoinProbeRows, left_rs.row_count() as u64);
    profile::count(Counter::JoinBuildRows, right_rs.row_count() as u64);
    // Charge the row form of both inputs transiently (refunded when the join finishes).
    let mut input_guard = crate::budget::BudgetGuard::new();
    if crate::budget::metered() {
        let value = std::mem::size_of::<Value>();
        input_guard.reserve(
            left_rs.row_count() * (left_rs.columns().len() * value + 24)
                + right_rs.row_count() * (right_rs.columns().len() * value + 24),
        )?;
    } else {
        crate::budget::check_cancel()?;
    }
    let left_rows = left_rs.to_rows();
    let right_rows = right_rs.to_rows();
    let left_width = left_rs.columns().len();
    let right_width = right_rs.columns().len();

    if left_rows.is_empty() {
        return Ok(ResultSet::new(schema.clone(), Vec::new()));
    }
    if right_rows.is_empty() {
        return match kind {
            JoinKind::Inner | JoinKind::Semi => Ok(ResultSet::new(schema.clone(), Vec::new())),
            JoinKind::Anti => Ok(rows_to_result_set(schema, &left_rows)),
            JoinKind::Left => {
                let nulls = vec![Value::Null; right_width];
                let out: Vec<Vec<Value>> = left_rows
                    .into_iter()
                    .map(|mut l| {
                        l.extend(nulls.iter().cloned());
                        l
                    })
                    .collect();
                Ok(rows_to_result_set(schema, &out))
            }
        };
    }

    // Cardinality-based build-side choice: for Inner joins, build on the smaller side.
    let swap_inner = kind == JoinKind::Inner && left_rows.len() < right_rows.len();

    // Cross join (no equijoin keys): nested loop with incremental output + build memory metering.
    if on.is_empty() {
        let mut build_budget = JoinBudget::new(memory_budget);
        for (i, r) in right_rows.iter().enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            build_budget.add(estimate_row_bytes(r))?;
        }
        build_budget.flush()?;
        let mut out_budget = JoinBudget::new(memory_budget);
        let out = cross_join(
            kind,
            &left_rows,
            &right_rows,
            right_width,
            filter,
            &mut out_budget,
        )?;
        out_budget.flush()?;
        drop(build_budget);
        let rs = rows_to_result_set(schema, &out);
        drop(out);
        drop(out_budget);
        drop(left_rows);
        drop(right_rows);
        drop(input_guard);
        return charged(rs);
    }

    if swap_inner {
        // Build on left, probe with right, still emit (left ++ right).
        let (table, build_budget) = build_hash_table(&left_rows, on, true, memory_budget)?;
        let mut out_budget = JoinBudget::new(memory_budget);
        let mut out = Vec::new();
        let mut combined = Vec::with_capacity(left_width + right_width);
        let mut key_buf = Vec::with_capacity(on.len());
        let mut probe_ops = 0usize;
        for (ri, r) in right_rows.iter().enumerate() {
            if ri & 0x3f == 0 {
                crate::budget::check_cancel()?;
            }
            key_buf.clear();
            let mut has_null = false;
            for &(_, r_pos) in on {
                if r[r_pos] == Value::Null {
                    has_null = true;
                    break;
                }
                key_buf.push(r[r_pos].clone());
            }
            if has_null {
                continue;
            }
            if let Some(matches) = table.get(&JoinKey(key_buf.clone())) {
                for &l_idx in matches {
                    probe_ops = probe_ops.wrapping_add(1);
                    if probe_ops & 0x3f == 0 {
                        crate::budget::check_cancel()?;
                    }
                    combined.clear();
                    combined.extend_from_slice(&left_rows[l_idx]);
                    combined.extend_from_slice(r);
                    let keep = match filter {
                        Some(f) => eval_row_expr(f, &combined)? == Value::Bool(true),
                        None => true,
                    };
                    if keep {
                        out_budget.add(estimate_row_bytes(&combined))?;
                        out.push(combined.clone());
                    }
                }
            }
        }
        out_budget.flush()?;
        drop(table);
        drop(build_budget);
        let rs = rows_to_result_set(schema, &out);
        drop(out);
        drop(out_budget);
        drop(left_rows);
        drop(right_rows);
        drop(input_guard);
        return charged(rs);
    }

    // Standard path: build on right, probe with left.
    let (table, build_budget) = build_hash_table(&right_rows, on, false, memory_budget)?;
    let mut out_budget = JoinBudget::new(memory_budget);
    let mut out = Vec::new();
    let mut combined = Vec::with_capacity(left_width + right_width);
    let mut key_buf = Vec::with_capacity(on.len());
    let nulls = vec![Value::Null; right_width];

    let mut probe_ops = 0usize;
    for (li, l) in left_rows.iter().enumerate() {
        if li & 0x3f == 0 {
            crate::budget::check_cancel()?;
        }
        key_buf.clear();
        let mut has_null = false;
        for &(l_pos, _) in on {
            if l[l_pos] == Value::Null {
                has_null = true;
                break;
            }
            key_buf.push(l[l_pos].clone());
        }

        let candidates = if has_null {
            None
        } else {
            table.get(&JoinKey(key_buf.clone()))
        };

        let mut matched = false;
        if let Some(matches) = candidates {
            for &r_idx in matches {
                probe_ops = probe_ops.wrapping_add(1);
                if probe_ops & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                combined.clear();
                combined.extend_from_slice(l);
                combined.extend_from_slice(&right_rows[r_idx]);
                let keep = match filter {
                    Some(f) => eval_row_expr(f, &combined)? == Value::Bool(true),
                    None => true,
                };
                if keep {
                    matched = true;
                    match kind {
                        JoinKind::Inner | JoinKind::Left => {
                            out_budget.add(estimate_row_bytes(&combined))?;
                            out.push(combined.clone());
                        }
                        JoinKind::Semi | JoinKind::Anti => break,
                    }
                }
            }
        }

        match kind {
            JoinKind::Inner => {}
            JoinKind::Left => {
                if !matched {
                    combined.clear();
                    combined.extend_from_slice(l);
                    combined.extend_from_slice(&nulls);
                    out_budget.add(estimate_row_bytes(&combined))?;
                    out.push(combined.clone());
                }
            }
            JoinKind::Semi => {
                if matched {
                    out_budget.add(estimate_row_bytes(l))?;
                    out.push(l.clone());
                }
            }
            JoinKind::Anti => {
                if !matched {
                    out_budget.add(estimate_row_bytes(l))?;
                    out.push(l.clone());
                }
            }
        }
    }
    out_budget.flush()?;
    drop(table);
    drop(build_budget);
    let rs = rows_to_result_set(schema, &out);
    drop(out);
    drop(out_budget);
    drop(left_rows);
    drop(right_rows);
    drop(input_guard);
    charged(rs)
}

fn build_hash_table(
    build_rows: &[Vec<Value>],
    on: &[(usize, usize)],
    use_left_pos: bool,
    memory_budget: usize,
) -> Result<(JoinMap, JoinBudget)> {
    let _t = profile::timer(Phase::JoinBuild);
    let mut table: JoinMap = HashMap::with_hasher(BuildHasherDefault::<FxHasher>::default());
    let mut budget = JoinBudget::new(memory_budget);
    for (idx, row) in build_rows.iter().enumerate() {
        if idx & 0x3f == 0 {
            crate::budget::check_cancel()?;
        }
        budget.add(estimate_row_bytes(row))?;
        let mut key = Vec::with_capacity(on.len());
        let mut has_null = false;
        for &(l_pos, r_pos) in on {
            let pos = if use_left_pos { l_pos } else { r_pos };
            if row[pos] == Value::Null {
                has_null = true;
                break;
            }
            key.push(row[pos].clone());
        }
        if has_null {
            continue;
        }
        let entry = table.entry(JoinKey(key));
        let is_new = matches!(entry, std::collections::hash_map::Entry::Vacant(_));
        entry.or_default().push(idx);
        let mut delta = std::mem::size_of::<usize>();
        if is_new {
            delta += std::mem::size_of::<JoinKey>()
                + std::mem::size_of::<Vec<usize>>()
                + on.len() * std::mem::size_of::<Value>();
        }
        budget.add(delta)?;
    }
    budget.flush()?;
    Ok((table, budget))
}

fn cross_join(
    kind: JoinKind,
    left_rows: &[Vec<Value>],
    right_rows: &[Vec<Value>],
    right_width: usize,
    filter: Option<&BoundExpr>,
    out_budget: &mut JoinBudget,
) -> Result<Vec<Vec<Value>>> {
    let mut out = Vec::new();
    let mut combined = Vec::new();
    let nulls = vec![Value::Null; right_width];
    let mut iter_count = 0usize;
    for l in left_rows {
        let mut matched = false;
        for r in right_rows {
            iter_count = iter_count.wrapping_add(1);
            if iter_count & 0x3f == 0 {
                crate::budget::check_cancel()?;
            }
            combined.clear();
            combined.extend_from_slice(l);
            combined.extend_from_slice(r);
            let keep = match filter {
                Some(f) => eval_row_expr(f, &combined)? == Value::Bool(true),
                None => true,
            };
            if keep {
                matched = true;
                match kind {
                    JoinKind::Inner | JoinKind::Left => {
                        out_budget.add(estimate_row_bytes(&combined))?;
                        out.push(combined.clone());
                    }
                    JoinKind::Semi | JoinKind::Anti => break,
                }
            }
        }
        match kind {
            JoinKind::Inner => {}
            JoinKind::Left if !matched => {
                combined.clear();
                combined.extend_from_slice(l);
                combined.extend_from_slice(&nulls);
                out_budget.add(estimate_row_bytes(&combined))?;
                out.push(combined.clone());
            }
            JoinKind::Semi if matched => {
                out_budget.add(estimate_row_bytes(l))?;
                out.push(l.clone());
            }
            JoinKind::Anti if !matched => {
                out_budget.add(estimate_row_bytes(l))?;
                out.push(l.clone());
            }
            _ => {}
        }
    }
    Ok(out)
}
