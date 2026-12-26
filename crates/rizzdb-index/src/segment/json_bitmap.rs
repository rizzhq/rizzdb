//! Segmented dynamic JSON path bitmap index (`ADR-0083`, `ADR-0049`).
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
use crate::segment::cache::{NoopSegmentCache, SegmentCache, get_cached, insert_cached};
use crate::segment::container::{
    SegWriter, decode_err as seg_decode_err, decode_key_block_entries, encode_key_block_payload,
    get_key_block_dir, io_err, open_segment, put_candidates, put_dirty_by_ts, read_crc_block,
};

/// Maximum UTF-8 byte length of a single indexed JSON dot-path.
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

const FORMAT_VERSION: u8 = 1;

const TYPE_BOOL: u8 = 1 << 0;
const TYPE_INT64: u8 = 1 << 1;
const TYPE_FLOAT64: u8 = 1 << 2;
const TYPE_TEXT: u8 = 1 << 3;

#[inline]
fn scalar_type_bit(v: &Value) -> u8 {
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

fn value_in_range(val: &Value, lower: &Bound<Value>, upper: &Bound<Value>) -> bool {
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

fn lower_exceeds_upper(lo: &Bound<Value>, hi: &Bound<Value>) -> bool {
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

    fn type_bit(&self) -> u8 {
        match &self.sub {
            JsonSubKey::Overflow => 0,
            JsonSubKey::Scalar(v) => scalar_type_bit(v),
        }
    }
}

/// Deduplicated set of indexable keys extracted from one row's JSON column value outside the
/// global commit lock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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
fn diff_sorted_keys<'a>(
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
    fn note_ts(&mut self, ts: Timestamp) {
        if self.min_ts == Timestamp::ZERO || ts < self.min_ts {
            self.min_ts = ts;
        }
        if ts > self.max_ts {
            self.max_ts = ts;
        }
    }

    fn apply_signed_bitmap_add(add: &mut PBitmap, del: &mut PBitmap, row_id: u64) -> i64 {
        if del.contains(row_id) {
            del.remove(row_id);
            -2
        } else if add.insert(row_id) {
            2
        } else {
            0
        }
    }

    fn apply_signed_bitmap_del(add: &mut PBitmap, del: &mut PBitmap, row_id: u64) -> i64 {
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
    fn adjust_approx_bytes(&mut self, d: i64) {
        if d > 0 {
            self.approx_bytes = self.approx_bytes.saturating_add(d as u64);
        } else if d < 0 {
            self.approx_bytes = self.approx_bytes.saturating_sub(d.unsigned_abs());
        }
    }

    fn apply_key_signed(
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

    fn apply_key_add(&mut self, key: &JsonKey, row_id: u64) {
        let d = Self::apply_key_signed(&mut self.add, &mut self.del, key, row_id);
        self.adjust_approx_bytes(d);
    }

    fn apply_key_del(&mut self, key: &JsonKey, row_id: u64) {
        let d = Self::apply_key_signed(&mut self.del, &mut self.add, key, row_id);
        self.adjust_approx_bytes(d);
    }

    fn record_dirty(&mut self, ts: Timestamp, row_id: u64) {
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

    fn record_dirty_bitmap(&mut self, ts: Timestamp, dirty: PBitmap) {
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

    fn apply_row_change_no_dirty(&mut self, change: &JsonRowChange) -> bool {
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

    fn apply_signed_bitmap_batch(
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

    fn apply_key_batches_signed(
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
    /// (unchanged JSON values are a complete no-op with zero dirty entry, `ADR-0031`).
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
    fn recompute_approx_bytes(&mut self) {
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
        // negatives (`ADR-0049`).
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

    fn merge_bulk_add_candidates(&mut self, key: JsonKey, bm: &Candidates) {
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

/// One cached decoded data block of a JSON bitmap segment: sorted `(JsonKey, Candidates)` pairs.
#[derive(Clone, Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct JsonBitmapBlock {
    /// Strictly ascending keys with non-empty bitmaps.
    pub entries: Vec<(JsonKey, Candidates)>,
    /// Fixed decoded heap charge in bytes for `BlockCache` accounting.
    pub charge: u64,
}

impl JsonBitmapBlock {
    /// Computes the decoded heap charge of `entries`.
    pub fn compute_charge(entries: &[(JsonKey, Candidates)]) -> u64 {
        let mut bytes = std::mem::size_of::<Self>() as u64 + (entries.len() as u64) * 64;
        for (k, bm) in entries {
            bytes += k.heap_bytes() + bm.heap_bytes();
        }
        bytes.max(64)
    }

    /// Binary-searches this block for `key`.
    #[inline]
    pub fn get(&self, key: &JsonKey) -> Option<&Candidates> {
        self.entries
            .binary_search_by(|(k, _)| k.cmp(key))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    /// Returns the contiguous sub-slice of entries belonging to `path`.
    #[inline]
    pub fn entries_for_path(&self, path: &str) -> &[(JsonKey, Candidates)] {
        let start = self
            .entries
            .partition_point(|(k, _)| k.path.as_str() < path);
        let end = start + self.entries[start..].partition_point(|(k, _)| k.path.as_str() == path);
        &self.entries[start..end]
    }
}

/// Directory entry for one data block in a JSON bitmap segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonBlockDirEntry {
    /// Byte offset of the block payload in the `.seg` file.
    pub offset: u64,
    /// Byte length of the block payload (excluding trailing 4-byte CRC-32C).
    pub len: u32,
    /// Smallest key in the block.
    pub first_key: JsonKey,
    /// Largest key in the block (`>= first_key`).
    pub last_key: JsonKey,
    /// Bitwise OR of scalar type bits across all scalar entries in this block.
    pub type_mask: u8,
    /// Number of entries in the block (`>= 1`).
    pub entry_count: u32,
    /// Sum of `bm.len()` over all entries in the block.
    pub row_sum: u64,
}

/// Fixed metadata of a JSON bitmap `.seg` file.
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct JsonSegmentMeta {
    /// Index identifier.
    pub index: IndexId,
    /// Owning table identifier.
    pub table: TableId,
    /// Indexed JSON column identifier.
    pub column: ColumnId,
    /// `true` for a base segment (`min_ts = 0`, empty `del_blocks`), `false` for a delta segment.
    pub is_base: bool,
    /// Inclusive start of commit timestamp range.
    pub min_ts: Timestamp,
    /// Inclusive end of commit timestamp range.
    pub max_ts: Timestamp,
    /// Minimum MVCC snapshot timestamp whose dirty set is complete in this segment.
    pub lower_ts: Timestamp,
    /// Live row count (base) or delta row-entry count (delta).
    pub row_count: u64,
    /// Distinct path count in `add_blocks`.
    pub path_count: u64,
    /// Distinct scalar value entry count in `add_blocks`.
    pub value_count: u64,
    /// Inserted/live rows covered by this segment.
    pub live_ins: Candidates,
    /// Deleted rows covered by this segment (empty for base).
    pub live_del: Candidates,
    /// Rows with `overflow_any` added in this segment.
    pub overflow_any_add: Candidates,
    /// Rows with `overflow_any` removed in this segment (empty for base).
    pub overflow_any_del: Candidates,
    /// Rows modified at each commit timestamp covered by this segment.
    pub dirty_by_ts: BTreeMap<Timestamp, Candidates>,
    /// Sorted, non-overlapping block directory for `Polarity::Add`.
    pub add_blocks: Vec<JsonBlockDirEntry>,
    /// Sorted, non-overlapping block directory for `Polarity::Del` (empty for base).
    pub del_blocks: Vec<JsonBlockDirEntry>,
}

impl JsonSegmentMeta {
    /// Approximate resident heap memory of this segment's metadata in bytes (`ADR-0088`).
    pub fn memory_bytes(&self) -> u64 {
        let mut bytes = std::mem::size_of::<Self>() as u64
            + self.live_ins.heap_bytes()
            + self.live_del.heap_bytes()
            + self.overflow_any_add.heap_bytes()
            + self.overflow_any_del.heap_bytes();
        for b in self.add_blocks.iter().chain(&self.del_blocks) {
            bytes += std::mem::size_of::<JsonBlockDirEntry>() as u64
                + b.first_key.heap_bytes()
                + b.last_key.heap_bytes();
        }
        for bm in self.dirty_by_ts.values() {
            bytes += 48 + bm.heap_bytes();
        }
        bytes
    }
}

/// Expected identity & metadata cross-checked on [`JsonBitmapSegmentReader::open`].
#[derive(Clone, Copy, Debug)]
pub struct JsonSegmentExpect {
    /// Expected index ID.
    pub index: IndexId,
    /// Expected table ID.
    pub table: TableId,
    /// Expected JSON column ID.
    pub column: ColumnId,
    /// Expected base vs delta role.
    pub is_base: bool,
}

/// Streaming writer for one immutable JSON bitmap `.seg` file (`IndexSegmentFamily::JsonBitmap`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct JsonBitmapSegmentWriter {
    seg: SegWriter,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    add_blocks: Vec<JsonBlockDirEntry>,
    del_blocks: Vec<JsonBlockDirEntry>,
    in_del: bool,
    cur_entries: Vec<(JsonKey, Candidates)>,
    cur_bytes: usize,
    cur_type_mask: u8,
    cur_row_sum: u64,
    last_key_written: Option<JsonKey>,
    distinct_paths: u64,
    last_add_path: Option<String>,
    distinct_scalar_values: u64,
}

impl JsonBitmapSegmentWriter {
    /// Creates a new `.seg` file and writes the 8-byte `RZSEG\0\0\x01` header magic.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        vfs: &dyn Vfs,
        file_id: FileId,
        index: IndexId,
        table: TableId,
        column: ColumnId,
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        lower_ts: Timestamp,
    ) -> Result<Self> {
        let seg = SegWriter::create(vfs, file_id, true)?;
        Ok(Self {
            seg,
            index,
            table,
            column,
            is_base,
            min_ts,
            max_ts,
            lower_ts,
            add_blocks: Vec::new(),
            del_blocks: Vec::new(),
            in_del: false,
            cur_entries: Vec::new(),
            cur_bytes: 0,
            cur_type_mask: 0,
            cur_row_sum: 0,
            last_key_written: None,
            distinct_paths: 0,
            last_add_path: None,
            distinct_scalar_values: 0,
        })
    }

    /// Switches from writing `Polarity::Add` entries to `Polarity::Del` entries.
    pub fn begin_del_stream(&mut self) -> Result<()> {
        debug_assert!(!self.in_del, "begin_del_stream called twice");
        self.flush_current_block()?;
        self.in_del = true;
        self.last_key_written = None;
        Ok(())
    }

    /// Appends one `(key, bitmap)` entry in strictly ascending `JsonKey` order within the current
    /// stream (`Add` or `Del`). Empty bitmaps are ignored.
    pub fn push(&mut self, key: JsonKey, bm: Candidates) -> Result<()> {
        if bm.is_empty() {
            return Ok(());
        }
        debug_assert!(
            self.last_key_written.as_ref().is_none_or(|p| p < &key),
            "JsonBitmapSegmentWriter keys must be strictly ascending"
        );
        self.last_key_written = Some(key.clone());
        if !self.in_del {
            if self.last_add_path.as_deref() != Some(key.path.as_str()) {
                self.distinct_paths += 1;
                self.last_add_path = Some(key.path.clone());
            }
            if matches!(key.sub, JsonSubKey::Scalar(_)) {
                self.distinct_scalar_values += 1;
            }
        }
        let est = estimate_entry_bytes(&key, &bm);
        if !self.cur_entries.is_empty() && self.cur_bytes + est > TARGET_BLOCK_BYTES {
            self.flush_current_block()?;
        }
        self.cur_type_mask |= key.type_bit();
        self.cur_row_sum = self.cur_row_sum.saturating_add(bm.len());
        self.cur_bytes += est;
        self.cur_entries.push((key, bm));
        if self.cur_bytes >= TARGET_BLOCK_BYTES {
            self.flush_current_block()?;
        }
        Ok(())
    }

    fn flush_current_block(&mut self) -> Result<()> {
        if self.cur_entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.cur_entries);
        let type_mask = self.cur_type_mask;
        let row_sum = self.cur_row_sum;
        self.cur_bytes = 0;
        self.cur_type_mask = 0;
        self.cur_row_sum = 0;

        let first_key = entries[0].0.clone();
        let last_key = entries[entries.len() - 1].0.clone();
        let (payload, entry_count) =
            encode_key_block_payload(self.seg.name(), &entries, put_json_key)?;
        let (offset, len) = self.seg.write_crc_block(&payload)?;

        let dir_entry = JsonBlockDirEntry {
            offset,
            len,
            first_key,
            last_key,
            type_mask,
            entry_count,
            row_sum,
        };
        if self.in_del {
            self.del_blocks.push(dir_entry);
        } else {
            self.add_blocks.push(dir_entry);
        }
        Ok(())
    }

    /// Writes the CRC-32C metadata section and 48-byte `RZSF` footer, syncs the file, and returns
    /// its manifest [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        row_count: u64,
        live_ins: &Candidates,
        live_del: &Candidates,
        overflow_any_add: &Candidates,
        overflow_any_del: &Candidates,
        dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    ) -> Result<IndexSegmentRef> {
        self.flush_current_block()?;

        let meta_bytes = encode_json_meta(
            self.seg.name(),
            self.index,
            self.table,
            self.column,
            self.is_base,
            self.min_ts,
            self.max_ts,
            self.lower_ts,
            row_count,
            self.distinct_paths,
            self.distinct_scalar_values,
            live_ins,
            live_del,
            overflow_any_add,
            overflow_any_del,
            dirty_by_ts,
            &self.add_blocks,
            &self.del_blocks,
        )?;
        let total_blocks = self.add_blocks.len().saturating_add(self.del_blocks.len());
        let block_count = u32::try_from(total_blocks)
            .map_err(|_| io_err(self.seg.name(), "block count exceeds u32"))?;
        self.seg.finish(
            &meta_bytes,
            self.is_base,
            self.min_ts,
            self.max_ts,
            row_count,
            block_count,
            [0u8; 4],
        )
    }
}

/// Block-cached immutable reader for one JSON bitmap `.seg` file (`IndexSegmentFamily::JsonBitmap`).
///
/// Supports deferred file retirement (`ADR-0036`): calling [`Self::defer_retire`] ensures the
/// underlying VFS file handle is closed before the file ID is pushed to [`RetireQueue`] on final
/// `Arc` drop.
pub struct JsonBitmapSegmentReader {
    file: Option<crate::segment::cache::SegmentFile>,
    file_ref: FileRef,
    file_name: String,
    meta: JsonSegmentMeta,
    cache: Arc<dyn SegmentCache>,
    retire_on_drop: std::sync::OnceLock<RetireQueue>,
}

impl std::fmt::Debug for JsonBitmapSegmentReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonBitmapSegmentReader")
            .field("file_id", &self.file_ref.id)
            .field("index", &self.meta.index)
            .field("is_base", &self.meta.is_base)
            .field("min_ts", &self.meta.min_ts)
            .field("max_ts", &self.meta.max_ts)
            .finish()
    }
}

impl Drop for JsonBitmapSegmentReader {
    fn drop(&mut self) {
        let mut keys = Vec::with_capacity(self.meta.add_blocks.len() + self.meta.del_blocks.len());
        for b in &self.meta.add_blocks {
            keys.push((b.offset, 0));
        }
        for b in &self.meta.del_blocks {
            keys.push((b.offset, 0));
        }
        if !keys.is_empty() {
            self.cache.evict_file(self.file_ref.id, &keys);
        }
        // Close/forget the VFS read handle BEFORE enqueuing file deletion (`ADR-0036`, `ADR-0106`).
        if let Some(f) = self.file.take() {
            f.close();
        }
        if let Some(retire) = self.retire_on_drop.take() {
            retire.retire(self.file_ref.id, FileKind::IndexSegment);
        }
    }
}

impl JsonBitmapSegmentReader {
    /// Opens and validates a JSON bitmap `.seg` file (reads only the header magic, 48-byte footer,
    /// and metadata section; data blocks are read on demand through `cache`).
    pub fn open(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &JsonSegmentExpect,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self> {
        let (opened, meta_bytes, _raw_meta_guard) = open_segment(vfs, seg_ref, cache.as_ref())?;
        let memory = cache.memory();
        let meta = decode_json_meta(
            &opened.name,
            &meta_bytes,
            opened.data_start,
            opened.footer.meta_offset,
            &memory,
        )?;

        if meta.index != expect.index || meta.table != expect.table || meta.column != expect.column
        {
            return Err(corrupted(
                &opened.name,
                "segment index/table/column mismatch",
            ));
        }
        if meta.is_base != expect.is_base || meta.is_base != seg_ref.is_base {
            return Err(corrupted(&opened.name, "segment base flag mismatch"));
        }
        if meta.min_ts != seg_ref.min_ts || meta.max_ts != seg_ref.max_ts {
            return Err(corrupted(
                &opened.name,
                "segment timestamp range differs from manifest",
            ));
        }
        if meta.row_count != seg_ref.row_count || meta.row_count != opened.footer.row_count {
            return Err(corrupted(
                &opened.name,
                "segment row_count differs from manifest/footer",
            ));
        }
        if meta.max_ts != opened.footer.max_ts {
            return Err(corrupted(&opened.name, "footer max_ts mismatch"));
        }
        let actual_blocks = meta.add_blocks.len() + meta.del_blocks.len();
        if actual_blocks != opened.footer.block_count as usize {
            return Err(corrupted(&opened.name, "footer block_count mismatch"));
        }

        Ok(Self {
            file: Some(opened.file),
            file_ref: opened.file_ref,
            file_name: opened.name,
            meta,
            cache,
            retire_on_drop: std::sync::OnceLock::new(),
        })
    }

    /// Opens without block caching (used for tests or one-shot verification) while still metering
    /// Roaring bitmap decoding against `memory` (`ADR-0113`).
    pub fn open_uncached(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &JsonSegmentExpect,
        memory: Arc<MemoryManager>,
    ) -> Result<Self> {
        Self::open(
            vfs,
            seg_ref,
            expect,
            Arc::new(NoopSegmentCache::new(memory)),
        )
    }

    /// Defers physical deletion of this `.seg` file until the last `Arc` drops and closes its VFS
    /// handle (`ADR-0036`).
    pub fn defer_retire(&self, retire: RetireQueue) {
        let _ = self.retire_on_drop.set(retire);
    }

    /// Underlying manifest [`FileId`].
    #[inline]
    pub fn file_id(&self) -> FileId {
        self.file_ref.id
    }

    /// Manifest [`IndexSegmentRef`] for this segment.
    #[inline]
    pub fn segment_ref(&self) -> IndexSegmentRef {
        IndexSegmentRef {
            file: self.file_ref,
            is_base: self.meta.is_base,
            min_ts: self.meta.min_ts,
            max_ts: self.meta.max_ts,
            row_count: self.meta.row_count,
        }
    }

    /// Parsed segment metadata.
    #[inline]
    pub fn meta(&self) -> &JsonSegmentMeta {
        &self.meta
    }

    /// Block directory for `polarity`.
    #[inline]
    pub fn blocks(&self, polarity: Polarity) -> &[JsonBlockDirEntry] {
        match polarity {
            Polarity::Add => &self.meta.add_blocks,
            Polarity::Del => &self.meta.del_blocks,
        }
    }

    /// Streams and CRC-verifies every JSON bitmap block in this segment without populating
    /// `SegmentCache`, returning the verified segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any block checksum or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each data block.
    ///
    /// # Errors
    ///
    /// `Error::Cancelled`, `Error::CheckpointCorrupted`, or `Error::Io`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        for entry in self.meta.add_blocks.iter().chain(&self.meta.del_blocks) {
            check_cancel()?;
            let _ = self.read_block_uncached(entry)?;
        }
        Ok(self.file_ref.len)
    }

    /// Contiguous slice of directory entries whose key range can contain `path`.
    #[inline]
    pub fn blocks_for_path(&self, polarity: Polarity, path: &str) -> &[JsonBlockDirEntry] {
        let dir = self.blocks(polarity);
        let start = dir.partition_point(|b| b.last_key.path.as_str() < path);
        let end = start + dir[start..].partition_point(|b| b.first_key.path.as_str() <= path);
        &dir[start..end]
    }

    /// Accumulates all rows dirty strictly after `read_ts` (`ts > read_ts`) into `out`.
    pub fn accumulate_dirty_after(&self, read_ts: Timestamp, out: &mut Candidates) {
        for (_, bm) in self
            .meta
            .dirty_by_ts
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            out.or_assign(bm);
        }
    }

    /// Reads and validates one data block through the shared [`SegmentCache`].
    pub fn read_block(&self, entry: &JsonBlockDirEntry) -> Result<Arc<JsonBitmapBlock>> {
        if let Some(hit) =
            get_cached::<JsonBitmapBlock>(&*self.cache, self.file_ref.id, entry.offset, 0)
        {
            return Ok(hit);
        }
        let block = Arc::new(self.read_block_uncached(entry)?);
        let charge = block.charge;
        insert_cached(
            &*self.cache,
            self.file_ref.id,
            entry.offset,
            0,
            Arc::clone(&block),
            charge,
        );
        Ok(block)
    }

    /// Reads and validates one data block directly from VFS without touching [`SegmentCache`]
    /// (used by background streaming merges so compaction never pollutes the hot cache).
    pub fn read_block_uncached(&self, entry: &JsonBlockDirEntry) -> Result<JsonBitmapBlock> {
        let file = self
            .file
            .as_ref()
            .expect("reader handle open while referenced");
        let memory = self.cache.memory();
        let payload = read_crc_block(file, &self.file_name, entry.offset, entry.len, &memory)?;
        let entries = decode_key_block_entries(
            &self.file_name,
            &payload,
            entry.entry_count,
            &entry.first_key,
            &entry.last_key,
            entry.row_sum,
            &memory,
            MemoryClass::Query,
            |r| get_json_key(&self.file_name, r),
        )?;
        let charge = JsonBitmapBlock::compute_charge(&entries);
        Ok(JsonBitmapBlock { entries, charge })
    }

    /// Point lookup of `key` in `polarity`, fetching at most one block via `BlockCache`.
    pub fn get_key(&self, polarity: Polarity, key: &JsonKey) -> Result<Option<Candidates>> {
        let dir = self.blocks(polarity);
        let idx = dir.partition_point(|b| &b.last_key < key);
        let Some(entry) = dir.get(idx) else {
            return Ok(None);
        };
        if key < &entry.first_key {
            return Ok(None);
        }
        let block = self.read_block(entry)?;
        Ok(block.get(key).cloned())
    }

    /// Point lookup of `(overflow_key, scalar_key)` for one path, reading a shared data block from
    /// `BlockCache` at most once.
    pub fn get_path_overflow_and_key(
        &self,
        polarity: Polarity,
        ov_key: &JsonKey,
        key: &JsonKey,
    ) -> Result<(Option<Candidates>, Option<Candidates>)> {
        let dir = self.blocks(polarity);
        let ov_idx = dir.partition_point(|b| &b.last_key < ov_key);
        let ov_entry = dir.get(ov_idx).filter(|e| ov_key >= &e.first_key);
        let key_idx = dir.partition_point(|b| &b.last_key < key);
        let key_entry = dir.get(key_idx).filter(|e| key >= &e.first_key);
        match (ov_entry, key_entry) {
            (Some(oe), Some(_)) if ov_idx == key_idx => {
                let block = self.read_block(oe)?;
                Ok((block.get(ov_key).cloned(), block.get(key).cloned()))
            }
            (oe, ke) => {
                let ov = match oe {
                    Some(e) => self.read_block(e)?.get(ov_key).cloned(),
                    None => None,
                };
                let val = match ke {
                    Some(e) => self.read_block(e)?.get(key).cloned(),
                    None => None,
                };
                Ok((ov, val))
            }
        }
    }
}

/// Flushes an in-memory [`JsonBitmapDelta`] into an immutable `.seg` file.
#[allow(clippy::too_many_arguments)]
pub fn flush_json_delta_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    delta: &JsonBitmapDelta,
    as_base: bool,
    prev_lower_ts: Timestamp,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let min_ts = if as_base {
        Timestamp::ZERO
    } else {
        delta.min_ts
    };
    let max_ts = delta.max_ts;
    let lower_ts = prev_lower_ts.max(version_horizon).min(max_ts);

    let mut w = JsonBitmapSegmentWriter::create(
        vfs, file_id, index, table, column, as_base, min_ts, max_ts, lower_ts,
    )?;

    let live_del_all = Candidates::from_pbitmap(&delta.live_del);
    for (k, bm) in delta.add.iter() {
        let mut c = Candidates::from_pbitmap(bm);
        if !live_del_all.is_empty() {
            c.and_not_assign(&live_del_all);
        }
        if !c.is_empty() {
            w.push(k.clone(), c)?;
        }
    }
    if !as_base {
        w.begin_del_stream()?;
        for (k, bm) in delta.del.iter() {
            let c = Candidates::from_pbitmap(bm);
            if !c.is_empty() {
                w.push(k.clone(), c)?;
            }
        }
    }

    let live_ins = Candidates::from_pbitmap(&delta.live_ins);
    let live_del = if as_base {
        Candidates::new()
    } else {
        live_del_all.clone()
    };
    let mut overflow_any_add = Candidates::from_pbitmap(&delta.overflow_any_add);
    if !live_del_all.is_empty() {
        overflow_any_add.and_not_assign(&live_del_all);
    }
    let overflow_any_del = if as_base {
        Candidates::new()
    } else {
        Candidates::from_pbitmap(&delta.overflow_any_del)
    };
    let mut dirty_by_ts = BTreeMap::new();
    for (&ts, bm) in delta
        .dirty_by_ts
        .range((Bound::Excluded(lower_ts), Bound::Unbounded))
    {
        let c = Candidates::from_pbitmap(bm);
        if !c.is_empty() {
            dirty_by_ts.insert(ts, c);
        }
    }
    let row_count = if as_base {
        live_ins.len()
    } else {
        delta.row_entries.max(live_ins.len() + live_del.len())
    };
    w.finish(
        row_count,
        &live_ins,
        &live_del,
        &overflow_any_add,
        &overflow_any_del,
        &dirty_by_ts,
    )
}

/// Uncached streaming cursor over one polarity stream of one [`JsonBitmapSegmentReader`].
struct RawStreamCursor<'a> {
    reader: &'a JsonBitmapSegmentReader,
    dir: &'a [JsonBlockDirEntry],
    next_block: usize,
    entries: std::vec::IntoIter<(JsonKey, Candidates)>,
}

