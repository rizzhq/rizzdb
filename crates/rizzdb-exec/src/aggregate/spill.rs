//! Streaming output and spilled/sorted partition iterators for [`Aggregate`] (`ADR-0080`).

use rizzdb_core::FoldMap;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{DataType, Result, ResultBatch, SqlSetKey, Value};
use rizzdb_sql::PlanAgg;

use crate::agg::{AggState, SoftCharge};
use crate::storage::Storage;

use super::{Aggregate, GROUP_BYTES};

/// Largest net extra transient bytes required to finalize any single group in `groups` beyond
/// what [`AggState::prepare_finish`] frees for that group before [`AggState::finish`] runs
/// (`ADR-0080`).
pub(super) fn max_group_finish_extra(groups: &[(Vec<Value>, Vec<AggState>)]) -> usize {
    groups
        .iter()
        .map(|(_, states)| {
            let pre_free: usize = states.iter().map(AggState::pre_finish_free_bytes).sum();
            let max_charge: usize = states
                .iter()
                .map(AggState::finish_charge_bytes)
                .max()
                .unwrap_or(0);
            max_charge.saturating_sub(pre_free)
        })
        .max()
        .unwrap_or(0)
}

/// Streams finalized `(key, Vec<AggState>)` groups in metered [`crate::spill::MeteredBatchBuilder`]
/// batches (`ADR-0080`).
pub(super) struct FinishedGroupsIter<'a> {
    pub(super) groups: std::vec::IntoIter<(Vec<Value>, Vec<AggState>)>,
    pub(super) types: &'a [DataType],
    /// Deferred finalized row together with the remaining `_held` bytes still reserved for it.
    pub(super) pending: Option<(Vec<Value>, usize)>,
    pub(super) rc: &'a dyn rizzdb_core::ctx::Resources,
    pub(super) _held: Reservation<'a>,
}

impl Iterator for FinishedGroupsIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut builder = crate::spill::MeteredBatchBuilder::new(self.types, self.rc);
        while !builder.is_full() {
            if let Err(e) = self.rc.check_cancel() {
                return Some(Err(e));
            }
            let (row, retained) = if let Some(pending) = self.pending.take() {
                pending
            } else {
                let Some((key, mut states)) = self.groups.next() else {
                    self._held.clear();
                    break;
                };
                // Release dead `DISTINCT` deduplication sets, post-sort `ORDER BY` key vectors,
                // and the already-dropped hash-index key copy before `finish()` charges its
                // transient output buffer (`ADR-0080`).
                let mut pre_freed: usize = key.iter().map(value_bytes).sum();
                let kb = pre_freed;
                for s in &mut states {
                    pre_freed = pre_freed.saturating_add(s.prepare_finish());
                }
                self._held.shrink(pre_freed);
                let mut retained = GROUP_BYTES
                    .saturating_add(kb)
                    .saturating_add(states.len().saturating_mul(64));
                let mut row = key;
                for s in states {
                    let rem = s.held_bytes();
                    let mut finish_mem = Reservation::new(self.rc);
                    let v = match s.finish(&mut finish_mem) {
                        Ok(v) => v,
                        Err(e) => return Some(Err(e)),
                    };
                    drop(finish_mem);
                    let keep = rem.min(value_bytes(&v));
                    self._held.shrink(rem.saturating_sub(keep));
                    retained = retained.saturating_add(keep);
                    row.push(v);
                }
                (row, retained)
            };
            let rb = crate::spill::row_bytes(&row);
            if builder.len() == 0 {
                // Transfer ownership of row 0 out of `_held` before hard reservation so a single
                // wide group near the pool limit never double-counts and trips spurious OOM.
                self._held.shrink(retained);
                match builder.try_reserve(rb) {
                    Ok(true) => {}
                    Ok(false) => {
                        debug_assert!(
                            false,
                            "first row in empty MeteredBatchBuilder must reserve or error"
                        );
                        self.pending = Some((row, 0));
                        break;
                    }
                    Err(e) => return Some(Err(e)),
                }
            } else {
                match builder.try_reserve(rb) {
                    Ok(true) => self._held.shrink(retained),
                    Ok(false) => {
                        self.pending = Some((row, retained));
                        break;
                    }
                    Err(e) => return Some(Err(e)),
                }
            }
            if let Err(e) = builder.push_row(&row) {
                return Some(Err(e));
            }
        }
        builder.finish().map(Ok)
    }
}

