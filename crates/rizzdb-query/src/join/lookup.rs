//! Streaming bounded-memory primary-key lookup join under `LIMIT` (with optional `ORDER BY`
//! on the driving table).
//!
//! When a `LIMIT k` (optionally over a `Sort` whose keys belong to the driving table, and an
//! optional `Project`) sits above a left-deep chain of `INNER` or `LEFT` equijoins where each
//! joined table is matched on its single-column `PRIMARY KEY`, every driving row produces at
//! most one joined row and preserves the driving table's order. Rather than building a hash
//! table over a potentially million-row parent table before sorting and discarding all but `k`
//! rows, we pull a bounded window of rows from the driving table (using `TopKOp` or an ordered
//! index in `O(window)` memory) and resolve each joined table with batched PK point lookups
//! (`Reader::get_many_by_pk_projected`).

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{Column, ColumnId, DataType, Result, ResultBatch, TableDef, TableId, Value};

use super::{
    JoinKey, PkLookup, charged, consolidate_columns, gather_column_opt, pk_lookup_target,
    row_matches_filters,
};
use crate::exec::run;
use crate::kernels::FxHasher;
use crate::logical::{JoinKind, LogicalPlan, Schema};
use crate::operators::TOP_K_MAX_LIMIT;
use crate::plan::plan_bound;
use crate::reader::Reader;
use crate::rewrite::combine_conjuncts;
use crate::{AccessPath, BoundExpr, BoundQuery, Order, ResultSet};

/// One PK-lookup join step above the driving table scan.
struct LookupStep<'p> {
    kind: JoinKind,
    target: PkLookup<'p>,
    /// Output width of `target` as a join input.
    side_width: usize,
    /// Positional column in the upstream (pre-step) join output that supplies the lookup key.
    upstream_key_pos: usize,
    /// `true` when this `INNER` join had the PK-looked-up table on its `left` child and the
    /// driving subtree on its `right` child.
    flipped: bool,
}

struct DrivingScan<'p> {
    table: TableId,
    def: &'p TableDef,
    /// Output `ColumnId`s of the driving `TableScan` node (in its schema order).
    scan_cols: Vec<ColumnId>,
    filters: &'p [BoundExpr],
    force: Option<AccessPath>,
}

struct LookupChain<'p> {
    driving: DrivingScan<'p>,
    /// Ordered from innermost (closest to `driving`) to outermost.
    steps: Vec<LookupStep<'p>>,
    /// Maps every output column position of the outermost `Join` to `(table_idx, col_pos)`
    /// where `table_idx == 0` is `driving` and `table_idx == 1..=steps.len()` is `steps[i - 1]`.
    col_origin: Vec<(usize, usize)>,
    /// Outermost join's schema.
    join_schema: Schema,
}

