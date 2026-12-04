//! Phase 62 (ISS-0034): a hash join whose probe side streams into its consumer.
//!
//! An `Aggregate` over a `Join` used to materialize both inputs and the whole join result
//! before folding it (the analytics "revenue by category" joined every `order_items` row:
//! three result sets of the fact table's size at once). Here the build side is evaluated and
//! hashed as before, and the probe side, a table scan, runs batch by batch
//! ([`run_each`](crate::exec::run_each)): each scan batch is probed, its joined output columns
//! are gathered and handed to the consumer, and dropped before the next one is read. Memory is
//! the build side plus one batch.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{Column, ColumnId, ColumnVec, DataType, Error, Physical, Result, Value};

use super::{
    ExecConfig, JoinKey, JoinMap, KEY_LOOKUP_MAX_KEYS, consolidate_columns,
    estimate_columnar_build_bytes, eval_child_pruned, gather_column_opt, lookup_by_keys,
    pk_lookup_target, prune_scan, scan_plan,
};
use crate::exec::run_each;
use crate::kernels::FxHasher;
use crate::logical::{JoinKind, LogicalPlan};
use crate::reader::Reader;

/// Receives one joined batch: the `needed_out` columns and their row count.
pub(super) type Sink<'s> = dyn FnMut(Vec<Column>, usize) -> Result<()> + 's;

/// Streams the join's `needed_out` columns (join output positions) into `sink`, a batch at a
/// time. `Ok(false)`, with nothing read, when neither side can be the streamed probe side: it
/// must be a table scan, and for a `Left`, `Semi` or `Anti` join the left side (every left row
/// is decided by its own matches).
///
/// The probe side is the larger table by the storage's row estimates; without estimates, the
/// side not joined on its primary key (a fact table joined to a dimension), else the left. When
/// the build side has at most [`KEY_LOOKUP_MAX_KEYS`] rows and the probe side is read by key
/// (Phase 60), its rows are point reads of the build side's keys instead of a scan.
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_join(
    reader: &impl Reader,
    kind: JoinKind,
    left: &LogicalPlan,
    right: &LogicalPlan,
    on: &[(usize, usize)],
    needed_out: &[usize],
    config: ExecConfig,
    sink: &mut Sink<'_>,
) -> Result<bool> {
    if on.is_empty() {
        return Ok(false);
    }
    let Some(probe_left) = probe_side(reader, kind, left, right, on) else {
        return Ok(false);
    };
    let left_width = left.schema().len();
    let emit_right = matches!(kind, JoinKind::Inner | JoinKind::Left);

    let mut left_needed: Vec<usize> = Vec::new();
    let mut right_needed: Vec<usize> = Vec::new();
    let push = |v: &mut Vec<usize>, p: usize| {
        if !v.contains(&p) {
            v.push(p);
        }
    };
    for &(l, r) in on {
        push(&mut left_needed, l);
        push(&mut right_needed, r);
    }
    for &pos in needed_out {
        if pos < left_width {
            push(&mut left_needed, pos);
        } else if emit_right {
            push(&mut right_needed, pos - left_width);
        }
    }
    let left_keys: Vec<usize> = on.iter().map(|&(l, _)| l).collect();
    let right_keys: Vec<usize> = on.iter().map(|&(_, r)| r).collect();
    let (probe, build, probe_needed, build_needed, probe_keys, build_keys) = if probe_left {
        (
            left,
            right,
            left_needed,
            right_needed,
            left_keys,
            right_keys,
        )
    } else {
        (
            right,
            left,
            right_needed,
            left_needed,
            right_keys,
            left_keys,
        )
    };
    // Each output column: (from the probe side, position in its side's output).
    let sources: Vec<(bool, usize)> = needed_out
        .iter()
        .map(|&pos| {
            let is_left = pos < left_width;
            let side_pos = if is_left { pos } else { pos - left_width };
            (is_left == probe_left, side_pos)
        })
        .collect();

    let (build_rs, build_map) = eval_child_pruned(reader, build, &build_needed, config)?;
    let lookup = if kind == JoinKind::Inner
        && build_rs.row_count() <= KEY_LOOKUP_MAX_KEYS
        && let [probe_key] = probe_keys[..]
        && let Some(target) = pk_lookup_target(probe, probe_key)
    {
        lookup_by_keys(
            reader,
            &target,
            &probe_needed,
            &build_rs,
            build_map[build_keys[0]],
        )?
    } else {
        None
    };
    let (build_cols, build_len) = consolidate_columns(&build_rs);
    drop(build_rs);
    // The build side's text columns, gathered once per probe batch, as dictionaries: a gather
    // copies a code instead of an `Arc` (an atomic increment a row), and a grouping by such a
    // column takes its codes (a star join grouped by a dimension's name). Keys stay as read.
    let build_cols: Vec<Column> = build_cols
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            if build_keys.iter().any(|&k| build_map[k] == i) {
                c
            } else {
                c.to_dict().unwrap_or(c)
            }
        })
        .collect();
    if build_len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi) {
        return Ok(true);
    }
    let build_key_cols: Vec<&Column> = build_keys
        .iter()
        .map(|&p| &build_cols[build_map[p]])
        .collect();
    let probe_schema = probe.schema();
    let probe_types: Vec<DataType> = probe_keys.iter().map(|&p| probe_schema[p].1).collect();
    profile::count(Counter::JoinBuildRows, build_len as u64);
    let table = profile::timed(Phase::JoinBuild, || {
        BuildTable::new(
            &build_key_cols,
            build_len,
            &probe_types,
            &build_cols,
            config.join_memory_budget,
        )
    })?;
    // Phase 64 (ISS-0037): the build side's columns and table.
    crate::budget::charge_checked(
        estimate_columnar_build_bytes(&build_cols, build_len) + build_len * 24,
    )?;

    let mut probe_batch = |cols: &[Column], len: usize, probe_map: &[usize]| -> Result<()> {
        let _t = profile::timer(Phase::JoinProbe);
        profile::count(Counter::JoinProbeRows, len as u64);
        let keys: Vec<&Column> = probe_keys.iter().map(|&p| &cols[probe_map[p]]).collect();
        let (p_idx, b_idx) = table.probe(kind, &keys, len);
        if p_idx.is_empty() {
            return Ok(());
        }
        let out: Vec<Column> = sources
            .iter()
            .map(|&(from_probe, p)| {
                if from_probe {
                    cols[probe_map[p]].gather(&p_idx)
                } else {
                    gather_build(&build_cols[build_map[p]], &b_idx)
                }
            })
            .collect();
        sink(out, p_idx.len())
    };

    if let Some((rs, map)) = lookup {
        for rb in rs.batches() {
            probe_batch(rb.columns(), rb.len(), &map)?;
        }
        return Ok(true);
    }
    let (scan_node, probe_map) = prune_scan(probe, &probe_needed)
        .unwrap_or_else(|| (probe.clone(), (0..probe_schema.len()).collect()));
    let plan = scan_plan(reader, &scan_node)?.expect("the probe side is a table scan");
    run_each(reader, &plan, |rb| {
        probe_batch(rb.columns(), rb.len(), &probe_map)
    })?;
    Ok(true)
}