pub(super) enum ActiveAggPart<'a> {
    Groups(FinishedGroupsIter<'a>),
    Sorted(Box<SortedAggIter<'a>>),
}

pub(super) struct SpilledAggregateIter<'a> {
    pub(super) agg: &'a Aggregate,
    pub(super) const_fracs: Vec<Option<Value>>,
    pub(super) pending: Vec<(rizzdb_txn::SpillFile, usize)>,
    pub(super) current: Option<ActiveAggPart<'a>>,
    pub(super) rc: &'a dyn rizzdb_core::ctx::Resources,
    pub(super) storage: &'a dyn Storage,
}

impl<'a> SpilledAggregateIter<'a> {
    fn open_next(&mut self) -> Result<bool> {
        while let Some((sf, depth)) = self.pending.pop() {
            self.rc.check_cancel()?;
            if depth >= crate::spill::MAX_PARTITION_DEPTH {
                let iter = SortedAggIter::new(
                    self.agg,
                    sf,
                    self.const_fracs.clone(),
                    self.rc,
                    self.storage,
                )?;
                self.current = Some(ActiveAggPart::Sorted(Box::new(iter)));
                return Ok(true);
            }
            match self.try_fold_partition(&sf)? {
                Some(iter) => {
                    drop(sf);
                    self.current = Some(ActiveAggPart::Groups(iter));
                    return Ok(true);
                }
                None => {
                    // Partition still exceeded budget: re-partition with next derived seed.
                    let seed = rizzdb_core::derive_stmt_seed(self.rc.hash_seed(), depth as u64);
                    let mut parts = crate::spill::create_partition_files(
                        self.storage,
                        crate::spill::SPILL_PARTITIONS,
                    )
                    .expect("spill support checked");
                    let mut reader = sf.into_reader()?;
                    while let Some(row) = reader.next_row()? {
                        self.rc.check_cancel()?;
                        let p = crate::spill::partition_of(
                            &row[..self.agg.groups],
                            seed,
                            crate::spill::SPILL_PARTITIONS,
                        );
                        parts[p].append_row(&row)?;
                    }
                    let mut sub = Vec::new();
                    for mut pfile in parts {
                        pfile.finish_write()?;
                        if !pfile.is_empty() {
                            sub.push((pfile, depth + 1));
                        }
                    }
                    if sub.len() == 1 {
                        // Pure key skew (all rows hashed to one bucket): jump directly to
                        // external sort-aggregation on the next pop.
                        sub[0].1 = crate::spill::MAX_PARTITION_DEPTH;
                    }
                    sub.reverse();
                    self.pending.extend(sub);
                }
            }
        }
        Ok(false)
    }

