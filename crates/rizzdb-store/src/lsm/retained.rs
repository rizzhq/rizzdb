//! GC accounting: the retained-bytes prefix log ([`RetainedLog`]) and `impl Gc`.

use std::collections::{BTreeSet, VecDeque};

use rizzdb_core::{ColumnId, Result, RowId, Timestamp, Value};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::{RunValue, versions};

use crate::authority::{
    RetainedBatch, RetainedValues, assert_outside_commit_section, retained_cost,
};
use crate::stats::{GcStats, PruneStep};
use crate::table::Gc;
use rizzdb_sync::locks::{LockClass, WORK_BOUND};
use rizzdb_sync::sync::Ordering;

use super::LsmAuthority;

/// The retained-bytes prefix log (ADR-0017 amendment 3).
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct RetainedLog {
    /// `(commit_ts, cumulative superseded bytes)`, ascending, except the **gap**
    /// `[write, cursor)`: slots the current coarsening sweep emptied, which every reader skips
    /// (agent code review of item 7: draining the gap in every hold moved O(n) entries per
    /// hold; it now travels with the sweep and is drained where it is cheap).
    entries: VecDeque<(Timestamp, u64)>,
    /// `cum` of the last entry popped (or merged away at the front).
    pub(super) popped_cum: u64,
    /// Coarsening starts above `cap` entries and ends at `cap / 2`.
    cap: usize,
    /// A coarsening started above `cap` and runs until `cap / 2` (and its gap is closed).
    coarsening: bool,
    /// The coarsening sweep's position: the first entry not yet considered in this sweep (the
    /// gap's end).
    cursor: usize,
    /// The gap's start: where the sweep writes the next kept entry (`write ≤ cursor`).
    write: usize,
    /// Whether the entry before `cursor` absorbed a removed one in this sweep.
    cursor_merged: bool,
    /// Entries moved by coarsening holds and gap drains (tests: the per-hold bound).
    #[cfg(test)]
    pub(super) moved: usize,
}

/// The retained log's default cap (65 536 entries, ≤ 2 MiB per table).
pub(crate) const RETAINED_CAP: usize = 65_536;

