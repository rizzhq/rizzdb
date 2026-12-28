//! Flushing in-memory [`BitmapDelta`]s and streaming k-way merging of bitmap `.seg` files (`ADR-0083`).
//!
//! Merge policy (`ADR-0083`):
//! - At most 1 base segment and `MAX_DELTA_SEGMENTS` (4) delta segments per index.
//! - When `deltas.len() > MAX_DELTA_SEGMENTS`:
//!   - If `sum(delta.row_count) * 100 > base.row_count * BASE_MERGE_THRESHOLD_PCT` (2%) or
//!     `base.is_none()`, merge `base + deltas` into a single new base segment.
//!   - Otherwise merge `deltas` into a single new delta segment (keeping `base` untouched).
//! - Any merge prunes `dirty_by_ts` entries with `ts <= version_horizon` and raises `lower_ts`
//!   to `max(prev_lower, version_horizon)`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use rizzdb_core::{IndexId, Result, TableId, Timestamp, Value};
use rizzdb_log::Vfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::IndexSegmentRef;

use crate::pbitmap::Candidates;
use crate::segment::bitmap::{
    BitmapBlock, BitmapSegmentReader, BitmapSegmentWriter, BlockIndexEntry, Polarity,
    PositionHeader,
};
use crate::segment::delta::BitmapDelta;

/// Maximum delta segments allowed before a background merge runs (`ADR-0083`).
pub const MAX_DELTA_SEGMENTS: usize = 4;

/// Delta-to-base row ratio percentage above which a merge folds into the base segment (`ADR-0083`).
pub const BASE_MERGE_THRESHOLD_PCT: u64 = 2;

/// Merge decision produced by [`plan_merge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergePlan {
    /// Merge `base` (if any) plus all `deltas` into a new base segment.
    BaseMerge,
    /// Merge all `deltas` into a single new delta segment, keeping `base` intact.
    DeltaMerge,
}

/// Decides whether `base` + `deltas` needs a merge under `ADR-0083` policy.
///
/// - If `deltas` is empty, no merge is needed.
/// - If there is no base yet, or base is empty, or total delta rows exceed 2% of base rows,
///   merge into a fresh base segment (`MergePlan::BaseMerge`) so read cost stays within the
///   1-2% delta envelope (`ADR-0083`).
/// - Otherwise, if `deltas.len() > MAX_DELTA_SEGMENTS`, compact the deltas into a single delta
///   segment (`MergePlan::DeltaMerge`).
pub fn plan_merge(base: Option<&IndexSegmentRef>, deltas: &[IndexSegmentRef]) -> Option<MergePlan> {
    if deltas.is_empty() {
        return None;
    }
    let delta_rows: u64 = deltas.iter().map(|d| d.row_count).sum();
    match base {
        None => Some(MergePlan::BaseMerge),
        Some(b) => {
            if b.row_count == 0
                || delta_rows.saturating_mul(100)
                    > b.row_count.saturating_mul(BASE_MERGE_THRESHOLD_PCT)
            {
                Some(MergePlan::BaseMerge)
            } else if deltas.len() > MAX_DELTA_SEGMENTS {
                Some(MergePlan::DeltaMerge)
            } else {
                None
            }
        }
    }
}

/// Flushes an in-memory [`BitmapDelta`] into an immutable `.seg` file.
///
/// If `as_base` is `true`, writes a base segment (`is_base = true`, `min_ts = 0`, empty `Del`
/// streams, `row_count = live_ins.len()`) and prunes `dirty_by_ts` entries `<= version_horizon`.
/// Otherwise writes a delta segment covering `delta.min_ts..=delta.max_ts` (also pruning
/// `dirty_by_ts` entries `<= version_horizon`).
#[allow(clippy::too_many_arguments)]
pub fn flush_delta_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    positions: Vec<PositionHeader>,
    delta: &BitmapDelta,
    as_base: bool,
    prev_lower_ts: Timestamp,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let mut writer =
        BitmapSegmentWriter::create(vfs, file_id, positions)?.with_level_trees(as_base);
    let max_ts = delta.max_ts;
    let min_ts = if as_base {
        Timestamp::ZERO
    } else {
        delta.min_ts.unwrap_or(max_ts).min(max_ts)
    };
    let lower_ts = prev_lower_ts.max(version_horizon).min(max_ts);

    for (p, pos) in delta.positions.iter().enumerate() {
        writer.begin_stream(p, Polarity::Add)?;
        for (v, bm) in pos.add.iter() {
            if !bm.is_empty() {
                writer.push_entry(v.clone(), Candidates::from_pbitmap(bm))?;
            }
        }
        if !as_base {
            writer.begin_stream(p, Polarity::Del)?;
            for (v, bm) in pos.del.iter() {
                if !bm.is_empty() {
                    writer.push_entry(v.clone(), Candidates::from_pbitmap(bm))?;
                }
            }
        }
        let mut dirty = BTreeMap::new();
        for (&ts, bm) in pos.dirty_by_ts.iter() {
            if ts > version_horizon && !bm.is_empty() {
                dirty.insert(ts, Candidates::from_pbitmap(bm));
            }
        }
        writer.set_dirty(p, dirty);
    }

    let live_ins = Candidates::from_pbitmap(&delta.live_ins);
    let live_del = if as_base {
        Candidates::new()
    } else {
        Candidates::from_pbitmap(&delta.live_del)
    };
    let row_count = if as_base {
        live_ins.len()
    } else {
        delta.changed_entries
    };

    writer.finish(
        index, table, as_base, min_ts, max_ts, lower_ts, row_count, live_ins, live_del,
    )
}