    fn try_fold_partition(
        &self,
        sf: &rizzdb_txn::SpillFile,
    ) -> Result<Option<FinishedGroupsIter<'a>>> {
        let mut held = Reservation::new(self.rc);
        let metered = self.rc.metered();
        let mut index: FoldMap<Vec<SqlSetKey>, usize> = FoldMap::with_seed(self.rc.hash_seed());
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        let mut reader = sf.reader()?;
        let mut rows_seen = 0u64;
        let mut max_row_bytes = 0usize;
        while let Some(row) = reader.next_row()? {
            if rows_seen.is_multiple_of(256) {
                self.rc.check_cancel()?;
            }
            rows_seen += 1;
            max_row_bytes = max_row_bytes.max(crate::spill::row_bytes(&row));
            let key: Vec<Value> = row[..self.agg.groups].to_vec();
            let set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
            let gid = match index.get(&set) {
                Some(g) => *g,
                None => {
                    if metered {
                        let kb: usize = key.iter().map(value_bytes).sum();
                        let bytes = GROUP_BYTES + kb * 2 + self.agg.aggs.len() * 64;
                        if !held.try_grow(bytes)? {
                            return Ok(None);
                        }
                    }
                    index.insert(set, groups.len());
                    groups.push((
                        key,
                        self.agg
                            .make_agg_states(&self.const_fracs, self.rc.hash_seed()),
                    ));
                    groups.len() - 1
                }
            };
            let mut soft = SoftCharge {
                held: &mut held,
                hit: false,
            };
            for ((plan_agg, state), ap) in self
                .agg
                .aggs
                .iter()
                .zip(groups[gid].1.iter_mut())
                .zip(&self.agg.args)
            {
                if AggState::is_ordered_set_plan(plan_agg)
                    && let Some(d) = ap.delim
                {
                    state.set_ordered_set_fraction_if_unset(row[d].clone());
                }
                if let Some(fp) = ap.filter
                    && row[fp] != Value::Bool(true)
                {
                    continue;
                }
                let keys: Vec<Value> = ap.order.iter().map(|&op| row[op].clone()).collect();
                let res = match (ap.arg, ap.delim) {
                    (None, _) => {
                        state.push_star();
                        Ok(())
                    }
                    (Some(a), None) => state.push_ordered(row[a].clone(), keys, &mut soft),
                    (Some(a), Some(d)) => state.push_string_agg_ordered(
                        row[a].clone(),
                        row[d].clone(),
                        keys,
                        &mut soft,
                    ),
                };
                if let Err(e) = res {
                    if soft.hit {
                        return Ok(None);
                    }
                    return Err(e);
                }
            }
            if metered
                && groups.len() > 1
                && self
                    .rc
                    .remaining_bytes()
                    .is_some_and(|rem| rem < max_row_bytes.saturating_add(4096))
            {
                return Ok(None);
            }
        }
        if metered
            && (groups.len() > 1
                || self
                    .agg
                    .aggs
                    .iter()
                    .any(|a| AggState::is_distinct_plan(a) || AggState::is_ordered_set_plan(a)))
        {
            let finish_extra = max_group_finish_extra(&groups);
            if finish_extra > 0
                && self
                    .rc
                    .remaining_bytes()
                    .is_some_and(|rem| rem < finish_extra.saturating_add(4096))
            {
                return Ok(None);
            }
        }
        Ok(Some(FinishedGroupsIter {
            groups: groups.into_iter(),
            types: &self.agg.types,
            pending: None,
            rc: self.rc,
            _held: held,
        }))
    }
}

impl Iterator for SpilledAggregateIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.current.is_none() {
                match self.open_next() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(e) => return Some(Err(e)),
                }
            }
            let next_item = match self.current.as_mut().expect("opened above") {
                ActiveAggPart::Groups(g) => g.next(),
                ActiveAggPart::Sorted(s) => s.next(),
            };
            match next_item {
                Some(item) => return Some(item),
                None => self.current = None,
            }
        }
    }
}