/// Whether the left side is the probe side (`None`: no side can stream).
fn probe_side(
    reader: &impl Reader,
    kind: JoinKind,
    left: &LogicalPlan,
    right: &LogicalPlan,
    on: &[(usize, usize)],
) -> Option<bool> {
    let is_scan = |p: &LogicalPlan| matches!(p, LogicalPlan::TableScan { .. });
    match (is_scan(left), kind == JoinKind::Inner && is_scan(right)) {
        (false, false) => None,
        (true, false) => Some(true),
        (false, true) => Some(false),
        (true, true) => {
            if let (Some(l), Some(r)) = (rows_estimate(reader, left), rows_estimate(reader, right))
            {
                return Some(l >= r);
            }
            let left_pk = keyed_by_pk(left, on.iter().map(|&(l, _)| l));
            let right_pk = keyed_by_pk(right, on.iter().map(|&(_, r)| r));
            Some(!left_pk || right_pk)
        }
    }
}

fn rows_estimate(reader: &impl Reader, side: &LogicalPlan) -> Option<u64> {
    match side {
        LogicalPlan::TableScan { table, .. } => reader.table_rows_estimate(*table),
        _ => None,
    }
}

/// Whether the table scan `side`'s output columns at `positions` are its primary key.
fn keyed_by_pk(side: &LogicalPlan, positions: impl Iterator<Item = usize>) -> bool {
    let LogicalPlan::TableScan {
        def, projection, ..
    } = side
    else {
        return false;
    };
    let out: Vec<ColumnId> = match projection {
        Some(cols) if !cols.is_empty() => cols.clone(),
        Some(_) => return false,
        None => def.live_columns().map(|(c, _)| c).collect(),
    };
    let mut cols: Vec<ColumnId> = positions.filter_map(|p| out.get(p).copied()).collect();
    let mut pk = def.primary_key.clone();
    cols.sort_unstable();
    cols.dedup();
    pk.sort_unstable();
    !pk.is_empty() && cols == pk
}

/// `col` gathered at the build rows (`None`: a `LEFT JOIN`'s `NULL`).
fn gather_build(col: &Column, rows: &[Option<usize>]) -> Column {
    let all: Option<Vec<usize>> = rows.iter().copied().collect();
    match all {
        Some(rows) => col.gather(&rows),
        None => gather_column_opt(col, rows),
    }
}

