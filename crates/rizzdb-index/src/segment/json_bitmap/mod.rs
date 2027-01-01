//! Segmented dynamic JSON path bitmap index (`ADR-0083`, `docs/internals/indexes-and-segments.md`).
//!
//! Replaces the resident `JsonBitmapIndex` + `jbm-*.jbm` sidecar with manifest-registered
//! immutable `.seg` files (`IndexSegmentFamily::JsonBitmap`) and bounded in-memory signed deltas
//! (`JsonBitmapDelta`):
//! - Keys are sorted [`JsonKey`] pairs `(path, JsonSubKey::Overflow | JsonSubKey::Scalar(Value))`
//!   packed into ~32 KiB CRC-32C blocks read on demand through the shared [`SegmentCache`]
//!   (`BlockCache`).
//! - No 256-path cap, no 65,536-values-per-path cap, no 32 MiB resident cap, and native 64-bit
//!   `RowId` bitmaps ([`Candidates`]).
//! - Exact abelian signed-delta algebra (`add`/`del` cancellation) with timestamped `dirty_by_ts`
//!   so fresh snapshots (`read_ts >= upper`) incur zero row rechecks and older snapshots recheck
//!   only rows modified in `(read_ts, upper]`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    Column, ColumnId, ColumnVec, DataType, IndexId, Json, JsonScalarRef, MAX_JSON_FLATTEN_DEPTH,
    MemoryClass, MemoryManager, Result, TableId, Timestamp, Value, ValueRange,
    coerce_shredded_scalar,
};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::codec::{Reader, Writer, get_value, put_value};
use rizzdb_log::files::{FileId, FileKind, FileRef, corrupted};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::pbitmap::{Candidates, DenseCandidates, PBitmap};
use crate::pmap::PMap;
use crate::segment::bitmap::{Polarity, TARGET_BLOCK_BYTES, value_heap_bytes};
use crate::segment::cache::{NoopSegmentCache, SegmentCache};
use crate::segment::container::{
    KeyBitmapBlock, SegWriter, decode_err as seg_decode_err, encode_key_block_payload,
    get_key_block_dir, get_or_load_cached, get_seg_meta_header, get_seg_meta_ts_range, io_err,
    lookup_key_in_dir, open_segment, put_candidates, put_dirty_by_ts, put_key_block_dir,
    put_seg_meta_header, put_seg_meta_ts_range, read_key_block_uncached, verify_seg_ref_matches,
};

/// Maximum UTF-8 byte length of a single indexed JSON dot-path.
mod eval;
mod format;
#[cfg(all(test, not(loom)))]
mod tests;

pub use eval::*;
pub use format::*;

/// Maximum JSON path length indexed in a JSON bitmap segment.
pub const MAX_JSON_BITMAP_PATH_LEN: usize = 256;

/// Maximum UTF-8 byte length of a single indexed JSON `Text` scalar value; longer strings spill
/// that document into the path's overflow set so row storage is rechecked with zero false
/// negatives (`ADR-0008`).
pub const MAX_JSON_BITMAP_TEXT_LEN: usize = 1_024;

/// Summary statistics for a live segmented JSON path bitmap index (`ADR-0083`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JsonBitmapStats {
    /// Number of indexed live documents.
    pub doc_count: u64,
    /// Number of distinct tracked JSON dot-paths.
    pub path_count: usize,
    /// Total number of distinct `(path, value)` posting bitmaps.
    pub value_count: usize,
    /// Approximate resident memory footprint in bytes.
    pub memory_bytes: usize,
}

pub(super) const FORMAT_VERSION: u8 = 1;

pub(super) const TYPE_BOOL: u8 = 1 << 0;
pub(super) const TYPE_INT64: u8 = 1 << 1;
pub(super) const TYPE_FLOAT64: u8 = 1 << 2;
pub(super) const TYPE_TEXT: u8 = 1 << 3;

#[inline]
pub(super) fn scalar_type_bit(v: &Value) -> u8 {
    match v {
        Value::Bool(_) => TYPE_BOOL,
        Value::Int64(_) => TYPE_INT64,
        Value::Float64(_) => TYPE_FLOAT64,
        Value::Text(_) => TYPE_TEXT,
        _ => 0,
    }
}

/// Strips a single leading `"$."` prefix from a JSON dot-path (preserving literal `$` keys such
/// as `"$.$.x"` -> `"$.x"`).
#[inline]
pub fn normalize_json_path(path: &str) -> &str {
    path.strip_prefix("$.").unwrap_or(path)
}

pub(super) fn value_in_range(val: &Value, lower: &Bound<Value>, upper: &Bound<Value>) -> bool {
    let lo_ok = match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => val >= l,
        Bound::Excluded(l) => val > l,
    };
    if !lo_ok {
        return false;
    }
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => val <= u,
        Bound::Excluded(u) => val < u,
    }
}

pub(super) fn lower_exceeds_upper(lo: &Bound<Value>, hi: &Bound<Value>) -> bool {
    match (lo, hi) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
        _ => false,
    }
}

