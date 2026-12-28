//! Format-2 (`Groups`) columnar source handling, zone skipping, late materialization, and
//! fused chunk checks (split out of `colscan/mod.rs`).

use std::ops::Bound;
use std::sync::Arc;

use crate::RunHandle;
use crate::encoding::{Checked, ChunkDict, DictEntries, FusedCheck, ValueChunk};
use crate::group::{CheckedChunk, ChunkId, GroupMeta};
use rizzdb_core::{Column, ColumnVec, DataType, Result, TextFilter, Timestamp, Value, ValueRange};

#[cfg(feature = "testing")]
use super::SELECT_SLICES;
use super::{Handle, LsmColumnScan, Out, Source, corrupt, row_id};

/// Groups a scan hints ahead of the one it loads ([`LsmColumnScan::hint_ahead`]): reads in
/// flight on a latency-bound disk, a few chunks each (32 measured slower than 8 deployed: the
/// hinted reads delay the scan's own).
const HINT_AHEAD: usize = 8;

/// A format-2 source: its runs in order and the group it is at.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub(super) struct GroupSource {
    pub(super) runs: Vec<Handle>,
    pub(super) run: usize,
    /// The group of `runs[run]` the source is at (its boundary) or in (`loaded`).
    pub(super) g: usize,
    /// Group directory of `runs[run]`, loaded once per run and released when moving on.
    pub(super) dir: Option<Arc<crate::run::GroupDir>>,
    pub(super) loaded: Option<Loaded>,
    /// The position in the loaded group.
    pub(super) pos: usize,
    /// `(run, group)`: the groups before it were hinted to the file system
    /// ([`LsmColumnScan::hint_ahead`]).
    pub(super) hinted: (usize, usize),
    /// Per scan slot, the entries of the last dictionary built in this source: a group whose
    /// chunk holds the same dictionary takes them ([`ValueChunk::text_dict_after`]).
    pub(super) last_dicts: Vec<Option<DictEntries>>,
    /// Whether the chunks this scan reads stay in the block cache
    /// ([`LsmColumnScan::keep_chunks`]).
    pub(super) keep: bool,
    /// Raw chunk bytes prefetched across consecutive non-excluded groups of the current
    /// multi-group cluster by [`RunHandle::read_cluster_column_bytes`]; each group's slice is
    /// removed on consumption and the map is cleared when leaving the cluster or advancing runs.
    pub(super) cluster_prefetch: rizzdb_core::FxMap<(usize, ChunkId), Arc<[u8]>>,
    /// Exclusive upper group bound of the cluster whose slices live in `cluster_prefetch`.
    pub(super) prefetch_cluster_end: usize,
    /// Total live bytes currently held in `cluster_prefetch`.
    pub(super) prefetch_bytes: usize,
}

/// A group's dictionary is built once the scan has read a `1 / DICT_BUILD_RATIO` of as many of
/// the slot's values as the dictionary has entries: a scan that goes on through the group then
/// reads the rest as codes, and a read that stops there has built at most this many times the
/// strings it needed.
const DICT_BUILD_RATIO: usize = 4;

/// A scan slot's dictionary in a loaded group ([`LsmColumnScan::dict`]).
#[derive(Clone)]
enum DictMemo {
    /// Not decided: the values of the slot read from the group so far.
    Unread(usize),
    /// The dictionary (`None`: the chunk has none).
    Known(Option<ChunkDict>),
}

/// A loaded group: the chunks the scan has needed so far (read once each, released when the
/// source leaves the group) and the merge winners waiting for their gather.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub(super) struct Loaded {
    /// The group's hoisted directory and its index there.
    dir: Arc<crate::run::GroupDir>,
    g: usize,
    /// The sequences chunk (`None` for a dense group: positions are computed).
    seqs: Option<Arc<CheckedChunk>>,
    ts: Option<Arc<CheckedChunk>>,
    kinds: Option<Arc<CheckedChunk>>,
    /// Per scan slot (`LsmColumnScan::slots`), its chunk once read.
    chunks: Vec<Option<Arc<CheckedChunk>>>,
    /// Per scan slot, its chunk's check across the scan's slices.
    folds: Vec<Fold>,
    /// Per scan slot, its chunk's dictionary for batches of codes.
    dicts: Vec<DictMemo>,
    /// Per `LsmColumnScan::text_filters` entry, cached per-dictionary-entry pass mask for this
    /// group (`Some(None)` = plain chunk, `Some(Some(mask))` = dictionary mask, `None` = unread).
    text_dict_pass: Vec<Option<Option<Arc<[bool]>>>>,
    /// Merge winners: (output row, put index), puts ascending.
    pub(super) pending: Vec<(u32, u32)>,
    /// The first position of the last sequence (a `continued` group's slices stop there).
    last_start: Option<usize>,
    counted_bulk: bool,
    counted_local: bool,
    /// Chunks read with others at the group's load (`RunHandle::scan_chunks`), each taken
    /// when the scan first needs it.
    read_ahead: Vec<(ChunkId, Arc<CheckedChunk>)>,
}

/// Chunk `c` out of `read_ahead`, if it is there.
fn take(
    read_ahead: &mut Vec<(ChunkId, Arc<CheckedChunk>)>,
    c: ChunkId,
) -> Option<Arc<CheckedChunk>> {
    let i = read_ahead.iter().position(|(id, _)| *id == c)?;
    Some(read_ahead.swap_remove(i).1)
}

impl Loaded {
    pub(super) fn meta(&self) -> &GroupMeta {
        &self.dir[self.g]
    }
}

/// The check of one slot chunk of a loaded group across the scan's contiguous slices.
#[derive(Debug, Default)]
enum Fold {
    /// No chunk read (a constant slot, or not needed yet).
    #[default]
    None,
    /// A structurally checked chunk: its fused check (dead once a slice left a gap).
    Fused(FusedCheck),
    /// A cached, fully checked chunk: the put its next contiguous decode must start at.
    Cached(usize),
    /// A cached chunk decoded with a gap: nothing more to count.
    Gapped,
    /// Completed: fused and finished, or cached and decoded to its end.
    Done,
}

impl Loaded {
    /// The fused checks of the group that did not complete (`fused_abandoned` when the source
    /// leaves the group or the scan drops).
    pub(super) fn abandoned(&self) -> u64 {
        self.folds
            .iter()
            .filter(|f| matches!(f, Fold::Fused(_)))
            .count() as u64
    }
}

impl GroupSource {
    fn handle(&self) -> Option<&Handle> {
        self.runs.get(self.run)
    }

    /// Loads and caches the group directory for `runs[run]` once per run.
    pub(super) fn current_dir(&mut self) -> Result<Option<Arc<crate::run::GroupDir>>> {
        if let Some(dir) = &self.dir {
            return Ok(Some(Arc::clone(dir)));
        }
        let Some(h) = self.runs.get(self.run) else {
            return Ok(None);
        };
        let dir = h.groups()?;
        self.dir = Some(Arc::clone(&dir));
        Ok(Some(dir))
    }

    /// The source's head: the sequence at its position, or its next group's `first_seq`.
    pub(super) fn head(&mut self) -> Result<Option<u64>> {
        if self.run >= self.runs.len() {
            return Ok(None);
        }
        if let Some(l) = &self.loaded {
            if self.pos < l.meta().entries as usize {
                return Ok(Some(seq_at(&self.runs[self.run], self.g, l, self.pos)?));
            }
            // At a loaded group's end: the next group's head (settled before it is used).
            return Ok(self.next_first(l));
        }
        let dir = self.current_dir()?.expect("run in bounds");
        Ok(Some(dir[self.g].first_seq))
    }

    /// The first sequence of the group after the current one, if any.
    fn next_first(&self, loaded: &Loaded) -> Option<u64> {
        if self.g + 1 < loaded.dir.len() {
            return Some(loaded.dir[self.g + 1].first_seq);
        }
        self.runs
            .get(self.run + 1)
            .and_then(|r| crate::key::row_sequence(&r.props().min_key))
    }

    /// Moves to the next group's boundary (the loaded group must be flushed first); returns
    /// the loaded group's abandoned fused checks.
    #[must_use]
    pub(super) fn next_group(&mut self) -> u64 {
        let abandoned = self.loaded.as_ref().map_or(0, Loaded::abandoned);
        self.loaded = None;
        self.pos = 0;
        self.g += 1;
        if self.handle().is_some_and(|h| self.g >= h.group_count()) {
            self.run += 1;
            self.g = 0;
            self.dir = None;
            self.cluster_prefetch.clear();
            self.prefetch_cluster_end = 0;
            self.prefetch_bytes = 0;
        } else if self.g >= self.prefetch_cluster_end && !self.cluster_prefetch.is_empty() {
            self.cluster_prefetch.clear();
            self.prefetch_cluster_end = 0;
            self.prefetch_bytes = 0;
        }
        abandoned
    }
}

/// The sequence at position `i` of loaded group `g` of `h`.
fn seq_at(h: &RunHandle, g: usize, l: &Loaded, i: usize) -> Result<u64> {
    match &l.seqs {
        None => Ok(l.meta().first_seq + i as u64),
        Some(c) => c.keys().get(i).map_err(|r| corrupt(h, g, &r)),
    }
}

/// How many bytes one stored byte of an output chunk may decode to (an FSST code expands to at
/// most 8 bytes): the bound [`LsmColumnScan::slice_room`] sizes slices by.
const DECODED_PER_STORED: usize = 8;

impl LsmColumnScan {
    // ----- chunk access ---------------------------------------------------------------

    /// Total bytes currently held across all sources' cluster prefetch buffers.
    fn total_prefetch_bytes(&self) -> usize {
        self.sources
            .iter()
            .map(|s| match s {
                Source::Groups(g) => g.prefetch_bytes,
                Source::Mem(_) | Source::Entries(_) => 0,
            })
            .sum()
    }