/// Attempts to evaluate `Limit { count, input }` (with optional `Sort` and `Project`) as a
/// bounded-window PK lookup join. Returns `Ok(None)` when the plan does not qualify or when
/// an `INNER JOIN` drops too many rows within `TOP_K_MAX_LIMIT`, allowing the caller to fall
/// back to the general hash-join path with identical semantics.
pub(super) fn try_eval_limit_pk_lookup_join(
    reader: &impl Reader,
    count: usize,
    sort_keys: &[(usize, Order)],
    node: &LogicalPlan,
) -> Result<Option<ResultSet>> {
    if count == 0 || count > TOP_K_MAX_LIMIT {
        return Ok(None);
    }

    // Unwrap optional `Project` directly over the join chain.
    let (join_node, out_to_join, out_schema) = match node {
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => {
            if !matches!(input.as_ref(), LogicalPlan::Join { .. }) {
                return Ok(None);
            }
            let map: Vec<usize> = columns.iter().map(|c| c.index()).collect();
            (input.as_ref(), map, schema.clone())
        }
        LogicalPlan::Join { schema, .. } => {
            let map: Vec<usize> = (0..schema.len()).collect();
            (node, map, schema.clone())
        }
        _ => return Ok(None),
    };

    let Some((chain, driving_sort_cols)) =
        extract_matching_chain(join_node, &out_to_join, sort_keys)
    else {
        return Ok(None);
    };

    // Track per-step key origins and verify every join key's type matches its target PK type.
    // Re-walk step schemas to map each step's `upstream_key_pos` into `(key_table, key_col_pos)`.
    let step_key_origins = resolve_step_key_origins(&chain);
    for (i, step) in chain.steps.iter().enumerate() {
        let (key_tbl, key_col_pos) = step_key_origins[i];
        let key_dt = table_col_type(&chain, key_tbl, key_col_pos);
        let pk_col = step.target.def.primary_key[0];
        let pk_dt = step.target.def.columns[pk_col.index()].data_type;
        if key_dt != pk_dt {
            return Ok(None);
        }
    }

    // Collect minimal needed columns per table (projection pruning across the entire chain).
    let num_tables = 1 + chain.steps.len();
    let mut needed_scan_pos: Vec<Vec<usize>> = vec![Vec::new(); num_tables];
    let push_uniq = |v: &mut Vec<usize>, pos: usize| -> usize {
        if let Some(idx) = v.iter().position(|&x| x == pos) {
            idx
        } else {
            v.push(pos);
            v.len() - 1
        }
    };

    let mut out_sources: Vec<(usize, usize)> = Vec::with_capacity(out_to_join.len());
    for &join_pos in &out_to_join {
        let (tbl, col_pos) = chain.col_origin[join_pos];
        let local_idx = push_uniq(&mut needed_scan_pos[tbl], col_pos);
        out_sources.push((tbl, local_idx));
    }
    let mut driving_order_by: Vec<(usize, Order)> = Vec::with_capacity(driving_sort_cols.len());
    for &(col_pos, order) in &driving_sort_cols {
        let local_idx = push_uniq(&mut needed_scan_pos[0], col_pos);
        driving_order_by.push((local_idx, order));
    }
    let mut step_key_local: Vec<(usize, usize)> = Vec::with_capacity(chain.steps.len());
    for &(key_tbl, key_col_pos) in &step_key_origins {
        let local_idx = push_uniq(&mut needed_scan_pos[key_tbl], key_col_pos);
        step_key_local.push((key_tbl, local_idx));
    }
    // Ensure the driving scan selects at least one column (e.g., if only parent columns were
    // projected and join keys were resolved; always true when `steps` is non-empty, guard anyway).
    if needed_scan_pos[0].is_empty() && !chain.driving.scan_cols.is_empty() {
        needed_scan_pos[0].push(0);
    }

    // Build driving table `select` ColumnIds and output schema once.
    let driving_select: Vec<ColumnId> = needed_scan_pos[0]
        .iter()
        .map(|&p| chain.driving.scan_cols[p])
        .collect();
    let driving_out_schema: Schema = driving_select
        .iter()
        .map(|c| {
            let col = &chain.driving.def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();

    // Precompute projected `ColumnId`s (output prefix + filter-only columns) and output
    // `DataType`s for each PK-looked-up table.
    let step_fetch_specs: Vec<(Vec<ColumnId>, Vec<DataType>)> = chain
        .steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let needed = &needed_scan_pos[i + 1];
            let mut cols: Vec<ColumnId> = needed.iter().map(|&p| step.target.columns[p]).collect();
            let out_types: Vec<DataType> = cols
                .iter()
                .map(|c| step.target.def.columns[c.index()].data_type)
                .collect();
            let mut filter_cols = Vec::new();
            for f in step.target.filters {
                f.columns(&mut filter_cols);
            }
            for c in filter_cols {
                if !cols.contains(&c) {
                    cols.push(c);
                }
            }
            if cols.is_empty() {
                cols.push(step.target.def.primary_key[0]);
            }
            (cols, out_types)
        })
        .collect();

    let driving_filter = combine_conjuncts(chain.driving.filters.to_vec());
    let mut window = count;

    loop {
        let bound = BoundQuery {
            filter: driving_filter.clone(),
            select: driving_select.clone(),
            group_by: Vec::new(),
            aggs: Vec::new(),
            order_by: driving_order_by.clone(),
            limit: Some(window),
            output: driving_out_schema.clone(),
        };
        let physical = plan_bound(
            reader,
            chain.driving.table,
            chain.driving.def.clone(),
            bound,
            chain.driving.force,
        )?;
        let driving_rs = run(reader, &physical)?;
        let driving_len = driving_rs.row_count();
        if driving_len == 0 {
            return Ok(Some(ResultSet::new(out_schema, Vec::new())));
        }

        let (driving_cols, cur_init_len) = consolidate_columns(&driving_rs);
        drop(driving_rs);

        let mut step_cols: Vec<Vec<Column>> = Vec::with_capacity(num_tables);
        step_cols.push(driving_cols);
        let mut cur_len = cur_init_len;

        for (i, step) in chain.steps.iter().enumerate() {
            let _t = profile::timer(Phase::JoinProbe);
            profile::count(Counter::JoinProbeRows, cur_len as u64);

            let (key_tbl, key_local_idx) = step_key_local[i];
            let key_col = &step_cols[key_tbl][key_local_idx];

            let mut distinct_map: HashMap<JoinKey, usize, BuildHasherDefault<FxHasher>> =
                HashMap::with_capacity_and_hasher(cur_len, BuildHasherDefault::default());
            let mut distinct_keys: Vec<Value> = Vec::with_capacity(cur_len);
            let mut row_to_distinct: Vec<Option<usize>> = Vec::with_capacity(cur_len);

            for r in 0..cur_len {
                let v = key_col.get(r);
                if v == Value::Null {
                    row_to_distinct.push(None);
                } else {
                    let jk = JoinKey(vec![v.clone()]);
                    let idx = match distinct_map.get(&jk) {
                        Some(&existing) => existing,
                        None => {
                            let next = distinct_keys.len();
                            distinct_keys.push(v);
                            distinct_map.insert(jk, next);
                            next
                        }
                    };
                    row_to_distinct.push(Some(idx));
                }
            }

            const PK_LOOKUP_CHUNK: usize = 256;
            let (fetch_cols, out_types) = &step_fetch_specs[i];
            let metered = crate::budget::metered();
            let mut step_guard = crate::budget::BudgetGuard::new();
            let mut parent_cols: Vec<Column> = out_types
                .iter()
                .map(|dt| Column::with_capacity(*dt, distinct_keys.len().min(PK_LOOKUP_CHUNK)))
                .collect();
            let mut distinct_to_row: Vec<Option<usize>> = Vec::with_capacity(distinct_keys.len());
            let mut next_row = 0usize;
            let mut fetched_total = 0u64;
            for key_chunk in distinct_keys.chunks(PK_LOOKUP_CHUNK) {
                crate::budget::check_cancel()?;
                let fetched =
                    reader.get_many_by_pk_projected(step.target.table, key_chunk, fetch_cols)?;
                fetched_total += fetched.len() as u64;
                let mut chunk_guard = crate::budget::BudgetGuard::new();
                if metered {
                    let chunk_bytes: usize = fetched
                        .iter()
                        .filter_map(|x| x.as_ref())
                        .map(|(_, vals)| crate::budget::row_values_bytes(vals))
                        .sum();
                    chunk_guard.reserve(chunk_bytes)?;
                }
                for item in fetched {
                    if let Some((_, vals)) = item
                        && row_matches_filters(step.target.filters, fetch_cols, &vals)?
                    {
                        if metered {
                            step_guard.reserve(crate::budget::row_values_bytes(
                                &vals[..parent_cols.len()],
                            ))?;
                        }
                        for (col, val) in parent_cols.iter_mut().zip(&vals) {
                            col.push(val);
                        }
                        distinct_to_row.push(Some(next_row));
                        next_row += 1;
                    } else {
                        distinct_to_row.push(None);
                    }
                }
            }
            profile::count(Counter::JoinBuildRows, fetched_total);

            match step.kind {
                JoinKind::Inner => {
                    let mut keep_prev: Vec<usize> = Vec::with_capacity(cur_len);
                    let mut keep_parent: Vec<usize> = Vec::with_capacity(cur_len);
                    for (r, d_opt) in row_to_distinct.iter().enumerate() {
                        if let Some(d_idx) = *d_opt
                            && let Some(p_idx) = distinct_to_row[d_idx]
                        {
                            keep_prev.push(r);
                            keep_parent.push(p_idx);
                        }
                    }
                    if keep_prev.len() < cur_len {
                        for prev_tbl_cols in &mut step_cols {
                            for col in prev_tbl_cols.iter_mut() {
                                *col = col.gather(&keep_prev);
                            }
                        }
                    }
                    cur_len = keep_prev.len();
                    let aligned: Vec<Column> = if needed_scan_pos[i + 1].is_empty() {
                        Vec::new()
                    } else {
                        parent_cols.iter().map(|c| c.gather(&keep_parent)).collect()
                    };
                    if metered {
                        crate::budget::charge(crate::budget::columns_bytes(&aligned, cur_len));
                    }
                    step_cols.push(aligned);
                }
                JoinKind::Left => {
                    let parent_opt: Vec<Option<usize>> = row_to_distinct
                        .iter()
                        .map(|d_opt| d_opt.and_then(|d_idx| distinct_to_row[d_idx]))
                        .collect();
                    let aligned: Vec<Column> = if needed_scan_pos[i + 1].is_empty() {
                        Vec::new()
                    } else {
                        parent_cols
                            .iter()
                            .map(|c| gather_column_opt(c, &parent_opt))
                            .collect()
                    };
                    if metered {
                        crate::budget::charge(crate::budget::columns_bytes(&aligned, cur_len));
                    }
                    step_cols.push(aligned);
                }
                JoinKind::Semi | JoinKind::Anti => unreachable!("filtered in extract_lookup_chain"),
            }
            drop(step_guard);

            crate::budget::check()?;
            if cur_len == 0 {
                break;
            }
        }

        // Complete if we have at least `count` surviving rows OR the driving scan was exhausted.
        if cur_len >= count || driving_len < window {
            let take = cur_len.min(count);
            if take == 0 {
                return Ok(Some(ResultSet::new(out_schema, Vec::new())));
            }
            let out_cols: Vec<Column> = if take == cur_len {
                out_sources
                    .iter()
                    .map(|&(tbl, idx)| step_cols[tbl][idx].clone())
                    .collect()
            } else {
                let sel: Vec<usize> = (0..take).collect();
                out_sources
                    .iter()
                    .map(|&(tbl, idx)| step_cols[tbl][idx].gather(&sel))
                    .collect()
            };
            let rs = ResultSet::new(out_schema, vec![ResultBatch::new(out_cols)]);
            return Ok(Some(charged(rs)?));
        }

        // An `INNER JOIN` dropped some rows from a full driving window; widen or fall back.
        // When a lookup-side filter is so selective that the observed survival rate cannot fill
        // `count` within `TOP_K_MAX_LIMIT`, bail out early so the general join path can use
        // indexes on the filtered lookup table instead of issuing thousands of futile PK probes.
        let has_filtered_inner = chain
            .steps
            .iter()
            .any(|s| s.kind == JoinKind::Inner && !s.target.filters.is_empty());
        if window >= TOP_K_MAX_LIMIT
            || (has_filtered_inner
                && driving_len >= 100
                && (cur_len == 0
                    || driving_len.saturating_mul(count) > TOP_K_MAX_LIMIT.saturating_mul(cur_len)))
        {
            return Ok(None);
        }
        window = window.saturating_mul(4).min(TOP_K_MAX_LIMIT);
    }
}