/// Streaming k-way merge of an optional `base` segment and chronologically ordered `deltas`
/// (oldest first) into a single new `.seg` file.
///
/// Reads input blocks directly without polluting `BlockCache`.
/// - When `as_base` is `true`, produces a base segment (`is_base = true`, `min_ts = 0`, no `Del`
///   blocks, exact live bitmaps and `live_ins`, `row_count = live_ins.len()`).
/// - When `as_base` is `false`, `base` must be `None`, and produces a signed delta segment using
///   exact abelian delta composition (`add = (a1 \ d2) | (a2 \ d1)`, `del = (d1 \ a2) | (d2 \ a1)`).
///
/// In both modes, `dirty_by_ts` entries with `ts <= version_horizon` are pruned and `lower_ts`
/// advances to `min(max(max_input_lower_ts, version_horizon), max_ts)`.
#[allow(clippy::too_many_arguments)]
pub fn merge_bitmap_segments(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    positions: Vec<PositionHeader>,
    base: Option<&BitmapSegmentReader>,
    deltas: &[Arc<BitmapSegmentReader>],
    as_base: bool,
    version_horizon: Timestamp,
) -> Result<(IndexSegmentRef, Timestamp)> {
    assert!(
        as_base || base.is_none(),
        "delta-only merge must not include a base segment"
    );
    assert!(
        base.is_some() || !deltas.is_empty(),
        "merge requires at least one input segment"
    );

    let num_pos = positions.len();
    let mut writer =
        BitmapSegmentWriter::create(vfs, file_id, positions)?.with_level_trees(as_base);

    let max_ts = deltas
        .iter()
        .map(|d| d.meta().max_ts)
        .chain(base.map(|b| b.meta().max_ts))
        .max()
        .unwrap_or(Timestamp::ZERO);
    let min_ts = if as_base {
        Timestamp::ZERO
    } else {
        deltas
            .iter()
            .map(|d| d.meta().min_ts)
            .filter(|&t| t != Timestamp::ZERO)
            .min()
            .unwrap_or(Timestamp::ZERO)
            .min(max_ts)
    };
    let mut lower_ts = version_horizon;
    if let Some(b) = base {
        lower_ts = lower_ts.max(b.meta().lower_ts);
    }
    for d in deltas {
        lower_ts = lower_ts.max(d.meta().lower_ts);
    }
    lower_ts = lower_ts.min(max_ts);

    let (live_ins, live_del) = if as_base {
        let mut live = base.map(|b| b.meta().live_ins.clone()).unwrap_or_default();
        for d in deltas {
            live.and_not_assign(&d.meta().live_del);
            live.or_assign(&d.meta().live_ins);
        }
        (live, Candidates::new())
    } else {
        let mut ins = Candidates::new();
        let mut del = Candidates::new();
        for d in deltas {
            let (next_ins, next_del) =
                compose_signed(&ins, &del, &d.meta().live_ins, &d.meta().live_del);
            ins = next_ins;
            del = next_del;
        }
        (ins, del)
    };

    let mut delta_changed_rows = 0u64;

    for p in 0..num_pos {
        if as_base {
            // Base merge: stream all Add + Del streams together in value order and fold into one Add stream.
            writer.begin_stream(p, Polarity::Add)?;
            let mut streams = Vec::with_capacity(1 + deltas.len() * 2);
            if let Some(b) = base {
                streams.push(StreamSpec {
                    reader: b,
                    layer: 0,
                    polarity: Polarity::Add,
                    pos: p,
                });
            }
            for (i, d) in deltas.iter().enumerate() {
                let layer = i + 1;
                streams.push(StreamSpec {
                    reader: d.as_ref(),
                    layer,
                    polarity: Polarity::Add,
                    pos: p,
                });
                streams.push(StreamSpec {
                    reader: d.as_ref(),
                    layer,
                    polarity: Polarity::Del,
                    pos: p,
                });
            }
            let num_layers = 1 + deltas.len();
            merge_position_streams(streams, |val, contribs| {
                // Fold chronologically: layer 0 = base, layer 1..=k = deltas oldest->newest.
                let mut per_layer: Vec<(Option<Candidates>, Option<Candidates>)> =
                    vec![(None, None); num_layers];
                for (layer, pol, bm) in contribs {
                    match pol {
                        Polarity::Add => per_layer[layer].0 = Some(bm),
                        Polarity::Del => per_layer[layer].1 = Some(bm),
                    }
                }
                let mut cur = per_layer[0].0.take().unwrap_or_default();
                for (add, del) in per_layer.into_iter().skip(1) {
                    if let Some(d) = del {
                        cur.and_not_assign(&d);
                    }
                    if let Some(a) = add {
                        cur.or_assign(&a);
                    }
                }
                if !cur.is_empty() {
                    writer.push_entry(val, cur)?;
                }
                Ok(())
            })?;
        } else {
            // Delta-only merge: compose signed deltas per value; emit Add stream then Del stream.
            // To keep both Add and Del sorted without buffering unbounded Add+Del together, we run
            // one streaming pass and buffer only Del entries? Even simpler & bounded: run a single
            // pass writing Add directly and collecting only non-empty Del entries? Better yet, run
            // two streaming passes (pass 1 emits Add, pass 2 emits Del) OR write Add/Del to the
            // writer: since delta segments are small (bounded by 4 × max_delta_bytes <= 16 MiB),
            // running a single pass for Add and a second pass for Del uses O(k * 32 KiB) memory
            // with zero buffering and reads only ~16 MiB sequentially (or cached in OS page cache).
            for target_pol in [Polarity::Add, Polarity::Del] {
                writer.begin_stream(p, target_pol)?;
                let mut streams = Vec::with_capacity(deltas.len() * 2);
                for (i, d) in deltas.iter().enumerate() {
                    streams.push(StreamSpec {
                        reader: d.as_ref(),
                        layer: i,
                        polarity: Polarity::Add,
                        pos: p,
                    });
                    streams.push(StreamSpec {
                        reader: d.as_ref(),
                        layer: i,
                        polarity: Polarity::Del,
                        pos: p,
                    });
                }
                let num_layers = deltas.len();
                merge_position_streams(streams, |val, contribs| {
                    let mut per_layer: Vec<(Option<Candidates>, Option<Candidates>)> =
                        vec![(None, None); num_layers];
                    for (layer, pol, bm) in contribs {
                        match pol {
                            Polarity::Add => per_layer[layer].0 = Some(bm),
                            Polarity::Del => per_layer[layer].1 = Some(bm),
                        }
                    }
                    let mut acc_add = Candidates::new();
                    let mut acc_del = Candidates::new();
                    let empty = Candidates::new();
                    for (add_opt, del_opt) in per_layer {
                        let a = add_opt.as_ref().unwrap_or(&empty);
                        let d = del_opt.as_ref().unwrap_or(&empty);
                        if a.is_empty() && d.is_empty() {
                            continue;
                        }
                        let (na, nd) = compose_signed(&acc_add, &acc_del, a, d);
                        acc_add = na;
                        acc_del = nd;
                    }
                    let out = match target_pol {
                        Polarity::Add => acc_add,
                        Polarity::Del => acc_del,
                    };
                    if !out.is_empty() {
                        if p == 0 {
                            delta_changed_rows += out.len();
                        }
                        writer.push_entry(val, out)?;
                    }
                    Ok(())
                })?;
            }
        }

        // Merge dirty_by_ts across all inputs, pruning entries <= version_horizon.
        let mut dirty: BTreeMap<Timestamp, Candidates> = BTreeMap::new();
        let all_inputs = base.into_iter().chain(deltas.iter().map(Arc::as_ref));
        for input in all_inputs {
            for (&ts, bm) in input.meta().positions[p].dirty_by_ts.range((
                std::ops::Bound::Excluded(version_horizon),
                std::ops::Bound::Unbounded,
            )) {
                dirty
                    .entry(ts)
                    .and_modify(|existing| existing.or_assign(bm))
                    .or_insert_with(|| bm.clone());
            }
        }
        writer.set_dirty(p, dirty);
    }

    let row_count = if as_base {
        live_ins.len()
    } else {
        delta_changed_rows.max(live_ins.len() + live_del.len())
    };

    let seg_ref = writer.finish(
        index, table, as_base, min_ts, max_ts, lower_ts, row_count, live_ins, live_del,
    )?;
    Ok((seg_ref, lower_ts))
}