impl RetainedLog {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            popped_cum: 0,
            cap: cap.max(2),
            coarsening: false,
            cursor: 0,
            write: 0,
            cursor_merged: false,
            #[cfg(test)]
            moved: 0,
        }
    }

    /// Entries, the gap excluded.
    fn live(&self) -> usize {
        self.entries.len() - (self.cursor - self.write)
    }

    fn last_cum(&self) -> u64 {
        // The newest entry is never in the gap (the sweep never considers it).
        self.entries.back().map_or(self.popped_cum, |e| e.1)
    }

    /// An update or delete at `ts` superseded `len` bytes (O(1); the commit section).
    pub(crate) fn push(&mut self, ts: Timestamp, len: u64) {
        let cum = self.last_cum() + len;
        match self.entries.back_mut() {
            Some(last) if last.0 == ts => last.1 = cum,
            _ => self.entries.push_back((ts, cum)),
        }
    }

    /// The first physical index in `lo..hi` whose entry is above `x` (binary search).
    fn above(&self, lo: usize, hi: usize, x: Timestamp) -> usize {
        let (mut lo, mut hi) = (lo, hi);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entries[mid].0 <= x {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// `cum` of the last entry at or below `x`, else `popped_cum` (binary search on both
    /// sides of the gap).
    pub(crate) fn cum_at(&self, x: Timestamp) -> u64 {
        let after = self.above(self.cursor, self.entries.len(), x);
        if after > self.cursor {
            return self.entries[after - 1].1;
        }
        self.above(0, self.write, x)
            .checked_sub(1)
            .map_or(self.popped_cum, |i| self.entries[i].1)
    }

    /// Drains the gap if it is at the front (O(1): nothing before it moves).
    fn drain_front_gap(&mut self) {
        if self.write == 0 && self.cursor > 0 {
            self.entries.drain(..self.cursor);
            self.cursor = 0;
        }
    }

    /// Pops at most `max` entries at or below `horizon`; whether some remain.
    pub(crate) fn pop(&mut self, horizon: Timestamp, max: usize) -> bool {
        for _ in 0..max.max(1) {
            self.drain_front_gap();
            match self.entries.front() {
                Some(&(ts, cum)) if ts <= horizon => {
                    self.popped_cum = cum;
                    self.entries.pop_front();
                    if self.cursor == 0 {
                        self.cursor_merged = false;
                    }
                    self.cursor = self.cursor.saturating_sub(1);
                    self.write = self.write.saturating_sub(1);
                }
                _ => break,
            }
        }
        self.drain_front_gap();
        self.entries.front().is_some_and(|e| e.0 <= horizon)
    }

    /// Drains the gap if that moves at most `budget` entries (`VecDeque` shifts the shorter
    /// side). Returns whether the gap is empty.
    fn drain_gap_within(&mut self, budget: usize) -> bool {
        if self.write == self.cursor {
            return true;
        }
        let shifted = self.write.min(self.entries.len() - self.cursor);
        if shifted > budget {
            return false;
        }
        #[cfg(test)]
        {
            self.moved += shifted;
        }
        self.entries.drain(self.write..self.cursor);
        self.cursor = self.write;
        true
    }

    /// Above the cap: removes entries (each removed entry's bytes fold into its successor,
    /// which keeps its timestamp and `cum`), at most `max` per hold, until at most `cap / 2`
    /// remain. A sweep moves through the whole log in windows of `2 × max` entries, removing in
    /// each window the entries with the **smallest** byte deltas, never two adjacent ones nor
    /// the newest entry (review of 13b item 5: front-only merging made the oldest entry absorb
    /// ever more bytes). So one sweep at most halves the log and adds at most one removed
    /// entry's bytes to the undercount of any horizon, the smallest such deltas first; the
    /// newest entry stays exact. Across sweeps the bound compounds: an entry that absorbed a
    /// removed one may be removed by a later sweep, so a horizon's undercount can double per
    /// sweep (still bounded by the bytes between two kept entries). The kept entries of a
    /// window move down to close the gap the sweep left so far, so a hold moves at most
    /// `2 × max` entries and a sweep O(n) (agent code review of item 7); the gap is drained
    /// once that moves at most `2 × max` entries (at the latest at the sweep's end, where only
    /// the newest entries follow it). Returns the entries removed.
    pub(crate) fn coarsen(&mut self, max: usize) -> usize {
        let window_len = 2 * max.max(1);
        if self.live() > self.cap {
            self.coarsening = true;
        }
        if !self.coarsening {
            return 0;
        }
        if self.live() <= self.cap / 2 {
            // Done removing: close the gap (bounded moves per hold), then stop.
            if !self.drain_gap_within(window_len) {
                let end = (self.cursor + window_len).min(self.entries.len());
                for i in self.cursor..end {
                    self.entries[self.write] = self.entries[i];
                    self.write += 1;
                }
                #[cfg(test)]
                {
                    self.moved += end - self.cursor;
                }
                self.cursor = end;
                if !self.drain_gap_within(window_len) {
                    return 0;
                }
            }
            self.coarsening = false;
            return 0;
        }
        let n = self.entries.len();
        if self.cursor + 1 >= n {
            // Next sweep: the gap is followed by at most the newest entry (O(1) to drain).
            self.drain_gap_within(usize::MAX);
            self.cursor = 0;
            self.write = 0;
            self.cursor_merged = false;
        }
        let n = self.entries.len();
        let start = self.cursor;
        let end = (start + window_len).min(n - 1); // the newest entry is never removed
        let mut prev = self
            .write
            .checked_sub(1)
            .map_or(self.popped_cum, |i| self.entries[i].1);
        let deltas: Vec<u64> = (start..end)
            .map(|i| {
                let c = self.entries[i].1;
                let d = c - prev;
                prev = c;
                d
            })
            .collect();
        let mut order: Vec<usize> = (0..deltas.len()).collect();
        order.sort_by_key(|&j| (deltas[j], j));
        let limit = (self.live() - self.cap / 2)
            .min(max.max(1))
            .min(deltas.len().div_ceil(2));
        let mut removed = vec![false; deltas.len()];
        let mut count = 0;
        for j in order {
            if count == limit {
                break;
            }
            // Never next to a removed entry (the successor of a removed one absorbed it).
            let left = if j == 0 {
                self.cursor_merged
            } else {
                removed[j - 1]
            };
            let right = removed.get(j + 1).copied().unwrap_or(false);
            if left || right {
                continue;
            }
            removed[j] = true;
            count += 1;
        }
        // The kept entries move down to the gap's start (`write ≤ start`: in order, never
        // overwriting an unread entry); the gap grows by the removed ones.
        for (j, &gone) in removed.iter().enumerate() {
            if !gone {
                self.entries[self.write] = self.entries[start + j];
                self.write += 1;
                #[cfg(test)]
                {
                    self.moved += 1;
                }
            }
        }
        self.cursor_merged = removed.last().copied().unwrap_or(false);
        self.cursor = end;
        self.drain_gap_within(window_len);
        count
    }

    /// Whether a coarsening is under way (`prune` reports more work until it ends).
    pub(crate) fn coarsening(&self) -> bool {
        self.coarsening
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn len(&self) -> usize {
        self.live()
    }

    /// The entries, the gap excluded (tests).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn kept(&self) -> Vec<(Timestamp, u64)> {
        let (a, b) = (self.write, self.cursor);
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| *i < a || *i >= b)
            .map(|(_, e)| *e)
            .collect()
    }
}

