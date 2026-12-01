//! Hash join and general [`LogicalPlan`] execution (Phase 33).
//!
//! Executes arbitrary composed [`LogicalPlan`] trees — including multi-way joins
//! (`Inner`, `Left`, `Semi`, `Anti`) and `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`
//! above joins — while delegating pure single-table subtrees to the physical planner
//! (`plan_bound` + `run`) so base scans keep full index/columnar pushdown and cost-based
//! access-path selection.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

use rizzdb_core::{Batch, Column, ColumnId, DataType, Error, Result, ResultBatch, RowId, Value};

use crate::exec::{Aggregator, emit, order_rows, run};
use crate::kernels::{FxHasher, Layout, select};
use crate::logical::{JoinKind, LogicalPlan, Schema};
use crate::plan::plan_bound;
use crate::reader::Reader;
use crate::rewrite::{combine_conjuncts, optimize};
use crate::{BoundExpr, BoundQuery, Order, ResultSet};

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

/// Evaluates a bound expression on a single combined row (positional `ColumnId`).
fn eval_row_expr(e: &BoundExpr, row: &[Value]) -> Value {
    match e {
        BoundExpr::Column(c, _) => row[c.index()].clone(),
        BoundExpr::Literal(v) => v.clone(),
        BoundExpr::Cmp(op, a, b) => match eval_row_expr(a, row).sql_cmp(&eval_row_expr(b, row)) {
            None => Value::Null,
            Some(ord) => Value::Bool(op.holds(ord)),
        },
        BoundExpr::And(a, b) => match (eval_row_expr(a, row), eval_row_expr(b, row)) {
            (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
            (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
            _ => Value::Null,
        },
        BoundExpr::Or(a, b) => match (eval_row_expr(a, row), eval_row_expr(b, row)) {
            (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
            (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
            _ => Value::Null,
        },
        BoundExpr::Not(a) => match eval_row_expr(a, row) {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        BoundExpr::IsNull(a) => Value::Bool(eval_row_expr(a, row) == Value::Null),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => crate::ast::eval_like(
            &eval_row_expr(expr, row),
            &eval_row_expr(pattern, row),
            *negated,
        ),
    }
}

fn eval_node(reader: &impl Reader, node: &LogicalPlan, config: ExecConfig) -> Result<ResultSet> {
    match node {
        LogicalPlan::Empty { schema } => Ok(ResultSet::new(schema.clone(), Vec::new())),
        LogicalPlan::TableScan {
            table,
            def,
            projection,
            filters,
            force,
        } => {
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
                let sel = select(Some(predicate), &batch, &layout);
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
            // If input is a TableScan, map table ColumnIds to its output positions.
            let pos_map = resolve_column_positions(input, columns);
            let child = eval_node(reader, input, config)?;
            let mut out_batches = Vec::new();
            for rb in child.batches() {
                if rb.is_empty() {
                    continue;
                }
                let cols: Vec<Column> = pos_map.iter().map(|&p| rb.columns()[p].clone()).collect();
                out_batches.push(ResultBatch::new(cols));
            }
            Ok(ResultSet::new(schema.clone(), out_batches))
        }
        LogicalPlan::Aggregate {
            group_by,
            aggs,
            schema,
            input,
        } => {
            // Map group_by and agg input columns to child's positional indices.
            let child_schema = input.schema();
            let col_pos = |c: ColumnId| resolve_one_position(input, c);
            let mapped_group: Vec<ColumnId> = group_by
                .iter()
                .map(|c| ColumnId::new(u16::try_from(col_pos(*c)).expect("fits in u16")))
                .collect();
            let mapped_aggs = aggs
                .iter()
                .map(|a| crate::BoundAgg {
                    func: a.func,
                    column: a
                        .column
                        .map(|c| ColumnId::new(u16::try_from(col_pos(c)).expect("fits in u16"))),
                    input: a.input,
                })
                .collect();
            let bound = BoundQuery {
                filter: None,
                select: Vec::new(),
                group_by: mapped_group,
                aggs: mapped_aggs,
                order_by: Vec::new(),
                limit: None,
                output: schema.clone(),
            };
            let child = eval_node(reader, input, config)?;
            let needed: Vec<ColumnId> = (0..child_schema.len())
                .map(|i| ColumnId::new(u16::try_from(i).expect("fits in u16")))
                .collect();
            let layout = Layout(&needed);
            let mut agg = Aggregator::new(&bound);
            for rb in child.batches() {
                if rb.is_empty() {
                    continue;
                }
                let batch = Batch {
                    row_ids: (0..rb.len() as u64).map(RowId::new).collect(),
                    columns: rb.columns().to_vec(),
                };
                agg.fold_all(&layout, &batch);
            }
            let (out, _) = agg.finish()?;
            Ok(ResultSet::new(schema.clone(), out.into_iter().collect()))
        }
        LogicalPlan::Sort { keys, input } => {
            let child = eval_node(reader, input, config)?;
            sort_result_set(child, keys, None)
        }
        LogicalPlan::Limit { count, input } => {
            if let LogicalPlan::Sort {
                keys,
                input: sort_input,
            } = input.as_ref()
            {
                let child = eval_node(reader, sort_input, config)?;
                return sort_result_set(child, keys, Some(*count));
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
            let left_rs = eval_node(reader, left, config)?;
            let right_rs = eval_node(reader, right, config)?;
            hash_join(
                *kind,
                &left_rs,
                &right_rs,
                on,
                filter.as_ref(),
                schema,
                config.join_memory_budget,
            )
        }
    }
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

/// Consolidates batches of `rs`, sorts by `keys`, optionally truncates to `limit`.
fn sort_result_set(
    rs: ResultSet,
    keys: &[(usize, Order)],
    limit: Option<usize>,
) -> Result<ResultSet> {
    let schema = rs.columns().to_vec();
    let total = rs.row_count();
    if total == 0 || limit == Some(0) {
        return Ok(ResultSet::new(schema, Vec::new()));
    }
    let mut columns: Vec<Column> = schema
        .iter()
        .map(|(_, dt)| Column::with_capacity(*dt, total))
        .collect();
    for rb in rs.batches() {
        for r in 0..rb.len() {
            for (dst, src) in columns.iter_mut().zip(rb.columns()) {
                dst.push_from(src, r);
            }
        }
    }
    let sel: Vec<usize> = (0..total).collect();
    let mut order = {
        let refs: Vec<&Column> = columns.iter().collect();
        order_rows(&refs, keys, sel)
    };
    if let Some(n) = limit {
        order.truncate(n);
    }
    let positions: Vec<usize> = (0..columns.len()).collect();
    let (out, _) = emit(columns, total, &positions, &order);
    Ok(ResultSet::new(schema, out.into_iter().collect()))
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

    // Cross join (no equijoin keys): nested loop with memory budget check on build side.
    if on.is_empty() {
        let mut used = 0usize;
        for r in &right_rows {
            used += estimate_row_bytes(r);
            if used > memory_budget {
                return Err(Error::MemoryBudgetExceeded {
                    used,
                    budget: memory_budget,
                });
            }
        }
        return Ok(rows_to_result_set(
            schema,
            &cross_join(kind, &left_rows, &right_rows, right_width, filter),
        ));
    }

    if swap_inner {
        // Build on left, probe with right, still emit (left ++ right).
        let (table, _) = build_hash_table(&left_rows, on, true, memory_budget)?;
        let mut out = Vec::new();
        let mut combined = Vec::with_capacity(left_width + right_width);
        let mut key_buf = Vec::with_capacity(on.len());
        for r in &right_rows {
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
                    combined.clear();
                    combined.extend_from_slice(&left_rows[l_idx]);
                    combined.extend_from_slice(r);
                    if filter.is_none_or(|f| eval_row_expr(f, &combined) == Value::Bool(true)) {
                        out.push(combined.clone());
                    }
                }
            }
        }
        return Ok(rows_to_result_set(schema, &out));
    }

    // Standard path: build on right, probe with left.
    let (table, _) = build_hash_table(&right_rows, on, false, memory_budget)?;
    let mut out = Vec::new();
    let mut combined = Vec::with_capacity(left_width + right_width);
    let mut key_buf = Vec::with_capacity(on.len());
    let nulls = vec![Value::Null; right_width];

    for l in &left_rows {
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
                combined.clear();
                combined.extend_from_slice(l);
                combined.extend_from_slice(&right_rows[r_idx]);
                if filter.is_none_or(|f| eval_row_expr(f, &combined) == Value::Bool(true)) {
                    matched = true;
                    match kind {
                        JoinKind::Inner | JoinKind::Left => out.push(combined.clone()),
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
                    out.push(combined.clone());
                }
            }
            JoinKind::Semi => {
                if matched {
                    out.push(l.clone());
                }
            }
            JoinKind::Anti => {
                if !matched {
                    out.push(l.clone());
                }
            }
        }
    }

    Ok(rows_to_result_set(schema, &out))
}

fn build_hash_table(
    build_rows: &[Vec<Value>],
    on: &[(usize, usize)],
    use_left_pos: bool,
    memory_budget: usize,
) -> Result<(JoinMap, usize)> {
    let mut table: JoinMap = HashMap::with_hasher(BuildHasherDefault::<FxHasher>::default());
    let mut used = 0usize;
    for (idx, row) in build_rows.iter().enumerate() {
        used += estimate_row_bytes(row);
        if used > memory_budget {
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: memory_budget,
            });
        }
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
        used += std::mem::size_of::<usize>();
        if is_new {
            used += std::mem::size_of::<JoinKey>()
                + std::mem::size_of::<Vec<usize>>()
                + on.len() * std::mem::size_of::<Value>();
        }
        if used > memory_budget {
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: memory_budget,
            });
        }
    }
    Ok((table, used))
}

fn cross_join(
    kind: JoinKind,
    left_rows: &[Vec<Value>],
    right_rows: &[Vec<Value>],
    right_width: usize,
    filter: Option<&BoundExpr>,
) -> Vec<Vec<Value>> {
    let mut out = Vec::new();
    let mut combined = Vec::new();
    let nulls = vec![Value::Null; right_width];
    for l in left_rows {
        let mut matched = false;
        for r in right_rows {
            combined.clear();
            combined.extend_from_slice(l);
            combined.extend_from_slice(r);
            if filter.is_none_or(|f| eval_row_expr(f, &combined) == Value::Bool(true)) {
                matched = true;
                match kind {
                    JoinKind::Inner | JoinKind::Left => out.push(combined.clone()),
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
                out.push(combined.clone());
            }
            JoinKind::Semi if matched => out.push(l.clone()),
            JoinKind::Anti if !matched => out.push(l.clone()),
            _ => {}
        }
    }
    out
}
