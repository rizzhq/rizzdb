//! Bounded in-memory signed delta for a bitmap index (`ADR-0083`).
//!
//! Uses persistent maps ([`PMap`]) and persistent bitmaps ([`PBitmap`]) so publishing a new
//! snapshot is O(1) (`BitmapDelta::clone()` bumps root `Arc`s) while in-place updates inside
//! a single delta maintain exact abelian cancellation:
//! - For every `(pos, value)`, `add[value] ∩ del[value] == ∅`.
//! - Unchanged positions (`old_code == new_code`) emit nothing and no dirty bit (`ADR-0031`).
//! - `live_ins` and `live_del` track net row insertions and deletions (`live_ins ∩ live_del == ∅`)
//!   so unfiltered row sets and `rows_bound` are O(1) without scanning base value blocks.

use rizzdb_core::{Timestamp, Value};

use crate::pbitmap::{Candidates, PBitmap};
use crate::pmap::PMap;
use crate::segment::bitmap::value_heap_bytes;

/// One row's old/new codes for a single bitmap index, prepared outside the commit lock.
#[derive(Clone, Debug, PartialEq, Eq)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct BitmapRowChange {
    /// Row sequence (`RowId::sequence`).
    pub row_seq: u64,
    /// Previous codes per position (`None` on insert).
    pub old_codes: Option<Vec<Value>>,
    /// New codes per position (`None` on delete).
    pub new_codes: Option<Vec<Value>>,
}

/// Signed in-memory delta state for one indexed position.
#[derive(Clone, Default)]
pub struct DeltaPosition {
    /// Rows added to each value (`add[v] ∩ del[v] == ∅`).
    pub add: PMap<Value, PBitmap>,
    /// Rows removed from each value (`add[v] ∩ del[v] == ∅`).
    pub del: PMap<Value, PBitmap>,
    /// Rows modified at this position at each commit timestamp.
    pub dirty_by_ts: PMap<Timestamp, PBitmap>,
    /// Sum of `add[v].len()`.
    pub add_rows: u64,
    /// Sum of `del[v].len()`.
    pub del_rows: u64,
}

impl std::fmt::Debug for DeltaPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaPosition")
            .field("add_values", &self.add.len())
            .field("del_values", &self.del.len())
            .field("dirty_ts_count", &self.dirty_by_ts.len())
            .field("add_rows", &self.add_rows)
            .field("del_rows", &self.del_rows)
            .finish()
    }
}

/// Bounded in-memory signed delta for a multi-position bitmap index (`ADR-0083`).
#[derive(Clone, Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct BitmapDelta {
    /// Per-position signed bitmaps and dirty timestamps.
    pub positions: Vec<DeltaPosition>,
    /// Net newly inserted row sequences (`live_ins ∩ live_del == ∅`).
    pub live_ins: PBitmap,
    /// Net deleted row sequences (`live_ins ∩ live_del == ∅`).
    pub live_del: PBitmap,
    /// Smallest commit timestamp absorbed into this delta (`None` when empty).
    pub min_ts: Option<Timestamp>,
    /// Largest commit timestamp absorbed into this delta (`Timestamp::ZERO` when empty).
    pub max_ts: Timestamp,
    /// Number of row-level changes absorbed (used as delta `row_count` in the manifest).
    pub changed_entries: u64,
    /// Approximate resident heap bytes (maintained incrementally in O(1)).
    pub approx_bytes: u64,
}

impl BitmapDelta {
    /// Creates an empty delta for an index with `num_positions` positions.
    pub fn empty(num_positions: usize) -> Self {
        Self {
            positions: vec![DeltaPosition::default(); num_positions],
            live_ins: PBitmap::new(),
            live_del: PBitmap::new(),
            min_ts: None,
            max_ts: Timestamp::ZERO,
            changed_entries: 0,
            approx_bytes: 0,
        }
    }