/// The build side's hash table: build row indexes by key (`NULL` keys are left out).
enum BuildTable {
    /// One key of an `i64`-backed type on both sides.
    I64(HashMap<i64, Vec<usize>, BuildHasherDefault<FxHasher>>),
    /// Any other keys, as values.
    Values(JoinMap),
}

/// The `i64` of row `i` of an `i64`-backed column (`None` for `NULL`).
fn i64_at(col: &Column, i: usize) -> Option<i64> {
    if !col.validity()[i] {
        return None;
    }
    match col.data() {
        ColumnVec::Int64(v) => Some(v[i]),
        _ => match col.get(i).physical() {
            Physical::I64(x) => Some(x),
            _ => None,
        },
    }
}

/// The key of row `i` (`None` when one of its values is `NULL`).
fn key_at(keys: &[&Column], i: usize) -> Option<JoinKey> {
    let mut key = Vec::with_capacity(keys.len());
    for col in keys {
        let v = col.get(i);
        if v == Value::Null {
            return None;
        }
        key.push(v);
    }
    Some(JoinKey(key))
}

impl BuildTable {
    /// Hashes the `len` build rows by `keys` under `memory_budget` (the build columns and the
    /// table, as the materializing join counts them).
    fn new(
        keys: &[&Column],
        len: usize,
        probe_types: &[DataType],
        build_cols: &[Column],
        memory_budget: usize,
    ) -> Result<Self> {
        let mut used = estimate_columnar_build_bytes(build_cols, len);
        let over = |used: usize| {
            (used > memory_budget).then_some(Error::MemoryBudgetExceeded {
                used,
                budget: memory_budget,
            })
        };
        if let Some(e) = over(used) {
            return Err(e);
        }
        let entry_bytes = std::mem::size_of::<JoinKey>()
            + std::mem::size_of::<Vec<usize>>()
            + keys.len() * std::mem::size_of::<Value>();
        let hasher = BuildHasherDefault::<FxHasher>::default();
        if let ([key], [probe_type]) = (keys, probe_types)
            && key.data_type() == *probe_type
            && probe_type.physical() == rizzdb_core::PhysicalType::I64
        {
            let mut table: HashMap<i64, Vec<usize>, _> =
                HashMap::with_capacity_and_hasher(len, hasher);
            for i in 0..len {
                let Some(k) = i64_at(key, i) else { continue };
                let entry = table.entry(k);
                if matches!(entry, std::collections::hash_map::Entry::Vacant(_)) {
                    used += std::mem::size_of::<i64>() + std::mem::size_of::<Vec<usize>>();
                }
                entry.or_default().push(i);
                used += std::mem::size_of::<usize>();
                if let Some(e) = over(used) {
                    return Err(e);
                }
            }
            return Ok(Self::I64(table));
        }
        let mut table: JoinMap = HashMap::with_hasher(hasher);
        for i in 0..len {
            let Some(k) = key_at(keys, i) else { continue };
            let entry = table.entry(k);
            if matches!(entry, std::collections::hash_map::Entry::Vacant(_)) {
                used += entry_bytes;
            }
            entry.or_default().push(i);
            used += std::mem::size_of::<usize>();
            if let Some(e) = over(used) {
                return Err(e);
            }
        }
        Ok(Self::Values(table))
    }

    fn get(&self, keys: &[&Column], i: usize) -> Option<&[usize]> {
        match self {
            Self::I64(t) => t.get(&i64_at(keys[0], i)?).map(Vec::as_slice),
            Self::Values(t) => t.get(&key_at(keys, i)?).map(Vec::as_slice),
        }
    }

    /// The joined pairs of `len` probe rows, in probe order: probe row indexes and their build
    /// rows (`None` for an unmatched `LEFT JOIN` row and for `Semi` / `Anti` rows, which emit no
    /// build column).
    fn probe(
        &self,
        kind: JoinKind,
        keys: &[&Column],
        len: usize,
    ) -> (Vec<usize>, Vec<Option<usize>>) {
        let mut p_idx = Vec::new();
        let mut b_idx = Vec::new();
        for i in 0..len {
            let matches = self.get(keys, i).unwrap_or(&[]);
            match kind {
                JoinKind::Inner | JoinKind::Left => {
                    for &b in matches {
                        p_idx.push(i);
                        b_idx.push(Some(b));
                    }
                    if kind == JoinKind::Left && matches.is_empty() {
                        p_idx.push(i);
                        b_idx.push(None);
                    }
                }
                JoinKind::Semi | JoinKind::Anti => {
                    if matches.is_empty() == (kind == JoinKind::Anti) {
                        p_idx.push(i);
                        b_idx.push(None);
                    }
                }
            }
        }
        (p_idx, b_idx)
    }
}