impl LsmAuthority {
    /// **Tests:** the retained log's cap.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn with_retained_cap(self, cap: usize) -> Self {
        *rizzdb_sync::sync::lock(&self.retained) = RetainedLog::new(cap);
        self
    }
}

impl Gc for LsmAuthority {
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
        self.lower.fetch_max(horizon.get(), Ordering::AcqRel);
        let more = {
            let mut log = self.locks.lock(&self.retained, LockClass::Authority);
            let more = log.pop(horizon, max);
            log.work(max.max(1));
            more
        };
        let coarsening = {
            let mut log = self.locks.lock(&self.retained, LockClass::Authority);
            let merges = log.coarsen(max);
            log.work(merges);
            log.coarsening()
        };
        PruneStep {
            stats: GcStats {
                horizon,
                ..GcStats::default()
            },
            // GC keeps stepping (bounded steps) until the coarsening ends, so the log stays
            // bounded under a stuck horizon (review of 13b item 5).
            more: more || coarsening,
        }
    }

    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
        let log = self.locks.lock(&self.retained, LockClass::Authority);
        log.cum_at(conflict).saturating_sub(log.cum_at(version))
    }

    fn live_bytes(&self) -> u64 {
        self.live_bytes.load(Ordering::Relaxed)
    }

    fn collect_live_blob_ids(
        &self,
        out: &mut std::collections::HashSet<rizzdb_log::files::FileId>,
    ) {
        let root = self.load();
        for &id in root.mem.rows.blob_ids() {
            out.insert(rizzdb_log::files::FileId(id));
        }
        for frozen in root.frozen.iter() {
            for &id in frozen.mem.rows.blob_ids() {
                out.insert(rizzdb_log::files::FileId(id));
            }
        }
        for (_, run) in root.version.rows().runs() {
            for &id in run.blob_ids() {
                out.insert(rizzdb_log::files::FileId(id));
            }
        }
    }

    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch> {
        assert_outside_commit_section();
        // `applied` before the root (review 13b-7): the root covers it.
        let applied = Timestamp::new(self.applied.load(Ordering::Acquire));
        let root = self.load();
        let lower = Timestamp::new(self.lower.load(Ordering::Acquire));
        let mut batch = RetainedBatch {
            applied_through: applied,
            pruned_at: lower,
            ..RetainedBatch::default()
        };
        let column = column.index();
        let mems = root.row_mems();
        let mut work = 0;
        for id in rows {
            let all = versions(&mems, root.version.rows(), &row_key(id.sequence))?;
            // The version visible at the horizon and every newer one.
            let mut retained: Vec<_> = Vec::new();
            for (t, v) in all {
                let at_or_below = t <= horizon;
                retained.push((t, v));
                if at_or_below {
                    break;
                }
            }
            // A row deleted at or below the pruned point is reclaimed (as the reference's
            // prune removes its chain).
            if let [(t, None)] = retained.as_slice()
                && *t <= lower
            {
                retained.clear();
            }
            let len = retained.len();
            let Some(cost) = retained_cost(batch.examined, work, len, max) else {
                break;
            };
            work += cost;
            batch.examined += 1;
            if len == 0 {
                continue;
            }
            if len > WORK_BOUND {
                batch.rows.push((*id, None));
                continue;
            }
            let value = |v: &Option<RunValue>| match v {
                Some(RunValue::Row(r)) => Some(r.get_or(column, default).clone()),
                _ => None,
            };
            let values: BTreeSet<Value> = retained.iter().filter_map(|(_, v)| value(v)).collect();
            let r = RetainedValues {
                values,
                latest: value(&retained[0].1),
                settled: len == 1 && retained[0].0 <= horizon,
            };
            batch.rows.push((*id, Some(r)));
        }
        Ok(batch)
    }
}

#[cfg(all(test, not(loom)))]
impl LsmAuthority {
    /// Retained-log entries (tests).
    pub(crate) fn retained_len(&self) -> usize {
        rizzdb_sync::sync::lock(&self.retained).len()
    }
}