/// Extracts a PK-lookup chain whose driving table owns every `ORDER BY` key, trying normal
/// (`right` as lookup target) first and `prefer_flipped` (`left` as lookup target on `INNER`)
/// second when a 1:1 PK-to-PK join orders by its right table.
fn extract_matching_chain<'p>(
    node: &'p LogicalPlan,
    out_to_join: &[usize],
    sort_keys: &[(usize, Order)],
) -> Option<(LookupChain<'p>, Vec<(usize, Order)>)> {
    for prefer_flipped in [false, true] {
        let Some(chain) = extract_lookup_chain(node, prefer_flipped) else {
            continue;
        };
        let mut driving_sort_cols: Vec<(usize, Order)> = Vec::with_capacity(sort_keys.len());
        let mut ok = true;
        for &(out_pos, order) in sort_keys {
            let Some(&join_pos) = out_to_join.get(out_pos) else {
                ok = false;
                break;
            };
            let (tbl_idx, col_pos) = chain.col_origin[join_pos];
            if tbl_idx != 0 {
                ok = false;
                break;
            }
            driving_sort_cols.push((col_pos, order));
        }
        if ok {
            return Some((chain, driving_sort_cols));
        }
    }
    None
}

/// Unwraps a chain of PK-lookup joins down to a single driving `TableScan`.
fn extract_lookup_chain(node: &LogicalPlan, prefer_flipped: bool) -> Option<LookupChain<'_>> {
    let join_schema = node.schema();
    let mut rev_steps: Vec<LookupStep<'_>> = Vec::new();
    let mut cur = node;

    while let LogicalPlan::Join {
        kind,
        left,
        right,
        on,
        filter: None,
        ..
    } = cur
    {
        if !matches!(kind, JoinKind::Inner | JoinKind::Left) || on.len() != 1 {
            return None;
        }
        let (l_pos, r_pos) = on[0];
        let left_pk = (*kind == JoinKind::Inner)
            .then(|| pk_lookup_target(left, l_pos))
            .flatten();
        let right_pk = pk_lookup_target(right, r_pos);
        match (prefer_flipped, left_pk, right_pk) {
            (true, Some(target), _) | (false, Some(target), None) => {
                rev_steps.push(LookupStep {
                    kind: *kind,
                    target,
                    side_width: left.schema().len(),
                    upstream_key_pos: r_pos,
                    flipped: true,
                });
                cur = right;
            }
            (_, _, Some(target)) => {
                rev_steps.push(LookupStep {
                    kind: *kind,
                    target,
                    side_width: right.schema().len(),
                    upstream_key_pos: l_pos,
                    flipped: false,
                });
                cur = left;
            }
            _ => return None,
        }
    }

    if rev_steps.is_empty() {
        return None;
    }

    let LogicalPlan::TableScan {
        table,
        def,
        projection,
        filters,
        force,
    } = cur
    else {
        return None;
    };

    let scan_cols: Vec<ColumnId> = match projection {
        Some(cols) if !cols.is_empty() => cols.clone(),
        Some(_) => return None,
        None => def.live_columns().map(|(c, _)| c).collect(),
    };

    rev_steps.reverse();

    // Replay column provenance from driving table (`0`) through each join step (`1..=k`).
    let mut col_origin: Vec<(usize, usize)> = (0..scan_cols.len()).map(|p| (0, p)).collect();
    for (i, step) in rev_steps.iter().enumerate() {
        let tbl_idx = i + 1;
        let step_origins: Vec<(usize, usize)> =
            (0..step.side_width).map(|p| (tbl_idx, p)).collect();
        if step.flipped {
            let mut combined = step_origins;
            combined.extend(col_origin);
            col_origin = combined;
        } else {
            col_origin.extend(step_origins);
        }
    }

    Some(LookupChain {
        driving: DrivingScan {
            table: *table,
            def,
            scan_cols,
            filters,
            force: *force,
        },
        steps: rev_steps,
        col_origin,
        join_schema,
    })
}