/// External sort-based aggregation over one spilled partition (`O(1)` RAM per group).
///
/// Sorts raw rows by `group_key` for non-distinct aggregates, and sorts `(group_key, arg_val)`
/// separately for each `DISTINCT` aggregate so duplicate values per group are eliminated in
/// streaming `O(1)` memory without any `HashSet`.
pub(super) struct SortedAggIter<'a> {
    agg: &'a Aggregate,
    const_fracs: Vec<Option<Value>>,
    /// Sorted raw rows stream (for group discovery and all non-distinct aggregates).
    base: std::iter::Peekable<crate::spill::SortedRowIter<'a>>,
    /// One sorted `(group_key..., arg_val[, delim_val][, order_keys...])` stream per `DISTINCT` aggregate index.
    distinct_streams: Vec<(usize, std::iter::Peekable<crate::spill::SortedRowIter<'a>>)>,
    /// One externally sorted `(group_key..., order_val)` stream per `PlanAgg::OrderedSet` index.
    ordered_streams: Vec<(usize, std::iter::Peekable<crate::spill::SortedRowIter<'a>>)>,
    pending: Option<Vec<Value>>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    storage: &'a dyn Storage,
}

impl<'a> SortedAggIter<'a> {
    pub(super) fn new(
        agg: &'a Aggregate,
        sf: rizzdb_txn::SpillFile,
        const_fracs: Vec<Option<Value>>,
        rc: &'a dyn rizzdb_core::ctx::Resources,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        use rizzdb_core::ast::{AggFunc, Order};
        let key_sort: Vec<(usize, Order)> = (0..agg.groups).map(|i| (i, Order::Asc)).collect();

        // 1. Sort base raw rows by `group_key` alone, flushing to disk so subsequent DISTINCT
        //    and ordered-set sorters get the full query memory budget.
        let mut base_sorter = crate::spill::RunSorter::new(key_sort.clone(), rc, storage);
        {
            let mut reader = sf.reader()?;
            let mut seen = 0u64;
            while let Some(row) = reader.next_row()? {
                if seen.is_multiple_of(256) {
                    rc.check_cancel()?;
                }
                seen += 1;
                base_sorter.push(row)?;
            }
        }
        let base = base_sorter.finish_on_disk()?.peekable();

        // 2. For each DISTINCT aggregate, sort `(group_key..., arg_val[, delim_val][, order_keys...])`
        //    one at a time so each sorter has the full budget and holds zero reservation bytes after finish.
        let mut distinct_streams = Vec::new();
        for (agg_idx, (plan_agg, ap)) in agg.aggs.iter().zip(&agg.args).enumerate() {
            if !AggState::is_distinct_plan(plan_agg) {
                continue;
            }
            let Some(arg_col) = ap.arg else {
                continue;
            };
            let keep_null = matches!(
                plan_agg,
                PlanAgg::Std(AggFunc::ArrayAggDistinct | AggFunc::JsonbAggDistinct, ..)
            );
            let mut dsort = key_sort.clone();
            dsort.push((agg.groups, Order::Asc));
            let mut dsorter = crate::spill::RunSorter::new(dsort, rc, storage);
            {
                let mut reader = sf.reader()?;
                let mut seen = 0u64;
                while let Some(row) = reader.next_row()? {
                    if seen.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    seen += 1;
                    if let Some(fp) = ap.filter
                        && row[fp] != Value::Bool(true)
                    {
                        continue;
                    }
                    let val = &row[arg_col];
                    if *val == Value::Null && !keep_null {
                        continue;
                    }
                    let sort_val = if matches!(plan_agg, PlanAgg::StringAgg { .. }) {
                        match val {
                            Value::Text(_) => val.clone(),
                            other => {
                                let text = other
                                    .try_format_text_with_enums(rc.time_zone(), &|id| {
                                        rc.enum_def(id)
                                    })?
                                    .ok_or_else(|| rizzdb_core::Error::InvalidQuery {
                                        kind: rizzdb_core::QueryErrorKind::Syntax,
                                        message: format!(
                                            "STRING_AGG cannot convert {:?} to Text",
                                            DataType::of_literal(other)
                                        ),
                                    })?;
                                Value::text(&text)
                            }
                        }
                    } else {
                        val.clone()
                    };
                    let mut drow = Vec::with_capacity(
                        (agg.groups + 1 + usize::from(ap.delim.is_some()) + ap.order.len())
                            .min(4096),
                    );
                    drow.extend_from_slice(&row[..agg.groups]);
                    drow.push(sort_val);
                    if let Some(dp) = ap.delim {
                        drow.push(row[dp].clone());
                    }
                    for &op in &ap.order {
                        drow.push(row[op].clone());
                    }
                    dsorter.push(drow)?;
                }
            }
            distinct_streams.push((agg_idx, dsorter.finish_on_disk()?.peekable()));
        }

        // 3. For each OrderedSet aggregate (`percentile_cont`/`percentile_disc`), externally sort
        //    `(group_key..., order_val)` by `(group_key ASC..., order_val <order>)` on disk so
        //    arbitrarily large groups evaluate in O(1) RAM (`ADR-0080`).
        let mut ordered_streams = Vec::new();
        for (agg_idx, (plan_agg, ap)) in agg.aggs.iter().zip(&agg.args).enumerate() {
            let PlanAgg::OrderedSet { order, .. } = plan_agg else {
                continue;
            };
            let Some(arg_col) = ap.arg else {
                continue;
            };
            let mut osort = key_sort.clone();
            osort.push((agg.groups, *order));
            let mut osorter = crate::spill::RunSorter::new(osort, rc, storage);
            {
                let mut reader = sf.reader()?;
                let mut seen = 0u64;
                while let Some(row) = reader.next_row()? {
                    if seen.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    seen += 1;
                    if let Some(fp) = ap.filter
                        && row[fp] != Value::Bool(true)
                    {
                        continue;
                    }
                    let val = &row[arg_col];
                    if *val == Value::Null {
                        continue;
                    }
                    let mut orow = Vec::with_capacity((agg.groups + 1).min(4096));
                    orow.extend_from_slice(&row[..agg.groups]);
                    orow.push(val.clone());
                    osorter.push(orow)?;
                }
            }
            ordered_streams.push((agg_idx, osorter.finish_on_disk()?.peekable()));
        }

        drop(sf);
        Ok(Self {
            agg,
            const_fracs,
            base,
            distinct_streams,
            ordered_streams,
            pending: None,
            rc,
            storage,
        })
    }

    fn next_group_row(&mut self) -> Result<Option<Vec<Value>>> {
        let Some(first) = self.base.next() else {
            return Ok(None);
        };
        let first = first?;
        let g = self.agg.groups;
        let key: Vec<Value> = first[..g].to_vec();
        let key_set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
        let mut states: Vec<AggState> = self.agg.make_agg_states_non_distinct(&self.const_fracs);
        let mut group_fracs: Vec<Option<Value>> = self.const_fracs.clone();
        let mut held = Reservation::new(self.rc);

        // Helper closure to fold non-distinct aggregates from one raw row.
        let mut fold_non_distinct = |row: &[Value],
                                     states: &mut [AggState],
                                     group_fracs: &mut [Option<Value>]|
         -> Result<()> {
            for (agg_idx, ((plan_agg, state), ap)) in self
                .agg
                .aggs
                .iter()
                .zip(states.iter_mut())
                .zip(&self.agg.args)
                .enumerate()
            {
                if AggState::is_ordered_set_plan(plan_agg) {
                    if group_fracs[agg_idx].is_none()
                        && let Some(d) = ap.delim
                    {
                        let f = row[d].clone();
                        state.set_ordered_set_fraction_if_unset(f.clone());
                        group_fracs[agg_idx] = Some(f);
                    }
                    continue;
                }
                if AggState::is_distinct_plan(plan_agg) {
                    continue;
                }
                if let Some(fp) = ap.filter
                    && row[fp] != Value::Bool(true)
                {
                    continue;
                }
                let keys: Vec<Value> = ap.order.iter().map(|&op| row[op].clone()).collect();
                match (ap.arg, ap.delim) {
                    (None, _) => state.push_star(),
                    (Some(a), None) => state.push_ordered(row[a].clone(), keys, &mut held)?,
                    (Some(a), Some(d)) => {
                        state.push_string_agg_ordered(
                            row[a].clone(),
                            row[d].clone(),
                            keys,
                            &mut held,
                        )?;
                    }
                }
            }
            Ok(())
        };

        fold_non_distinct(&first, &mut states, &mut group_fracs)?;
        while let Some(peeked) = self.base.peek() {
            match peeked {
                Ok(r)
                    if r[..g]
                        .iter()
                        .cloned()
                        .map(SqlSetKey)
                        .eq(key_set.iter().cloned()) =>
                {
                    let row = self.base.next().expect("peeked")?;
                    fold_non_distinct(&row, &mut states, &mut group_fracs)?;
                }
                Ok(_) => break,
                Err(_) => {
                    let _ = self.base.next().expect("peeked")?;
                }
            }
        }

        // Advance each DISTINCT stream for this group, deduplicating consecutive values in O(1).
        for (agg_idx, stream) in &mut self.distinct_streams {
            let is_string_agg = matches!(self.agg.aggs[*agg_idx], PlanAgg::StringAgg { .. });
            let mut last_val: Option<SqlSetKey> = None;
            let mut last_str: Option<String> = None;
            while let Some(peeked) = stream.peek() {
                match peeked {
                    Ok(r)
                        if r[..g]
                            .iter()
                            .cloned()
                            .map(SqlSetKey)
                            .eq(key_set.iter().cloned()) =>
                    {
                        let row = stream.next().expect("peeked")?;
                        let val = row[g].clone();
                        if is_string_agg {
                            let s = match &val {
                                Value::Text(t) => t.to_string(),
                                other => other
                                    .try_format_text_with_enums(
                                        held.resources().time_zone(),
                                        &|id| held.resources().enum_def(id),
                                    )?
                                    .unwrap_or_default(),
                            };
                            if last_str.as_deref() == Some(s.as_str()) {
                                continue;
                            }
                            last_str = Some(s);
                            let delim = row.get(g + 1).cloned().unwrap_or(Value::Null);
                            let keys: Vec<Value> = row.get(g + 2..).unwrap_or(&[]).to_vec();
                            states[*agg_idx]
                                .push_string_agg_ordered(val, delim, keys, &mut held)?;
                        } else {
                            let vk = SqlSetKey(val.clone());
                            if last_val.as_ref() == Some(&vk) {
                                continue;
                            }
                            last_val = Some(vk);
                            let keys: Vec<Value> = row.get(g + 1..).unwrap_or(&[]).to_vec();
                            states[*agg_idx].push_ordered(val, keys, &mut held)?;
                        }
                    }
                    Ok(_) => break,
                    Err(_) => {
                        let _ = stream.next().expect("peeked")?;
                    }
                }
            }
        }

        // Advance each OrderedSet stream for this group into a single-column sorted SpillFile
        // and evaluate `percentile_cont`/`percentile_disc` in O(1) RAM (`ADR-0080`).
        let mut ordered_results: Vec<Option<Value>> = vec![None; self.agg.aggs.len()];
        for (agg_idx, stream) in &mut self.ordered_streams {
            let mut group_sf = self
                .storage
                .create_spill_file()
                .expect("spill support checked");
            let mut count = 0usize;
            while let Some(peeked) = stream.peek() {
                match peeked {
                    Ok(r)
                        if r[..g]
                            .iter()
                            .cloned()
                            .map(SqlSetKey)
                            .eq(key_set.iter().cloned()) =>
                    {
                        let row = stream.next().expect("peeked")?;
                        group_sf.append_row(&row[g..=g])?;
                        count += 1;
                    }
                    Ok(_) => break,
                    Err(_) => {
                        let _ = stream.next().expect("peeked")?;
                    }
                }
            }
            group_sf.finish_write()?;
            let PlanAgg::OrderedSet {
                func, order_expr, ..
            } = &self.agg.aggs[*agg_idx]
            else {
                continue;
            };
            let continuous = *func == rizzdb_core::ast::AggFunc::PercentileCont;
            let input_ty = order_expr.data_type();
            let out_elem = if continuous {
                if input_ty == Some(DataType::Interval) {
                    Some(DataType::Interval)
                } else {
                    Some(DataType::Float64)
                }
            } else {
                input_ty
            };
            let mut finish_mem = Reservation::new(self.rc);
            let v = crate::agg_stats::finish_percentile_from_sorted_spill(
                &group_sf,
                count,
                group_fracs[*agg_idx].as_ref(),
                continuous,
                out_elem,
                self.rc,
                &mut finish_mem,
            )?;
            drop(finish_mem);
            ordered_results[*agg_idx] = Some(v);
        }

        let mut pre_freed = 0usize;
        for s in &mut states {
            pre_freed = pre_freed.saturating_add(s.prepare_finish());
        }
        held.shrink(pre_freed);
        let mut out = key;
        for (agg_idx, s) in states.into_iter().enumerate() {
            if let Some(v) = ordered_results[agg_idx].take() {
                out.push(v);
                continue;
            }
            let rem = s.held_bytes();
            let mut finish_mem = Reservation::new(self.rc);
            let v = s.finish(&mut finish_mem)?;
            drop(finish_mem);
            let keep = rem.min(value_bytes(&v));
            held.shrink(rem.saturating_sub(keep));
            out.push(v);
        }
        Ok(Some(out))
    }
}

impl Iterator for SortedAggIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut builder = crate::spill::MeteredBatchBuilder::new(&self.agg.types, self.rc);
        while !builder.is_full() {
            if let Err(e) = self.rc.check_cancel() {
                return Some(Err(e));
            }
            let row = if let Some(row) = self.pending.take() {
                row
            } else {
                match self.next_group_row() {
                    Ok(Some(row)) => row,
                    Ok(None) => break,
                    Err(e) => return Some(Err(e)),
                }
            };
            match builder.try_push_row(&row) {
                Ok(true) => {}
                Ok(false) => {
                    self.pending = Some(row);
                    break;
                }
                Err(e) => return Some(Err(e)),
            }
        }
        builder.finish().map(Ok)
    }
}