    /// Whether this delta has absorbed no row changes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.min_ts.is_none()
    }

    /// Approximate resident memory of this delta in bytes (for `MemoryManager` and flush triggers).
    #[inline]
    pub fn approx_bytes(&self) -> u64 {
        self.approx_bytes
    }

    /// Applies one transaction's batch of row changes at `commit_ts`.
    pub fn apply_batch(&mut self, commit_ts: Timestamp, changes: &[BitmapRowChange]) {
        if changes.is_empty() {
            return;
        }
        let mut any_effective = false;
        let num_pos = self.positions.len();
        let mut dirty_per_pos: Vec<PBitmap> = vec![PBitmap::new(); num_pos];
        let live_bytes_before =
            self.live_ins.approx_heap_bytes() as u64 + self.live_del.approx_heap_bytes() as u64;

        for ch in changes {
            let row = ch.row_seq;
            // Maintain net live row insert/delete sets.
            match (&ch.old_codes, &ch.new_codes) {
                (None, Some(_)) => {
                    if !self.live_del.remove(row) {
                        self.live_ins.insert(row);
                    }
                    any_effective = true;
                }
                (Some(_), None) => {
                    if !self.live_ins.remove(row) {
                        self.live_del.insert(row);
                    }
                    any_effective = true;
                }
                (Some(_), Some(_)) | (None, None) => {}
            }

            let mut row_changed = false;
            for p in 0..num_pos {
                let old_v = ch.old_codes.as_ref().map(|v| &v[p]);
                let new_v = ch.new_codes.as_ref().map(|v| &v[p]);
                if old_v == new_v {
                    // ADR-0031: unchanged column emits nothing and no dirty bit.
                    continue;
                }
                row_changed = true;
                any_effective = true;
                dirty_per_pos[p].insert(row);
                let pos = &mut self.positions[p];
                let mut byte_delta: i64 = 0;

                if let Some(old) = old_v {
                    byte_delta += apply_remove(pos, old, row);
                }
                if let Some(new) = new_v {
                    byte_delta += apply_insert(pos, new, row);
                }
                self.approx_bytes = self.approx_bytes.saturating_add_signed(byte_delta);
            }
            if row_changed || ch.old_codes.is_none() || ch.new_codes.is_none() {
                self.changed_entries += 1;
            }
        }

        let live_bytes_after =
            self.live_ins.approx_heap_bytes() as u64 + self.live_del.approx_heap_bytes() as u64;
        if live_bytes_after >= live_bytes_before {
            self.approx_bytes = self
                .approx_bytes
                .saturating_add(live_bytes_after - live_bytes_before);
        } else {
            self.approx_bytes = self
                .approx_bytes
                .saturating_sub(live_bytes_before - live_bytes_after);
        }

        if !any_effective {
            return;
        }
        for (p, dirty) in dirty_per_pos.into_iter().enumerate() {
            if !dirty.is_empty() {
                let pos = &mut self.positions[p];
                let added_bytes = dirty.approx_heap_bytes() as u64 + 48;
                if let Some(existing) = pos.dirty_by_ts.get(&commit_ts) {
                    let merged = existing.or(&dirty);
                    let old_b = existing.approx_heap_bytes() as u64;
                    let new_b = merged.approx_heap_bytes() as u64;
                    pos.dirty_by_ts.insert(commit_ts, merged);
                    self.approx_bytes = self
                        .approx_bytes
                        .saturating_add(new_b.saturating_sub(old_b));
                } else {
                    pos.dirty_by_ts.insert(commit_ts, dirty);
                    self.approx_bytes = self.approx_bytes.saturating_add(added_bytes);
                }
            }
        }
        self.min_ts = Some(match self.min_ts {
            Some(prev) => prev.min(commit_ts),
            None => commit_ts,
        });
        self.max_ts = self.max_ts.max(commit_ts);
    }

    /// Unions every dirty bitmap of position `pos` with `touch_ts > read_ts` into `out`.
    pub fn accumulate_dirty_after(&self, pos: usize, read_ts: Timestamp, out: &mut Candidates) {
        if self.is_empty() || read_ts >= self.max_ts {
            return;
        }
        for (&ts, bm) in self.positions[pos].dirty_by_ts.range((
            std::ops::Bound::Excluded(read_ts),
            std::ops::Bound::Unbounded,
        )) {
            debug_assert!(ts > read_ts);
            out.or_assign_pbitmap(bm);
        }
    }

    /// Recomputes `approx_bytes` from scratch (used in tests and sanity checks).
    pub fn recompute_approx_bytes(&self) -> u64 {
        let mut total =
            self.live_ins.approx_heap_bytes() as u64 + self.live_del.approx_heap_bytes() as u64;
        for pos in &self.positions {
            for (v, bm) in pos.add.iter() {
                total += value_heap_bytes(v) + bm.approx_heap_bytes() as u64 + 48;
            }
            for (v, bm) in pos.del.iter() {
                total += value_heap_bytes(v) + bm.approx_heap_bytes() as u64 + 48;
            }
            for (_, bm) in pos.dirty_by_ts.iter() {
                total += bm.approx_heap_bytes() as u64 + 48;
            }
        }
        total
    }
}