    /// Reads chunk `c` of source `i`'s loaded group: from single-group `read_ahead`, from
    /// `cluster_prefetch`, from the block cache, or — on a miss inside a multi-group cluster —
    /// by coalescing `c`'s chunks across the cluster's consecutive non-excluded groups into one
    /// bounded file read.
    fn read_loaded_chunk(&mut self, i: usize, c: ChunkId) -> Result<(Arc<CheckedChunk>, bool)> {
        let (h, dir, gi, keep, from_ahead, from_cluster) = {
            let Source::Groups(g) = &mut self.sources[i] else {
                unreachable!("a format-2 source")
            };
            let h = g.runs[g.run].clone();
            let gi = g.g;
            let keep = g.keep;
            let l = g.loaded.as_mut().expect("a loaded group");
            let dir = Arc::clone(&l.dir);
            let from_ahead = take(&mut l.read_ahead, c);
            let from_cluster = if from_ahead.is_none() {
                g.cluster_prefetch.remove(&(gi, c)).inspect(|buf| {
                    g.prefetch_bytes = g.prefetch_bytes.saturating_sub(buf.len());
                })
            } else {
                None
            };
            (h, dir, gi, keep, from_ahead, from_cluster)
        };
        if let Some(chunk) = from_ahead {
            return Ok((chunk, true));
        }
        if let Some(own) = from_cluster {
            return h.check_prefetched_chunk(gi, c, own, keep);
        }
        if let Some(chunk) = h.peek_scan_chunk(gi, c, keep) {
            return Ok((chunk, false));
        }
        if let Some(cluster) = dir.cluster_bounds(gi) {
            let n_group_sources = self
                .sources
                .iter()
                .filter(|s| matches!(s, Source::Groups(_)))
                .count()
                .max(1);
            let remaining =
                RunHandle::CLUSTER_READ_MAX_BYTES.saturating_sub(self.total_prefetch_bytes());
            let budget = remaining.min(RunHandle::CLUSTER_READ_MAX_BYTES / n_group_sources);
            let mut groups = Vec::with_capacity((cluster.end - gi).min(64));
            groups.push(gi);
            for next_g in (gi + 1)..cluster.end {
                let meta = &dir[next_g];
                if !self.excludes(meta) {
                    groups.push(next_g);
                }
            }
            if groups.len() >= 2 && budget > 0 {
                let fetched = h.read_cluster_column_bytes(&groups, c, budget)?;
                let mut iter = fetched.into_iter();
                if let Some((first_g, own)) = iter.next() {
                    debug_assert_eq!(first_g, gi);
                    let Source::Groups(g) = &mut self.sources[i] else {
                        unreachable!("a format-2 source")
                    };
                    g.prefetch_cluster_end = g.prefetch_cluster_end.max(cluster.end);
                    for (fg, fbuf) in iter {
                        let len = fbuf.len();
                        if let Some(old) = g.cluster_prefetch.insert((fg, c), fbuf) {
                            g.prefetch_bytes = g.prefetch_bytes.saturating_sub(old.len());
                        }
                        g.prefetch_bytes = g.prefetch_bytes.saturating_add(len);
                    }
                    return h.check_prefetched_chunk(gi, c, own, keep);
                }
            }
        }
        h.chunk_for_scan_read(gi, c, keep)
    }

    /// Chunk `c` of source `i`'s loaded group, read once (structurally checked unless cached).
    fn chunk(&mut self, i: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        {
            let Source::Groups(g) = &mut self.sources[i] else {
                unreachable!("a format-2 source")
            };
            let l = g.loaded.as_mut().expect("a loaded group");
            let cell = match c {
                ChunkId::Sequences => &l.seqs,
                ChunkId::Timestamps => &l.ts,
                ChunkId::Kinds => &l.kinds,
                ChunkId::Slot(_) => unreachable!("slot chunks are read by `slot_chunk`"),
            };
            if let Some(chunk) = cell {
                return Ok(chunk.clone());
            }
        }
        let (chunk, read) = self.read_loaded_chunk(i, c)?;
        let (structural, len) = {
            let Source::Groups(g) = &mut self.sources[i] else {
                unreachable!("a format-2 source")
            };
            let structural = !g.keep;
            let l = g.loaded.as_mut().expect("a loaded group");
            let len = l.meta().chunk_range(c).len() as u64;
            let cell = match c {
                ChunkId::Sequences => &mut l.seqs,
                ChunkId::Timestamps => &mut l.ts,
                ChunkId::Kinds => &mut l.kinds,
                ChunkId::Slot(_) => unreachable!("slot chunks are read by `slot_chunk`"),
            };
            *cell = Some(chunk.clone());
            (structural, len)
        };
        self.stats.scan.chunks_read += 1;
        self.stats.bytes_read += len;
        if read {
            self.stats.scan.chunks_checked_structural += u64::from(structural);
            self.stats.scan.crc_bytes += len;
        }
        Ok(chunk)
    }

    /// The chunk of scan slot `k` in source `i`'s loaded group, or the constant every put of
    /// the group reads there (a dropped slot reads `Null`, and a slot at or beyond the group's
    /// slot count reads its default).
    pub(super) fn slot(&mut self, i: usize, k: usize) -> Result<SlotRead> {
        let (dropped, default) = &self.reads[k];
        let c = self.slots[k];
        if *dropped {
            return Ok(SlotRead::Constant(Value::Null));
        }
        {
            let Source::Groups(g) = &self.sources[i] else {
                unreachable!("a format-2 source")
            };
            let l = g.loaded.as_ref().expect("a loaded group");
            if c >= usize::from(l.meta().slots) {
                return Ok(SlotRead::Constant(default.clone()));
            }
            if let Some(chunk) = &l.chunks[k] {
                return Ok(SlotRead::Chunk(chunk.clone()));
            }
        }
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit u16"));
        let (chunk, read) = self.read_loaded_chunk(i, id)?;
        let (structural, len) = {
            let Source::Groups(g) = &mut self.sources[i] else {
                unreachable!("a format-2 source")
            };
            let structural = !g.keep;
            let l = g.loaded.as_mut().expect("a loaded group");
            let len = l.meta().chunk_range(id).len() as u64;
            let vc = chunk.slot();
            l.folds[k] = match vc.checked() {
                Checked::Full => Fold::Cached(0),
                Checked::Structural => Fold::Fused(FusedCheck::new(vc)),
            };
            l.chunks[k] = Some(chunk.clone());
            (structural, len)
        };
        self.stats.scan.chunks_read += 1;
        self.stats.bytes_read += len;
        if read {
            self.stats.scan.chunks_checked_structural += u64::from(structural);
            self.stats.scan.crc_bytes += len;
        }
        Ok(SlotRead::Chunk(chunk))
    }

    /// Whether a filter excludes every put of `meta`'s group: a constant slot that fails its
    /// range, or a zone that excludes it.
    pub(super) fn excludes(&self, meta: &GroupMeta) -> bool {
        self.filters
            .iter()
            .any(|(k, range)| self.excludes_by(meta, *k, range))
            || self
                .text_filters
                .iter()
                .any(|(k, tf)| self.excludes_by_text(meta, *k, tf))
    }

    /// [`Self::excludes`] for one filter.
    fn excludes_by(&self, meta: &GroupMeta, k: usize, range: &ValueRange) -> bool {
        let k = &k;
        let (dropped, default) = &self.reads[*k];
        let c = self.slots[*k];
        if *dropped {
            return !range.matches(&Value::Null);
        }
        if c >= usize::from(meta.slots) {
            return !range.matches(default);
        }
        let specs = self.specs.as_ref().expect("a column table");
        meta.zone(specs, c).is_some_and(|z| !z.may_match(range))
    }

    /// [`Self::excludes`] for one text filter.
    fn excludes_by_text(&self, meta: &GroupMeta, k: usize, tf: &TextFilter) -> bool {
        let (dropped, default) = &self.reads[k];
        let c = self.slots[k];
        if *dropped {
            return !tf.matches(&Value::Null);
        }
        if c >= usize::from(meta.slots) {
            return !tf.matches(default);
        }
        let specs = self.specs.as_ref().expect("a column table");
        meta.zone(specs, c).is_some_and(|z| !z.may_match_text(tf))
    }