/// Exact abelian composition of two signed deltas `(a1, d1)` followed by `(a2, d2)`:
/// `add = (a1 \ d2) | (a2 \ d1)`, `del = (d1 \ a2) | (d2 \ a1)`.
#[inline]
pub fn compose_signed(
    a1: &Candidates,
    d1: &Candidates,
    a2: &Candidates,
    d2: &Candidates,
) -> (Candidates, Candidates) {
    let mut add = a1.and_not(d2);
    add.or_assign(&a2.and_not(d1));
    let mut del = d1.and_not(a2);
    del.or_assign(&d2.and_not(a1));
    (add, del)
}

// ---- k-way streaming merge over uncached segment blocks ------------------------------------

struct StreamSpec<'a> {
    reader: &'a BitmapSegmentReader,
    layer: usize,
    polarity: Polarity,
    pos: usize,
}

struct BlockCursor<'a> {
    reader: &'a BitmapSegmentReader,
    dir: &'a [BlockIndexEntry],
    block_idx: usize,
    current_block: Option<BitmapBlock>,
    entry_idx: usize,
    layer: usize,
    polarity: Polarity,
}

impl<'a> BlockCursor<'a> {
    fn new(spec: StreamSpec<'a>) -> Result<Self> {
        let dir = spec.reader.blocks(spec.pos, spec.polarity);
        let mut cursor = Self {
            reader: spec.reader,
            dir,
            block_idx: 0,
            current_block: None,
            entry_idx: 0,
            layer: spec.layer,
            polarity: spec.polarity,
        };
        cursor.load_next_block()?;
        Ok(cursor)
    }