/// Sub-key within one JSON dot-path: `Overflow` sorts strictly before all `Scalar(Value)` entries
/// so every path's overflow bitmap sits at the start of its contiguous key range.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JsonSubKey {
    /// Per-path overflow bitmap (ancestor object paths, arrays, or strings longer than
    /// `MAX_JSON_BITMAP_TEXT_LEN`).
    Overflow,
    /// Typed scalar value at this path (`Bool`, `Int64`, `Float64`, `Text`).
    Scalar(Value),
}

/// Composite key `(path, sub)` stored in sorted order across JSON bitmap segments and deltas.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JsonKey {
    /// Dot-separated JSON path (normalized, no leading `"$."`).
    pub path: String,
    /// Either per-path overflow or a typed scalar value.
    pub sub: JsonSubKey,
}

impl JsonKey {
    /// Constructs a per-path overflow key.
    pub fn overflow(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            sub: JsonSubKey::Overflow,
        }
    }

    /// Constructs a `(path, scalar_value)` key.
    pub fn scalar(path: impl Into<String>, value: Value) -> Self {
        Self {
            path: path.into(),
            sub: JsonSubKey::Scalar(value),
        }
    }

    /// Approximate heap bytes of this key.
    pub fn heap_bytes(&self) -> u64 {
        let sub_bytes = match &self.sub {
            JsonSubKey::Overflow => 0,
            JsonSubKey::Scalar(v) => value_heap_bytes(v),
        };
        std::mem::size_of::<Self>() as u64 + self.path.len() as u64 + sub_bytes
    }

    pub(super) fn type_bit(&self) -> u8 {
        match &self.sub {
            JsonSubKey::Overflow => 0,
            JsonSubKey::Scalar(v) => scalar_type_bit(v),
        }
    }
}

/// Deduplicated set of indexable keys extracted from one row's JSON column value outside the
/// global commit lock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedJsonKeySet {
    /// Document exceeded flatten depth or `MAX_JSON_BITMAP_PATH_LEN`.
    pub overflow_any: bool,
    /// Strictly ascending deduplicated `(path, Overflow | Scalar(val))` keys present in this doc.
    pub keys: Vec<JsonKey>,
}

impl PreparedJsonKeySet {
    /// Extracts the exact deduplicated key set from an optional `Json` value (`None` for SQL
    /// `NULL`).
    pub fn from_json(json: Option<&Json>) -> Self {
        let Some(j) = json else {
            return Self::default();
        };
        let mut out = Self::default();
        let _ = rizzdb_core::json_for_each_indexable(j, MAX_JSON_FLATTEN_DEPTH, |ev| match ev {
            rizzdb_core::JsonIndexEvent::Scalar(path, sv) => {
                if path.is_empty() || path.len() > MAX_JSON_BITMAP_PATH_LEN {
                    out.overflow_any = true;
                    return;
                }
                if matches!(sv, JsonScalarRef::Text(s) if s.len() > MAX_JSON_BITMAP_TEXT_LEN) {
                    out.keys.push(JsonKey::overflow(path));
                    return;
                }
                let val = sv.to_value();
                if scalar_type_bit(&val) != 0 {
                    out.keys.push(JsonKey::scalar(path, val));
                }
            }
            rizzdb_core::JsonIndexEvent::OverflowPath(path) => {
                if path.is_empty() || path.len() > MAX_JSON_BITMAP_PATH_LEN {
                    out.overflow_any = true;
                    return;
                }
                out.keys.push(JsonKey::overflow(path));
            }
            rizzdb_core::JsonIndexEvent::OverflowAny => {
                out.overflow_any = true;
            }
        });
        if out.keys.len() > 1 {
            out.keys.sort_unstable();
            out.keys.dedup();
        }
        out
    }

    /// Extracts from a column [`Value`] (non-JSON / `NULL` yields empty key set).
    pub fn from_value(val: &Value) -> Self {
        match val {
            Value::Json(j) => Self::from_json(Some(j)),
            _ => Self::default(),
        }
    }
}