/// Resolves each step's `upstream_key_pos` into `(table_idx, col_pos_in_table_scan)`.
fn resolve_step_key_origins(chain: &LookupChain<'_>) -> Vec<(usize, usize)> {
    let mut cur_origin: Vec<(usize, usize)> =
        (0..chain.driving.scan_cols.len()).map(|p| (0, p)).collect();
    let mut key_origins = Vec::with_capacity(chain.steps.len());
    for (i, step) in chain.steps.iter().enumerate() {
        key_origins.push(cur_origin[step.upstream_key_pos]);
        let tbl_idx = i + 1;
        let step_origins: Vec<(usize, usize)> =
            (0..step.side_width).map(|p| (tbl_idx, p)).collect();
        if step.flipped {
            let mut combined = step_origins;
            combined.extend(cur_origin);
            cur_origin = combined;
        } else {
            cur_origin.extend(step_origins);
        }
    }
    let _ = &chain.join_schema;
    key_origins
}

fn table_col_type(chain: &LookupChain<'_>, tbl_idx: usize, col_pos: usize) -> DataType {
    if tbl_idx == 0 {
        let cid = chain.driving.scan_cols[col_pos];
        chain.driving.def.columns[cid.index()].data_type
    } else {
        let step = &chain.steps[tbl_idx - 1];
        let cid = step.target.columns[col_pos];
        step.target.def.columns[cid.index()].data_type
    }
}