    fn load_next_block(&mut self) -> Result<()> {
        if self.block_idx < self.dir.len() {
            let block = self.reader.read_block_uncached(&self.dir[self.block_idx])?;
            self.block_idx += 1;
            self.entry_idx = 0;
            self.current_block = Some(block);
        } else {
            self.current_block = None;
            self.entry_idx = 0;
        }
        Ok(())
    }

    fn peek_value(&self) -> Option<&Value> {
        let block = self.current_block.as_ref()?;
        block.entries.get(self.entry_idx).map(|(v, _)| v)
    }

    fn pop_entry(&mut self) -> Result<Option<(Value, Candidates)>> {
        let Some(block) = self.current_block.as_mut() else {
            return Ok(None);
        };
        let (v, bm) = std::mem::replace(
            &mut block.entries[self.entry_idx],
            (Value::Null, Candidates::new()),
        );
        self.entry_idx += 1;
        if self.entry_idx >= block.entries.len() {
            self.load_next_block()?;
        }
        Ok(Some((v, bm)))
    }
}

struct HeapItem {
    value: Value,
    cursor_idx: usize,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value && self.cursor_idx == other.cursor_idx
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
        // Min-heap by Value, then cursor_idx.
        other
            .value
            .cmp(&self.value)
            .then_with(|| other.cursor_idx.cmp(&self.cursor_idx))
    }
}

fn merge_position_streams<'a, F>(specs: Vec<StreamSpec<'a>>, mut emit: F) -> Result<()>
where
    F: FnMut(Value, Vec<(usize, Polarity, Candidates)>) -> Result<()>,
{
    let mut cursors: Vec<BlockCursor<'a>> = Vec::with_capacity(specs.len());
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(specs.len());
    for (idx, spec) in specs.into_iter().enumerate() {
        let cursor = BlockCursor::new(spec)?;
        if let Some(v) = cursor.peek_value() {
            heap.push(HeapItem {
                value: v.clone(),
                cursor_idx: idx,
            });
        }
        cursors.push(cursor);
    }

    let mut contribs: Vec<(usize, Polarity, Candidates)> = Vec::new();
    while let Some(top) = heap.pop() {
        let key = top.value;
        contribs.clear();

        let mut indices = vec![top.cursor_idx];
        while let Some(next) = heap.peek() {
            if next.value == key {
                indices.push(heap.pop().expect("peeked").cursor_idx);
            } else {
                break;
            }
        }

        for idx in indices {
            let cursor = &mut cursors[idx];
            if let Some((v, bm)) = cursor.pop_entry()? {
                debug_assert_eq!(v, key);
                contribs.push((cursor.layer, cursor.polarity, bm));
                if let Some(next_v) = cursor.peek_value() {
                    heap.push(HeapItem {
                        value: next_v.clone(),
                        cursor_idx: idx,
                    });
                }
            }
        }

        emit(key, std::mem::take(&mut contribs))?;
    }
    Ok(())
}