/// Invokes `on_diff(false, k)` for keys in `old \ new` and `on_diff(true, k)` for keys in
/// `new \ old`, given two strictly ascending key slices.
#[inline]
pub(super) fn diff_sorted_keys<'a>(
    old: &'a [JsonKey],
    new: &'a [JsonKey],
    mut on_diff: impl FnMut(bool, &'a JsonKey),
) {
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        match old[i].cmp(&new[j]) {
            Ordering::Less => {
                on_diff(false, &old[i]);
                i += 1;
            }
            Ordering::Greater => {
                on_diff(true, &new[j]);
                j += 1;
            }
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    for k in &old[i..] {
        on_diff(false, k);
    }
    for k in &new[j..] {
        on_diff(true, k);
    }
}

/// Prepared signed JSON bitmap change for a single row (`old` pre-image -> `new` after-image).
#[derive(Clone, Debug)]
pub struct JsonRowChange {
    /// 64-bit row sequence.
    pub row_id: u64,
    /// Previous row's JSON keys (`None` for inserts).
    pub old: Option<PreparedJsonKeySet>,
    /// New row's JSON keys (`None` for deletes).
    pub new: Option<PreparedJsonKeySet>,
}

/// Bounded, O(1)-cloneable in-memory signed delta for one JSON path bitmap index (`ADR-0083`).
#[derive(Clone, Debug, Default)]
pub struct JsonBitmapDelta {
    /// Rows that gained `(path, sub)` in this delta.
    pub add: PMap<JsonKey, PBitmap>,
    /// Rows that lost `(path, sub)` in this delta.
    pub del: PMap<JsonKey, PBitmap>,
    /// Rows that gained global `overflow_any` in this delta.
    pub overflow_any_add: PBitmap,
    /// Rows that lost global `overflow_any` in this delta.
    pub overflow_any_del: PBitmap,
    /// Rows inserted (not previously live) in this delta.
    pub live_ins: PBitmap,
    /// Rows deleted (previously live) in this delta.
    pub live_del: PBitmap,
    /// Rows modified at each commit timestamp in this delta (`dirty_after` source).
    pub dirty_by_ts: PMap<Timestamp, PBitmap>,
    /// Smallest commit timestamp applied to this delta (`Timestamp::ZERO` if empty).
    pub min_ts: Timestamp,
    /// Largest commit timestamp applied to this delta (`Timestamp::ZERO` if empty).
    pub max_ts: Timestamp,
    /// Count of distinct row-mutation events folded into this delta (merge-ratio proxy).
    pub row_entries: u64,
    /// Approximate heap footprint in bytes (used to bound resident memory).
    pub approx_bytes: u64,
}

impl JsonBitmapDelta {
    /// Creates an empty delta.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Whether this delta has no pending changes.
    pub fn is_empty(&self) -> bool {
        self.add.is_empty()
            && self.del.is_empty()
            && self.overflow_any_add.is_empty()
            && self.overflow_any_del.is_empty()
            && self.live_ins.is_empty()
            && self.live_del.is_empty()
            && self.dirty_by_ts.is_empty()
    }

    /// Approximate resident heap bytes.
    #[inline]
    pub fn approx_bytes(&self) -> u64 {
        self.approx_bytes
    }

    #[inline]
    pub(super) fn note_ts(&mut self, ts: Timestamp) {
        if self.min_ts == Timestamp::ZERO || ts < self.min_ts {
            self.min_ts = ts;
        }
        if ts > self.max_ts {
            self.max_ts = ts;
        }
    }

    pub(super) fn apply_signed_bitmap_add(
        add: &mut PBitmap,
        del: &mut PBitmap,
        row_id: u64,
    ) -> i64 {
        if del.contains(row_id) {
            del.remove(row_id);
            -2
        } else if add.insert(row_id) {
            2
        } else {
            0
        }
    }

    pub(super) fn apply_signed_bitmap_del(
        add: &mut PBitmap,
        del: &mut PBitmap,
        row_id: u64,
    ) -> i64 {
        if add.contains(row_id) {
            add.remove(row_id);
            -2
        } else if del.insert(row_id) {
            2
        } else {
            0
        }
    }

    #[inline]
    pub(super) fn adjust_approx_bytes(&mut self, d: i64) {
        if d > 0 {
            self.approx_bytes = self.approx_bytes.saturating_add(d as u64);
        } else if d < 0 {
            self.approx_bytes = self.approx_bytes.saturating_sub(d.unsigned_abs());
        }
    }

    pub(super) fn apply_key_signed(
        primary: &mut PMap<JsonKey, PBitmap>,
        opposite: &mut PMap<JsonKey, PBitmap>,
        key: &JsonKey,
        row_id: u64,
    ) -> i64 {
        if opposite.get(key).is_some_and(|bm| bm.contains(row_id)) {
            let mut removed_key = false;
            opposite.update(key.clone(), |opt| {
                let Some(bm) = opt else {
                    return (None, ());
                };
                bm.remove(row_id);
                if bm.is_empty() {
                    removed_key = true;
                    (None, ())
                } else {
                    (Some(bm.clone()), ())
                }
            });
            if removed_key {
                opposite.remove(key);
            }
            let freed = if removed_key {
                key.heap_bytes() + 64
            } else {
                4
            };
            return -(freed as i64);
        }
        let mut new_key = false;
        let mut inserted = false;
        primary.update(key.clone(), |opt| {
            let mut bm = match opt {
                Some(b) => b.clone(),
                None => {
                    new_key = true;
                    PBitmap::new()
                }
            };
            inserted = bm.insert(row_id);
            (Some(bm), ())
        });
        if new_key {
            (key.heap_bytes() + 64) as i64
        } else if inserted {
            4
        } else {
            0
        }
    }

    pub(super) fn apply_key_add(&mut self, key: &JsonKey, row_id: u64) {
        let d = Self::apply_key_signed(&mut self.add, &mut self.del, key, row_id);
        self.adjust_approx_bytes(d);
    }

    pub(super) fn apply_key_del(&mut self, key: &JsonKey, row_id: u64) {
        let d = Self::apply_key_signed(&mut self.del, &mut self.add, key, row_id);
        self.adjust_approx_bytes(d);
    }

    pub(super) fn record_dirty(&mut self, ts: Timestamp, row_id: u64) {
        let mut added = false;
        let mut new_ts = false;
        self.dirty_by_ts.update(ts, |opt| {
            let mut bm = match opt {
                Some(b) => b.clone(),
                None => {
                    new_ts = true;
                    PBitmap::new()
                }
            };
            added = bm.insert(row_id);
            (Some(bm), ())
        });
        if new_ts {
            self.approx_bytes = self.approx_bytes.saturating_add(64);
        } else if added {
            self.approx_bytes = self.approx_bytes.saturating_add(4);
        }
    }

    pub(super) fn record_dirty_bitmap(&mut self, ts: Timestamp, dirty: PBitmap) {
        if dirty.is_empty() {
            return;
        }
        let mut added_bytes = 0i64;
        self.dirty_by_ts.update(ts, |opt| match opt {
            Some(existing) => {
                let old_len = existing.len();
                let merged = existing.or(&dirty);
                added_bytes = merged.len().saturating_sub(old_len).saturating_mul(4) as i64;
                (Some(merged), ())
            }
            None => {
                added_bytes =
                    64i64.saturating_add(dirty.len().saturating_sub(1).saturating_mul(4) as i64);
                (Some(dirty), ())
            }
        });
        self.adjust_approx_bytes(added_bytes);
    }

    pub(super) fn apply_row_change_no_dirty(&mut self, change: &JsonRowChange) -> bool {
        let row_id = change.row_id;
        match (&change.old, &change.new) {
            (None, None) => return false,
            (Some(o), Some(n)) if o == n => return false,
            (None, Some(n)) => {
                let d =
                    Self::apply_signed_bitmap_add(&mut self.live_ins, &mut self.live_del, row_id);
                self.adjust_approx_bytes(d);
                if n.overflow_any {
                    let d = Self::apply_signed_bitmap_add(
                        &mut self.overflow_any_add,
                        &mut self.overflow_any_del,
                        row_id,
                    );
                    self.adjust_approx_bytes(d);
                }
                for k in &n.keys {
                    self.apply_key_add(k, row_id);
                }
            }
            (Some(_), None) => {
                // RowIds are monotonically allocated and never reused, so a row delete only needs
                // a `live_del` tombstone (masked across queries, flushes, and merges) rather than
                // re-parsing the old JSON value to emit per-key `del` entries.
                let removed_ins = self.live_ins.remove(row_id);
                let removed_ov = self.overflow_any_add.remove(row_id);
                let added_del = self.live_del.insert(row_id);
                let delta_b =
                    (i64::from(added_del) - i64::from(removed_ins) - i64::from(removed_ov)) * 4;
                self.adjust_approx_bytes(delta_b);
            }
            (Some(o), Some(n)) => {
                if o.overflow_any && !n.overflow_any {
                    let d = Self::apply_signed_bitmap_del(
                        &mut self.overflow_any_add,
                        &mut self.overflow_any_del,
                        row_id,
                    );
                    self.adjust_approx_bytes(d);
                } else if !o.overflow_any && n.overflow_any {
                    let d = Self::apply_signed_bitmap_add(
                        &mut self.overflow_any_add,
                        &mut self.overflow_any_del,
                        row_id,
                    );
                    self.adjust_approx_bytes(d);
                }
                diff_sorted_keys(&o.keys, &n.keys, |is_add, k| {
                    if is_add {
                        self.apply_key_add(k, row_id);
                    } else {
                        self.apply_key_del(k, row_id);
                    }
                });
            }
        }
        self.row_entries = self.row_entries.saturating_add(1);
        true
    }

    pub(super) fn apply_signed_bitmap_batch(
        primary: &mut PBitmap,
        opposite: &mut PBitmap,
        batch: &PBitmap,
    ) -> i64 {
        if batch.is_empty() {
            return 0;
        }
        let mut delta_bytes = 0i64;
        let rem = if !opposite.is_empty() {
            let cancel = opposite.and(batch);
            if !cancel.is_empty() {
                *opposite = opposite.andnot(&cancel);
                delta_bytes -= (cancel.len() as i64) * 2;
                batch.andnot(&cancel)
            } else {
                batch.clone()
            }
        } else {
            batch.clone()
        };
        if !rem.is_empty() {
            let old_len = primary.len();
            *primary = primary.or(&rem);
            delta_bytes += (primary.len().saturating_sub(old_len) as i64) * 2;
        }
        delta_bytes
    }

    pub(super) fn apply_key_batches_signed(
        primary: &mut PMap<JsonKey, PBitmap>,
        opposite: &mut PMap<JsonKey, PBitmap>,
        batches: BTreeMap<&JsonKey, Vec<u64>>,
    ) -> i64 {
        let mut net_bytes = 0i64;
        for (k, ids) in batches {
            let mut bm_in = PBitmap::from_sorted(ids);
            if opposite.get(k).is_some() {
                let mut cancelled = PBitmap::new();
                let mut removed_key = false;
                opposite.update(k.clone(), |opt| {
                    let Some(bm) = opt else {
                        return (None, ());
                    };
                    let inter = bm.and(&bm_in);
                    if inter.is_empty() {
                        return (Some(bm.clone()), ());
                    }
                    let rem = bm.andnot(&inter);
                    cancelled = inter;
                    if rem.is_empty() {
                        removed_key = true;
                        (None, ())
                    } else {
                        (Some(rem), ())
                    }
                });
                if removed_key {
                    opposite.remove(k);
                }
                if !cancelled.is_empty() {
                    let freed = if removed_key {
                        k.heap_bytes() + 64 + cancelled.len().saturating_sub(1) * 4
                    } else {
                        cancelled.len() * 4
                    };
                    net_bytes = net_bytes.saturating_sub(freed as i64);
                    bm_in = bm_in.andnot(&cancelled);
                }
            }
            if !bm_in.is_empty() {
                let mut added_bytes = 0u64;
                primary.update(k.clone(), |opt| match opt {
                    Some(existing) => {
                        let old_len = existing.len();
                        let merged = existing.or(&bm_in);
                        added_bytes = merged.len().saturating_sub(old_len).saturating_mul(4);
                        (Some(merged), ())
                    }
                    None => {
                        added_bytes = k
                            .heap_bytes()
                            .saturating_add(64)
                            .saturating_add(bm_in.len().saturating_sub(1).saturating_mul(4));
                        (Some(bm_in), ())
                    }
                });
                net_bytes = net_bytes.saturating_add(added_bytes as i64);
            }
        }
        net_bytes
    }

    /// Applies one prepared row change at `ts`, returning `true` if the row actually changed
    /// (unchanged JSON values are a complete no-op with zero dirty entry, `docs/internals/indexes-and-segments.md`).
    pub fn apply_row_change(&mut self, ts: Timestamp, change: &JsonRowChange) -> bool {
        if !self.apply_row_change_no_dirty(change) {
            return false;
        }
        self.note_ts(ts);
        self.record_dirty(ts, change.row_id);
        true
    }

    /// Applies a batch of prepared row changes at `ts`, updating `dirty_by_ts` once for the batch.
    pub fn apply_batch(&mut self, ts: Timestamp, changes: &[JsonRowChange]) -> u64 {
        if changes.is_empty() {
            return 0;
        }
        let strictly_unique =
            changes.len() > 1 && changes.windows(2).all(|w| w[0].row_id < w[1].row_id);
        let mut applied = 0u64;
        if strictly_unique {
            let mut dirty_ids: Vec<u64> = Vec::with_capacity(changes.len());
            let mut live_add_ids: Vec<u64> = Vec::new();
            let mut live_del_ids: Vec<u64> = Vec::new();
            let mut ov_add_ids: Vec<u64> = Vec::new();
            let mut ov_del_ids: Vec<u64> = Vec::new();
            let mut key_adds: BTreeMap<&JsonKey, Vec<u64>> = BTreeMap::new();
            let mut key_dels: BTreeMap<&JsonKey, Vec<u64>> = BTreeMap::new();
            for ch in changes {
                let row_id = ch.row_id;
                match (&ch.old, &ch.new) {
                    (None, None) => continue,
                    (Some(o), Some(n)) if o == n => continue,
                    (None, Some(n)) => {
                        live_add_ids.push(row_id);
                        if n.overflow_any {
                            ov_add_ids.push(row_id);
                        }
                        for k in &n.keys {
                            key_adds.entry(k).or_default().push(row_id);
                        }
                    }
                    (Some(_), None) => {
                        live_del_ids.push(row_id);
                    }
                    (Some(o), Some(n)) => {
                        if o.overflow_any && !n.overflow_any {
                            ov_del_ids.push(row_id);
                        } else if !o.overflow_any && n.overflow_any {
                            ov_add_ids.push(row_id);
                        }
                        diff_sorted_keys(&o.keys, &n.keys, |is_add, k| {
                            if is_add {
                                key_adds.entry(k).or_default().push(row_id);
                            } else {
                                key_dels.entry(k).or_default().push(row_id);
                            }
                        });
                    }
                }
                self.row_entries = self.row_entries.saturating_add(1);
                dirty_ids.push(row_id);
                applied += 1;
            }
            if !live_add_ids.is_empty() {
                let bm = PBitmap::from_sorted(live_add_ids);
                let d =
                    Self::apply_signed_bitmap_batch(&mut self.live_ins, &mut self.live_del, &bm);
                self.adjust_approx_bytes(d);
            }
            if !live_del_ids.is_empty() {
                let bm = PBitmap::from_sorted(live_del_ids);
                let old_ins = self.live_ins.len();
                self.live_ins = self.live_ins.andnot(&bm);
                let removed_ins = old_ins.saturating_sub(self.live_ins.len());
                let old_ov = self.overflow_any_add.len();
                self.overflow_any_add = self.overflow_any_add.andnot(&bm);
                let removed_ov = old_ov.saturating_sub(self.overflow_any_add.len());
                let old_del = self.live_del.len();
                self.live_del = self.live_del.or(&bm);
                let added_del = self.live_del.len().saturating_sub(old_del);
                let delta_b = (added_del as i64 - removed_ins as i64 - removed_ov as i64) * 4;
                self.adjust_approx_bytes(delta_b);
            }
            if !ov_add_ids.is_empty() {
                let bm = PBitmap::from_sorted(ov_add_ids);
                let d = Self::apply_signed_bitmap_batch(
                    &mut self.overflow_any_add,
                    &mut self.overflow_any_del,
                    &bm,
                );
                self.adjust_approx_bytes(d);
            }
            if !ov_del_ids.is_empty() {
                let bm = PBitmap::from_sorted(ov_del_ids);
                let d = Self::apply_signed_bitmap_batch(
                    &mut self.overflow_any_del,
                    &mut self.overflow_any_add,
                    &bm,
                );
                self.adjust_approx_bytes(d);
            }
            let d_del = Self::apply_key_batches_signed(&mut self.del, &mut self.add, key_dels);
            self.adjust_approx_bytes(d_del);
            let d_add = Self::apply_key_batches_signed(&mut self.add, &mut self.del, key_adds);
            self.adjust_approx_bytes(d_add);
            if applied > 0 {
                self.note_ts(ts);
                self.record_dirty_bitmap(ts, PBitmap::from_sorted(dirty_ids));
            }
        } else {
            let mut dirty = PBitmap::new();
            for ch in changes {
                if self.apply_row_change_no_dirty(ch) {
                    dirty.insert(ch.row_id);
                    applied += 1;
                }
            }
            if applied > 0 {
                self.note_ts(ts);
                self.record_dirty_bitmap(ts, dirty);
            }
        }
        applied
    }

    /// Merges another delta `other` (with commits strictly after `self`) into `self`.
    pub fn merge_from(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        // Live bitmaps: retain `other.live_del` so row-level tombstones continue to mask any
        // matching keys in `self.add` as well as older segments.
        for r in other.live_del.iter() {
            let removed_ins = self.live_ins.remove(r);
            let removed_ov = self.overflow_any_add.remove(r);
            let added_del = self.live_del.insert(r);
            let d = (i64::from(added_del) - i64::from(removed_ins) - i64::from(removed_ov)) * 4;
            self.adjust_approx_bytes(d);
        }
        for r in other.live_ins.iter() {
            let d = Self::apply_signed_bitmap_add(&mut self.live_ins, &mut self.live_del, r);
            self.adjust_approx_bytes(d);
        }
        for r in other.overflow_any_del.iter() {
            let d = Self::apply_signed_bitmap_del(
                &mut self.overflow_any_add,
                &mut self.overflow_any_del,
                r,
            );
            self.adjust_approx_bytes(d);
        }
        for r in other.overflow_any_add.iter() {
            let d = Self::apply_signed_bitmap_add(
                &mut self.overflow_any_add,
                &mut self.overflow_any_del,
                r,
            );
            self.adjust_approx_bytes(d);
        }
        for (k, bm) in other.del.iter() {
            for r in bm.iter() {
                self.apply_key_del(k, r);
            }
        }
        for (k, bm) in other.add.iter() {
            for r in bm.iter() {
                self.apply_key_add(k, r);
            }
        }
        for (&ts, bm) in other.dirty_by_ts.iter() {
            for r in bm.iter() {
                self.record_dirty(ts, r);
            }
        }
        if other.min_ts != Timestamp::ZERO {
            self.note_ts(other.min_ts);
        }
        if other.max_ts != Timestamp::ZERO {
            self.note_ts(other.max_ts);
        }
        self.row_entries = self.row_entries.saturating_add(other.row_entries);
    }

    /// Accumulates all rows dirty strictly after `read_ts` (`ts > read_ts`) into `out`.
    pub fn accumulate_dirty_after(&self, read_ts: Timestamp, out: &mut Candidates) {
        for (_, bm) in self
            .dirty_by_ts
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            out.or_assign_pbitmap(bm);
        }
    }

    /// Recomputes `approx_bytes` directly from current delta contents so repeated cancellations
    /// and dirty-timestamp prunes never ratchet `approx_bytes` upward.
    pub(super) fn recompute_approx_bytes(&mut self) {
        let mut bytes = self
            .live_ins
            .len()
            .saturating_add(self.live_del.len())
            .saturating_add(self.overflow_any_add.len())
            .saturating_add(self.overflow_any_del.len())
            .saturating_mul(2);
        for (k, bm) in self.add.iter() {
            bytes = bytes.saturating_add(
                k.heap_bytes()
                    .saturating_add(64)
                    .saturating_add(bm.len().saturating_sub(1).saturating_mul(4)),
            );
        }
        for (k, bm) in self.del.iter() {
            bytes = bytes.saturating_add(
                k.heap_bytes()
                    .saturating_add(64)
                    .saturating_add(bm.len().saturating_sub(1).saturating_mul(4)),
            );
        }
        for (_, bm) in self.dirty_by_ts.iter() {
            bytes = bytes
                .saturating_add(64u64.saturating_add(bm.len().saturating_sub(1).saturating_mul(4)));
        }
        self.approx_bytes = bytes;
    }

    /// Prunes dirty timestamps settled at or below `horizon`.
    pub fn prune_dirty_up_to(&mut self, horizon: Timestamp) {
        let to_remove: Vec<Timestamp> = self
            .dirty_by_ts
            .range(..=horizon)
            .map(|(ts, _)| *ts)
            .collect();
        if to_remove.is_empty() {
            return;
        }
        for ts in to_remove {
            let _ = self.dirty_by_ts.remove(&ts);
        }
        self.recompute_approx_bytes();
    }

    /// Iterates `(key, bitmap)` entries in `add` whose path equals `path`.
    pub fn path_add_entries<'a>(
        &'a self,
        path: &'a str,
    ) -> impl Iterator<Item = (&'a JsonKey, &'a PBitmap)> + 'a {
        let lo = JsonKey::overflow(path);
        self.add
            .range((Bound::Included(lo), Bound::Unbounded))
            .take_while(move |(k, _)| k.path == path)
    }

    /// Iterates `(key, bitmap)` entries in `del` whose path equals `path`.
    pub fn path_del_entries<'a>(
        &'a self,
        path: &'a str,
    ) -> impl Iterator<Item = (&'a JsonKey, &'a PBitmap)> + 'a {
        let lo = JsonKey::overflow(path);
        self.del
            .range((Bound::Included(lo), Bound::Unbounded))
            .take_while(move |(k, _)| k.path == path)
    }

    /// Merges a disjoint base-build worker [`JsonBitmapDelta`] into `self` via bitmap unions.
    pub fn merge_from_bulk(&mut self, other: JsonBitmapDelta) {
        if other.is_empty() {
            return;
        }
        debug_assert!(other.del.is_empty(), "bulk shard must have empty del");
        debug_assert!(
            other.live_del.is_empty(),
            "bulk shard must have empty live_del"
        );
        debug_assert!(
            other.overflow_any_del.is_empty(),
            "bulk shard must have empty overflow_any_del"
        );
        debug_assert!(
            other.dirty_by_ts.is_empty(),
            "bulk shard must have empty dirty_by_ts"
        );
        self.row_entries = self.row_entries.saturating_add(other.row_entries);
        self.live_ins = self.live_ins.or(&other.live_ins);
        self.overflow_any_add = self.overflow_any_add.or(&other.overflow_any_add);
        for (k, bm) in other.add.iter() {
            let merged = match self.add.get(k) {
                Some(existing) => existing.or(bm),
                None => bm.clone(),
            };
            self.add.insert(k.clone(), merged);
        }
        self.approx_bytes = self.approx_bytes.saturating_add(other.approx_bytes);
    }

    /// Bulk-inserts one decoded shredded JSON subcolumn (`path`, `col`) aligned 1:1 with unique
    /// snapshot `row_ids` into a fresh base-build delta without reconstructing JSON strings.
    pub fn insert_shredded_column(&mut self, path: &str, col: &Column, row_ids: &[u64]) {
        let validity = col.validity();
        debug_assert_eq!(validity.len(), row_ids.len());
        if row_ids.is_empty() || !validity.iter().any(|&v| v) {
            return;
        }
        // Record every ancestor object path (`"a"`, `"a.b"` for `"a.b.c"`) in that ancestor's
        // per-path overflow bitmap so parent-object queries recheck storage with zero false
        // negatives (`docs/internals/indexes-and-segments.md`).
        for (dot_pos, _) in path.match_indices('.') {
            let parent = &path[..dot_pos];
            if parent.is_empty() || parent.len() > MAX_JSON_BITMAP_PATH_LEN {
                for (&rid, &valid) in row_ids.iter().zip(validity.iter()) {
                    if valid {
                        self.overflow_any_add.insert(rid);
                    }
                }
            } else {
                let mut bm = Candidates::new();
                for (&rid, &valid) in row_ids.iter().zip(validity.iter()) {
                    if valid {
                        bm.insert(rid);
                    }
                }
                self.merge_bulk_add_candidates(JsonKey::overflow(parent), &bm);
            }
        }
        if path.is_empty() || path.len() > MAX_JSON_BITMAP_PATH_LEN {
            for (&rid, &valid) in row_ids.iter().zip(validity.iter()) {
                if valid {
                    self.overflow_any_add.insert(rid);
                }
            }
            return;
        }
        match col.data() {
            ColumnVec::Dict(d) => {
                // alloc-bounded: resident dictionary code count
                let mut per_code: Vec<Candidates> = vec![Candidates::new(); d.code_count()];
                for ((&code, &valid), &rid) in
                    d.codes.iter().zip(validity.iter()).zip(row_ids.iter())
                {
                    if valid {
                        per_code[code as usize].insert(rid);
                    }
                }
                let mut overflow = Candidates::new();
                for (code, bm) in per_code.into_iter().enumerate() {
                    if bm.is_empty() {
                        continue;
                    }
                    let s = d.string(code as u32);
                    if s.len() > MAX_JSON_BITMAP_TEXT_LEN {
                        overflow.or_assign(&bm);
                    } else {
                        self.merge_bulk_add_candidates(
                            JsonKey::scalar(path, Value::Text(Arc::clone(s))),
                            &bm,
                        );
                    }
                }
                if !overflow.is_empty() {
                    self.merge_bulk_add_candidates(JsonKey::overflow(path), &overflow);
                }
            }
            ColumnVec::Bool(v) => {
                let mut t_bm = Candidates::new();
                let mut f_bm = Candidates::new();
                for ((&b, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        if b {
                            t_bm.insert(rid);
                        } else {
                            f_bm.insert(rid);
                        }
                    }
                }
                if !t_bm.is_empty() {
                    self.merge_bulk_add_candidates(JsonKey::scalar(path, Value::Bool(true)), &t_bm);
                }
                if !f_bm.is_empty() {
                    self.merge_bulk_add_candidates(
                        JsonKey::scalar(path, Value::Bool(false)),
                        &f_bm,
                    );
                }
            }
            ColumnVec::Int64(v) => {
                let mut local: BTreeMap<i64, Candidates> = BTreeMap::new();
                for ((&n, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        local.entry(n).or_default().insert(rid);
                    }
                }
                for (n, bm) in local {
                    self.merge_bulk_add_candidates(JsonKey::scalar(path, Value::Int64(n)), &bm);
                }
            }
            ColumnVec::Float64(v) => {
                let mut local: BTreeMap<rizzdb_core::F64, Candidates> = BTreeMap::new();
                for ((&f, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        let raw = f.get();
                        if raw.is_finite() && raw.to_bits() != (-0.0_f64).to_bits() {
                            local.entry(f).or_default().insert(rid);
                        }
                    }
                }
                for (f, bm) in local {
                    self.merge_bulk_add_candidates(JsonKey::scalar(path, Value::Float64(f)), &bm);
                }
            }
            ColumnVec::Text(v) => {
                let mut local: BTreeMap<Arc<str>, Candidates> = BTreeMap::new();
                let mut overflow = Candidates::new();
                for ((s, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        if s.len() > MAX_JSON_BITMAP_TEXT_LEN {
                            overflow.insert(rid);
                        } else {
                            local.entry(Arc::clone(s)).or_default().insert(rid);
                        }
                    }
                }
                for (s, bm) in local {
                    self.merge_bulk_add_candidates(JsonKey::scalar(path, Value::Text(s)), &bm);
                }
                if !overflow.is_empty() {
                    self.merge_bulk_add_candidates(JsonKey::overflow(path), &overflow);
                }
            }
            _ => {}
        }
    }

    pub(super) fn merge_bulk_add_candidates(&mut self, key: JsonKey, bm: &Candidates) {
        if bm.is_empty() {
            return;
        }
        let mut new_key = false;
        self.add.update(key.clone(), |opt| {
            let mut dst = match opt {
                Some(b) => b.clone(),
                None => {
                    new_key = true;
                    PBitmap::new()
                }
            };
            for r in bm.iter() {
                dst.insert(r);
            }
            (Some(dst), ())
        });
        let added = if new_key {
            key.heap_bytes() + 64 + bm.len().saturating_mul(2)
        } else {
            bm.len().saturating_mul(2)
        };
        self.approx_bytes = self.approx_bytes.saturating_add(added);
    }

    /// Marks unique snapshot `row_ids` as live during a base-segment bulk build.
    pub fn add_live_rows_bulk(&mut self, row_ids: &[u64]) {
        for &rid in row_ids {
            self.live_ins.insert(rid);
        }
        self.row_entries = self.row_entries.saturating_add(row_ids.len() as u64);
        self.approx_bytes = self
            .approx_bytes
            .saturating_add((row_ids.len() as u64).saturating_mul(2));
    }

    /// Adds residual JSON document keys for an already-live `row_id` during a base-segment build.
    pub fn insert_residual_json_bulk(&mut self, row_id: u64, json: &Json) {
        let ks = PreparedJsonKeySet::from_json(Some(json));
        if ks.overflow_any {
            self.overflow_any_add.insert(row_id);
        }
        for k in &ks.keys {
            self.apply_key_add(k, row_id);
        }
    }
}

impl super::SegmentDelta for JsonBitmapDelta {
    type RowChange = JsonRowChange;

    fn delta_meta(&self) -> super::SegmentDeltaMeta {
        let empty = self.is_empty();
        super::SegmentDeltaMeta {
            is_empty: empty,
            approx_bytes: self.approx_bytes(),
            min_ts: (!empty).then_some(self.min_ts),
            max_ts: self.max_ts,
            can_flush_as_base: self.live_del.is_empty()
                && self.overflow_any_del.is_empty()
                && self.del.is_empty(),
        }
    }

    fn apply_row_changes(&mut self, commit_ts: Timestamp, changes: &[Self::RowChange]) {
        for c in changes {
            self.apply_row_change(commit_ts, c);
        }
    }

    fn prune_horizon(&mut self, horizon: Timestamp) -> bool {
        let n = self.dirty_by_ts.len();
        self.prune_dirty_up_to(horizon);
        self.dirty_by_ts.len() != n
    }
}