/// Applies a single signed key mutation (`primary` gains `row`, cancelling `opposite` first).
/// Returns the approximate heap-byte delta.
fn apply_signed_key(
    primary: &mut PMap<Value, PBitmap>,
    primary_rows: &mut u64,
    opposite: &mut PMap<Value, PBitmap>,
    opposite_rows: &mut u64,
    key: &Value,
    row: u64,
) -> i64 {
    if let Some(bm) = opposite.get(key)
        && bm.contains(row)
    {
        let before = bm.approx_heap_bytes() as i64;
        let remove_entry = bm.len() == 1;
        *opposite_rows -= 1;
        if remove_entry {
            opposite.remove(key);
            return -(before + value_heap_bytes(key) as i64 + 48);
        }
        let mut after = before;
        opposite.update(key.clone(), |slot| {
            if let Some(b) = slot {
                b.remove(row);
                after = b.approx_heap_bytes() as i64;
            }
            (None, ())
        });
        return after - before;
    }

    if let Some(bm) = primary.get(key) {
        if bm.contains(row) {
            return 0;
        }
        let before = bm.approx_heap_bytes() as i64;
        let mut after = before;
        primary.update(key.clone(), |slot| {
            if let Some(b) = slot {
                b.insert(row);
                after = b.approx_heap_bytes() as i64;
            }
            (None, ())
        });
        *primary_rows += 1;
        after - before
    } else {
        let mut b = PBitmap::new();
        b.insert(row);
        let added = b.approx_heap_bytes() as i64 + value_heap_bytes(key) as i64 + 48;
        primary.insert(key.clone(), b);
        *primary_rows += 1;
        added
    }
}

/// Removes `row` from `old`: cancels an existing `add[old]` bit if present, else sets `del[old]`.
#[inline]
fn apply_remove(pos: &mut DeltaPosition, old: &Value, row: u64) -> i64 {
    apply_signed_key(
        &mut pos.del,
        &mut pos.del_rows,
        &mut pos.add,
        &mut pos.add_rows,
        old,
        row,
    )
}

/// Inserts `row` into `new`: cancels an existing `del[new]` bit if present, else sets `add[new]`.
#[inline]
fn apply_insert(pos: &mut DeltaPosition, new: &Value, row: u64) -> i64 {
    apply_signed_key(
        &mut pos.add,
        &mut pos.add_rows,
        &mut pos.del,
        &mut pos.del_rows,
        new,
        row,
    )
}

impl super::SegmentDelta for BitmapDelta {
    type RowChange = BitmapRowChange;

    #[inline]
    fn delta_meta(&self) -> super::SegmentDeltaMeta {
        super::SegmentDeltaMeta {
            is_empty: self.is_empty(),
            approx_bytes: self.approx_bytes(),
            min_ts: self.min_ts,
            max_ts: self.max_ts,
            can_flush_as_base: self.live_del.is_empty()
                && self.positions.iter().all(|p| p.del.is_empty()),
        }
    }

    fn apply_row_changes(&mut self, commit_ts: Timestamp, changes: &[Self::RowChange]) {
        self.apply_batch(commit_ts, changes);
    }

    fn prune_horizon(&mut self, horizon: Timestamp) -> bool {
        let mut changed = false;
        for pos in &mut self.positions {
            let old_ts: Vec<Timestamp> = pos
                .dirty_by_ts
                .range(..=horizon)
                .map(|(&ts, _)| ts)
                .collect();
            if !old_ts.is_empty() {
                for ts in old_ts {
                    pos.dirty_by_ts.remove(&ts);
                }
                changed = true;
            }
        }
        if changed {
            self.approx_bytes = self.recompute_approx_bytes();
        }
        changed
    }
}