    /// Whether the chunks this scan reads stay in the block cache: when the chunks it may
    /// read of every group of its column runs (the columns asked for, not the table) take at
    /// most the part of the cache a scan may fill ([`RunHandle::scan_cache_room`]). The next
    /// scan of those columns then finds them, read and checked; a scan of more than that
    /// would turn the cache over for chunks the next scan cannot rely on, and reads as
    /// before (ADR-0034, amendment of 2026-12-05, a scan's chunks).
    pub(super) fn keep_chunks(&self) -> Result<bool> {
        let mut room = None;
        let mut bytes = 0u64;
        for s in &self.sources {
            let Source::Groups(g) = s else { continue };
            for run in &g.runs {
                let room = *room.get_or_insert_with(|| run.scan_cache_room());
                if room == 0 {
                    return Ok(false);
                }
                let dir = run.groups()?;
                for meta in dir.as_slice() {
                    for c in self.chunk_ids(meta) {
                        bytes += u64::from(meta.chunk_lens[c.index()]);
                    }
                    if bytes > room {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(room.is_some_and(|room| bytes <= room))
    }

    /// The chunks a load of `meta`'s group may read: sequences (unless dense), timestamps
    /// (unless one), kinds (unless clean) and the scan's slots the group holds.
    fn chunk_ids(&self, meta: &GroupMeta) -> Vec<ChunkId> {
        let mut cs = Vec::with_capacity(self.slots.len() + 3);
        if !meta.dense() {
            cs.push(ChunkId::Sequences);
        }
        if !(meta.clean && meta.min_ts == meta.max_ts) {
            cs.push(ChunkId::Timestamps);
        }
        if !meta.clean {
            cs.push(ChunkId::Kinds);
        }
        for (k, &c) in self.slots.iter().enumerate() {
            if !self.reads[k].0 && c < usize::from(meta.slots) {
                cs.push(ChunkId::Slot(u16::try_from(c).expect("slots fit u16")));
            }
        }
        cs
    }

    /// The most sequences a slice of source `i`'s loaded group may take so that the output
    /// values it adds to a chunk holding `used` bytes stay near [`super::CHUNK_BYTES`] (ADR-0067):
    /// `None` when the group's output chunks fit whole, as nearly every group's do. The output
    /// is estimated from the chunks' stored bytes times [`DECODED_PER_STORED`] (FSST text expands
    /// at most that much), spread evenly over the group's entries.
    pub(super) fn slice_room(
        &mut self,
        i: usize,
        used: usize,
        byte_limit: usize,
    ) -> Result<Option<usize>> {
        let (has_blobs, stored, entries, pos) = {
            let Source::Groups(g) = &self.sources[i] else {
                return Ok(None);
            };
            let Some(l) = g.loaded.as_ref() else {
                return Ok(None);
            };
            let meta = l.meta();
            let stored: usize = self.slots[..self.columns]
                .iter()
                .enumerate()
                .filter(|(k, c)| !self.reads[*k].0 && **c < usize::from(meta.slots))
                .map(|(_, &c)| {
                    let id = ChunkId::Slot(u16::try_from(c).expect("slots fit u16"));
                    meta.chunk_lens[id.index()] as usize
                })
                .sum();
            (
                !g.runs[g.run].blob_ids().is_empty(),
                stored,
                meta.entries as usize,
                g.pos,
            )
        };
        let room = byte_limit.min(super::CHUNK_BYTES).saturating_sub(used);
        let mut limit: Option<usize> = None;
        let decoded = stored.saturating_mul(DECODED_PER_STORED);
        if decoded > room {
            limit = Some((entries.saturating_mul(room) / decoded).max(1));
        }
        if has_blobs {
            let mut blob_chunks = Vec::new();
            for k in 0..self.columns {
                if self.reads[k].0 {
                    continue;
                }
                if let SlotRead::Chunk(chunk) = self.slot(i, k)?
                    && chunk.slot().encoding() == crate::encoding::Encoding::BlobMixed
                {
                    blob_chunks.push(chunk);
                }
            }
            if !blob_chunks.is_empty() {
                let clean = {
                    let Source::Groups(g) = &self.sources[i] else {
                        unreachable!();
                    };
                    g.loaded.as_ref().expect("loaded above").meta().clean
                };
                let kinds = if clean {
                    None
                } else {
                    Some(self.chunk(i, ChunkId::Kinds)?)
                };
                let mut acc = 0usize;
                let mut rows = 0usize;
                let mut put_idx = match &kinds {
                    None => pos,
                    Some(k) => k.kinds().rank(pos),
                };
                for e_idx in pos..entries {
                    let is_put = match &kinds {
                        None => true,
                        Some(k) => k.kinds().is_put(e_idx),
                    };
                    if is_put {
                        let row_blob_bytes: usize = blob_chunks
                            .iter()
                            .map(|ch| {
                                let b = ch.slot().blob_bytes_at(put_idx);
                                if b > 0 {
                                    b.saturating_add(std::mem::size_of::<Value>())
                                } else {
                                    0
                                }
                            })
                            .sum();
                        put_idx += 1;
                        if rows > 0 && acc.saturating_add(row_blob_bytes) > room {
                            break;
                        }
                        acc = acc.saturating_add(row_blob_bytes);
                        rows += 1;
                        if acc >= room {
                            break;
                        }
                    } else {
                        rows += 1;
                    }
                }
                if rows < entries.saturating_sub(pos) {
                    let blob_limit = rows.max(1);
                    limit = Some(limit.map_or(blob_limit, |prev| prev.min(blob_limit)));
                }
            }
        }
        Ok(limit)
    }

    /// Hints the chunks of source `i`'s next [`HINT_AHEAD`] groups after its current one (across
    /// its runs; not those the filter excludes, not those hinted before) to the file system
    /// ([`RunHandle::will_need`]): on a disk whose reads are latency-bound, the reads of the
    /// next groups are in flight while this one is decoded instead of one at a time.
    fn hint_ahead(&mut self, i: usize) {
        let Source::Groups(g) = &self.sources[i] else {
            return;
        };
        let (mut run, mut gi) = (g.run, g.g + 1);
        let mut hints = Vec::new();
        for _ in 0..HINT_AHEAD {
            while g.runs.get(run).is_some_and(|h| gi >= h.group_count()) {
                run += 1;
                gi = 0;
            }
            let Some(h) = g.runs.get(run) else {
                break;
            };
            let dir = if run == g.run {
                g.dir.clone()
            } else {
                h.peek_dir()
            };
            let Some(dir) = dir else {
                break;
            };
            let meta = &dir[gi];
            if (run, gi) >= g.hinted && !self.excludes(meta) {
                hints.push((h.clone(), gi, self.chunk_ids(meta)));
            }
            gi += 1;
        }
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        g.hinted = g.hinted.max((run, gi));
        for (h, gi, cs) in hints {
            h.will_need(gi, &cs);
        }
    }

    /// Loads source `i`'s group at its boundary (`groups_loaded`; the sequences chunk is read
    /// unless the group is dense).
    pub(super) fn load(&mut self, i: usize) -> Result<()> {
        let n_slots = self.slots.len();
        let (h, dir, gi, keep) = {
            let Source::Groups(g) = &mut self.sources[i] else {
                unreachable!("a format-2 source")
            };
            debug_assert!(g.loaded.is_none(), "a group loaded at its boundary");
            let dir = g.current_dir()?.expect("dir for active group");
            (g.runs[g.run].clone(), dir, g.g, g.keep)
        };
        let meta = &dir[gi];
        let dense = meta.dense();
        // The chunks the scan may read, read at once when they lie together (single-group
        // clusters only; multi-group clusters coalesce per column across consecutive groups in
        // `read_loaded_chunk`).
        let read_ahead = if dir.cluster_bounds(gi).is_some() {
            Vec::new()
        } else {
            let cs = self.chunk_ids(meta);
            h.scan_chunks(gi, &cs, keep)?
        };
        self.hint_ahead(i);
        let n_text_filters = self.text_filters.len();
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        g.loaded = Some(Loaded {
            dir,
            g: g.g,
            seqs: None,
            ts: None,
            kinds: None,
            chunks: vec![None; n_slots],
            folds: (0..n_slots).map(|_| Fold::None).collect(),
            dicts: vec![DictMemo::Unread(0); n_slots],
            text_dict_pass: vec![None; n_text_filters],
            pending: Vec::new(),
            last_start: None,
            counted_bulk: false,
            counted_local: false,
            read_ahead,
        });
        g.pos = 0;
        #[cfg(debug_assertions)]
        let gi = g.g;
        self.stats.scan.groups_loaded += 1;
        self.stats.blocks_read += 1;
        if dense {
            // Debug builds (G15): a dense group's sequences are `first_seq + i`.
            #[cfg(debug_assertions)]
            h.read_chunk_unaccounted(gi, ChunkId::Sequences)?;
        } else {
            self.chunk(i, ChunkId::Sequences)?;
        }
        Ok(())
    }

    /// The first position at or after `from` in source `i`'s loaded group whose sequence is
    /// `≥ v` (`entries` if none).
    fn position(&self, i: usize, from: usize, v: u64) -> Result<usize> {
        let Source::Groups(g) = &self.sources[i] else {
            unreachable!("a format-2 source")
        };
        let l = g.loaded.as_ref().expect("a loaded group");
        let n = l.meta().entries as usize;
        match &l.seqs {
            None => Ok(usize::try_from(v.saturating_sub(l.meta().first_seq))
                .unwrap_or(usize::MAX)
                .clamp(from, n)),
            Some(c) => c
                .keys()
                .gallop(from, v)
                .map_err(|r| corrupt(&g.runs[g.run], g.g, &r)),
        }
    }

    pub(super) fn seq(&self, i: usize, pos: usize) -> Result<u64> {
        let Source::Groups(g) = &self.sources[i] else {
            unreachable!("a format-2 source")
        };
        seq_at(&g.runs[g.run], g.g, g.loaded.as_ref().expect("loaded"), pos)
    }

    /// Entry `pos`'s timestamp and put index (`None`: a tombstone) in source `i`'s loaded
    /// group.
    pub(super) fn entry(&mut self, i: usize, pos: usize) -> Result<(Timestamp, Option<u32>)> {
        let (clean, max_ts, min_ts) = {
            let Source::Groups(g) = &self.sources[i] else {
                unreachable!()
            };
            let m = g.loaded.as_ref().expect("loaded").meta();
            (m.clean, m.max_ts, m.min_ts)
        };
        let ts = if clean && min_ts == max_ts {
            max_ts
        } else {
            let c = self.chunk(i, ChunkId::Timestamps)?;
            Timestamp::new(c.keys().get(pos).map_err(|r| self.corrupt_in(i, &r))?)
        };
        if clean {
            return Ok((ts, Some(u32::try_from(pos).expect("≤ 2^20"))));
        }
        let k = self.chunk(i, ChunkId::Kinds)?;
        let kinds = k.kinds();
        let put = kinds
            .is_put(pos)
            .then(|| u32::try_from(kinds.rank(pos)).expect("≤ 2^20"));
        Ok((ts, put))
    }

    pub(super) fn corrupt_in(&self, i: usize, reason: &str) -> rizzdb_core::Error {
        let Source::Groups(g) = &self.sources[i] else {
            unreachable!()
        };
        corrupt(&g.runs[g.run], g.g, reason)
    }

    pub(super) fn decode_err_in(
        &self,
        i: usize,
        err: rizzdb_core::DecodeError,
    ) -> rizzdb_core::Error {
        err.into_error(|reason| self.corrupt_in(i, &reason))
    }

    /// Scan slot `k`'s dictionary in source `i`'s loaded group, for batches of codes
    /// (`ValueChunk::text_dict`), before a read of `values` of its values: `None` for a chunk
    /// that is not DICT Text, and for a dictionary with more than [`DICT_BUILD_RATIO`] times as
    /// many entries as the values read of the group so far (building it would cost more than
    /// the values built one by one: a selective read of a slot with many distinct values).
    /// Built once per group.
    fn dict(
        &mut self,
        i: usize,
        k: usize,
        vc: &ValueChunk,
        values: usize,
    ) -> Result<Option<ChunkDict>> {
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        let l = g.loaded.as_mut().expect("a loaded group");
        let read = match &l.dicts[k] {
            DictMemo::Known(known) => return Ok(known.clone()),
            DictMemo::Unread(read) => read.saturating_add(values),
        };
        let Some(entries) = vc.text_dict_entries() else {
            l.dicts[k] = DictMemo::Known(None);
            return Ok(None);
        };
        if entries > read.saturating_mul(DICT_BUILD_RATIO) {
            l.dicts[k] = DictMemo::Unread(read);
            return Ok(None);
        }
        if g.last_dicts.len() <= k {
            g.last_dicts.resize(k + 1, None);
        }
        match vc.text_dict_after(g.last_dicts[k].as_ref()) {
            Ok(dict) => {
                if let Some(d) = &dict {
                    g.last_dicts[k] = Some(d.kept());
                }
                l.dicts[k] = DictMemo::Known(dict.clone());
                Ok(dict)
            }
            Err(reason) => Err(self.corrupt_in(i, &reason)),
        }
    }

    // ----- emission -------------------------------------------------------------------

    /// Emits the candidates `cands` (ascending puts) of source `i`'s loaded group, with
    /// their positions' row ids, keeping those that pass the filter: late materialization of a
    /// slice (the spec's "Late materialization of a slice"; item A7). With `n` candidates, put
    /// range `R` (from the first candidate to the last) and `k` kept rows:
    /// 1. the filter slot: if `8n ≥ R`, its values are decoded over `R` (folded into its check)
    ///    and tested, then intersected with the candidates (`F = R`); otherwise the candidates'
    ///    values are gathered and tested (`F = n`). A slice whose candidates are its whole put
    ///    range (`n = R`: a bulk slice, or a local one such as the puts after a tombstone) of a
    ///    FOR slot without NULLs is tested in its unpack loop instead, only the kept values
    ///    decoded out (`ValueChunk::select_i64`; item 27a/2, lever L1);
    /// 2. each other output slot: if `8k ≥ R`, decoded over `R` (folded) and the kept rows taken
    ///    from it (`R` values); otherwise gathered at the kept rows (`k` values; the coordinator,
    ///    review of A7: `8k ≥ n` decoded `R ≫ n` values for a local slice of many versions);
    /// 3. the filter slot as an output takes its kept values from step 1 (not counted again);
    /// 4. row ids are the sequences at the kept positions.
    ///
    /// Without a filter `k = n`: an output slot is decoded over `R` if `8n ≥ R` (always for a
    /// bulk slice, `R = n`), else gathered at the candidates. `select` stays per decoded value
    /// (A7's per-entry DICT `select` was cut, note 9).
    fn emit_puts(&mut self, i: usize, cands: Candidates<'_>, out: &mut Out) -> Result<()> {
        let n = cands.len();
        if n == 0 {
            return Ok(());
        }
        let r = cands.put(0) as usize..cands.put(n - 1) as usize + 1;
        // Step 1: which candidates pass (indices into `puts`; `None`: all of them), and the
        // filter slot's values.
        let mut kept: Option<Vec<usize>> = None;
        let mut filtered: Vec<(usize, Decoded)> = Vec::new();
        let filters = self.filters.clone();
        for (at, (fk, range)) in filters.iter().enumerate() {
            let fk = *fk;
            // The candidates of this filter: the rows the filters before it kept.
            let m = kept.as_ref().map_or(n, Vec::len);
            if m == 0 {
                break;
            }
            match self.slot(i, fk)? {
                SlotRead::Constant(v) => {
                    // Not excluded (else no emission): a constant that passes.
                    debug_assert!(range.matches(&v), "an excluding constant emits nothing");
                }
                SlotRead::Chunk(chunk) => {
                    let vc = chunk.slot();
                    // Item A10b: the range as raw bounds once (no `Value` per value).
                    let bounds = range.i64_bounds(vc.spec().data_type);
                    if kept.is_none()
                        && n == r.len()
                        && let Some(lo_hi) = bounds
                        && vc.selects_i64()
                    {
                        // Candidates that are the whole put range (`n = R`: a bulk slice or a
                        // local one) of a FOR slot without NULLs (item 27a/2, lever L1): the
                        // bounds tested in the unpack loop, only the kept values decoded out
                        // (folded as `decode_over`; every value decoded and tested).
                        let mut col = Column::empty(vc.spec().data_type);
                        let mut passed = Vec::new();
                        self.folded(i, fk, vc, r.clone(), |fused| {
                            vc.select_i64(r.clone(), lo_hi, fused, &mut passed, &mut col)
                        })?;
                        self.stats.values_decoded += r.len() as u64;
                        self.stats.scan.filter_evaluations += r.len() as u64;
                        #[cfg(feature = "testing")]
                        SELECT_SLICES.with(|c| c.set(c.get() + 1));
                        // The values are the kept rows' unless a later filter drops some.
                        let rows = (at + 1 < filters.len()
                            || !self.text_filters.is_empty()
                            || !self.json_filters.is_empty())
                        .then(|| passed.clone());
                        filtered.push((fk, Decoded::Rows(col, rows)));
                        kept = Some(passed);
                    } else if vc.is_raw_text() {
                        let need_out = fk < self.columns && !filtered.iter().any(|(c, _)| *c == fk);
                        let mut col = need_out.then(|| Column::empty(vc.spec().data_type));
                        if kept.is_none() && n == r.len() {
                            let mut passed = Vec::new();
                            let blobs = self.blobs.clone();
                            let evaluated = self.folded(i, fk, vc, r.clone(), |fused| {
                                vc.select_text_range_with_blobs(
                                    r.clone(),
                                    range,
                                    fused,
                                    &mut passed,
                                    col.as_mut(),
                                    blobs.as_deref(),
                                )
                            })?;
                            self.stats.values_decoded += r.len() as u64;
                            self.stats.scan.filter_evaluations += evaluated;
                            if let Some(col) = col {
                                let rows = (at + 1 < filters.len()
                                    || !self.text_filters.is_empty()
                                    || !self.json_filters.is_empty())
                                .then(|| passed.clone());
                                filtered.push((fk, Decoded::Rows(col, rows)));
                            }
                            kept = Some(passed);
                        } else {
                            let narrowed: Option<Vec<u32>> = kept
                                .as_ref()
                                .map(|kept| kept.iter().map(|x| cands.put(*x)).collect());
                            let all;
                            let at_puts = match (&narrowed, cands) {
                                (Some(narrowed), _) => narrowed.as_slice(),
                                (None, Candidates::Listed { puts, .. }) => puts,
                                (None, Candidates::Run { .. }) => {
                                    all = (0..n).map(|x| cands.put(x)).collect::<Vec<u32>>();
                                    all.as_slice()
                                }
                            };
                            let mut passed_idx = Vec::new();
                            let evaluated = vc
                                .select_text_range_candidates_with_blobs(
                                    at_puts,
                                    range,
                                    &mut passed_idx,
                                    col.as_mut(),
                                    self.blobs.as_deref(),
                                )
                                .map_err(|err| self.decode_err_in(i, err))?;
                            self.stats.values_decoded += m as u64;
                            self.stats.scan.filter_evaluations += evaluated;
                            let prev = kept.take();
                            let next_kept: Vec<usize> = match &prev {
                                None => passed_idx,
                                Some(prev) => passed_idx.iter().map(|&idx| prev[idx]).collect(),
                            };
                            if let Some(col) = col {
                                let rows = (at + 1 < filters.len()
                                    || !self.text_filters.is_empty()
                                    || !self.json_filters.is_empty())
                                .then(|| next_kept.clone());
                                filtered.push((fk, Decoded::Rows(col, rows)));
                            }
                            kept = Some(next_kept);
                        }
                    } else if 8 * m >= r.len()
                        && vc.encoding() != crate::encoding::Encoding::BlobMixed
                    {
                        let col = self.decode_over(i, fk, vc, &r)?;
                        // `select` over the range: every value decoded is tested.
                        let evaluated = col.validity().iter().filter(|v| **v).count();
                        self.stats.scan.filter_evaluations += evaluated as u64;
                        let pass = passing(range, bounds, &col);
                        kept = Some(match kept.take() {
                            // The candidates are the range (a bulk slice; item A10b).
                            None if n == r.len() => kept_of(0..n, |j| pass[j]),
                            None => kept_of(0..n, |x| pass[cands.put(x) as usize - r.start]),
                            Some(prev) => {
                                kept_of(prev.into_iter(), |x| pass[cands.put(x) as usize - r.start])
                            }
                        });
                        filtered.push((fk, Decoded::Range(col)));
                    } else {
                        let dict = self.dict(i, fk, vc, m)?;
                        let mut col = match &dict {
                            Some(d) => d.column(m),
                            None => Column::with_capacity(vc.spec().data_type, m),
                        };
                        let narrowed: Option<Vec<u32>> = kept
                            .as_ref()
                            .map(|kept| kept.iter().map(|x| cands.put(*x)).collect());
                        let all;
                        let at_puts = match (&narrowed, cands) {
                            (Some(narrowed), _) => narrowed.as_slice(),
                            (None, Candidates::Listed { puts, .. }) => puts,
                            (None, Candidates::Run { .. }) => {
                                all = (0..n).map(|x| cands.put(x)).collect::<Vec<u32>>();
                                all.as_slice()
                            }
                        };
                        match &dict {
                            Some(d) => vc
                                .gather_codes(at_puts, d, &mut col)
                                .map_err(rizzdb_core::DecodeError::from),
                            None => vc.gather_with_blobs(at_puts, &mut col, self.blobs.as_deref()),
                        }
                        .map_err(|err| self.decode_err_in(i, err))?;
                        self.stats.values_decoded += m as u64;
                        let evaluated = col.validity().iter().filter(|v| **v).count();
                        self.stats.scan.filter_evaluations += evaluated as u64;
                        let pass = passing(range, bounds, &col);
                        let prev = kept.take();
                        kept = Some(match &prev {
                            None => kept_of(0..n, |x| pass[x]),
                            Some(prev) => {
                                let mut at = 0;
                                kept_of(prev.iter().copied(), |_| {
                                    at += 1;
                                    pass[at - 1]
                                })
                            }
                        });
                        filtered.push((fk, Decoded::Candidates(col, prev)));
                    }
                }
            }
        }
        let text_filters = self.text_filters.clone();
        for (at, (fk, tf)) in text_filters.iter().enumerate() {
            let fk = *fk;
            let m = kept.as_ref().map_or(n, Vec::len);
            if m == 0 {
                break;
            }
            let need_out = fk < self.columns && !filtered.iter().any(|(c, _)| *c == fk);
            match self.slot(i, fk)? {
                SlotRead::Constant(v) => {
                    self.stats.scan.filter_evaluations += m as u64;
                    if !tf.matches(&v) {
                        kept = Some(Vec::new());
                    }
                }
                SlotRead::Chunk(chunk) => {
                    let vc = chunk.slot();
                    if kept.is_none() && n == r.len() {
                        let dict = need_out
                            .then(|| self.dict(i, fk, vc, r.len()))
                            .transpose()?
                            .flatten();
                        let cached_mask = {
                            let Source::Groups(g) = &self.sources[i] else {
                                unreachable!()
                            };
                            g.loaded.as_ref().expect("loaded").text_dict_pass[at].clone()
                        };
                        let dict_pass = match cached_mask {
                            Some(m) => m,
                            None => {
                                let computed: Option<Arc<[bool]>> = match &dict {
                                    Some(d) => Some(
                                        d.entries()
                                            .iter()
                                            .map(|s| tf.matches_str(s))
                                            .collect::<Vec<bool>>()
                                            .into(),
                                    ),
                                    None => vc
                                        .dict_text_matches(tf)
                                        .map_err(|reason| self.corrupt_in(i, &reason))?,
                                };
                                let Source::Groups(g) = &mut self.sources[i] else {
                                    unreachable!()
                                };
                                g.loaded.as_mut().expect("loaded").text_dict_pass[at] =
                                    Some(computed.clone());
                                computed
                            }
                        };
                        let mut col = need_out.then(|| match &dict {
                            Some(d) => d.column(r.len()),
                            None => Column::empty(vc.spec().data_type),
                        });
                        let mut passed = Vec::new();
                        let blobs = self.blobs.clone();
                        let evaluated = self.folded(i, fk, vc, r.clone(), |fused| {
                            match (&dict, col.as_mut()) {
                                (Some(d), Some(col)) => vc
                                    .select_text_codes(
                                        r.clone(),
                                        tf,
                                        d,
                                        dict_pass.as_deref(),
                                        fused,
                                        &mut passed,
                                        col,
                                    )
                                    .map_err(rizzdb_core::DecodeError::from),
                                _ => vc.select_text_with_blobs(
                                    r.clone(),
                                    tf,
                                    dict_pass.as_deref(),
                                    fused,
                                    &mut passed,
                                    col.as_mut(),
                                    blobs.as_deref(),
                                ),
                            }
                        })?;
                        self.stats.values_decoded += r.len() as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        if let Some(col) = col {
                            let rows = (at + 1 < text_filters.len()
                                || !self.json_filters.is_empty())
                            .then(|| passed.clone());
                            filtered.push((fk, Decoded::Rows(col, rows)));
                        }
                        kept = Some(passed);
                    } else {
                        let narrowed: Option<Vec<u32>> = kept
                            .as_ref()
                            .map(|kept| kept.iter().map(|x| cands.put(*x)).collect());
                        let all;
                        let at_puts = match (&narrowed, cands) {
                            (Some(narrowed), _) => narrowed.as_slice(),
                            (None, Candidates::Listed { puts, .. }) => puts,
                            (None, Candidates::Run { .. }) => {
                                all = (0..n).map(|x| cands.put(x)).collect::<Vec<u32>>();
                                all.as_slice()
                            }
                        };
                        let dict = need_out
                            .then(|| self.dict(i, fk, vc, m))
                            .transpose()?
                            .flatten();
                        let dict_pass: Option<Arc<[bool]>> = if dict.is_some() {
                            let cached_mask = {
                                let Source::Groups(g) = &self.sources[i] else {
                                    unreachable!()
                                };
                                g.loaded.as_ref().expect("loaded").text_dict_pass[at].clone()
                            };
                            match cached_mask {
                                Some(mask) => mask,
                                None => {
                                    let computed: Option<Arc<[bool]>> = dict.as_ref().map(|d| {
                                        d.entries()
                                            .iter()
                                            .map(|s| tf.matches_str(s))
                                            .collect::<Vec<bool>>()
                                            .into()
                                    });
                                    let Source::Groups(g) = &mut self.sources[i] else {
                                        unreachable!()
                                    };
                                    g.loaded.as_mut().expect("loaded").text_dict_pass[at] =
                                        Some(computed.clone());
                                    computed
                                }
                            }
                        } else {
                            None
                        };
                        let mut col = need_out.then(|| match &dict {
                            Some(d) => d.column(m),
                            None => Column::empty(vc.spec().data_type),
                        });
                        let mut passed_idx = Vec::new();
                        let evaluated = match (&dict, col.as_mut()) {
                            (Some(d), Some(col)) => vc
                                .select_text_candidates_codes(
                                    at_puts,
                                    tf,
                                    d,
                                    dict_pass.as_deref(),
                                    &mut passed_idx,
                                    col,
                                )
                                .map_err(rizzdb_core::DecodeError::from),
                            _ => vc.select_text_candidates_with_blobs(
                                at_puts,
                                tf,
                                &mut passed_idx,
                                col.as_mut(),
                                self.blobs.as_deref(),
                            ),
                        }
                        .map_err(|err| self.decode_err_in(i, err))?;
                        self.stats.values_decoded += m as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        let prev = kept.take();
                        let next_kept: Vec<usize> = match &prev {
                            None => passed_idx,
                            Some(prev) => passed_idx.iter().map(|&idx| prev[idx]).collect(),
                        };
                        if let Some(col) = col {
                            let rows = (at + 1 < text_filters.len()
                                || !self.json_filters.is_empty())
                            .then(|| next_kept.clone());
                            filtered.push((fk, Decoded::Rows(col, rows)));
                        }
                        kept = Some(next_kept);
                    }
                }
            }
        }
        let json_filters = self.json_filters.clone();
        for (fk, jf) in json_filters.iter() {
            let fk = *fk;
            let m = kept.as_ref().map_or(n, Vec::len);
            if m == 0 {
                break;
            }
            match self.slot(i, fk)? {
                SlotRead::Constant(v) => {
                    self.stats.scan.filter_evaluations += m as u64;
                    if !jf.matches(&v) {
                        kept = Some(Vec::new());
                    }
                }
                SlotRead::Chunk(chunk) => {
                    let vc = chunk.slot();
                    if !vc.json_subcolumn_may_match(&jf.path, jf.target_type, &jf.range) {
                        kept = Some(Vec::new());
                        break;
                    }
                    if kept.is_none() && n == r.len() {
                        let mut passed = Vec::new();
                        let evaluated = vc
                            .select_json_subcolumn_with_blobs(
                                &jf.path,
                                jf.target_type,
                                &jf.range,
                                r.clone(),
                                &mut passed,
                                None,
                                self.blobs.as_deref(),
                            )
                            .map_err(|err| self.decode_err_in(i, err))?;
                        self.stats.values_decoded += r.len() as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        kept = Some(passed);
                    } else {
                        let narrowed: Option<Vec<u32>> = kept
                            .as_ref()
                            .map(|kept| kept.iter().map(|x| cands.put(*x)).collect());
                        let all;
                        let at_puts = match (&narrowed, cands) {
                            (Some(narrowed), _) => narrowed.as_slice(),
                            (None, Candidates::Listed { puts, .. }) => puts,
                            (None, Candidates::Run { .. }) => {
                                all = (0..n).map(|x| cands.put(x)).collect::<Vec<u32>>();
                                all.as_slice()
                            }
                        };
                        let mut passed_idx = Vec::new();
                        let evaluated = vc
                            .select_json_subcolumn_candidates_with_blobs(
                                &jf.path,
                                jf.target_type,
                                &jf.range,
                                at_puts,
                                &mut passed_idx,
                                None,
                                self.blobs.as_deref(),
                            )
                            .map_err(|err| self.decode_err_in(i, err))?;
                        self.stats.values_decoded += m as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        let prev = kept.take();
                        let next_kept: Vec<usize> = match &prev {
                            None => passed_idx,
                            Some(prev) => passed_idx.iter().map(|&idx| prev[idx]).collect(),
                        };
                        kept = Some(next_kept);
                    }
                }
            }
        }
        // Step 4: the row ids (item A10b: a dense group's are `first_seq + position`, in bulk).
        let dense_first = match &self.sources[i] {
            Source::Groups(g) => g
                .loaded
                .as_ref()
                .filter(|l| l.seqs.is_none())
                .map(|l| l.meta().first_seq),
            _ => None,
        };
        match (&kept, dense_first) {
            (None, Some(first)) => out
                .row_ids
                .extend((0..n).map(|x| row_id(first + cands.position(x) as u64))),
            (Some(kept), Some(first)) => out.row_ids.extend(
                kept.iter()
                    .map(|x| row_id(first + cands.position(*x) as u64)),
            ),
            (None, None) => {
                for x in 0..n {
                    out.row_ids.push(row_id(self.seq(i, cands.position(x))?));
                }
            }
            (Some(kept), None) => {
                for x in kept {
                    out.row_ids.push(row_id(self.seq(i, cands.position(*x))?));
                }
            }
        }
        let k = kept.as_ref().map_or(n, Vec::len);
        self.stats.scan.rows_emitted += k as u64;
        let whole = k == r.len();
        // The kept rows' offsets in the put range (not needed when they are all of it).
        let at_range: Vec<usize> = if whole {
            Vec::new()
        } else {
            match &kept {
                Some(kept) => kept
                    .iter()
                    .map(|x| cands.put(*x) as usize - r.start)
                    .collect(),
                None => (0..n).map(|x| cands.put(x) as usize - r.start).collect(),
            }
        };
        // Every put kept without a filter: no column below reads the list.
        let kept: Vec<usize> =
            kept.unwrap_or_else(|| if whole { Vec::new() } else { (0..n).collect() });
        for (c, out_col) in out.columns.iter_mut().enumerate().take(self.columns) {
            // Step 3: the filter slot's kept values from step 1.
            if let Some((_, decoded)) = filtered.iter().find(|(fk, _)| *fk == c) {
                let picked = match decoded {
                    Decoded::Rows(col, None) => {
                        adopt_dict(out_col, col);
                        out_col.append(col, 0..col.len());
                        continue;
                    }
                    Decoded::Range(col) if whole => col.clone(),
                    Decoded::Range(col) => col.gather(&at_range),
                    Decoded::Candidates(col, None) => col.gather(&kept),
                    Decoded::Rows(col, Some(rows)) | Decoded::Candidates(col, Some(rows)) => {
                        col.gather(&places(rows, &kept))
                    }
                };
                adopt_dict(out_col, &picked);
                out_col.append(&picked, 0..picked.len());
                continue;
            }
            match self.slot(i, c)? {
                SlotRead::Constant(v) => {
                    for _ in 0..k {
                        out_col.push(&v);
                    }
                }
                SlotRead::Chunk(chunk) => {
                    let vc = chunk.slot();
                    if whole {
                        // Step 2, every put of the range kept (a bulk slice without a filter, or
                        // one the filter passes whole): decoded straight into the output
                        // (item A10b: no intermediate column), as codes when the chunk has a
                        // dictionary and the output is empty or already holds it.
                        let dt = vc.spec().data_type;
                        let dict = self.dict(i, c, vc, r.len())?;
                        let mut col = std::mem::replace(out_col, Column::empty(dt));
                        if col.is_empty()
                            && let Some(d) = &dict
                        {
                            col = d.column(r.len());
                        }
                        let blobs = self.blobs.clone();
                        let res = self.folded(i, c, vc, r.clone(), |fused| match &dict {
                            Some(d) => vc
                                .decode_codes(r.clone(), d, &mut col, fused)
                                .map_err(rizzdb_core::DecodeError::from),
                            None => vc.decode_range_with_blobs(
                                r.clone(),
                                &mut col,
                                fused,
                                blobs.as_deref(),
                            ),
                        });
                        *out_col = col;
                        res?;
                        self.stats.values_decoded += r.len() as u64;
                    } else if 8 * k >= r.len()
                        && vc.encoding() != crate::encoding::Encoding::BlobMixed
                    {
                        // Step 2, dense enough in the range (so never for `k = 0`): decoded
                        // over it, the kept rows taken.
                        let col = self.decode_over(i, c, vc, &r)?;
                        let picked = col.gather(&at_range);
                        adopt_dict(out_col, &picked);
                        out_col.append(&picked, 0..picked.len());
                    } else {
                        // Step 2, sparse: gathered at the kept rows.
                        let kept_puts: Vec<u32> = kept.iter().map(|x| cands.put(*x)).collect();
                        let dict = self.dict(i, c, vc, kept_puts.len())?;
                        if out_col.is_empty()
                            && let Some(d) = &dict
                        {
                            *out_col = d.column(k);
                        }
                        match &dict {
                            Some(d) => vc
                                .gather_codes(&kept_puts, d, out_col)
                                .map_err(rizzdb_core::DecodeError::from),
                            None => {
                                vc.gather_with_blobs(&kept_puts, out_col, self.blobs.as_deref())
                            }
                        }
                        .map_err(|err| self.decode_err_in(i, err))?;
                        self.stats.values_decoded += k as u64;
                    }
                }
            }
        }
        if !self.json_projs.is_empty() && k > 0 {
            let json_projs = self.json_projs.clone();
            let kept_puts: Option<Vec<u32>> =
                (!whole && 8 * k < r.len()).then(|| kept.iter().map(|x| cands.put(*x)).collect());
            for (p_idx, (sk, jp)) in json_projs.iter().enumerate() {
                let out_c = self.columns + p_idx;
                match self.slot(i, *sk)? {
                    SlotRead::Constant(v) => {
                        let val = jp.eval(&v)?;
                        for _ in 0..k {
                            out.columns[out_c].push(&val);
                        }
                    }
                    SlotRead::Chunk(chunk) => {
                        let vc = chunk.slot();
                        if whole {
                            vc.decode_json_subcolumn_with_blobs(
                                &jp.path,
                                jp.target_type,
                                r.clone(),
                                &mut out.columns[out_c],
                                self.blobs.as_deref(),
                            )
                            .map_err(|err| self.decode_err_in(i, err))?;
                            self.stats.values_decoded += r.len() as u64;
                        } else if let Some(puts) = kept_puts.as_deref() {
                            vc.gather_json_subcolumn_with_blobs(
                                &jp.path,
                                jp.target_type,
                                puts,
                                &mut out.columns[out_c],
                                self.blobs.as_deref(),
                            )
                            .map_err(|err| self.decode_err_in(i, err))?;
                            self.stats.values_decoded += k as u64;
                        } else {
                            let mut tmp = Column::with_capacity(jp.target_type, r.len());
                            vc.decode_json_subcolumn_with_blobs(
                                &jp.path,
                                jp.target_type,
                                r.clone(),
                                &mut tmp,
                                self.blobs.as_deref(),
                            )
                            .map_err(|err| self.decode_err_in(i, err))?;
                            let picked = tmp.gather(&at_range);
                            out.columns[out_c].append(&picked, 0..picked.len());
                            self.stats.values_decoded += r.len() as u64;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Scan slot `k`'s chunk `vc` in source `i`'s loaded group decoded over the put range `r`,
    /// folded into the slot's check (`values_decoded += |r|`).
    fn decode_over(
        &mut self,
        i: usize,
        k: usize,
        vc: &ValueChunk,
        r: &std::ops::Range<usize>,
    ) -> Result<Column> {
        let dict = self.dict(i, k, vc, r.len())?;
        let mut col = match &dict {
            Some(d) => d.column(r.len()),
            None => Column::with_capacity(vc.spec().data_type, r.len()),
        };
        let blobs = self.blobs.clone();
        self.folded(i, k, vc, r.clone(), |fused| match &dict {
            Some(d) => vc
                .decode_codes(r.clone(), d, &mut col, fused)
                .map_err(rizzdb_core::DecodeError::from),
            None => vc.decode_range_with_blobs(r.clone(), &mut col, fused, blobs.as_deref()),
        })?;
        self.stats.values_decoded += r.len() as u64;
        Ok(col)
    }

    /// Runs `read` (a `decode_range`, `select` or `select_i64` of the contiguous puts `r` of scan
    /// slot `k`'s chunk `vc` in source `i`'s loaded group) with the slot's fused check, and
    /// completes the check at the chunk's end: `finish` with the directory's zone
    /// (`values_checked_fused`), or for a cached chunk `values_checked_cached` (item A6b).
    fn folded<T, E: Into<rizzdb_core::DecodeError>>(
        &mut self,
        i: usize,
        k: usize,
        vc: &ValueChunk,
        r: std::ops::Range<usize>,
        read: impl FnOnce(Option<&mut FusedCheck>) -> std::result::Result<T, E>,
    ) -> Result<T> {
        let mut fold = std::mem::take(self.fold_mut(i, k));
        let result = read(match &mut fold {
            Fold::Fused(f) => Some(f),
            _ => None,
        });
        if let Fold::Cached(next) = &mut fold {
            if result.is_ok() && *next == r.start {
                *next = r.end;
            } else {
                fold = Fold::Gapped;
            }
        }
        let value = match result {
            Ok(v) => v,
            Err(err) => {
                *self.fold_mut(i, k) = fold;
                return Err(err.into().into_error(|reason| self.corrupt_in(i, &reason)));
            }
        };
        match fold {
            Fold::Fused(f) if f.complete(vc) => {
                let zone = {
                    let Source::Groups(g) = &self.sources[i] else {
                        unreachable!()
                    };
                    let specs = self.specs.as_ref().expect("a column table");
                    let meta = g.loaded.as_ref().expect("loaded").meta();
                    meta.zone(specs, self.slots[k]).cloned()
                };
                *self.fold_mut(i, k) = Fold::Done;
                f.finish(vc, zone.as_ref())
                    .map_err(|reason| self.corrupt_in(i, &reason))?;
                self.stats.scan.values_checked_fused += vc.len() as u64;
            }
            Fold::Cached(next) if next == vc.len() => {
                *self.fold_mut(i, k) = Fold::Done;
                self.stats.scan.values_checked_cached += vc.len() as u64;
            }
            other => *self.fold_mut(i, k) = other,
        }
        Ok(value)
    }

    fn fold_mut(&mut self, i: usize, k: usize) -> &mut Fold {
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        &mut g.loaded.as_mut().expect("a loaded group").folds[k]
    }

    /// Gathers source `i`'s pending merge winners into their reserved output positions.
    pub(super) fn flush(&mut self, i: usize, out: &mut Out) -> Result<()> {
        let pending = {
            let Source::Groups(g) = &mut self.sources[i] else {
                return Ok(());
            };
            match g.loaded.as_mut() {
                Some(l) if !l.pending.is_empty() => std::mem::take(&mut l.pending),
                _ => return Ok(()),
            }
        };
        let puts: Vec<u32> = pending.iter().map(|(_, j)| *j).collect();
        for (k, out_col) in out.columns.iter_mut().enumerate().take(self.columns) {
            if let SlotRead::Chunk(chunk) = self.slot(i, k)? {
                let vc = chunk.slot();
                let mut col = Column::with_capacity(vc.spec().data_type, puts.len());
                vc.gather_with_blobs(&puts, &mut col, self.blobs.as_deref())
                    .map_err(|err| self.decode_err_in(i, err))?;
                self.stats.values_decoded += puts.len() as u64;
                for (x, (row, _)) in pending.iter().enumerate() {
                    out_col.set_from(*row as usize, &col, x);
                }
            }
        }
        let json_projs = self.json_projs.clone();
        for (p_idx, (sk, jp)) in json_projs.iter().enumerate() {
            let out_c = self.columns + p_idx;
            if let SlotRead::Chunk(chunk) = self.slot(i, *sk)? {
                let vc = chunk.slot();
                let mut col = Column::with_capacity(jp.target_type, puts.len());
                vc.gather_json_subcolumn_with_blobs(
                    &jp.path,
                    jp.target_type,
                    &puts,
                    &mut col,
                    self.blobs.as_deref(),
                )
                .map_err(|err| self.decode_err_in(i, err))?;
                self.stats.values_decoded += puts.len() as u64;
                for (x, (row, _)) in pending.iter().enumerate() {
                    out.columns[out_c].set_from(*row as usize, &col, x);
                }
            }
        }
        Ok(())
    }

    /// Step 3: whether source `i`, at a boundary, skips its next group whole (isolated below
    /// `b`, no continuation, the filter excluded). Counts the skip.
    pub(super) fn try_skip(&mut self, i: usize, b: Option<u64>) -> Result<bool> {
        let (_h, dir, gi) = {
            let Source::Groups(g) = &mut self.sources[i] else {
                return Ok(false);
            };
            let dir = g.current_dir()?.expect("dir for active group");
            (g.runs[g.run].clone(), dir, g.g)
        };
        let meta = &dir[gi];
        // A `continues` group is never at its boundary: the merge of the previous group's
        // continued last sequence crosses into it and loads it.
        debug_assert!(!meta.continues, "a continues group at its boundary");
        if b.is_some_and(|bound| meta.last_seq >= bound) || meta.continued || !self.excludes(meta) {
            return Ok(false);
        }
        #[cfg(debug_assertions)]
        self.check_skipped(&_h, meta, gi)?;
        self.stats.scan.groups_skipped += 1;
        self.stats.scan.rows_skipped += u64::from(meta.distinct);
        self.stats.scan.rows_examined += u64::from(meta.distinct);
        self.stats.values_skipped += u64::from(meta.puts) * self.slots.len() as u64;
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!()
        };
        // At a boundary: no group loaded, no check to abandon.
        let abandoned = g.next_group();
        debug_assert_eq!(abandoned, 0, "a skipped group is not loaded");
        Ok(true)
    }

    /// Debug builds: a skipped group's puts really fail the filter (read without the cache or
    /// counters).
    #[cfg(debug_assertions)]
    fn check_skipped(&self, h: &RunHandle, meta: &GroupMeta, g: usize) -> Result<()> {
        if let Some((k, range)) = self
            .filters
            .iter()
            .find(|(k, range)| self.excludes_by(meta, *k, range))
        {
            let c = self.slots[*k];
            if self.reads[*k].0 || c >= usize::from(meta.slots) {
                return Ok(());
            }
            let chunk =
                h.read_chunk_unaccounted(g, ChunkId::Slot(u16::try_from(c).expect("u16")))?;
            let vc = chunk.slot();
            let mut col = Column::with_capacity(vc.spec().data_type, vc.len());
            vc.decode_range(0..vc.len(), &mut col, None)
                .map_err(|err| err.into_error(|r| corrupt(h, g, &r)))?;
            for j in 0..col.len() {
                if range.matches(&col.get(j)) {
                    return Err(corrupt(h, g, "a skipped group holds a matching value"));
                }
            }
            return Ok(());
        }
        if let Some((k, tf)) = self
            .text_filters
            .iter()
            .find(|(k, tf)| self.excludes_by_text(meta, *k, tf))
        {
            let c = self.slots[*k];
            if self.reads[*k].0 || c >= usize::from(meta.slots) {
                return Ok(());
            }
            let chunk =
                h.read_chunk_unaccounted(g, ChunkId::Slot(u16::try_from(c).expect("u16")))?;
            let vc = chunk.slot();
            let mut col = Column::with_capacity(vc.spec().data_type, vc.len());
            vc.decode_range(0..vc.len(), &mut col, None)
                .map_err(|err| err.into_error(|r| corrupt(h, g, &r)))?;
            for j in 0..col.len() {
                if tf.matches(&col.get(j)) {
                    return Err(corrupt(h, g, "a skipped group holds a matching text value"));
                }
            }
        }
        Ok(())
    }

    /// Step 4: source `i` is in its loaded group at `s` (not continued), every other head at or
    /// above `b`; examines the slice `[p, q)` within `units` sequences. Returns the sequences
    /// examined and the last one.
    pub(super) fn slice(
        &mut self,
        i: usize,
        b: Option<u64>,
        units: usize,
        out: &mut Out,
    ) -> Result<(usize, u64)> {
        let (p, dir, gi) = {
            let Source::Groups(g) = &self.sources[i] else {
                unreachable!()
            };
            let l = g.loaded.as_ref().expect("loaded");
            (g.pos, Arc::clone(&l.dir), l.g)
        };
        let meta = &dir[gi];
        let n = meta.entries as usize;
        let mut q = match b {
            Some(bound) => self.position(i, p, bound)?.min(n),
            None => n,
        };
        if meta.continued {
            // The last sequence is resolved by the merge across the boundary.
            let last_start = self.last_start(i)?;
            q = q.min(last_start);
        }
        // At most `units` sequences. A clean group holds one entry per sequence, so its slice
        // is counted without walking it.
        let (q, distinct, last) = if meta.clean {
            let q = p + units.min(q.saturating_sub(p));
            debug_assert!(
                q > p,
                "a slice holds a sequence: p {p} q {q} b {b:?} {meta:?}"
            );
            (q, q - p, self.seq(i, q - 1)?)
        } else {
            let mut seqs = Vec::new();
            let mut end = p;
            while end < q {
                let s = self.seq(i, end)?;
                if seqs.last() != Some(&s) {
                    if seqs.len() == units {
                        break;
                    }
                    seqs.push(s);
                }
                end += 1;
            }
            debug_assert!(
                end > p && !seqs.is_empty(),
                "a slice holds a sequence: p {p} q {end} b {b:?} units {units} {meta:?}"
            );
            (end, seqs.len(), *seqs.last().expect("a sequence"))
        };
        if self.excludes(meta) {
            // Excluded slice: nothing emitted, no further chunk read.
            self.stats.scan.rows_skipped += distinct as u64;
            self.stats.values_skipped += (q - p) as u64 * self.slots.len() as u64;
        } else if meta.clean && meta.max_ts <= self.ts {
            // Bulk: every entry is its row's only version, a visible put; puts = positions.
            self.stats.scan.rows_bulk += distinct as u64;
            self.count_group(i, true);
            let end = u32::try_from(q).expect("≤ 2^20");
            let run = Candidates::Run {
                put: end - (q - p) as u32,
                position: p,
                len: q - p,
            };
            self.emit_puts(i, run, out)?;
        } else {
            // Local: per sequence its newest entry `≤ T` decides.
            self.stats.scan.rows_local += distinct as u64;
            self.count_group(i, false);
            let mut puts = Vec::new();
            let mut positions = Vec::new();
            let mut x = p;
            while x < q {
                let s = self.seq(i, x)?;
                let mut decided = false;
                while x < q && self.seq(i, x)? == s {
                    if !decided {
                        let (t, put) = self.entry(i, x)?;
                        if t <= self.ts {
                            decided = true;
                            if let Some(j) = put {
                                puts.push(j);
                                positions.push(x);
                            }
                        }
                    }
                    x += 1;
                }
            }
            let listed = Candidates::Listed {
                puts: &puts,
                positions: &positions,
            };
            self.emit_puts(i, listed, out)?;
        }
        self.stats.scan.rows_examined += distinct as u64;
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!()
        };
        g.pos = q;
        Ok((distinct, last))
    }

    /// Counts source `i`'s loaded group once in `groups_bulk` or `groups_local`.
    fn count_group(&mut self, i: usize, bulk: bool) {
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!()
        };
        let l = g.loaded.as_mut().expect("loaded");
        let flag = if bulk {
            &mut l.counted_bulk
        } else {
            &mut l.counted_local
        };
        if !*flag {
            *flag = true;
            if bulk {
                self.stats.scan.groups_bulk += 1;
            } else {
                self.stats.scan.groups_local += 1;
            }
        }
    }

    /// The first position of source `i`'s loaded group's last sequence.
    fn last_start(&mut self, i: usize) -> Result<usize> {
        let (cached, last) = {
            let Source::Groups(g) = &self.sources[i] else {
                unreachable!()
            };
            let l = g.loaded.as_ref().expect("loaded");
            (l.last_start, l.meta().last_seq)
        };
        if let Some(x) = cached {
            return Ok(x);
        }
        let x = self.position(i, 0, last)?;
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!()
        };
        g.loaded.as_mut().expect("loaded").last_start = Some(x);
        Ok(x)
    }

    /// Whether `s`, source `i`'s head, is a continued sequence of it (step 1: the last
    /// sequence of a `continued` group; the first of a `continues` group is never a head, as
    /// the merge that resolves the previous group's last sequence crosses into it and moves
    /// past that sequence).
    pub(super) fn continued_head(&mut self, i: usize, s: u64) -> Result<bool> {
        let Source::Groups(g) = &mut self.sources[i] else {
            return Ok(false);
        };
        if g.run >= g.runs.len() {
            return Ok(false);
        }
        if let Some(l) = &g.loaded {
            debug_assert!(
                !(l.meta().continues && s == l.meta().first_seq),
                "a continues group's first sequence as a head"
            );
            return Ok(l.meta().continued && s == l.meta().last_seq);
        }
        // At the boundary the head is the group's first sequence: continued if it is also
        // its last and the group is continued.
        let gi = g.g;
        let dir = g.current_dir()?.expect("run in bounds");
        let m = &dir[gi];
        debug_assert!(!m.continues, "a continues group at its boundary");
        Ok(m.continued && m.first_seq == m.last_seq)
    }
}

/// The candidates of an emission: the puts of a loaded group a slice may emit, ascending, each
/// with its entry's position. A bulk slice's are consecutive (no list is built for them).
#[derive(Clone, Copy)]
enum Candidates<'a> {
    /// `len` consecutive puts from `put`, at the consecutive positions from `position`.
    Run {
        put: u32,
        position: usize,
        len: usize,
    },
    /// The puts and their positions, one for one.
    Listed {
        puts: &'a [u32],
        positions: &'a [usize],
    },
}

impl Candidates<'_> {
    fn len(&self) -> usize {
        match self {
            Candidates::Run { len, .. } => *len,
            Candidates::Listed { puts, .. } => puts.len(),
        }
    }

    /// The put index of candidate `x`.
    #[inline]
    fn put(&self, x: usize) -> u32 {
        match self {
            Candidates::Run { put, .. } => *put + x as u32,
            Candidates::Listed { puts, .. } => puts[x],
        }
    }

    /// The entry position of candidate `x`.
    #[inline]
    fn position(&self, x: usize) -> usize {
        match self {
            Candidates::Run { position, .. } => *position + x,
            Candidates::Listed { positions, .. } => positions[x],
        }
    }
}

/// The candidates that pass, in order. Each is written and the count moved by whether it
/// passes, so a filter that keeps about half of its rows costs no mispredicted branch a row.
fn kept_of(
    candidates: impl ExactSizeIterator<Item = usize>,
    mut passes: impl FnMut(usize) -> bool,
) -> Vec<usize> {
    let mut kept = vec![0; candidates.len()];
    let mut n = 0;
    for x in candidates {
        kept[n] = x;
        n += usize::from(passes(x));
    }
    kept.truncate(n);
    kept
}

/// Per slot of `col`, whether it is valid and its value is in `range` (the pushed filter):
/// integers against the raw `bounds` (item A10b), a column of dictionary codes once per
/// dictionary entry, anything else per value.
fn passing(range: &ValueRange, bounds: Option<(i64, i64)>, col: &Column) -> Vec<bool> {
    let valid = col.validity();
    match (bounds, col.data()) {
        (Some((lo, hi)), ColumnVec::Int16(v)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| *ok && lo <= i64::from(*x) && i64::from(*x) <= hi)
            .collect(),
        (Some((lo, hi)), ColumnVec::Int32(v)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| *ok && lo <= i64::from(*x) && i64::from(*x) <= hi)
            .collect(),
        (Some((lo, hi)), ColumnVec::Int64(v)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| *ok && lo <= *x && *x <= hi)
            .collect(),
        (_, ColumnVec::Int128(v)) => match range.i128_bounds(col.data_type()) {
            Some((lo, hi)) => v
                .iter()
                .zip(valid)
                .map(|(x, ok)| *ok && lo <= *x && *x <= hi)
                .collect(),
            None => (0..col.len()).map(|i| range.matches(&col.get(i))).collect(),
        },
        (_, ColumnVec::Dict(d)) if d.extra().is_empty() => {
            let by_code: Vec<bool> = d
                .dict
                .iter()
                .map(|s| range.matches(&Value::Text(s.clone())))
                .collect();
            d.codes
                .iter()
                .zip(valid)
                .map(|(code, ok)| *ok && by_code[*code as usize])
                .collect()
        }
        // The two values tested once.
        (_, ColumnVec::Bool(v)) => {
            let by_value = [false, true].map(|b| range.matches(&Value::Bool(b)));
            v.iter()
                .zip(valid)
                .map(|(b, ok)| *ok && by_value[usize::from(*b)])
                .collect()
        }
        (_, ColumnVec::Float64(v)) => match float_bounds(range) {
            Some((lower, upper)) => v
                .iter()
                .zip(valid)
                .map(|(x, ok)| {
                    *ok && match lower {
                        Bound::Unbounded => true,
                        Bound::Included(l) => *x >= l,
                        Bound::Excluded(l) => *x > l,
                    } && match upper {
                        Bound::Unbounded => true,
                        Bound::Included(u) => *x <= u,
                        Bound::Excluded(u) => *x < u,
                    }
                })
                .collect(),
            None => (0..col.len())
                .map(|j| valid[j] && range.matches(&col.get(j)))
                .collect(),
        },
        _ => (0..col.len())
            .map(|j| valid[j] && range.matches(&col.get(j)))
            .collect(),
    }
}

/// `range`'s bounds as floats, when each is unbounded or a `Float64` (the order of `F64` is
/// the order of `Value::Float64`).
fn float_bounds(range: &ValueRange) -> Option<(Bound<rizzdb_core::F64>, Bound<rizzdb_core::F64>)> {
    let float = |b: &Bound<Value>| match b {
        Bound::Unbounded => Some(Bound::Unbounded),
        Bound::Included(Value::Float64(x)) => Some(Bound::Included(*x)),
        Bound::Excluded(Value::Float64(x)) => Some(Bound::Excluded(*x)),
        _ => None,
    };
    Some((float(&range.lower)?, float(&range.upper)?))
}

/// An empty `Text` output column takes `src`'s dictionary, so that `src`'s codes are appended
/// as codes (`Column::append`); a column that already holds values keeps its form.
fn adopt_dict(target: &mut Column, src: &Column) {
    if target.is_empty()
        && let ColumnVec::Dict(s) = src.data()
        && !matches!(target.data(), ColumnVec::Dict(t) if Arc::ptr_eq(&t.dict, &s.dict))
    {
        *target = Column::typed(
            DataType::Text,
            ColumnVec::Dict(rizzdb_core::Dict::new(s.dict.clone())),
            Vec::new(),
        );
    }
}

/// A filter slot's values decoded by step 1 of late materialization.
// mem-bounded: O(batch) decoded column selection
enum Decoded {
    /// Over the put range (index: put − the range's start).
    Range(Column),
    /// At the filter's candidates: every candidate of the slice (index: the candidate's), or
    /// the listed ones, which the filters before it kept (index: the place in the list).
    Candidates(Column, Option<Vec<usize>>),
    /// At the rows the filter kept (item 27a/2): the slice's kept rows, or the listed
    /// candidates when a later filter may drop some (index: the place in the list).
    Rows(Column, Option<Vec<usize>>),
}

/// The place in `rows` of each of `kept` (both ascending, `kept` a subset of `rows`).
fn places(rows: &[usize], kept: &[usize]) -> Vec<usize> {
    let mut at = 0;
    kept.iter()
        .map(|x| {
            while rows[at] != *x {
                at += 1;
            }
            at
        })
        .collect()
}

/// What a scan slot reads in a group: its chunk, or a constant.
pub(super) enum SlotRead {
    Chunk(Arc<CheckedChunk>),
    Constant(Value),
}

#[cfg(test)]
mod kept_tests {
    use super::kept_of;

    /// The candidates kept without a branch a row are the candidates filtered: a range and a
    /// list, with none, some and all passing.
    #[test]
    fn the_kept_candidates_are_the_candidates_that_pass() {
        let list = [3usize, 4, 9, 10, 11, 40, 41];
        type Rule = (&'static str, fn(usize) -> bool);
        let rules: [Rule; 4] = [
            ("none", |_| false),
            ("all", |_| true),
            ("odd", |x| x % 2 == 1),
            ("ends", |x| x == 0 || x >= 40),
        ];
        for (what, passes) in rules {
            for n in [0usize, 1, 7, 64, 100] {
                let want: Vec<usize> = (0..n).filter(|x| passes(*x)).collect();
                assert_eq!(kept_of(0..n, passes), want, "{what} of 0..{n}");
            }
            let want: Vec<usize> = list.iter().copied().filter(|x| passes(*x)).collect();
            assert_eq!(kept_of(list.iter().copied(), passes), want, "{what}");
        }
    }
}
