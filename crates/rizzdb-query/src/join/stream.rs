//! Hash join whose probe side streams into its consumer.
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
/// the build side has at most [`KEY_LOOKUP_MAX_KEYS`] rows and the probe side is read by key,
/// its rows are point reads of the build side's keys instead of a scan.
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
    let effective_budget =
        super::effective_join_cap(config.join_memory_budget).unwrap_or(usize::MAX);
    let table = profile::timed(Phase::JoinBuild, || {
        BuildTable::new(
            &build_key_cols,
            build_len,
            &probe_types,
            &build_cols,
            effective_budget,
        )
    })?;
    // Charge the build side's columns and table transiently (refunded when stream_join ends).
    let mut build_guard = crate::budget::BudgetGuard::new();
    build_guard.reserve(estimate_columnar_build_bytes(&build_cols, build_len) + build_len * 24)?;

    const MAX_PROBE_CHUNK: usize = 4_096;
    let mut probe_batch = |cols: &[Column], len: usize, probe_map: &[usize]| -> Result<()> {
        crate::budget::check_cancel()?;
        let _t = profile::timer(Phase::JoinProbe);
        profile::count(Counter::JoinProbeRows, len as u64);
        let keys: Vec<&Column> = probe_keys.iter().map(|&p| &cols[probe_map[p]]).collect();
        if let Some((p_idx, matched)) = table.probe_dense(kind, &keys, len) {
            if p_idx.is_empty() {
                return Ok(());
            }
            let whole = p_idx.len() == len && p_idx.iter().enumerate().all(|(i, p)| i == *p);
            let mut out = Vec::with_capacity(sources.len());
            let mut chunk_guard = crate::budget::BudgetGuard::new();
            for (from_probe, p) in sources.iter().copied() {
                crate::budget::check_cancel_now()?;
                let col = if from_probe && whole {
                    cols[probe_map[p]].clone()
                } else if from_probe {
                    cols[probe_map[p]].gather(&p_idx)
                } else {
                    build_cols[build_map[p]].gather(&matched)
                };
                chunk_guard.reserve(crate::budget::columns_bytes(
                    std::slice::from_ref(&col),
                    p_idx.len(),
                ))?;
                out.push(col);
            }
            return sink(out, p_idx.len());
        }
        table.probe_chunked(kind, &keys, len, MAX_PROBE_CHUNK, |p_idx, b_idx| {
            let whole = p_idx.len() == len && p_idx.iter().enumerate().all(|(i, p)| i == *p);
            let mut out = Vec::with_capacity(sources.len());
            let mut chunk_guard = crate::budget::BudgetGuard::new();
            chunk_guard.reserve(p_idx.len().saturating_mul(
                std::mem::size_of::<usize>() + std::mem::size_of::<Option<usize>>(),
            ))?;
            for (from_probe, p) in sources.iter().copied() {
                crate::budget::check_cancel_now()?;
                let col = if from_probe && whole {
                    cols[probe_map[p]].clone()
                } else if from_probe {
                    cols[probe_map[p]].gather(p_idx)
                } else {
                    gather_build(&build_cols[build_map[p]], b_idx)
                };
                chunk_guard.reserve(crate::budget::columns_bytes(
                    std::slice::from_ref(&col),
                    p_idx.len(),
                ))?;
                out.push(col);
            }
            sink(out, p_idx.len())
        })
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

/// Probe rows and the build row of each.
type Pairs = (Vec<usize>, Vec<usize>);

/// The build side's hash table: build row indexes by key (`NULL` keys are left out).
enum BuildTable {
    /// One key of an `i64`-backed type on both sides.
    I64(HashMap<i64, Vec<usize>, BuildHasherDefault<FxHasher>>),
    /// One `i64` key, each value on one build row and the values close together (a table
    /// joined by its integer key): the build row of key `lo + i` at `rows[i]`, `u32::MAX` for
    /// none.
    Dense { lo: i64, rows: Vec<u32> },
    /// Any other keys, as values.
    Values(JoinMap),
}

/// The dense form of `table` ([`BuildTable::Dense`]) when every key has one row and the keys
/// span at most four slots a key (so it is no larger than the hash table).
fn dense(table: &HashMap<i64, Vec<usize>, BuildHasherDefault<FxHasher>>) -> Option<BuildTable> {
    let lo = *table.keys().min()?;
    let hi = *table.keys().max()?;
    let span = usize::try_from(i128::from(hi) - i128::from(lo)).ok()?;
    if span >= table.len().saturating_mul(4) || table.values().any(|rows| rows.len() != 1) {
        return None;
    }
    let mut rows = vec![u32::MAX; span + 1];
    for (k, at) in table {
        let slot = usize::try_from(i128::from(*k) - i128::from(lo)).expect("within the span");
        rows[slot] = u32::try_from(at[0]).ok().filter(|r| *r != u32::MAX)?;
    }
    Some(BuildTable::Dense { lo, rows })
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
                if i & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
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
            return Ok(dense(&table).unwrap_or(Self::I64(table)));
        }
        let mut table: JoinMap = HashMap::with_hasher(hasher);
        for i in 0..len {
            if i & 0x3f == 0 {
                crate::budget::check_cancel()?;
            }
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

    fn get<'a>(
        &'a self,
        keys: &[&Column],
        i: usize,
        one: &'a mut [usize; 1],
    ) -> Option<&'a [usize]> {
        match self {
            Self::I64(t) => t.get(&i64_at(keys[0], i)?).map(Vec::as_slice),
            Self::Dense { lo, rows } => {
                let k = i64_at(keys[0], i)?;
                let slot = usize::try_from(k.checked_sub(*lo)?).ok()?;
                let row = *rows.get(slot)?;
                (row != u32::MAX).then(|| {
                    one[0] = row as usize;
                    &one[..]
                })
            }
            Self::Values(t) => t.get(&key_at(keys, i)?).map(Vec::as_slice),
        }
    }

    /// [`BuildTable::probe`] of an inner join to unique integer keys by probe keys that are
    /// integers without a NULL: one slot read a row, the pairs written past the kept ones
    /// without a branch. `None` for any other join.
    fn probe_dense(&self, kind: JoinKind, keys: &[&Column], len: usize) -> Option<Pairs> {
        let (Self::Dense { lo, rows }, JoinKind::Inner, ColumnVec::Int64(v)) =
            (self, kind, keys[0].data())
        else {
            return None;
        };
        if !crate::kernels::all_valid(keys[0].validity()) {
            return None;
        }
        let mut p_idx = vec![0usize; len];
        let mut b_idx = vec![0usize; len];
        let mut m = 0;
        for (i, k) in v[..len].iter().enumerate() {
            // A key below `lo` wraps beyond the slots (the span is below 2^63).
            let slot = k.wrapping_sub(*lo) as u64;
            let row = usize::try_from(slot)
                .ok()
                .and_then(|s| rows.get(s))
                .copied()
                .unwrap_or(u32::MAX);
            p_idx[m] = i;
            b_idx[m] = row as usize;
            m += usize::from(row != u32::MAX);
        }
        p_idx.truncate(m);
        b_idx.truncate(m);
        Some((p_idx, b_idx))
    }

    /// Streams joined pairs of `len` probe rows in probe order, calling `emit` whenever
    /// `chunk_limit` pairs have been collected (and once at the end for any remainder).
    fn probe_chunked(
        &self,
        kind: JoinKind,
        keys: &[&Column],
        len: usize,
        chunk_limit: usize,
        mut emit: impl FnMut(&[usize], &[Option<usize>]) -> Result<()>,
    ) -> Result<()> {
        let cap = chunk_limit.max(1);
        let mut p_idx = Vec::with_capacity(cap.min(len.max(1)));
        let mut b_idx = Vec::with_capacity(cap.min(len.max(1)));
        let mut one = [0usize; 1];
        let mut ops = 0usize;
        for i in 0..len {
            if i & 0x3f == 0 {
                crate::budget::check_cancel()?;
            }
            let matches = self.get(keys, i, &mut one).unwrap_or(&[]);
            match kind {
                JoinKind::Inner | JoinKind::Left => {
                    for &b in matches {
                        ops = ops.wrapping_add(1);
                        if ops & 0x3f == 0 {
                            crate::budget::check_cancel()?;
                        }
                        p_idx.push(i);
                        b_idx.push(Some(b));
                        if p_idx.len() >= cap {
                            emit(&p_idx, &b_idx)?;
                            p_idx.clear();
                            b_idx.clear();
                        }
                    }
                    if kind == JoinKind::Left && matches.is_empty() {
                        p_idx.push(i);
                        b_idx.push(None);
                        if p_idx.len() >= cap {
                            emit(&p_idx, &b_idx)?;
                            p_idx.clear();
                            b_idx.clear();
                        }
                    }
                }
                JoinKind::Semi | JoinKind::Anti => {
                    if matches.is_empty() == (kind == JoinKind::Anti) {
                        p_idx.push(i);
                        b_idx.push(None);
                        if p_idx.len() >= cap {
                            emit(&p_idx, &b_idx)?;
                            p_idx.clear();
                            b_idx.clear();
                        }
                    }
                }
            }
        }
        if !p_idx.is_empty() {
            emit(&p_idx, &b_idx)?;
        }
        Ok(())
    }

    /// The joined pairs of `len` probe rows, in probe order: probe row indexes and their build
    /// rows (`None` for an unmatched `LEFT JOIN` row and for `Semi` / `Anti` rows, which emit no
    /// build column).
    #[cfg(test)]
    fn probe(
        &self,
        kind: JoinKind,
        keys: &[&Column],
        len: usize,
    ) -> Result<(Vec<usize>, Vec<Option<usize>>)> {
        let mut p_idx = Vec::new();
        let mut b_idx = Vec::new();
        self.probe_chunked(kind, keys, len, usize::MAX, |p, b| {
            p_idx.extend_from_slice(p);
            b_idx.extend_from_slice(b);
            Ok(())
        })?;
        Ok((p_idx, b_idx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(values: &[Option<i64>]) -> Column {
        let mut col = Column::with_capacity(DataType::Int64, values.len());
        for v in values {
            col.push(&v.map_or(Value::Null, Value::Int64));
        }
        col
    }

    fn table(build: &Column) -> BuildTable {
        BuildTable::new(&[build], build.len(), &[DataType::Int64], &[], usize::MAX).unwrap()
    }

    /// The dense table is built for unique keys close together only, and its inner probe
    /// equals the hash table's pairs: keys below, inside (present or not) and above the span.
    #[test]
    fn the_dense_table_is_for_unique_close_keys() {
        let unique = keys(&[Some(7), Some(-2), None, Some(3), Some(4)]);
        let repeated = keys(&[Some(7), Some(-2), Some(7)]);
        let far = keys(&[Some(0), Some(1_000)]);
        assert!(matches!(table(&unique), BuildTable::Dense { lo: -2, .. }));
        assert!(matches!(table(&repeated), BuildTable::I64(_)));
        assert!(matches!(table(&far), BuildTable::I64(_)));

        let probe = keys(&[
            Some(3),
            Some(i64::MIN),
            Some(-3),
            Some(-2),
            Some(0),
            Some(7),
            Some(8),
            Some(i64::MAX),
            Some(4),
        ]);
        let dense = table(&unique);
        let (p, b) = dense
            .probe_dense(JoinKind::Inner, &[&probe], probe.len())
            .unwrap();
        assert_eq!(
            (p.as_slice(), b.as_slice()),
            (&[0, 3, 5, 8][..], &[3, 1, 0, 4][..])
        );
        let (gp, gb) = dense
            .probe(JoinKind::Inner, &[&probe], probe.len())
            .unwrap();
        assert_eq!(gp, p);
        assert_eq!(gb, b.iter().map(|r| Some(*r)).collect::<Vec<_>>());
        // A probe key that is NULL, and any other join kind: the general probe.
        let with_null = keys(&[Some(3), None]);
        assert!(
            dense
                .probe_dense(JoinKind::Inner, &[&with_null], 2)
                .is_none()
        );
        assert!(
            dense
                .probe_dense(JoinKind::Left, &[&probe], probe.len())
                .is_none()
        );
        let (lp, lb) = dense.probe(JoinKind::Left, &[&with_null], 2).unwrap();
        assert_eq!((lp, lb), (vec![0, 1], vec![Some(3), None]));
    }
}