impl<'a> RawStreamCursor<'a> {
    fn new(reader: &'a JsonBitmapSegmentReader, polarity: Polarity) -> Self {
        Self {
            reader,
            dir: reader.blocks(polarity),
            next_block: 0,
            entries: Vec::new().into_iter(),
        }
    }

    fn next_entry(&mut self) -> Result<Option<(JsonKey, Candidates)>> {
        loop {
            if let Some(item) = self.entries.next() {
                return Ok(Some(item));
            }
            let Some(entry) = self.dir.get(self.next_block) else {
                return Ok(None);
            };
            self.next_block += 1;
            let block = self.reader.read_block_uncached(entry)?;
            self.entries = block.entries.into_iter();
        }
    }
}

struct HeapItem {
    key: JsonKey,
    stream_idx: usize,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.stream_idx == other.stream_idx
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by `(key, stream_idx)`.
        other
            .key
            .cmp(&self.key)
            .then_with(|| other.stream_idx.cmp(&self.stream_idx))
    }
}

/// Streaming uncached k-way merge of JSON bitmap `.seg` files (`base + deltas` into a new base,
/// or `deltas` into a single delta), pruning settled `dirty_by_ts` entries `<= version_horizon`.
#[allow(clippy::too_many_arguments)]
pub fn merge_json_bitmap_segments(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    base: Option<&JsonBitmapSegmentReader>,
    deltas: &[Arc<JsonBitmapSegmentReader>],
    into_base: bool,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let mut sources: Vec<&JsonBitmapSegmentReader> = Vec::with_capacity(1 + deltas.len());
    if into_base && let Some(b) = base {
        sources.push(b);
    }
    for d in deltas {
        sources.push(d.as_ref());
    }
    debug_assert!(!sources.is_empty(), "merge requires at least one source");

    let min_ts = if into_base {
        Timestamp::ZERO
    } else {
        sources[0].meta().min_ts
    };
    let max_ts = sources.last().expect("non-empty").meta().max_ts;
    let prev_lower = sources
        .iter()
        .map(|s| s.meta().lower_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let lower_ts = prev_lower.max(version_horizon).min(max_ts);

    let mut live_ins = Candidates::new();
    let mut live_del = Candidates::new();
    let mut overflow_any_add = Candidates::new();
    let mut overflow_any_del = Candidates::new();
    let mut dirty_by_ts: BTreeMap<Timestamp, Candidates> = BTreeMap::new();
    let mut delta_row_entries = 0u64;

    for src in &sources {
        let m = src.meta();
        if into_base {
            live_ins.and_not_assign(&m.live_del);
            live_ins.or_assign(&m.live_ins);
            overflow_any_add.and_not_assign(&m.overflow_any_del);
            overflow_any_add.or_assign(&m.overflow_any_add);
            overflow_any_add.and_not_assign(&m.live_del);
        } else {
            // Retain `m.live_del` so row-level tombstones continue masking base segments.
            live_ins.and_not_assign(&m.live_del);
            live_del.or_assign(&m.live_del);

            let cancel_ins = live_del.and(&m.live_ins);
            live_del.and_not_assign(&cancel_ins);
            let rem_ins = m.live_ins.and_not(&cancel_ins);
            live_ins.or_assign(&rem_ins);

            let cancel_od = overflow_any_add.and(&m.overflow_any_del);
            overflow_any_add.and_not_assign(&cancel_od);
            let rem_od = m.overflow_any_del.and_not(&cancel_od);
            overflow_any_del.or_assign(&rem_od);

            let cancel_oa = overflow_any_del.and(&m.overflow_any_add);
            overflow_any_del.and_not_assign(&cancel_oa);
            let rem_oa = m.overflow_any_add.and_not(&cancel_oa);
            overflow_any_add.or_assign(&rem_oa);
            overflow_any_add.and_not_assign(&m.live_del);

            delta_row_entries = delta_row_entries.saturating_add(m.row_count);
        }
        for (&ts, bm) in m
            .dirty_by_ts
            .range((Bound::Excluded(lower_ts), Bound::Unbounded))
        {
            dirty_by_ts.entry(ts).or_default().or_assign(bm);
        }
    }

    let mut w = JsonBitmapSegmentWriter::create(
        vfs, file_id, index, table, column, into_base, min_ts, max_ts, lower_ts,
    )?;

    // Two-pass O(1)-RAM k-way merge (matching `segment/merge.rs`): pass 1 streams `Add` entries
    // and notes whether any non-empty `Del` entries exist; pass 2 (delta-only, when needed)
    // re-streams the sources to emit `Del` entries without buffering them in RAM.
    let mut has_any_del = false;
    stream_merged_json_entries(&sources, into_base, |cur_key, acc_add, acc_del| {
        if !acc_add.is_empty() {
            w.push(cur_key, acc_add)?;
        }
        if !into_base && !acc_del.is_empty() {
            has_any_del = true;
        }
        Ok(())
    })?;

    if !into_base && has_any_del {
        w.begin_del_stream()?;
        stream_merged_json_entries(&sources, into_base, |cur_key, _acc_add, acc_del| {
            if !acc_del.is_empty() {
                w.push(cur_key, acc_del)?;
            }
            Ok(())
        })?;
    }

    let row_count = if into_base {
        live_ins.len()
    } else {
        delta_row_entries.max(live_ins.len() + live_del.len())
    };
    w.finish(
        row_count,
        &live_ins,
        &live_del,
        &overflow_any_add,
        &overflow_any_del,
        &dirty_by_ts,
    )
}

fn stream_merged_json_entries(
    sources: &[&JsonBitmapSegmentReader],
    into_base: bool,
    mut emit: impl FnMut(JsonKey, Candidates, Candidates) -> Result<()>,
) -> Result<()> {
    let mut cursors: Vec<RawStreamCursor<'_>> = Vec::with_capacity(sources.len() * 2);
    let mut heads: Vec<Option<(JsonKey, Candidates)>> = Vec::with_capacity(sources.len() * 2);
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();

    for (i, src) in sources.iter().enumerate() {
        let mut c_add = RawStreamCursor::new(src, Polarity::Add);
        let h_add = c_add.next_entry()?;
        if let Some((ref k, _)) = h_add {
            heap.push(HeapItem {
                key: k.clone(),
                stream_idx: 2 * i,
            });
        }
        cursors.push(c_add);
        heads.push(h_add);

        let mut c_del = RawStreamCursor::new(src, Polarity::Del);
        let h_del = c_del.next_entry()?;
        if let Some((ref k, _)) = h_del {
            heap.push(HeapItem {
                key: k.clone(),
                stream_idx: 2 * i + 1,
            });
        }
        cursors.push(c_del);
        heads.push(h_del);
    }

    let mut per_source_add: Vec<Option<Candidates>> = vec![None; sources.len()];
    let mut per_source_del: Vec<Option<Candidates>> = vec![None; sources.len()];

    while let Some(top) = heap.pop() {
        let cur_key = top.key;
        let mut touched_streams = vec![top.stream_idx];
        while let Some(peek) = heap.peek() {
            if peek.key == cur_key {
                touched_streams.push(heap.pop().expect("peeked").stream_idx);
            } else {
                break;
            }
        }
        for s_idx in touched_streams {
            let (_, bm) = heads[s_idx].take().expect("head present");
            let src_i = s_idx / 2;
            if s_idx % 2 == 0 {
                per_source_add[src_i] = Some(bm);
            } else {
                per_source_del[src_i] = Some(bm);
            }
            let next = cursors[s_idx].next_entry()?;
            if let Some((ref nk, _)) = next {
                heap.push(HeapItem {
                    key: nk.clone(),
                    stream_idx: s_idx,
                });
            }
            heads[s_idx] = next;
        }

        let mut acc_add = Candidates::new();
        let mut acc_del = Candidates::new();
        for (src_i, src) in sources.iter().enumerate() {
            if let Some(d) = per_source_del[src_i].take() {
                if into_base {
                    acc_add.and_not_assign(&d);
                } else {
                    let cancel = acc_add.and(&d);
                    acc_add.and_not_assign(&cancel);
                    let rem = d.and_not(&cancel);
                    acc_del.or_assign(&rem);
                }
            }
            if let Some(a) = per_source_add[src_i].take() {
                if into_base {
                    acc_add.or_assign(&a);
                } else {
                    let cancel = acc_del.and(&a);
                    acc_del.and_not_assign(&cancel);
                    let rem = a.and_not(&cancel);
                    acc_add.or_assign(&rem);
                }
            }
            let src_live_del = &src.meta().live_del;
            if !src_live_del.is_empty() {
                acc_add.and_not_assign(src_live_del);
            }
        }

        emit(cur_key, acc_add, acc_del)?;
    }
    Ok(())
}

/// Wait-free immutable snapshot of one segmented JSON path bitmap index (`ADR-0083`).
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct JsonBitmapSnapshot {
    /// Index identifier.
    pub index: IndexId,
    /// Owning table identifier.
    pub table: TableId,
    /// Indexed JSON column identifier.
    pub column: ColumnId,
    /// Optional base segment covering `0..=base.max_ts`.
    pub base: Option<Arc<JsonBitmapSegmentReader>>,
    /// Chronologically ordered delta segments (oldest first).
    pub deltas: Vec<Arc<JsonBitmapSegmentReader>>,
    /// Frozen in-memory deltas awaiting flush to `.seg` (oldest first).
    pub frozen: Vec<Arc<JsonBitmapDelta>>,
    /// Active in-memory delta (`PMap`-backed, O(1) cloned at publish).
    pub active: JsonBitmapDelta,
    /// Minimum MVCC snapshot timestamp whose dirty set is complete in this snapshot.
    pub lower: Timestamp,
    /// Exact commit timestamp represented by `base + deltas + frozen + active`.
    pub upper: Timestamp,
}

impl JsonBitmapSnapshot {
    /// Creates an empty snapshot covering `lower..=upper`.
    pub fn empty(
        index: IndexId,
        table: TableId,
        column: ColumnId,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self {
        Self {
            index,
            table,
            column,
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: JsonBitmapDelta::empty(),
            lower,
            upper,
        }
    }

    /// Whether this snapshot covers `read_ts` (`lower <= read_ts`).
    ///
    /// Commits touching the indexed JSON column apply synchronously inside `CommitSection` before
    /// `visible_ts` advances, so any valid snapshot `read_ts <= visible_ts` with `lower <= read_ts`
    /// is covered even if later commits on other tables or non-JSON columns advanced `visible_ts`
    /// past `self.upper`.
    #[inline]
    pub fn covers(&self, read_ts: Timestamp) -> bool {
        self.lower <= read_ts
    }

    /// Approximate resident memory of the in-memory deltas (active + frozen) in bytes.
    pub fn delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    /// Chronological iterator over all in-memory deltas (`frozen`, then `active`).
    fn mem_deltas(&self) -> impl Iterator<Item = &JsonBitmapDelta> {
        self.frozen
            .iter()
            .map(Arc::as_ref)
            .chain(std::iter::once(&self.active))
    }

    /// Exact set of rows modified strictly after `read_ts` (`ts > read_ts`).
    /// O(1) empty on the latest snapshot (`read_ts >= self.upper`).
    pub fn dirty_after(&self, read_ts: Timestamp) -> Candidates {
        let mut out = Candidates::new();
        if read_ts >= self.upper {
            return out;
        }
        if let Some(b) = &self.base {
            b.accumulate_dirty_after(read_ts, &mut out);
        }
        for d in &self.deltas {
            d.accumulate_dirty_after(read_ts, &mut out);
        }
        for m in self.mem_deltas() {
            m.accumulate_dirty_after(read_ts, &mut out);
        }
        out
    }

    /// Exact set of live rows of this index as of `self.upper` (O(1) over metadata bitmaps).
    pub fn live_rows_at_upper(&self) -> Candidates {
        let mut live = self
            .base
            .as_ref()
            .map(|b| b.meta().live_ins.clone())
            .unwrap_or_default();
        for d in &self.deltas {
            live.and_not_assign(&d.meta().live_del);
            live.or_assign(&d.meta().live_ins);
        }
        for m in self.mem_deltas() {
            live.and_not_assign_pbitmap(&m.live_del);
            live.or_assign_pbitmap(&m.live_ins);
        }
        live
    }

    /// Exact set of rows with global `overflow_any` as of `self.upper`.
    pub fn overflow_any_at_upper(&self) -> Candidates {
        let mut ov = self
            .base
            .as_ref()
            .filter(|b| !b.meta().overflow_any_add.is_empty())
            .map(|b| b.meta().overflow_any_add.clone())
            .unwrap_or_default();
        for d in &self.deltas {
            if !ov.is_empty() && !d.meta().overflow_any_del.is_empty() {
                ov.and_not_assign(&d.meta().overflow_any_del);
            }
            if !d.meta().overflow_any_add.is_empty() {
                ov.or_assign(&d.meta().overflow_any_add);
            }
            if !ov.is_empty() && !d.meta().live_del.is_empty() {
                ov.and_not_assign(&d.meta().live_del);
            }
        }
        for m in self.mem_deltas() {
            if !ov.is_empty() && !m.overflow_any_del.is_empty() {
                ov.and_not_assign_pbitmap(&m.overflow_any_del);
            }
            if !m.overflow_any_add.is_empty() {
                ov.or_assign_pbitmap(&m.overflow_any_add);
            }
            if !ov.is_empty() && !m.live_del.is_empty() {
                ov.and_not_assign_pbitmap(&m.live_del);
            }
        }
        ov
    }

    /// Exact set of rows matching `key` as of `self.upper`.
    pub fn effective_key_at_upper(&self, key: &JsonKey) -> Result<Candidates> {
        let mut bm = match &self.base {
            Some(b) => b.get_key(Polarity::Add, key)?.unwrap_or_default(),
            None => Candidates::new(),
        };
        for d in &self.deltas {
            if let Some(del) = d.get_key(Polarity::Del, key)? {
                bm.and_not_assign(&del);
            }
            if let Some(add) = d.get_key(Polarity::Add, key)? {
                bm.or_assign(&add);
            }
            if !d.meta().live_del.is_empty() {
                bm.and_not_assign(&d.meta().live_del);
            }
        }
        for m in self.mem_deltas() {
            if let Some(del) = m.del.get(key) {
                bm.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(key) {
                bm.or_assign_pbitmap(add);
            }
            if !m.live_del.is_empty() {
                bm.and_not_assign_pbitmap(&m.live_del);
            }
        }
        Ok(bm)
    }

    /// Conservative union of scalar and overflow type bits present across
    /// `base + deltas + frozen + active` for `path` (reads only block directory metadata and
    /// in-memory deltas, zero data blocks).
    fn path_type_mask(&self, path: &str) -> u8 {
        let mut mask = 0u8;
        if let Some(b) = &self.base {
            for e in b.blocks_for_path(Polarity::Add, path) {
                mask |= e.type_mask;
            }
        }
        for d in &self.deltas {
            for e in d.blocks_for_path(Polarity::Add, path) {
                mask |= e.type_mask;
            }
        }
        for m in self.mem_deltas() {
            for (k, _) in m.path_add_entries(path) {
                mask |= k.type_bit();
            }
        }
        mask
    }

    /// Whether any segment or in-memory delta has recorded a `Float64` value at `path`.
    pub fn path_has_float(&self, path: &str) -> bool {
        (self.path_type_mask(normalize_json_path(path)) & TYPE_FLOAT64) != 0
    }

    /// Exact set of rows whose `path` overflowed (global `overflow_any` unioned with per-path
    /// `JsonSubKey::Overflow`) as of `self.upper`.
    pub fn path_uncertain_at_upper(&self, path: &str) -> Result<Candidates> {
        let path = normalize_json_path(path);
        let mut unc = self.overflow_any_at_upper();
        let path_ov = self.effective_key_at_upper(&JsonKey::overflow(path))?;
        unc.or_assign(&path_ov);
        Ok(unc)
    }

    /// Exact `(key_hits_at_upper, path_uncertain_at_upper)` for one `(path, scalar)` key, reusing
    /// one `BlockCache` lookup per segment when overflow and scalar share a block.
    fn effective_key_and_uncertain(
        &self,
        path: &str,
        key: &JsonKey,
    ) -> Result<(Candidates, Candidates)> {
        let ov_key = JsonKey::overflow(path);
        let mut unc = self.overflow_any_at_upper();
        let (mut path_ov, mut bm) = match &self.base {
            Some(b) => {
                let (ov, val) = b.get_path_overflow_and_key(Polarity::Add, &ov_key, key)?;
                (ov.unwrap_or_default(), val.unwrap_or_default())
            }
            None => (Candidates::new(), Candidates::new()),
        };
        for d in &self.deltas {
            let (ov_del, k_del) = d.get_path_overflow_and_key(Polarity::Del, &ov_key, key)?;
            if let Some(del) = ov_del {
                path_ov.and_not_assign(&del);
            }
            if let Some(del) = k_del {
                bm.and_not_assign(&del);
            }
            let (ov_add, k_add) = d.get_path_overflow_and_key(Polarity::Add, &ov_key, key)?;
            if let Some(add) = ov_add {
                path_ov.or_assign(&add);
            }
            if let Some(add) = k_add {
                bm.or_assign(&add);
            }
            if !d.meta().live_del.is_empty() {
                if !path_ov.is_empty() {
                    path_ov.and_not_assign(&d.meta().live_del);
                }
                if !bm.is_empty() {
                    bm.and_not_assign(&d.meta().live_del);
                }
            }
        }
        for m in self.mem_deltas() {
            if let Some(del) = m.del.get(&ov_key) {
                path_ov.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(&ov_key) {
                path_ov.or_assign_pbitmap(add);
            }
            if let Some(del) = m.del.get(key) {
                bm.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(key) {
                bm.or_assign_pbitmap(add);
            }
            if !m.live_del.is_empty() {
                if !path_ov.is_empty() {
                    path_ov.and_not_assign_pbitmap(&m.live_del);
                }
                if !bm.is_empty() {
                    bm.and_not_assign_pbitmap(&m.live_del);
                }
            }
        }
        if !path_ov.is_empty() {
            unc.or_assign(&path_ov);
        }
        Ok((bm, unc))
    }

    /// Collects exact effective bitmaps at `self.upper` for every scalar value of `path` matching
    /// `predicate`, applying `base -> deltas -> frozen -> active` chronologically per value so
    /// deletions cancel cleanly. Polls `res.check_cancel()` and charges working-set growth to `res`.
    fn collect_matching_path_values(
        &self,
        path: &str,
        res: &dyn Resources,
        predicate: impl Fn(&Value) -> bool,
    ) -> Result<Candidates> {
        res.check_cancel()?;
        let mut mem = Reservation::new(res);
        let has_overlays = !self.deltas.is_empty()
            || !self.frozen.is_empty()
            || !self.active.live_del.is_empty()
            || self.active.path_add_entries(path).next().is_some()
            || self.active.path_del_entries(path).next().is_some();
        if !has_overlays {
            let mut hits = Candidates::new();
            let mut tracked_hits_bytes = 0u64;
            if let Some(b) = &self.base {
                for entry in b.blocks_for_path(Polarity::Add, path) {
                    res.check_cancel()?;
                    let block = b.read_block(entry)?;
                    for (k, bm) in block.entries_for_path(path) {
                        if let JsonSubKey::Scalar(v) = &k.sub
                            && predicate(v)
                        {
                            hits.or_assign(bm);
                            let after = hits.heap_bytes();
                            if after > tracked_hits_bytes {
                                mem.grow(
                                    usize::try_from(after - tracked_hits_bytes)
                                        .unwrap_or(usize::MAX),
                                )?;
                                tracked_hits_bytes = after;
                            }
                        }
                    }
                }
            }
            return Ok(hits);
        }

        let mut by_val: BTreeMap<Value, Candidates> = BTreeMap::new();
        let entry_overhead = |v: &Value| -> usize {
            std::mem::size_of::<(Value, Candidates)>()
                .saturating_add(usize::try_from(value_heap_bytes(v)).unwrap_or(usize::MAX))
                .saturating_add(64)
        };
        let add_candidates = |v: &Value,
                              bm: &Candidates,
                              by_val: &mut BTreeMap<Value, Candidates>,
                              mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(dst) = by_val.get_mut(v) {
                let before = dst.heap_bytes();
                dst.or_assign(bm);
                let after = dst.heap_bytes();
                if after > before {
                    mem.grow(usize::try_from(after - before).unwrap_or(usize::MAX))?;
                }
            } else {
                let bm_bytes = usize::try_from(bm.heap_bytes()).unwrap_or(usize::MAX);
                mem.grow(entry_overhead(v).saturating_add(bm_bytes))?;
                by_val.insert(v.clone(), bm.clone());
            }
            Ok(())
        };
        let add_pbitmap = |v: &Value,
                           bm: &PBitmap,
                           by_val: &mut BTreeMap<Value, Candidates>,
                           mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(dst) = by_val.get_mut(v) {
                let before = dst.heap_bytes();
                dst.or_assign_pbitmap(bm);
                let after = dst.heap_bytes();
                if after > before {
                    mem.grow(usize::try_from(after - before).unwrap_or(usize::MAX))?;
                }
            } else {
                let mut c = Candidates::new();
                c.or_assign_pbitmap(bm);
                let bm_bytes = usize::try_from(c.heap_bytes()).unwrap_or(usize::MAX);
                mem.grow(entry_overhead(v).saturating_add(bm_bytes))?;
                by_val.insert(v.clone(), c);
            }
            Ok(())
        };

        let apply_seg = |seg: &JsonBitmapSegmentReader,
                         polarity: Polarity,
                         by_val: &mut BTreeMap<Value, Candidates>,
                         mem: &mut Reservation<'_>|
         -> Result<()> {
            for entry in seg.blocks_for_path(polarity, path) {
                res.check_cancel()?;
                let block = seg.read_block(entry)?;
                for (k, bm) in block.entries_for_path(path) {
                    if let JsonSubKey::Scalar(v) = &k.sub
                        && predicate(v)
                    {
                        match polarity {
                            Polarity::Add => add_candidates(v, bm, by_val, mem)?,
                            Polarity::Del => {
                                if let Some(dst) = by_val.get_mut(v) {
                                    dst.and_not_assign(bm);
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        if let Some(b) = &self.base {
            apply_seg(b, Polarity::Add, &mut by_val, &mut mem)?;
        }
        for d in &self.deltas {
            res.check_cancel()?;
            apply_seg(d, Polarity::Del, &mut by_val, &mut mem)?;
            apply_seg(d, Polarity::Add, &mut by_val, &mut mem)?;
            if !d.meta().live_del.is_empty() {
                for (idx, dst) in by_val.values_mut().enumerate() {
                    if (idx & 0xFF) == 0 {
                        res.check_cancel()?;
                    }
                    dst.and_not_assign(&d.meta().live_del);
                }
            }
        }
        for m in self.mem_deltas() {
            res.check_cancel()?;
            for (idx, (k, bm)) in m.path_del_entries(path).enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub
                    && predicate(v)
                    && let Some(dst) = by_val.get_mut(v)
                {
                    dst.and_not_assign_pbitmap(bm);
                }
            }
            for (idx, (k, bm)) in m.path_add_entries(path).enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub
                    && predicate(v)
                {
                    add_pbitmap(v, bm, &mut by_val, &mut mem)?;
                }
            }
            if !m.live_del.is_empty() {
                for (idx, dst) in by_val.values_mut().enumerate() {
                    if (idx & 0xFF) == 0 {
                        res.check_cancel()?;
                    }
                    dst.and_not_assign_pbitmap(&m.live_del);
                }
            }
        }

        let mut hits = Candidates::new();
        for (idx, (_, bm)) in by_val.into_iter().enumerate() {
            if (idx & 0xFF) == 0 {
                res.check_cancel()?;
            }
            hits.or_assign(&bm);
        }
        Ok(hits)
    }

    /// Returns `(exact_hits_at_upper, uncertain_overflow_docs_at_upper)` for documents where
    /// `path` equals any value in `values` (matching `JsonBitmapIndex::match_values` coercion
    /// rules exactly).
    pub fn match_values(
        &self,
        path: &str,
        values: &[Value],
        res: &dyn Resources,
    ) -> Result<(Candidates, Candidates)> {
        res.check_cancel()?;
        let path = normalize_json_path(path);
        if values.is_empty() {
            return Ok((Candidates::new(), self.path_uncertain_at_upper(path)?));
        }
        let type_mask = self.path_type_mask(path);
        if values.len() == 1 {
            let v = &values[0];
            let no_extra = match v {
                Value::Float64(_) => (type_mask & TYPE_INT64) == 0,
                Value::Text(_) => (type_mask & !TYPE_TEXT) == 0,
                _ => true,
            };
            if no_extra {
                return self.effective_key_and_uncertain(path, &JsonKey::scalar(path, v.clone()));
            }
        }
        let mut mem = rizzdb_core::ctx::Reservation::new(res);
        let uncertain = self.path_uncertain_at_upper(path)?;
        let unc_bytes = usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX);
        if unc_bytes > 0 {
            mem.grow(unc_bytes)?;
        }
        if type_mask == 0 {
            return Ok((Candidates::new(), uncertain));
        }
        let mut hits: Option<Candidates> = None;
        let mut hits_bytes = 0usize;
        let mut need_text_coercion: Vec<&Value> = Vec::new();
        let mut need_float_i64_ranges: Vec<(i64, i64, rizzdb_core::F64)> = Vec::new();

        for v in values {
            res.check_cancel()?;
            let key = JsonKey::scalar(path, v.clone());
            let bm = self.effective_key_at_upper(&key)?;
            match &mut hits {
                Some(acc) => acc.or_assign(&bm),
                None => hits = Some(bm),
            }
            if let Some(acc) = &hits {
                let new_b = usize::try_from(acc.heap_bytes()).unwrap_or(usize::MAX);
                if new_b > hits_bytes {
                    mem.grow(new_b - hits_bytes)?;
                    hits_bytes = new_b;
                }
            }
            match v {
                Value::Float64(f) if (type_mask & TYPE_INT64) != 0 => {
                    if let Some((lo, hi)) = rizzdb_core::f64_rounding_i64_range(*f) {
                        if lo == hi {
                            if rizzdb_core::i64_rounds_to_f64(lo, *f) {
                                let bm = self.effective_key_at_upper(&JsonKey::scalar(
                                    path,
                                    Value::Int64(lo),
                                ))?;
                                if let Some(acc) = &mut hits {
                                    acc.or_assign(&bm);
                                    let new_b =
                                        usize::try_from(acc.heap_bytes()).unwrap_or(usize::MAX);
                                    if new_b > hits_bytes {
                                        mem.grow(new_b - hits_bytes)?;
                                        hits_bytes = new_b;
                                    }
                                }
                            }
                        } else {
                            need_float_i64_ranges.push((lo, hi, *f));
                        }
                    }
                }
                Value::Text(_) if (type_mask & !TYPE_TEXT) != 0 => {
                    need_text_coercion.push(v);
                }
                _ => {}
            }
        }

        let mut hits = hits.unwrap_or_default();
        if !need_float_i64_ranges.is_empty() || !need_text_coercion.is_empty() {
            let extra = self.collect_matching_path_values(path, res, |k| {
                if let Value::Int64(iv) = k
                    && need_float_i64_ranges.iter().any(|&(lo, hi, f)| {
                        *iv >= lo && *iv <= hi && rizzdb_core::i64_rounds_to_f64(*iv, f)
                    })
                {
                    return true;
                }
                if !need_text_coercion.is_empty() && !matches!(k, Value::Text(_)) {
                    let coerced = coerce_shredded_scalar(k, DataType::Text);
                    if need_text_coercion.iter().any(|target| coerced == **target) {
                        return true;
                    }
                }
                false
            })?;
            hits.or_assign(&extra);
            let new_b = usize::try_from(hits.heap_bytes()).unwrap_or(usize::MAX);
            if new_b > hits_bytes {
                mem.grow(new_b - hits_bytes)?;
            }
        }

        Ok((hits, uncertain))
    }

    /// Returns `(exact_hits_at_upper, uncertain_overflow_docs_at_upper)` for documents where
    /// `path`, interpreted as `target_type`, falls within `range`.
    pub fn match_range(
        &self,
        path: &str,
        target_type: DataType,
        range: &ValueRange,
        res: &dyn Resources,
    ) -> Result<(Candidates, Candidates)> {
        res.check_cancel()?;
        let path = normalize_json_path(path);
        let type_mask = self.path_type_mask(path);
        if type_mask == 0 {
            return Ok((Candidates::new(), self.path_uncertain_at_upper(path)?));
        }

        match target_type {
            DataType::Int64 => {
                if (type_mask & TYPE_INT64) == 0 {
                    return Ok((Candidates::new(), self.path_uncertain_at_upper(path)?));
                }
                if let (Bound::Included(lo), Bound::Included(hi)) = (&range.lower, &range.upper)
                    && lo == hi
                    && matches!(lo, Value::Int64(_))
                {
                    return self
                        .effective_key_and_uncertain(path, &JsonKey::scalar(path, lo.clone()));
                }
                let uncertain = self.path_uncertain_at_upper(path)?;
                let lo = match &range.lower {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MIN)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                let hi = match &range.upper {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MAX)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                if lower_exceeds_upper(&lo, &hi) {
                    return Ok((Candidates::new(), uncertain));
                }
                let hits = self.collect_matching_path_values(path, res, |k| {
                    matches!(k, Value::Int64(_)) && value_in_range(k, &lo, &hi)
                })?;
                Ok((hits, uncertain))
            }
            DataType::Bool => {
                let uncertain = self.path_uncertain_at_upper(path)?;
                if (type_mask & TYPE_BOOL) == 0 {
                    return Ok((Candidates::new(), uncertain));
                }
                let mut hits = Candidates::new();
                for b in [false, true] {
                    res.check_cancel()?;
                    let v = Value::Bool(b);
                    if value_in_range(&v, &range.lower, &range.upper) {
                        let bm = self.effective_key_at_upper(&JsonKey::scalar(path, v))?;
                        hits.or_assign(&bm);
                    }
                }
                Ok((hits, uncertain))
            }
            DataType::Text => {
                if (type_mask & !TYPE_TEXT) == 0 {
                    if let (Bound::Included(lo), Bound::Included(hi)) = (&range.lower, &range.upper)
                        && lo == hi
                        && matches!(lo, Value::Text(_))
                    {
                        return self
                            .effective_key_and_uncertain(path, &JsonKey::scalar(path, lo.clone()));
                    }
                    let uncertain = self.path_uncertain_at_upper(path)?;
                    if lower_exceeds_upper(&range.lower, &range.upper) {
                        return Ok((Candidates::new(), uncertain));
                    }
                    let hits = self.collect_matching_path_values(path, res, |k| {
                        matches!(k, Value::Text(_)) && value_in_range(k, &range.lower, &range.upper)
                    })?;
                    Ok((hits, uncertain))
                } else {
                    let uncertain = self.path_uncertain_at_upper(path)?;
                    let hits = self.collect_matching_path_values(path, res, |k| {
                        let coerced = coerce_shredded_scalar(k, DataType::Text);
                        coerced != Value::Null
                            && value_in_range(&coerced, &range.lower, &range.upper)
                    })?;
                    Ok((hits, uncertain))
                }
            }
            DataType::Float64 => {
                let uncertain = self.path_uncertain_at_upper(path)?;
                let hits = self.collect_matching_path_values(path, res, |k| {
                    let coerced = coerce_shredded_scalar(k, DataType::Float64);
                    coerced != Value::Null && value_in_range(&coerced, &range.lower, &range.upper)
                })?;
                Ok((hits, uncertain))
            }
            _ => Ok((Candidates::new(), self.path_uncertain_at_upper(path)?)),
        }
    }

    /// Computes exact clean scalar value counts for `path` within `clean` (which must already
    /// exclude dirty, own-write, and overflow rows), using signed `i64` additive counting across
    /// `base + deltas + frozen + active` with zero bitmap cloning on the hot path (`ADR-0083`).
    pub fn clean_path_counts(
        &self,
        path: &str,
        clean: &DenseCandidates,
        res: &dyn Resources,
    ) -> Result<BTreeMap<Value, usize>> {
        res.check_cancel()?;
        let mut mem = Reservation::new(res);
        let path = normalize_json_path(path);
        let has_overlays = !self.deltas.is_empty()
            || !self.frozen.is_empty()
            || self.active.path_add_entries(path).next().is_some()
            || self.active.path_del_entries(path).next().is_some();

        let entry_bytes = |v: &Value| -> usize {
            std::mem::size_of::<(Value, i64)>()
                .saturating_add(usize::try_from(value_heap_bytes(v)).unwrap_or(usize::MAX))
                .saturating_add(64)
        };

        if !has_overlays {
            let mut out = BTreeMap::new();
            if let Some(b) = &self.base {
                for entry in b.blocks_for_path(Polarity::Add, path) {
                    res.check_cancel()?;
                    let block = b.read_block(entry)?;
                    for (k, bm) in block.entries_for_path(path) {
                        if let JsonSubKey::Scalar(v) = &k.sub {
                            let n = clean.and_len_candidates(bm);
                            if n > 0 {
                                if !out.contains_key(v) {
                                    mem.grow(entry_bytes(v))?;
                                }
                                out.insert(v.clone(), usize::try_from(n).expect("fits usize"));
                            }
                        }
                    }
                }
            }
            return Ok(out);
        }

        let mut acc: BTreeMap<Value, i64> = BTreeMap::new();
        let bump_count = |v: &Value,
                          delta: i64,
                          acc: &mut BTreeMap<Value, i64>,
                          mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(slot) = acc.get_mut(v) {
                *slot += delta;
            } else {
                mem.grow(entry_bytes(v))?;
                acc.insert(v.clone(), delta);
            }
            Ok(())
        };

        let apply_seg_counts = |seg: &JsonBitmapSegmentReader,
                                polarity: Polarity,
                                sign: i64,
                                acc: &mut BTreeMap<Value, i64>,
                                mem: &mut Reservation<'_>|
         -> Result<()> {
            for entry in seg.blocks_for_path(polarity, path) {
                res.check_cancel()?;
                let block = seg.read_block(entry)?;
                for (k, bm) in block.entries_for_path(path) {
                    if let JsonSubKey::Scalar(v) = &k.sub {
                        let n = clean.and_len_candidates(bm);
                        if n > 0 {
                            let delta = sign * i64::try_from(n).expect("fits i64");
                            bump_count(v, delta, acc, mem)?;
                        }
                    }
                }
            }
            Ok(())
        };

        if let Some(b) = &self.base {
            apply_seg_counts(b, Polarity::Add, 1, &mut acc, &mut mem)?;
        }
        for d in &self.deltas {
            res.check_cancel()?;
            apply_seg_counts(d, Polarity::Add, 1, &mut acc, &mut mem)?;
            apply_seg_counts(d, Polarity::Del, -1, &mut acc, &mut mem)?;
        }
        fn apply_mem_counts<'a>(
            entries: impl Iterator<Item = (&'a JsonKey, &'a PBitmap)>,
            sign: i64,
            clean: &DenseCandidates,
            res: &dyn Resources,
            acc: &mut BTreeMap<Value, i64>,
            mem: &mut Reservation<'_>,
            bump: &impl Fn(&Value, i64, &mut BTreeMap<Value, i64>, &mut Reservation<'_>) -> Result<()>,
        ) -> Result<()> {
            for (idx, (k, bm)) in entries.enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub {
                    let n = clean.and_len(bm);
                    if n > 0 {
                        let delta = sign * i64::try_from(n).expect("fits i64");
                        bump(v, delta, acc, mem)?;
                    }
                }
            }
            Ok(())
        }
        for m in self.mem_deltas() {
            res.check_cancel()?;
            apply_mem_counts(
                m.path_add_entries(path),
                1,
                clean,
                res,
                &mut acc,
                &mut mem,
                &bump_count,
            )?;
            apply_mem_counts(
                m.path_del_entries(path),
                -1,
                clean,
                res,
                &mut acc,
                &mut mem,
                &bump_count,
            )?;
        }

        let mut out = BTreeMap::new();
        for (idx, (v, cnt)) in acc.into_iter().enumerate() {
            if (idx & 0xFF) == 0 {
                res.check_cancel()?;
            }
            debug_assert!(cnt >= 0, "negative signed json facet count {cnt} for {v:?}");
            if cnt > 0 {
                out.insert(v, usize::try_from(cnt).expect("fits usize"));
            }
        }
        Ok(out)
    }

    /// Summary statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes` of resident
    /// deltas) for diagnostics and `Engine::json_bitmap_stats`.
    pub fn stats(&self) -> JsonBitmapStats {
        let doc_count = self.live_rows_at_upper().len();
        let memory_bytes = usize::try_from(self.delta_bytes()).unwrap_or(usize::MAX);
        // Estimate distinct paths & scalar values without reading data blocks when base-only,
        // or folding distinct path names from active/frozen deltas when overlays exist.
        let mut path_count = self.base.as_ref().map_or(0usize, |b| {
            usize::try_from(b.meta().path_count).unwrap_or(usize::MAX)
        });
        let mut value_count = self.base.as_ref().map_or(0usize, |b| {
            usize::try_from(b.meta().value_count).unwrap_or(usize::MAX)
        });
        if self.base.is_none() {
            let mut paths = BTreeSet::new();
            let mut values = BTreeSet::new();
            for d in &self.deltas {
                for b in &d.meta().add_blocks {
                    paths.insert(b.first_key.path.clone());
                    paths.insert(b.last_key.path.clone());
                }
                value_count = value_count
                    .saturating_add(usize::try_from(d.meta().value_count).unwrap_or(usize::MAX));
            }
            for f in &self.frozen {
                for (k, _) in f.add.iter() {
                    paths.insert(k.path.clone());
                    if matches!(k.sub, JsonSubKey::Scalar(_)) {
                        values.insert(k.clone());
                    }
                }
            }
            for (k, _) in self.active.add.iter() {
                paths.insert(k.path.clone());
                if matches!(k.sub, JsonSubKey::Scalar(_)) {
                    values.insert(k.clone());
                }
            }
            path_count = paths.len();
            value_count = value_count.max(values.len());
        } else {
            // Include any new paths in overlays beyond base.
            let mut overlay_paths = BTreeSet::new();
            let mut overlay_values = 0usize;
            for d in &self.deltas {
                overlay_values = overlay_values
                    .saturating_add(usize::try_from(d.meta().value_count).unwrap_or(usize::MAX));
            }
            for f in &self.frozen {
                for (k, _) in f.add.iter() {
                    overlay_paths.insert(k.path.as_str());
                    if matches!(k.sub, JsonSubKey::Scalar(_)) {
                        overlay_values += 1;
                    }
                }
            }
            for (k, _) in self.active.add.iter() {
                overlay_paths.insert(k.path.as_str());
                if matches!(k.sub, JsonSubKey::Scalar(_)) {
                    overlay_values += 1;
                }
            }
            path_count = path_count.max(overlay_paths.len());
            value_count = value_count.max(overlay_values);
        }
        JsonBitmapStats {
            doc_count,
            path_count,
            value_count,
            memory_bytes,
        }
    }
}

fn estimate_entry_bytes(key: &JsonKey, bm: &Candidates) -> usize {
    let val_bytes = match &key.sub {
        JsonSubKey::Overflow => 1,
        JsonSubKey::Scalar(Value::Text(s)) => 5 + s.len(),
        JsonSubKey::Scalar(Value::Bytes(b)) => 5 + b.len(),
        JsonSubKey::Scalar(_) => 10,
    };
    let bm_bytes: usize = bm.chunks().map(|(_, c)| 12 + c.serialized_size()).sum();
    4 + key.path.len() + val_bytes + 4 + bm_bytes
}

fn put_json_key(w: &mut Writer, key: &JsonKey) {
    w.len(key.path.len());
    w.raw(key.path.as_bytes());
    match &key.sub {
        JsonSubKey::Overflow => w.u8(0),
        JsonSubKey::Scalar(v) => {
            w.u8(1);
            put_value(w, v);
        }
    }
}

fn get_json_key(file: &str, r: &mut Reader<'_>) -> Result<JsonKey> {
    let plen = r.u32().map_err(|e| seg_decode_err(file, e))? as usize;
    if plen == 0 || plen > MAX_JSON_BITMAP_PATH_LEN {
        return Err(corrupted(
            file,
            format!("invalid json key path length {plen}"),
        ));
    }
    let pbytes = r.bytes(plen).map_err(|e| seg_decode_err(file, e))?;
    let path = std::str::from_utf8(pbytes)
        .map_err(|_| corrupted(file, "invalid utf-8 json key path"))?
        .to_owned();
    let tag = r.u8().map_err(|e| seg_decode_err(file, e))?;
    let sub = match tag {
        0 => JsonSubKey::Overflow,
        1 => JsonSubKey::Scalar(get_value(r).map_err(|e| seg_decode_err(file, e))?),
        other => return Err(corrupted(file, format!("invalid json sub-key tag {other}"))),
    };
    Ok(JsonKey { path, sub })
}

#[allow(clippy::too_many_arguments)]
fn encode_json_meta(
    file: &str,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    row_count: u64,
    path_count: u64,
    value_count: u64,
    live_ins: &Candidates,
    live_del: &Candidates,
    overflow_any_add: &Candidates,
    overflow_any_del: &Candidates,
    dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    add_blocks: &[JsonBlockDirEntry],
    del_blocks: &[JsonBlockDirEntry],
) -> Result<Vec<u8>> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(IndexSegmentFamily::JsonBitmap.tag());
    w.u8(u8::from(is_base));
    w.u8(0); // flags
    w.u32(index.get());
    w.u32(table.get());
    w.u16(column.get());
    w.u64(min_ts.get());
    w.u64(max_ts.get());
    w.u64(lower_ts.get());
    w.u64(row_count);
    w.u64(path_count);
    w.u64(value_count);
    put_candidates(&mut w, live_ins);
    put_candidates(&mut w, live_del);
    put_candidates(&mut w, overflow_any_add);
    put_candidates(&mut w, overflow_any_del);
    put_dirty_by_ts(file, &mut w, dirty_by_ts)?;
    put_json_block_dir(file, &mut w, add_blocks)?;
    put_json_block_dir(file, &mut w, del_blocks)?;
    Ok(w.into_bytes())
}

fn put_json_block_dir(file: &str, w: &mut Writer, dir: &[JsonBlockDirEntry]) -> Result<()> {
    let n = u32::try_from(dir.len())
        .map_err(|_| io_err(file, "json block directory length exceeds u32"))?;
    w.u32(n);
    for b in dir {
        w.u64(b.offset);
        w.u32(b.len);
        put_json_key(w, &b.first_key);
        put_json_key(w, &b.last_key);
        w.u8(b.type_mask);
        w.u32(b.entry_count);
        w.u64(b.row_sum);
    }
    Ok(())
}

fn decode_json_meta(
    file: &str,
    bytes: &[u8],
    data_start: u64,
    data_end: u64,
    memory: &Arc<MemoryManager>,
) -> Result<JsonSegmentMeta> {
    let mut r = Reader::new(bytes);
    let version = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if version != FORMAT_VERSION {
        return Err(corrupted(
            file,
            format!("unsupported json bitmap segment format version {version}"),
        ));
    }
    let family = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if family != IndexSegmentFamily::JsonBitmap.tag() {
        return Err(corrupted(
            file,
            format!("unexpected segment family tag {family}"),
        ));
    }
    let is_base = match r.u8().map_err(|e| seg_decode_err(file, e))? {
        0 => false,
        1 => true,
        other => return Err(corrupted(file, format!("invalid is_base byte {other}"))),
    };
    let flags = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if flags != 0 {
        return Err(corrupted(
            file,
            format!("unknown json bitmap segment flags {flags}"),
        ));
    }
    let index = IndexId::new(r.u32().map_err(|e| seg_decode_err(file, e))?);
    let table = TableId::new(r.u32().map_err(|e| seg_decode_err(file, e))?);
    let column = ColumnId::new(r.u16().map_err(|e| seg_decode_err(file, e))?);
    let min_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    let max_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    if min_ts > max_ts {
        return Err(corrupted(file, "json bitmap segment min_ts > max_ts"));
    }
    let lower_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    let row_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let path_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let value_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let mut meta_guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), MemoryClass::Query);
    let live_ins = super::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let live_del = super::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let overflow_any_add = super::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let overflow_any_del = super::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let dirty_by_ts = super::container::get_dirty_by_ts_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        false,
        &mut meta_guard,
    )?;
    let parse_block_dir = |r: &mut Reader<'_>, guard: &mut rizzdb_core::MemoryGuard| {
        get_key_block_dir(
            r,
            file,
            data_start,
            data_end,
            guard,
            |r| get_json_key(file, r),
            |r, offset, len, first_key, last_key| {
                let type_mask = r.u8().map_err(|e| seg_decode_err(file, e))?;
                let entry_count = r.u32().map_err(|e| seg_decode_err(file, e))?;
                let row_sum = r.u64().map_err(|e| seg_decode_err(file, e))?;
                Ok((
                    entry_count,
                    JsonBlockDirEntry {
                        offset,
                        len,
                        first_key,
                        last_key,
                        type_mask,
                        entry_count,
                        row_sum,
                    },
                ))
            },
            |e: &JsonBlockDirEntry| {
                (std::mem::size_of::<JsonBlockDirEntry>() as u64)
                    .saturating_add(e.first_key.heap_bytes())
                    .saturating_add(e.last_key.heap_bytes())
            },
        )
    };
    let add_blocks = parse_block_dir(&mut r, &mut meta_guard)?;
    let del_blocks = parse_block_dir(&mut r, &mut meta_guard)?;
    if is_base && (!del_blocks.is_empty() || !live_del.is_empty() || !overflow_any_del.is_empty()) {
        return Err(corrupted(
            file,
            "base json bitmap segment must not have del streams",
        ));
    }
    if r.remaining() != 0 {
        return Err(corrupted(
            file,
            "trailing bytes in json bitmap segment metadata",
        ));
    }
    Ok(JsonSegmentMeta {
        index,
        table,
        column,
        is_base,
        min_ts,
        max_ts,
        lower_ts,
        row_count,
        path_count,
        value_count,
        live_ins,
        live_del,
        overflow_any_add,
        overflow_any_del,
        dirty_by_ts,
        add_blocks,
        del_blocks,
    })
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::Error;
    use rizzdb_core::ctx::{Resources, Unmetered};
    use rizzdb_log::SimVfs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    const UNMETERED: Unmetered = Unmetered { micros: 0 };

    struct TestResources {
        budget: usize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }

    impl TestResources {
        fn with_budget(budget: usize) -> Self {
            Self {
                budget,
                used: AtomicUsize::new(0),
                cancelled: AtomicBool::new(false),
            }
        }

        fn cancelled() -> Self {
            Self {
                budget: usize::MAX,
                used: AtomicUsize::new(0),
                cancelled: AtomicBool::new(true),
            }
        }
    }

    impl Resources for TestResources {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.load(AtomicOrdering::Relaxed) {
                Err(Error::QueryCancelled {
                    reason: "cancelled".to_owned(),
                })
            } else {
                Ok(())
            }
        }

        fn reserve(&self, bytes: usize) -> Result<()> {
            self.check_cancel()?;
            let prev = self.used.fetch_add(bytes, AtomicOrdering::Relaxed);
            let next = prev.saturating_add(bytes);
            if next > self.budget {
                self.used.fetch_sub(bytes, AtomicOrdering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.budget,
                });
            }
            Ok(())
        }

        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, AtomicOrdering::Relaxed);
        }

        fn statement_micros(&self) -> i64 {
            0
        }
    }

    #[test]
    fn json_segment_unlimited_paths_64bit_rows_flush_merge_and_eval() {
        let vfs = SimVfs::new(42);
        let mem = MemoryManager::unlimited();
        let index = IndexId::new(7);
        let table = TableId::new(1);
        let col = ColumnId::new(2);

        // Insert > 300 distinct paths (above legacy 256-path cap) and 64-bit RowIds (> u32::MAX).
        let mut d0 = JsonBitmapDelta::empty();
        let hi_base = (u64::from(u32::MAX)) + 100;
        for i in 0..320u64 {
            let rid = hi_base + i;
            let doc = Json::parse(&format!(
                r#"{{"p{i:03}":"v{i}","shared":"{}","num":{},"nested":{{"k":{}}}}}"#,
                if i % 2 == 0 { "even" } else { "odd" },
                i,
                i % 5
            ))
            .expect("json");
            d0.apply_row_change(
                Timestamp::new(1),
                &JsonRowChange {
                    row_id: rid,
                    old: None,
                    new: Some(PreparedJsonKeySet::from_json(Some(&doc))),
                },
            );
        }

        let base_ref = flush_json_delta_to_segment(
            &vfs,
            FileId(1),
            index,
            table,
            col,
            &d0,
            true,
            Timestamp::ZERO,
            Timestamp::ZERO,
        )
        .expect("flush base");
        let expect_base = JsonSegmentExpect {
            index,
            table,
            column: col,
            is_base: true,
        };
        let base_reader = Arc::new(
            JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, Arc::clone(&mem))
                .expect("open base"),
        );
        assert!(
            base_reader.meta().path_count >= 323,
            "must track >256 paths without cap, got {}",
            base_reader.meta().path_count
        );

        // Apply delta 1: update row hi_base+0 and delete row hi_base+1, plus unchanged no-op on hi_base+2.
        let mut d1 = JsonBitmapDelta::empty();
        let old0 =
            Json::parse(r#"{"p000":"v0","shared":"even","num":0,"nested":{"k":0}}"#).expect("json");
        let new0 = Json::parse(r#"{"p000":"v0_new","shared":"odd","num":999,"nested":{"k":4}}"#)
            .expect("json");
        assert!(d1.apply_row_change(
            Timestamp::new(2),
            &JsonRowChange {
                row_id: hi_base,
                old: Some(PreparedJsonKeySet::from_json(Some(&old0))),
                new: Some(PreparedJsonKeySet::from_json(Some(&new0))),
            },
        ));
        let old1 =
            Json::parse(r#"{"p001":"v1","shared":"odd","num":1,"nested":{"k":1}}"#).expect("json");
        assert!(d1.apply_row_change(
            Timestamp::new(2),
            &JsonRowChange {
                row_id: hi_base + 1,
                old: Some(PreparedJsonKeySet::from_json(Some(&old1))),
                new: None,
            },
        ));
        let same2 =
            Json::parse(r#"{"p002":"v2","shared":"even","num":2,"nested":{"k":2}}"#).expect("json");
        assert!(
            !d1.apply_row_change(
                Timestamp::new(2),
                &JsonRowChange {
                    row_id: hi_base + 2,
                    old: Some(PreparedJsonKeySet::from_json(Some(&same2))),
                    new: Some(PreparedJsonKeySet::from_json(Some(&same2))),
                },
            ),
            "unchanged JSON must be a no-op"
        );

        let d1_ref = flush_json_delta_to_segment(
            &vfs,
            FileId(2),
            index,
            table,
            col,
            &d1,
            false,
            Timestamp::ZERO,
            Timestamp::ZERO,
        )
        .expect("flush delta");
        let expect_delta = JsonSegmentExpect {
            index,
            table,
            column: col,
            is_base: false,
        };
        let d1_reader = Arc::new(
            JsonBitmapSegmentReader::open_uncached(&vfs, &d1_ref, &expect_delta, Arc::clone(&mem))
                .expect("open delta"),
        );

        let snap = JsonBitmapSnapshot {
            index,
            table,
            column: col,
            base: Some(Arc::clone(&base_reader)),
            deltas: vec![Arc::clone(&d1_reader)],
            frozen: Vec::new(),
            active: JsonBitmapDelta::empty(),
            lower: Timestamp::ZERO,
            upper: Timestamp::new(2),
        };

        assert_eq!(snap.live_rows_at_upper().len(), 319);
        assert!(snap.dirty_after(Timestamp::new(2)).is_empty());
        let dirty_at_1 = snap.dirty_after(Timestamp::new(1));
        assert!(dirty_at_1.contains(hi_base));
        assert!(dirty_at_1.contains(hi_base + 1));
        assert!(!dirty_at_1.contains(hi_base + 2));

        // Verify path > 256 (`p310`) is exact with zero overflow!
        let (hits_310, unc_310) = snap
            .match_values("p310", &[Value::text("v310")], &UNMETERED)
            .expect("match p310");
        assert_eq!(hits_310.len(), 1);
        assert!(hits_310.contains(hi_base + 310));
        assert!(unc_310.is_empty());

        // Verify update cancelled old value and added new value, and float->i64 coercion works.
        let (hits_f, _) = snap
            .match_values("num", &[Value::float(999.0)], &UNMETERED)
            .expect("match float 999.0");
        assert!(hits_f.contains(hi_base));
        assert_eq!(hits_f.len(), 1);

        // Verify signed i64 facet counts on `shared` across base + delta.
        let live = snap.live_rows_at_upper();
        let dense = DenseCandidates::new(&live);
        let counts = snap
            .clean_path_counts("shared", &dense, &UNMETERED)
            .expect("counts");
        assert_eq!(counts.get(&Value::text("even")), Some(&159));
        assert_eq!(counts.get(&Value::text("odd")), Some(&160));

        // Merge base + delta into new base and verify identical answers + pruned dirty set.
        let merged_ref = merge_json_bitmap_segments(
            &vfs,
            FileId(3),
            index,
            table,
            col,
            Some(&base_reader),
            &[d1_reader],
            true,
            Timestamp::new(2),
        )
        .expect("merge into base");
        let merged_reader = Arc::new(
            JsonBitmapSegmentReader::open_uncached(&vfs, &merged_ref, &expect_base, mem)
                .expect("open merged"),
        );
        assert!(merged_reader.meta().dirty_by_ts.is_empty());
        let merged_snap = JsonBitmapSnapshot {
            index,
            table,
            column: col,
            base: Some(merged_reader),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: JsonBitmapDelta::empty(),
            lower: Timestamp::new(2),
            upper: Timestamp::new(2),
        };
        assert_eq!(merged_snap.live_rows_at_upper(), live);
        let merged_counts = merged_snap
            .clean_path_counts("shared", &dense, &UNMETERED)
            .expect("merged counts");
        assert_eq!(merged_counts, counts);
    }

    #[test]
    fn json_snapshot_enforces_resources_budget_and_cancellation() {
        let vfs = SimVfs::new(99);
        let mem = MemoryManager::unlimited();
        let index = IndexId::new(11);
        let table = TableId::new(2);
        let col = ColumnId::new(3);

        let mut d0 = JsonBitmapDelta::empty();
        for i in 0..200u64 {
            let doc = Json::parse(&format!(r#"{{"num":{i},"tag":"tag_{i:04}"}}"#)).expect("json");
            d0.apply_row_change(
                Timestamp::new(1),
                &JsonRowChange {
                    row_id: i,
                    old: None,
                    new: Some(PreparedJsonKeySet::from_json(Some(&doc))),
                },
            );
        }
        let base_ref = flush_json_delta_to_segment(
            &vfs,
            FileId(10),
            index,
            table,
            col,
            &d0,
            true,
            Timestamp::ZERO,
            Timestamp::ZERO,
        )
        .expect("flush base");
        let expect_base = JsonSegmentExpect {
            index,
            table,
            column: col,
            is_base: true,
        };
        // A tiny MemoryManager must reject roaring deserialization during segment open.
        let tiny_mem = MemoryManager::new(16);
        assert!(matches!(
            JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, tiny_mem),
            Err(Error::MemoryBudgetExceeded { .. })
        ));

        let base_reader = Arc::new(
            JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, mem)
                .expect("open base"),
        );
        let mut active = JsonBitmapDelta::empty();
        let extra_doc = Json::parse(r#"{"num":201,"tag":"tag_0201"}"#).expect("json");
        active.apply_row_change(
            Timestamp::new(2),
            &JsonRowChange {
                row_id: 201,
                old: None,
                new: Some(PreparedJsonKeySet::from_json(Some(&extra_doc))),
            },
        );
        let snap = JsonBitmapSnapshot {
            index,
            table,
            column: col,
            base: Some(base_reader),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active,
            lower: Timestamp::ZERO,
            upper: Timestamp::new(2),
        };
        let live = snap.live_rows_at_upper();
        let dense = DenseCandidates::new(&live);
        let full_range = ValueRange {
            column: col,
            lower: Bound::Included(Value::Int64(0)),
            upper: Bound::Included(Value::Int64(300)),
        };

        // Tight per-statement budget must reject both match_range and clean_path_counts cleanly.
        let tight = TestResources::with_budget(512);
        assert!(matches!(
            snap.match_range("num", DataType::Int64, &full_range, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(AtomicOrdering::Relaxed), 0);
        assert!(matches!(
            snap.clean_path_counts("tag", &dense, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(AtomicOrdering::Relaxed), 0);

        // Cancelled resources must abort match_values, match_range, and clean_path_counts.
        let cancelled = TestResources::cancelled();
        assert!(matches!(
            snap.match_values("num", &[Value::Int64(5)], &cancelled),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            snap.match_range("num", DataType::Int64, &full_range, &cancelled),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            snap.clean_path_counts("tag", &dense, &cancelled),
            Err(Error::QueryCancelled { .. })
        ));
    }

    #[test]
    fn json_delta_apply_key_signed_prunes_empty_tombstones() {
        let mut delta = JsonBitmapDelta::empty();
        // Insert row 1 with an initial value, then update it 150 times across distinct scalar keys.
        let mut prev =
            PreparedJsonKeySet::from_json(Some(&Json::parse(r#"{"k":"val_0"}"#).expect("json")));
        delta.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: 1,
                old: None,
                new: Some(prev.clone()),
            },
        );
        for i in 1..=150u64 {
            let next = PreparedJsonKeySet::from_json(Some(
                &Json::parse(&format!(r#"{{"k":"val_{i:04}_padding_text"}}"#)).expect("json"),
            ));
            delta.apply_row_change(
                Timestamp::new(1),
                &JsonRowChange {
                    row_id: 1,
                    old: Some(prev),
                    new: Some(next.clone()),
                },
            );
            prev = next;
        }
        // Every cancelled key must be removed from `add` (zero empty PBitmap tombstones) and
        // `approx_bytes` must stay proportional to the single live key, not 150 leaked keys.
        assert_eq!(delta.add.len(), 1, "cancelled keys must be pruned from add");
        assert!(
            delta.del.is_empty(),
            "self-cancelled deletes must be pruned from del"
        );
        for (_, bm) in delta.add.iter() {
            assert!(!bm.is_empty());
        }
        assert!(
            delta.approx_bytes() < 512,
            "approx_bytes {} should reflect 1 live key, not leaked tombstones",
            delta.approx_bytes()
        );
    }
}
