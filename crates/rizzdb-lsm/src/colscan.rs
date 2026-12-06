//! The columnar scan of an LSM table over run format 2 (Phase 25 spec, "The scan"; ADR-0034
//! decisions 6–7; item A6a). Sources: each memtable, each level-0 run, one per deeper level.
//! Each `next_chunk` takes the smallest head `s` of source `S` and decides it by one of four
//! paths, each counted:
//!
//! - **merge** (step 5): several sources hold `s`, `S` is a memtable or an entries run, or `s`
//!   is a continued sequence of `S`. The newest entry `≤ T` across the holders decides, as in
//!   Phase 15. A format-2 winner reserves its output position (a placeholder) and is gathered
//!   into it, one `gather` per (source, group), when the source leaves the group or at the
//!   chunk's end (R2-M6, R3-M3, R4-L9): no `Value` is built for a run cell.
//! - **skip** (step 3): `S` is at a group boundary, its next group `g` lies below every other
//!   head and has no continuation flag, and `g`'s zone (or a constant slot) excludes the
//!   filter: `g` is passed whole, no chunk read, one unit.
//! - **excluded slice** (step 4): a slice `[p, q)` of `S`'s group below every other head, whose
//!   zone excludes the filter: nothing emitted, no further chunk read.
//! - **bulk** (step 4): such a slice of a clean group with `max_ts ≤ T`: every entry is its
//!   row's only version, a visible put; emitted by `select` / `select_i64` / `decode_range` /
//!   `gather`.
//! - **local** (step 4): such a slice otherwise: per sequence its newest entry `≤ T` decides.
//!
//! Step 2's argument (no other source holds a sequence in `[s, b)`, `b` the other heads'
//! minimum) makes the slice paths equal to the merge (the spec's "Equivalence argument"). Dense
//! groups (clean, no gaps) read no sequences chunk: positions are `seq − first_seq`. Chunks are
//! read through `RunHandle::chunk_for_scan_read`: the cache peeked and never filled, or, for a
//! scan of columns small against the cache, read through it (`LsmColumnScan::keep_chunks`).
//! The Phase 15 scan
//! is kept as `MergeAllScan` (with `testing`), the oracle.
//!
//! **Checks** (item A6b; the spec's "Checks on the scan's chunks"). A chunk read from the file is
//! structurally checked (`chunks_checked_structural`, `crc_bytes`); every value handed out is
//! checked as it is decoded. Each slot chunk of a loaded group carries a `Fold`: a
//! structurally checked chunk's `FusedCheck`, folded by every contiguous `decode_range`,
//! `select` or `select_i64` of it across `next_chunk` calls and finished, with the directory's zone, at the slice
//! that ends the chunk (`values_checked_fused`); a cached (fully checked) chunk's next put,
//! counted in `values_checked_cached` once decoded contiguously to its end. A gather, a local
//! selection or an excluded slice leaves a gap: the next contiguous slice meets it
//! (`FusedCheck` abandons itself), or the group ends with the check incomplete. Either way the
//! check counts once in `fused_abandoned` when the source leaves the group or the scan drops.

#[cfg(feature = "testing")]
mod merge_all;

use std::ops::Bound;
use std::sync::Arc;

#[cfg(feature = "testing")]
use crate::colblock::Zone;
use crate::colblock::{BlockFormat, ColumnSpec};
use crate::encoding::{Checked, ChunkDict, DictEntries, FusedCheck, ValueChunk};
use crate::group::{CheckedChunk, ChunkId, GroupMeta};
use crate::memtable::{DeltaCursor, DeltaRoot};
use crate::{RunHandle, Version};
use rizzdb_core::{
    Batch, Column, ColumnVec, DataType, Result, RowId, TextFilter, Timestamp, Value, ValueRange,
};

#[cfg(feature = "testing")]
pub use merge_all::MergeAllScan;

/// A run handle as the scan's sources hold it (the scan's copy of the engine's `Handle`).
type Handle = std::sync::Arc<RunHandle>;

/// The row id of row sequence `sequence` (the scan's copy of the engine's `row_id`).
fn row_id(sequence: u64) -> RowId {
    RowId::new(sequence)
}

/// Counters of one scan, handed to the sink when the scan drops (the engine adds them to its
/// `LsmStats`; measurement only, they decide nothing).
#[derive(Debug, Default, Clone, Copy)]
pub struct ColumnScanStats {
    /// Blocks or groups the scan read or loaded (entries blocks, format-2 groups).
    pub blocks_read: u64,
    /// Bytes of the blocks or chunks read (on disk, cached or not).
    pub bytes_read: u64,
    /// Value slots decoded.
    pub values_decoded: u64,
    /// Value slots not decoded because the filter excluded their block, group or slice (zone
    /// maps or a constant slot).
    pub values_skipped: u64,
    /// Phase 25: the spec's scan counters (`crate::scan_stats`).
    pub scan: crate::scan_stats::ScanStats,
}

#[cfg(feature = "testing")]
thread_local! {
    /// [`select_slices`]'s count.
    static SELECT_SLICES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// **Test only:** the slices whose filter the scans on the calling thread tested in
/// `ValueChunk::select_i64`'s unpack loop (the select path of the filter step), since the
/// thread started (batch A review of Phase 30a, finding 5).
#[cfg(feature = "testing")]
#[doc(hidden)]
#[must_use]
pub fn select_slices() -> u64 {
    SELECT_SLICES.with(std::cell::Cell::get)
}

/// The zone of table column `c` among a block's zones (every slot but Json is zoned).
#[cfg(feature = "testing")]
fn zone_of<'z>(specs: &[ColumnSpec], zones: Option<&'z [Zone]>, c: usize) -> Option<&'z Zone> {
    let zones = zones?;
    if !crate::colblock::zoned(specs[c].data_type) {
        return None;
    }
    let k = specs[..c]
        .iter()
        .filter(|s| crate::colblock::zoned(s.data_type))
        .count();
    zones.get(k)
}

fn corrupt(handle: &RunHandle, block: usize, reason: &str) -> rizzdb_core::Error {
    rizzdb_core::Error::StorageCorrupted {
        file: handle.name().to_owned(),
        offset: 0,
        reason: format!("block {block}: {reason}"),
    }
}

/// What a scan reads: the sources of one published root, and what keeps its runs (Phase 29b,
/// cut C2). The sources must be one root's, so that the scan reads one snapshot (README
/// invariant 1). What the type enforces: its fields are private, so no struct literal builds
/// one outside `colscan` (and its `merge_all` child), and [`ColumnScanInput::new`], the only
/// constructor, holds the root it hands to the caller's closure. What it does not check: that
/// the closure reads the sources only from that root (a closure that read another root's
/// memtables or version would build a torn input); that is the caller's obligation.
///
/// The order of the sources decides nothing on a tie, because one root has none (Phase 30a
/// item 19): no two of its sources hold an entry of one sequence at one timestamp. A flush
/// removes the frozen memtable and adds its run in one root swap; a compaction's inputs and
/// outputs never share a version; replay starts above the installed `freeze_ts`. Debug builds
/// assert it in the merge.
pub struct ColumnScanInput {
    /// Held for the scan's life: the runs are not retired while the scan reads them (README
    /// invariant 6). The first field of the scan too, so it drops before the sources.
    hold: Box<dyn Send>,
    /// The memtables' row roots: the active memtable, then the frozen ones, newest first.
    mems: Vec<DeltaRoot>,
    /// The version whose row runs the scan reads.
    version: Arc<Version>,
}

impl ColumnScanInput {
    /// The input of the published root `root`: `sources` reads from it the memtables' row
    /// roots (the active memtable, then the frozen ones, newest first) and the version; the
    /// input then holds `root`.
    ///
    /// `sources` must read them only from the root it is given, never from another root or
    /// from captured state: this function does not check that, so an input built from a
    /// closure that breaks it can mix two snapshots.
    pub fn new<R: Send + 'static>(
        root: R,
        sources: impl FnOnce(&R) -> (Vec<DeltaRoot>, Arc<Version>),
    ) -> Self {
        let (mems, version) = sources(&root);
        Self {
            hold: Box::new(root),
            mems,
            version,
        }
    }
}

/// Phase 30a item 19: no second source offers sequence `s` at the timestamp `chosen` an
/// earlier source won with (`t` is a candidate entry's, `ts` the scan's). A published root
/// never holds two such entries (see [`ColumnScanInput`]), so the merge's choice on a tie is
/// free; a debug build asserts it.
fn debug_assert_no_tie(s: u64, t: Timestamp, ts: Timestamp, chosen: Option<Timestamp>) {
    debug_assert!(
        !(t <= ts && chosen == Some(t)),
        "engine bug: two scan sources offer sequence {s} at {t:?}"
    );
}

/// One chunk of a column scan (Phase 29b, cut C3): what the engine's `ChunkedRead` returns,
/// with the rows as a batch.
pub struct ScanChunk {
    /// The visible rows among the examined units that pass the filter.
    pub batch: Batch,
    /// The last sequence examined or skipped (the stream's overlay point; the amended
    /// `ChunkedRead` contract).
    pub examined_through: Option<RowId>,
    /// Rows may follow.
    pub more: bool,
}

/// A column scan read in chunks (Phase 29b, cut C3): the engine's `ChunkedRead` contract, with
/// the rows as a batch.
pub trait ColumnChunks {
    /// Examines at most `max` units and returns the visible rows among them that pass the
    /// filter (the engine's `ChunkedRead::next_chunk`).
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0`; `Io`, `StorageCorrupted`.
    fn next_chunk(&mut self, max: usize) -> Result<ScanChunk>;
}

/// `Unsupported` for `max == 0` (a chunk of no items would claim the end of the table; code
/// review of Phase 13b item 8, M2). The scan's copy of the engine's `check_chunk_max`.
fn check_chunk_max(max: usize) -> Result<()> {
    if max == 0 {
        return Err(rizzdb_core::Error::Unsupported {
            message: "a chunk of 0 items".to_owned(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Sources

/// One source of the scan. A scan holds at most 21 (memtables, level-0 runs, one per level).
#[allow(clippy::large_enum_variant)]
enum Source {
    /// A memtable (active or frozen): always merged per entry.
    Mem(Box<MemSource>),
    /// An entries-format run or level (a row-primary LSM table's): always merged per entry.
    Entries(EntriesSource),
    /// A format-2 run or level (a column-primary table's).
    Groups(GroupSource),
}

/// A memtable source (boxed: a delta root and its cursor are large).
struct MemSource {
    root: DeltaRoot,
    cursor: DeltaCursor,
    current: Option<(u64, Timestamp, Option<u32>)>,
}

/// Current decoded block held by an [`EntriesSource`].
enum EntriesCurrent {
    /// Block from (or inserted into) the block cache.
    Cached(Vec<u64>, Arc<crate::Block>),
    /// Zero-copy uncached block decoded into `EntriesSource::scratch`, borrowing `&span[range]`.
    Span(std::ops::Range<usize>),
}

/// An entries-format source: its runs in order, one block at a time.
struct EntriesSource {
    runs: Vec<Handle>,
    run: usize,
    /// The next block to load.
    block: usize,
    current: Option<EntriesCurrent>,
    /// Reusable decoded metadata for uncached (`!keep`) blocks borrowed from `span`.
    scratch: crate::run::RowBlockScratch,
    pos: usize,
    /// Blocks of `runs[run]` read ahead in one read, in order: `(block_idx, range_in_span)`.
    ahead: std::collections::VecDeque<(usize, std::ops::Range<usize>)>,
    /// The read's buffer, kept between reads.
    span: Vec<u8>,
    /// The bytes the next read ahead may take (it doubles up to [`ENTRIES_SPAN`]).
    span_max: usize,
    /// Whether the blocks this scan reads stay in the block cache
    /// ([`crate::RunHandle::scan_keeps`]).
    keep: bool,
}

impl EntriesSource {
    #[inline]
    fn current_seqs(&self) -> Option<&[u64]> {
        match self.current.as_ref()? {
            EntriesCurrent::Cached(seqs, _) => Some(seqs.as_slice()),
            EntriesCurrent::Span(_) => Some(self.scratch.seqs()),
        }
    }

    /// Whether the current block's `last_seq` is proven not to continue into the next block of
    /// this source (either the next block is already in `span` with a strictly larger first
    /// sequence, or this is the last block of the last run).
    #[inline]
    fn last_seq_complete(&self, last_seq: u64) -> bool {
        if let Some((next_b, next_range)) = self.ahead.front()
            && *next_b == self.block
        {
            let bytes = &self.span[next_range.clone()];
            if bytes.len() >= 12
                && u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes")) == 8
            {
                let next_first = u64::from_be_bytes(bytes[4..12].try_into().expect("8 bytes"));
                return next_first > last_seq;
            }
            return false;
        }
        self.run + 1 >= self.runs.len()
            && self
                .runs
                .get(self.run)
                .is_some_and(|r| self.block >= r.block_count())
    }
}

/// Maximum distinct strings kept in a row-primary scan's per-column dictionary before spilling
/// back to plain `ColumnVec::Text`.
const MAX_ROW_SCAN_DICT: usize = 2_048;

/// Per-output-column dictionary state for row-primary (`Entries`) scans.
enum EntriesTextDict {
    /// Not a `Text` column, or spilled past [`MAX_ROW_SCAN_DICT`].
    Off,
    /// Active dictionary-encoded text column; starts empty and promotes sorted strings (with a
    /// shared O(1) hash lookup table) across chunks so downstream `GROUP BY` / `DISTINCT` reuse
    /// `Arc::ptr_eq`.
    Active(Arc<[Arc<str>]>, Option<Arc<[u32]>>),
}

/// The bytes of blocks an entries source reads ahead at once at first, and at most: a scan
/// that goes on reads its blocks in a few large reads, one that stops early reads little.
const ENTRIES_SPAN_FIRST: usize = 16 << 10;
const ENTRIES_SPAN: usize = 256 << 10;

/// Groups a scan hints ahead of the one it loads ([`LsmColumnScan::hint_ahead`]): reads in
/// flight on a latency-bound disk, a few chunks each (32 measured slower than 8 deployed: the
/// hinted reads delay the scan's own).
const HINT_AHEAD: usize = 8;

/// A format-2 source: its runs in order and the group it is at.
struct GroupSource {
    runs: Vec<Handle>,
    run: usize,
    /// The group of `runs[run]` the source is at (its boundary) or in (`loaded`).
    g: usize,
    loaded: Option<Loaded>,
    /// The position in the loaded group.
    pos: usize,
    /// `(run, group)`: the groups before it were hinted to the file system
    /// ([`LsmColumnScan::hint_ahead`]).
    hinted: (usize, usize),
    /// Per scan slot, the entries of the last dictionary built in this source: a group whose
    /// chunk holds the same dictionary takes them ([`ValueChunk::text_dict_after`]).
    last_dicts: Vec<Option<DictEntries>>,
    /// Whether the chunks this scan reads stay in the block cache
    /// ([`LsmColumnScan::keep_chunks`]).
    keep: bool,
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
struct Loaded {
    /// The group's run and its index there (the meta is read in place, not copied: its zones
    /// are a heap slice).
    run: Handle,
    g: usize,
    /// The sequences chunk (`None` for a dense group: positions are computed).
    seqs: Option<Arc<CheckedChunk>>,
    ts: Option<Arc<CheckedChunk>>,
    kinds: Option<Arc<CheckedChunk>>,
    /// Per scan slot (`LsmColumnScan::slots`), its chunk once read.
    chunks: Vec<Option<Arc<CheckedChunk>>>,
    /// Per scan slot, its chunk's check across the scan's slices (item A6b).
    folds: Vec<Fold>,
    /// Per scan slot, its chunk's dictionary for batches of codes.
    dicts: Vec<DictMemo>,
    /// Per `LsmColumnScan::text_filters` entry, cached per-dictionary-entry pass mask for this
    /// group (`Some(None)` = plain chunk, `Some(Some(mask))` = dictionary mask, `None` = unread).
    text_dict_pass: Vec<Option<Option<Arc<[bool]>>>>,
    /// Merge winners: (output row, put index), puts ascending.
    pending: Vec<(u32, u32)>,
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
    fn meta(&self) -> &GroupMeta {
        &self.run.groups()[self.g]
    }
}

/// The check of one slot chunk of a loaded group across the scan's contiguous slices (item
/// A6b, findings R2-H1, R3-M1, R3-M2).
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
    fn abandoned(&self) -> u64 {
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

    /// The source's head: the sequence at its position, or its next group's `first_seq`.
    fn head(&self) -> Result<Option<u64>> {
        let Some(h) = self.handle() else {
            return Ok(None);
        };
        match &self.loaded {
            Some(l) if self.pos < l.meta().entries as usize => {
                Ok(Some(seq_at(h, self.g, l, self.pos)?))
            }
            // At a loaded group's end: the next group's head (settled before it is used).
            Some(_) => Ok(self.next_first()),
            None => Ok(Some(h.groups()[self.g].first_seq)),
        }
    }

    /// The first sequence of the group after the current one, if any.
    fn next_first(&self) -> Option<u64> {
        let h = self.handle()?;
        if self.g + 1 < h.groups().len() {
            return Some(h.groups()[self.g + 1].first_seq);
        }
        self.runs.get(self.run + 1).map(|r| r.groups()[0].first_seq)
    }

    /// Moves to the next group's boundary (the loaded group must be flushed first); returns
    /// the loaded group's abandoned fused checks.
    #[must_use]
    fn next_group(&mut self) -> u64 {
        let abandoned = self.loaded.as_ref().map_or(0, Loaded::abandoned);
        self.loaded = None;
        self.pos = 0;
        self.g += 1;
        if self.handle().is_some_and(|h| self.g >= h.groups().len()) {
            self.run += 1;
            self.g = 0;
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

// ---------------------------------------------------------------------------------------------
// The scan

/// The LSM's table-columns scan (`Projection::Columns` over the whole table): the rows of one
/// root visible at the scan's timestamp, the newest version at or below it deciding (README
/// invariant 1; the module documentation).
pub struct LsmColumnScan {
    /// Held for the scan's life: its runs are not retired while the scan reads them.
    _hold: Box<dyn Send>,
    ts: Timestamp,
    specs: Option<Arc<[ColumnSpec]>>,
    types: Vec<DataType>,
    /// Output columns: the first `columns` entries of `slots`.
    columns: usize,
    /// Table column positions read: the output columns, then the filter columns that are not
    /// among them.
    slots: Vec<usize>,
    /// The filters, a conjunction tested in this order: each one's index in `slots` and its
    /// range.
    filters: Arc<[(usize, ValueRange)]>,
    /// Text predicates (`LIKE` / `NOT LIKE`), tested after `filters` directly on stored text.
    text_filters: Arc<[(usize, TextFilter)]>,
    /// Phase 16, per entry of `slots`: whether the reader drops it (reads `Null`), and its
    /// default (what a group without the slot reads).
    reads: Vec<(bool, Value)>,
    /// Precomputed sorted `(stored_slot, out_col)` for non-dropped output columns (`< columns`).
    entries_wanted: Vec<(usize, usize)>,
    /// Output column indices (`< columns`) whose column is dropped (`Value::Null`).
    entries_dropped_out: Vec<usize>,
    /// Precomputed filter order sorted by `stored_slot`: `(stored_slot, is_text_filter, idx)`.
    entries_filter_order: Vec<(usize, bool, usize)>,
    /// Reusable scratch buffer for missing slots in `append_walked_row_slots`.
    entries_missing: Vec<usize>,
    /// Per output column (`0..columns`), dictionary state for row-primary text decoding.
    entries_dicts: Vec<EntriesTextDict>,
    sources: Vec<Source>,
    stats: ColumnScanStats,
    sink: Box<dyn Fn(ColumnScanStats) + Send>,
}

// The scans are `Send` (a compile-time check; Phase 29b's cut C2 keeps them so).
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<LsmColumnScan>();
    #[cfg(feature = "testing")]
    assert_send::<MergeAllScan>();
};

/// The output of one `next_chunk`.
struct Out {
    row_ids: Vec<RowId>,
    columns: Vec<Column>,
}

/// A sequence's deciding entry in one source (the merge).
enum Winner {
    /// A tombstone, or a put the zone excludes: the row is not emitted.
    Hidden,
    /// A memtable or entries-run put: its values (scan slots).
    Values(Vec<Value>),
    /// A put of format-2 source `src`'s loaded group.
    Group { src: usize, put: u32 },
    /// A put of a group the source has left (a continued sequence): its values gathered
    /// typed, one row per scan slot.
    Captured(Vec<Column>),
}

impl LsmColumnScan {
    /// A scan of `input` at `ts` returning the table columns `columns` (positions), keeping
    /// rows whose column `filter.0` lies in `filter.1`.
    ///
    /// # Errors
    ///
    /// A read error of a first entries block.
    pub fn new(
        input: ColumnScanInput,
        ts: Timestamp,
        format: &BlockFormat,
        def: &rizzdb_core::TableDef,
        columns: &[usize],
        filters: Vec<(usize, ValueRange)>,
        sink: Box<dyn Fn(ColumnScanStats) + Send>,
    ) -> Result<Self> {
        Self::new_filtered(input, ts, format, def, columns, filters, Vec::new(), sink)
    }

    /// Like [`LsmColumnScan::new`], additionally evaluating `text_filters` directly on stored
    /// text chunks.
    ///
    /// # Errors
    ///
    /// A read error of a first entries block.
    #[allow(clippy::too_many_arguments)]
    pub fn new_filtered(
        input: ColumnScanInput,
        ts: Timestamp,
        format: &BlockFormat,
        def: &rizzdb_core::TableDef,
        columns: &[usize],
        filters: Vec<(usize, ValueRange)>,
        text_filters: Vec<(usize, TextFilter)>,
        sink: Box<dyn Fn(ColumnScanStats) + Send>,
    ) -> Result<Self> {
        let types: Vec<DataType> = def.columns.iter().map(|c| c.data_type).collect();
        let mut slots = columns.to_vec();
        let filters: Arc<[(usize, ValueRange)]> = filters
            .into_iter()
            .map(|(c, r)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, r)
            })
            .collect();
        let text_filters: Arc<[(usize, TextFilter)]> = text_filters
            .into_iter()
            .map(|(c, f)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, f)
            })
            .collect();
        let reads: Vec<(bool, Value)> = slots
            .iter()
            .map(|c| {
                let id = rizzdb_core::ColumnId::new(u16::try_from(*c).expect("slots fit u16"));
                (def.is_dropped(id), def.default_of(id).clone())
            })
            .collect();
        let specs = match format {
            BlockFormat::Columns(s) => Some(s.clone()),
            BlockFormat::Entries => None,
        };
        let ColumnScanInput {
            hold,
            mems,
            version,
        } = input;
        let mut sources = Vec::new();
        for mem in mems {
            let mut cursor = mem.cursor(None);
            let current = cursor.next();
            sources.push(Source::Mem(Box::new(MemSource {
                root: mem,
                cursor,
                current,
            })));
        }
        let levels = version.rows();
        let mut run_sources: Vec<Vec<Handle>> =
            levels.level(0).iter().map(|r| vec![r.clone()]).collect();
        for l in 1..crate::LEVELS {
            if !levels.level(l).is_empty() {
                run_sources.push(levels.level(l).to_vec());
            }
        }
        let mut stats = ColumnScanStats::default();
        for runs in run_sources {
            if specs.is_some() {
                debug_assert!(
                    runs.iter().all(|r| !r.groups().is_empty()),
                    "a column-primary table's row runs are format 2"
                );
                stats.scan.groups_total +=
                    runs.iter().map(|r| r.groups().len() as u64).sum::<u64>();
                sources.push(Source::Groups(GroupSource {
                    runs,
                    run: 0,
                    g: 0,
                    loaded: None,
                    pos: 0,
                    hinted: (0, 0),
                    last_dicts: Vec::new(),
                    keep: false,
                }));
            } else {
                sources.push(Source::Entries(EntriesSource {
                    runs,
                    run: 0,
                    block: 0,
                    current: None,
                    scratch: crate::run::RowBlockScratch::default(),
                    pos: 0,
                    ahead: std::collections::VecDeque::new(),
                    span: Vec::new(),
                    span_max: ENTRIES_SPAN_FIRST,
                    keep: false,
                }));
            }
        }
        let mut entries_wanted: Vec<(usize, usize)> = (0..columns.len())
            .filter(|k| !reads[*k].0)
            .map(|k| (slots[k], k))
            .collect();
        entries_wanted.sort_unstable();
        let entries_dropped_out: Vec<usize> = (0..columns.len()).filter(|k| reads[*k].0).collect();
        let mut entries_filter_order: Vec<(usize, bool, usize)> =
            Vec::with_capacity(filters.len() + text_filters.len());
        for (idx, (fk, _)) in filters.iter().enumerate() {
            entries_filter_order.push((slots[*fk], false, idx));
        }
        for (idx, (fk, _)) in text_filters.iter().enumerate() {
            entries_filter_order.push((slots[*fk], true, idx));
        }
        entries_filter_order.sort_unstable();
        let entries_dicts: Vec<EntriesTextDict> = (0..columns.len())
            .map(|k| {
                if specs.is_none() && types[slots[k]] == DataType::Text && !reads[k].0 {
                    EntriesTextDict::Active(Arc::from([]), None)
                } else {
                    EntriesTextDict::Off
                }
            })
            .collect();
        let mut scan = Self {
            _hold: hold,
            ts,
            specs,
            types,
            columns: columns.len(),
            slots,
            filters,
            text_filters,
            reads,
            entries_wanted,
            entries_dropped_out,
            entries_filter_order,
            entries_missing: Vec::new(),
            entries_dicts,
            sources,
            stats,
            sink,
        };
        // The table's entry runs against the cache, once for the scan.
        let table_bytes: u64 = scan
            .sources
            .iter()
            .filter_map(|s| match s {
                Source::Entries(e) => Some(e.runs.iter().map(|r| r.data_bytes()).sum::<u64>()),
                _ => None,
            })
            .sum();
        for s in &mut scan.sources {
            if let Source::Entries(e) = s {
                e.keep = e.runs.first().is_some_and(|r| r.scan_keeps(table_bytes));
            }
        }
        let keep = scan.keep_chunks();
        for s in &mut scan.sources {
            if let Source::Groups(g) = s {
                g.keep = keep;
            }
        }
        for i in 0..scan.sources.len() {
            scan.fill_entries(i)?;
        }
        Ok(scan)
    }

    /// The Phase 15 scan of the same read (the oracle; `#[doc(hidden)]` in spirit).
    ///
    /// # Errors
    ///
    /// A read error of a first block (the errors of the oracle's constructor).
    #[cfg(feature = "testing")]
    pub fn merge_all(
        input: ColumnScanInput,
        ts: Timestamp,
        format: &BlockFormat,
        def: &rizzdb_core::TableDef,
        columns: &[usize],
        filters: Vec<(usize, ValueRange)>,
        sink: Box<dyn Fn(ColumnScanStats) + Send>,
    ) -> Result<MergeAllScan> {
        MergeAllScan::new(input, ts, format, def, columns, filters, sink)
    }

    // ----- entries sources --------------------------------------------------------------

    /// Makes entries source `i` hold its next entry (loading its next block or run); a no-op
    /// for other sources or at the end.
    fn fill_entries(&mut self, i: usize) -> Result<()> {
        loop {
            let Source::Entries(e) = &mut self.sources[i] else {
                return Ok(());
            };
            if e.current_seqs().is_some_and(|s| e.pos < s.len()) {
                return Ok(());
            }
            e.current = None;
            e.pos = 0;
            let Some(handle) = e.runs.get(e.run).cloned() else {
                return Ok(());
            };
            if e.block >= handle.block_count() {
                e.run += 1;
                e.block = 0;
                e.ahead.clear();
                continue;
            }
            let b = e.block;
            e.block += 1;
            if e.ahead.front().is_some_and(|(at, _)| *at != b) {
                e.ahead.clear();
            }
            let encoded_len = match handle.block_if_cached(b) {
                Some(block) => {
                    if e.ahead.front().is_some_and(|(at, _)| *at == b) {
                        e.ahead.pop_front();
                    }
                    let seqs = (0..block.len())
                        .map(|k| crate::key::row_sequence(block.key(k)).expect("row keys"))
                        .collect();
                    let len = block.encoded_len();
                    e.current = Some(EntriesCurrent::Cached(seqs, block));
                    len
                }
                None => {
                    if e.ahead.is_empty() {
                        // The blocks from `b` on in one read, kept in `e.span` without copying.
                        let ranges = handle.read_block_span(b, e.span_max, &mut e.span)?;
                        e.span_max = (2 * e.span_max).min(ENTRIES_SPAN);
                        for (k, r) in ranges.into_iter().enumerate() {
                            e.ahead.push_back((b + k, r));
                        }
                    }
                    match e.ahead.pop_front() {
                        Some((_, range)) if !e.keep => {
                            handle.decode_row_block_into(
                                b,
                                &e.span[range.clone()],
                                &mut e.scratch,
                            )?;
                            let len = e.scratch.encoded_len();
                            e.current = Some(EntriesCurrent::Span(range));
                            len
                        }
                        Some((_, range)) => {
                            let block = handle.block_from(b, e.span[range].to_vec(), true)?;
                            let seqs = (0..block.len())
                                .map(|k| crate::key::row_sequence(block.key(k)).expect("row keys"))
                                .collect();
                            let len = block.encoded_len();
                            e.current = Some(EntriesCurrent::Cached(seqs, block));
                            len
                        }
                        None => {
                            let block = handle.block(b)?;
                            let seqs = (0..block.len())
                                .map(|k| crate::key::row_sequence(block.key(k)).expect("row keys"))
                                .collect();
                            let len = block.encoded_len();
                            e.current = Some(EntriesCurrent::Cached(seqs, block));
                            len
                        }
                    }
                }
            };
            self.stats.blocks_read += 1;
            self.stats.scan.chunks_read += 1;
            self.stats.bytes_read += encoded_len as u64;
        }
    }

    /// The sequences at entries source `i`'s position that lie below `b` (every other
    /// source's head) and before its block's last one (whose entries may go on in the next
    /// block), at most `units`: each resolved as the merge resolves it (its newest entry
    /// `≤ T`; a put is emitted if it passes the filters), a put's values decoded straight into
    /// the output columns. Returns the sequences examined and the last one.
    fn entries_run(
        &mut self,
        i: usize,
        b: u64,
        units: usize,
        out: &mut Out,
    ) -> Result<(usize, Option<u64>)> {
        let Source::Entries(e) = &mut self.sources[i] else {
            return Ok((0, None));
        };
        let Some(current) = e.current.take() else {
            return Ok((0, None));
        };
        let (run, at) = (e.runs[e.run].clone(), e.block.saturating_sub(1));
        let mut pos = e.pos;
        let out_slots = self.columns as u64;
        let all_slots = self.slots.len() as u64;
        let has_filters = !self.entries_filter_order.is_empty();
        let filters_arc = self.filters.clone();
        let text_filters_arc = self.text_filters.clone();
        let filter_defaults: Vec<(bool, Value)> = if has_filters {
            self.entries_filter_order
                .iter()
                .map(|&(_, is_text, idx)| {
                    let fk = if is_text {
                        text_filters_arc[idx].0
                    } else {
                        filters_arc[idx].0
                    };
                    self.reads[fk].clone()
                })
                .collect()
        } else {
            Vec::new()
        };
        let filter_specs: Vec<(usize, rizzdb_log::codec::RowSlotFilter<'_>, bool, &Value)> =
            if has_filters {
                self.entries_filter_order
                    .iter()
                    .zip(&filter_defaults)
                    .map(|(&(stored, is_text, idx), (dropped, def_val))| {
                        let pred = if is_text {
                            rizzdb_log::codec::RowSlotFilter::Text(&text_filters_arc[idx].1)
                        } else {
                            rizzdb_log::codec::RowSlotFilter::Range(
                                &filters_arc[idx].1,
                                self.types[stored],
                            )
                        };
                        (stored, pred, *dropped, def_val)
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let mut done = 0usize;
        let mut last = None;
        let mut rows_decoded = 0u64;
        let mut result = Ok(());

        match &current {
            EntriesCurrent::Span(range) => {
                let block_bytes = &e.span[range.clone()];
                let seqs = e.scratch.seqs();
                let last_seq = *seqs.last().expect("a block holds an entry");
                let finish_last = e.last_seq_complete(last_seq);
                while done < units
                    && pos < seqs.len()
                    && seqs[pos] < b
                    && (finish_last || seqs[pos] != last_seq)
                {
                    let s = seqs[pos];
                    let mut end = pos + 1;
                    while end < seqs.len() && seqs[end] == s {
                        end += 1;
                    }
                    let newest = (pos..end).find(|&k| e.scratch.ts(k) <= self.ts);
                    pos = end;
                    done += 1;
                    last = Some(s);
                    self.stats.scan.rows_merged += 1;
                    self.stats.scan.rows_examined += 1;
                    let Some(k) = newest else {
                        continue;
                    };
                    let Some(raw) = e.scratch.put_bytes(block_bytes, k) else {
                        continue;
                    };
                    if has_filters {
                        let mut r = rizzdb_log::codec::Reader::new(raw);
                        match rizzdb_log::codec::eval_walked_row_filters(
                            &mut r,
                            &filter_specs,
                            &mut self.stats.scan.filter_evaluations,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                rows_decoded += 1;
                                self.stats.values_decoded += (all_slots - out_slots).max(1);
                                continue;
                            }
                            Err(reason) => {
                                result = Err(run.corrupt_block(at, reason));
                                break;
                            }
                        }
                    }
                    rows_decoded += 1;
                    if !self.entries_wanted.is_empty() {
                        let mut r = rizzdb_log::codec::Reader::new(raw);
                        self.entries_missing.clear();
                        if let Err(reason) = rizzdb_log::codec::append_walked_row_slots(
                            &mut r,
                            &self.entries_wanted,
                            &mut out.columns,
                            &mut self.entries_missing,
                        ) {
                            result = Err(run.corrupt_block(at, reason));
                            break;
                        }
                        for c in self.entries_missing.drain(..) {
                            out.columns[c].push(&self.reads[c].1);
                        }
                    }
                    for &c in &self.entries_dropped_out {
                        out.columns[c].push_null();
                    }
                    self.stats.values_decoded += all_slots;
                    self.stats.scan.values_boxed += all_slots;
                    out.row_ids.push(row_id(s));
                    self.stats.scan.rows_emitted += 1;
                }
            }
            EntriesCurrent::Cached(seqs, block) => {
                let last_seq = *seqs.last().expect("a block holds an entry");
                let finish_last = e.last_seq_complete(last_seq);
                while done < units
                    && pos < seqs.len()
                    && seqs[pos] < b
                    && (finish_last || seqs[pos] != last_seq)
                {
                    let s = seqs[pos];
                    let mut end = pos + 1;
                    while end < seqs.len() && seqs[end] == s {
                        end += 1;
                    }
                    let newest = (pos..end).find(|&k| block.ts(k) <= self.ts);
                    pos = end;
                    done += 1;
                    last = Some(s);
                    self.stats.scan.rows_merged += 1;
                    self.stats.scan.rows_examined += 1;
                    let Some(k) = newest.filter(|&k| block.is_put(k)) else {
                        continue;
                    };
                    if let Some(raw) = block.raw_put_bytes(k) {
                        if has_filters {
                            let mut r = rizzdb_log::codec::Reader::new(raw);
                            match rizzdb_log::codec::eval_walked_row_filters(
                                &mut r,
                                &filter_specs,
                                &mut self.stats.scan.filter_evaluations,
                            ) {
                                Ok(true) => {}
                                Ok(false) => {
                                    self.stats.values_decoded += (all_slots - out_slots).max(1);
                                    continue;
                                }
                                Err(reason) => {
                                    result = Err(run.corrupt_block(at, reason));
                                    break;
                                }
                            }
                        }
                        if !self.entries_wanted.is_empty() {
                            let mut r = rizzdb_log::codec::Reader::new(raw);
                            self.entries_missing.clear();
                            if let Err(reason) = rizzdb_log::codec::append_walked_row_slots(
                                &mut r,
                                &self.entries_wanted,
                                &mut out.columns,
                                &mut self.entries_missing,
                            ) {
                                result = Err(run.corrupt_block(at, reason));
                                break;
                            }
                            for c in self.entries_missing.drain(..) {
                                out.columns[c].push(&self.reads[c].1);
                            }
                        }
                        for &c in &self.entries_dropped_out {
                            out.columns[c].push_null();
                        }
                        self.stats.values_decoded += all_slots;
                        self.stats.scan.values_boxed += all_slots;
                        out.row_ids.push(row_id(s));
                        self.stats.scan.rows_emitted += 1;
                    } else {
                        // A row decoded before (a cached block's): its values as the merge reads them.
                        match block.value_columns(k, &self.slots) {
                            Ok(values) => {
                                let values = values.expect("a put of the row tree");
                                self.stats.values_decoded += all_slots;
                                self.stats.scan.values_boxed += all_slots;
                                let values = values
                                    .into_iter()
                                    .zip(&self.reads)
                                    .map(|(v, (dropped, d))| match (dropped, v) {
                                        (true, _) => Value::Null,
                                        (false, Some(v)) => v,
                                        (false, None) => d.clone(),
                                    })
                                    .collect();
                                if let Err(err) = self.emit_winner(Winner::Values(values), s, out) {
                                    result = Err(err);
                                    break;
                                }
                            }
                            Err(r) => {
                                result = Err(run.corrupt_block(at, r));
                                break;
                            }
                        }
                    }
                }
            }
        }
        if rows_decoded > 0 {
            run.count_entry_values_decoded(rows_decoded);
        }
        for (c, state) in self.entries_dicts.iter_mut().enumerate() {
            if matches!(state, EntriesTextDict::Active(..))
                && out.columns[c].materialize_dict_if_over(MAX_ROW_SCAN_DICT)
            {
                *state = EntriesTextDict::Off;
            }
        }
        let exhausted = {
            let Source::Entries(e) = &mut self.sources[i] else {
                unreachable!("an entries source")
            };
            e.pos = pos;
            e.current = Some(current);
            e.current_seqs().is_some_and(|s| e.pos >= s.len())
        };
        if result.is_ok() && exhausted {
            result = self.fill_entries(i);
        }
        result.map(|()| (done, last))
    }

    // ----- heads ----------------------------------------------------------------------

    /// Source `i`'s head sequence, `None` at its end.
    fn head(&self, i: usize) -> Result<Option<u64>> {
        Ok(match &self.sources[i] {
            Source::Mem(m) => m.current.map(|(s, _, _)| s),
            Source::Entries(e) => e.current_seqs().map(|s| s[e.pos]),
            Source::Groups(g) => return g.head(),
        })
    }

    /// Moves every format-2 source that ended its loaded group on to the next boundary,
    /// gathering its pending winners first (they release its chunks; R3-M3).
    fn settle(&mut self, out: &mut Out) -> Result<()> {
        for i in 0..self.sources.len() {
            let Source::Groups(g) = &self.sources[i] else {
                continue;
            };
            if g.loaded
                .as_ref()
                .is_some_and(|l| g.pos >= l.meta().entries as usize)
            {
                self.flush(i, out)?;
                let Source::Groups(g) = &mut self.sources[i] else {
                    unreachable!()
                };
                self.stats.scan.fused_abandoned += g.next_group();
            }
        }
        Ok(())
    }

    // ----- chunk access ---------------------------------------------------------------

    /// Chunk `c` of source `i`'s loaded group, read once (structurally checked unless cached).
    fn chunk(&mut self, i: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        let l = g.loaded.as_mut().expect("a loaded group");
        let cell = match c {
            ChunkId::Sequences => &mut l.seqs,
            ChunkId::Timestamps => &mut l.ts,
            ChunkId::Kinds => &mut l.kinds,
            ChunkId::Slot(_) => unreachable!("slot chunks are read by `slot_chunk`"),
        };
        if let Some(chunk) = cell {
            return Ok(chunk.clone());
        }
        let h = &g.runs[g.run];
        let (chunk, read) = match take(&mut l.read_ahead, c) {
            Some(chunk) => (chunk, true),
            None => h.chunk_for_scan_read(g.g, c, g.keep)?,
        };
        let structural = !g.keep;
        let len = h.groups()[g.g].chunk_range(c).len() as u64;
        self.stats.scan.chunks_read += 1;
        self.stats.bytes_read += len;
        if read {
            self.stats.scan.chunks_checked_structural += u64::from(structural);
            self.stats.scan.crc_bytes += len;
        }
        *cell = Some(chunk.clone());
        Ok(chunk)
    }

    /// The chunk of scan slot `k` in source `i`'s loaded group, or the constant every put of
    /// the group reads there (Phase 16: a dropped slot reads `Null`, a slot at or beyond the
    /// group's reads its default).
    fn slot(&mut self, i: usize, k: usize) -> Result<SlotRead> {
        let (dropped, default) = &self.reads[k];
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        let l = g.loaded.as_mut().expect("a loaded group");
        let c = self.slots[k];
        if *dropped {
            return Ok(SlotRead::Constant(Value::Null));
        }
        if c >= usize::from(l.meta().slots) {
            return Ok(SlotRead::Constant(default.clone()));
        }
        if let Some(chunk) = &l.chunks[k] {
            return Ok(SlotRead::Chunk(chunk.clone()));
        }
        let h = &g.runs[g.run];
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit u16"));
        let (chunk, read) = match take(&mut l.read_ahead, id) {
            Some(chunk) => (chunk, true),
            None => h.chunk_for_scan_read(g.g, id, g.keep)?,
        };
        let structural = !g.keep;
        let len = l.meta().chunk_range(id).len() as u64;
        self.stats.scan.chunks_read += 1;
        self.stats.bytes_read += len;
        if read {
            self.stats.scan.chunks_checked_structural += u64::from(structural);
            self.stats.scan.crc_bytes += len;
        }
        let vc = chunk.slot();
        l.folds[k] = match vc.checked() {
            Checked::Full => Fold::Cached(0),
            Checked::Structural => Fold::Fused(FusedCheck::new(vc)),
        };
        l.chunks[k] = Some(chunk.clone());
        Ok(SlotRead::Chunk(chunk))
    }

    /// Whether a filter excludes every put of `meta`'s group: a constant slot that fails its
    /// range, or a zone that excludes it.
    fn excludes(&self, meta: &GroupMeta) -> bool {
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
    fn keep_chunks(&self) -> bool {
        let mut room = None;
        let mut bytes = 0u64;
        for s in &self.sources {
            let Source::Groups(g) = s else { continue };
            for run in &g.runs {
                let room = *room.get_or_insert_with(|| run.scan_cache_room());
                for meta in run.groups() {
                    for c in self.chunk_ids(meta) {
                        bytes += u64::from(meta.chunk_lens[c.index()]);
                    }
                    if bytes > room {
                        return false;
                    }
                }
            }
        }
        room.is_some_and(|room| bytes <= room)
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
            while g.runs.get(run).is_some_and(|h| gi >= h.groups().len()) {
                run += 1;
                gi = 0;
            }
            let Some(h) = g.runs.get(run) else {
                break;
            };
            let meta = &h.groups()[gi];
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
    fn load(&mut self, i: usize) -> Result<()> {
        let n_slots = self.slots.len();
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        debug_assert!(g.loaded.is_none(), "a group loaded at its boundary");
        let h = g.runs[g.run].clone();
        let gi = g.g;
        let keep = g.keep;
        let meta = &h.groups()[gi];
        let dense = meta.dense();
        // The chunks the scan may read, read at once when they lie together.
        let cs = self.chunk_ids(meta);
        let read_ahead = h.scan_chunks(gi, &cs, keep)?;
        self.hint_ahead(i);
        let n_text_filters = self.text_filters.len();
        let Source::Groups(g) = &mut self.sources[i] else {
            unreachable!("a format-2 source")
        };
        g.loaded = Some(Loaded {
            run: h.clone(),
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
            // Debug builds (G15, R3-H2): a dense group's sequences are `first_seq + i`.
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

    fn seq(&self, i: usize, pos: usize) -> Result<u64> {
        let Source::Groups(g) = &self.sources[i] else {
            unreachable!("a format-2 source")
        };
        seq_at(&g.runs[g.run], g.g, g.loaded.as_ref().expect("loaded"), pos)
    }

    /// Entry `pos`'s timestamp and put index (`None`: a tombstone) in source `i`'s loaded
    /// group.
    fn entry(&mut self, i: usize, pos: usize) -> Result<(Timestamp, Option<u32>)> {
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

    fn corrupt_in(&self, i: usize, reason: &str) -> rizzdb_core::Error {
        let Source::Groups(g) = &self.sources[i] else {
            unreachable!()
        };
        corrupt(&g.runs[g.run], g.g, reason)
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
                        let rows = (at + 1 < filters.len() || !self.text_filters.is_empty())
                            .then(|| passed.clone());
                        filtered.push((fk, Decoded::Rows(col, rows)));
                        kept = Some(passed);
                    } else if 8 * m >= r.len() {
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
                            Some(d) => vc.gather_codes(at_puts, d, &mut col),
                            None => vc.gather(at_puts, &mut col),
                        }
                        .map_err(|reason| self.corrupt_in(i, &reason))?;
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
                        let cached_mask = {
                            let Source::Groups(g) = &self.sources[i] else {
                                unreachable!()
                            };
                            g.loaded.as_ref().expect("loaded").text_dict_pass[at].clone()
                        };
                        let dict_pass = match cached_mask {
                            Some(m) => m,
                            None => {
                                let computed = vc
                                    .dict_text_matches(tf)
                                    .map_err(|reason| self.corrupt_in(i, &reason))?;
                                let Source::Groups(g) = &mut self.sources[i] else {
                                    unreachable!()
                                };
                                g.loaded.as_mut().expect("loaded").text_dict_pass[at] =
                                    Some(computed.clone());
                                computed
                            }
                        };
                        let mut col = need_out.then(|| Column::empty(vc.spec().data_type));
                        let mut passed = Vec::new();
                        let evaluated = self.folded(i, fk, vc, r.clone(), |fused| {
                            vc.select_text(
                                r.clone(),
                                tf,
                                dict_pass.as_deref(),
                                fused,
                                &mut passed,
                                col.as_mut(),
                            )
                        })?;
                        self.stats.values_decoded += r.len() as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        if let Some(col) = col {
                            let rows = (at + 1 < text_filters.len()).then(|| passed.clone());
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
                        let mut col = need_out.then(|| Column::empty(vc.spec().data_type));
                        let mut passed_idx = Vec::new();
                        let evaluated = vc
                            .select_text_candidates(at_puts, tf, &mut passed_idx, col.as_mut())
                            .map_err(|reason| self.corrupt_in(i, &reason))?;
                        self.stats.values_decoded += m as u64;
                        self.stats.scan.filter_evaluations += evaluated;
                        let prev = kept.take();
                        let next_kept: Vec<usize> = match &prev {
                            None => passed_idx,
                            Some(prev) => passed_idx.iter().map(|&idx| prev[idx]).collect(),
                        };
                        if let Some(col) = col {
                            let rows = (at + 1 < text_filters.len()).then(|| next_kept.clone());
                            filtered.push((fk, Decoded::Rows(col, rows)));
                        }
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
        for c in 0..self.columns {
            // Step 3: the filter slot's kept values from step 1.
            if let Some((_, decoded)) = filtered.iter().find(|(fk, _)| *fk == c) {
                let picked = match decoded {
                    Decoded::Rows(col, None) => {
                        adopt_dict(&mut out.columns[c], col);
                        out.columns[c].append(col, 0..col.len());
                        continue;
                    }
                    Decoded::Range(col) if whole => col.clone(),
                    Decoded::Range(col) => col.gather(&at_range),
                    Decoded::Candidates(col, None) => col.gather(&kept),
                    Decoded::Rows(col, Some(rows)) | Decoded::Candidates(col, Some(rows)) => {
                        col.gather(&places(rows, &kept))
                    }
                };
                adopt_dict(&mut out.columns[c], &picked);
                out.columns[c].append(&picked, 0..picked.len());
                continue;
            }
            match self.slot(i, c)? {
                SlotRead::Constant(v) => {
                    for _ in 0..k {
                        out.columns[c].push(&v);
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
                        let mut col = std::mem::replace(&mut out.columns[c], Column::empty(dt));
                        if col.is_empty()
                            && let Some(d) = &dict
                        {
                            col = d.column(r.len());
                        }
                        let res = self.folded(i, c, vc, r.clone(), |fused| match &dict {
                            Some(d) => vc.decode_codes(r.clone(), d, &mut col, fused),
                            None => vc.decode_range(r.clone(), &mut col, fused),
                        });
                        out.columns[c] = col;
                        res?;
                        self.stats.values_decoded += r.len() as u64;
                    } else if 8 * k >= r.len() {
                        // Step 2, dense enough in the range (so never for `k = 0`): decoded
                        // over it, the kept rows taken.
                        let col = self.decode_over(i, c, vc, &r)?;
                        let picked = col.gather(&at_range);
                        adopt_dict(&mut out.columns[c], &picked);
                        out.columns[c].append(&picked, 0..picked.len());
                    } else {
                        // Step 2, sparse: gathered at the kept rows.
                        let kept_puts: Vec<u32> = kept.iter().map(|x| cands.put(*x)).collect();
                        let dict = self.dict(i, c, vc, kept_puts.len())?;
                        if out.columns[c].is_empty()
                            && let Some(d) = &dict
                        {
                            out.columns[c] = d.column(k);
                        }
                        match &dict {
                            Some(d) => vc.gather_codes(&kept_puts, d, &mut out.columns[c]),
                            None => vc.gather(&kept_puts, &mut out.columns[c]),
                        }
                        .map_err(|reason| self.corrupt_in(i, &reason))?;
                        self.stats.values_decoded += k as u64;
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
        self.folded(i, k, vc, r.clone(), |fused| match &dict {
            Some(d) => vc.decode_codes(r.clone(), d, &mut col, fused),
            None => vc.decode_range(r.clone(), &mut col, fused),
        })?;
        self.stats.values_decoded += r.len() as u64;
        Ok(col)
    }

    /// Runs `read` (a `decode_range`, `select` or `select_i64` of the contiguous puts `r` of scan
    /// slot `k`'s chunk `vc` in source `i`'s loaded group) with the slot's fused check, and
    /// completes the check at the chunk's end: `finish` with the directory's zone
    /// (`values_checked_fused`), or for a cached chunk `values_checked_cached` (item A6b).
    fn folded<T>(
        &mut self,
        i: usize,
        k: usize,
        vc: &ValueChunk,
        r: std::ops::Range<usize>,
        read: impl FnOnce(Option<&mut FusedCheck>) -> std::result::Result<T, String>,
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
            Err(reason) => {
                *self.fold_mut(i, k) = fold;
                return Err(self.corrupt_in(i, &reason));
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
    fn flush(&mut self, i: usize, out: &mut Out) -> Result<()> {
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
        for k in 0..self.columns {
            if let SlotRead::Chunk(chunk) = self.slot(i, k)? {
                let vc = chunk.slot();
                let mut col = Column::with_capacity(vc.spec().data_type, puts.len());
                vc.gather(&puts, &mut col)
                    .map_err(|r| self.corrupt_in(i, &r))?;
                self.stats.values_decoded += puts.len() as u64;
                for (x, (row, _)) in pending.iter().enumerate() {
                    out.columns[k].set_from(*row as usize, &col, x);
                }
            }
        }
        Ok(())
    }

    // ----- the paths ------------------------------------------------------------------

    /// Step 5: merges sequence `s` across every source holding it. Returns the units (1).
    fn merge(&mut self, s: u64, out: &mut Out) -> Result<()> {
        let mut best: Option<(Timestamp, Winner)> = None;
        for i in 0..self.sources.len() {
            if self.head(i)? != Some(s) {
                continue;
            }
            if let Some((t, w)) = self.consume(i, s, best.as_ref().map(|(t, _)| *t), out)? {
                best = Some((t, w));
            }
        }
        self.stats.scan.rows_merged += 1;
        self.stats.scan.rows_examined += 1;
        let Some((_, winner)) = best else {
            return Ok(());
        };
        self.emit_winner(winner, s, out)
    }

    /// Consumes source `i`'s entries of `s`, returning its newest entry `≤ T` if it is newer
    /// than `newer_than`.
    fn consume(
        &mut self,
        i: usize,
        s: u64,
        newer_than: Option<Timestamp>,
        out: &mut Out,
    ) -> Result<Option<(Timestamp, Winner)>> {
        // Called on each entry of `s` until a winner is found, so on this source's newest
        // entry `≤ T` among them.
        let better = |t: Timestamp, ts: Timestamp| {
            debug_assert_no_tie(s, t, ts, newer_than);
            t <= ts && newer_than.is_none_or(|b| t > b)
        };
        match &mut self.sources[i] {
            Source::Mem(m) => {
                let mut found = None;
                while let Some((q, t, e)) = m.current {
                    if q != s {
                        break;
                    }
                    if found.is_none() && better(t, self.ts) {
                        found = Some((t, e));
                    }
                    m.current = m.cursor.next();
                }
                let Some((t, e)) = found else {
                    return Ok(None);
                };
                let w = match e {
                    None => Winner::Hidden,
                    Some(e) => {
                        let width = m.root.schema.types().len();
                        self.stats.values_decoded += self.slots.len() as u64;
                        self.stats.scan.mem_values += self.slots.len() as u64;
                        Winner::Values(
                            self.slots
                                .iter()
                                .zip(&self.reads)
                                .map(|(c, (dropped, d))| {
                                    if *dropped {
                                        Value::Null
                                    } else if *c < width {
                                        m.root.value_of(*c, e)
                                    } else {
                                        d.clone()
                                    }
                                })
                                .collect(),
                        )
                    }
                };
                Ok(Some((t, w)))
            }
            Source::Entries(_) => {
                let mut found = None;
                loop {
                    let Source::Entries(e) = &mut self.sources[i] else {
                        unreachable!()
                    };
                    let Some(seqs) = e.current_seqs() else {
                        break;
                    };
                    if seqs[e.pos] != s {
                        break;
                    }
                    let t = match e.current.as_ref().expect("checked above") {
                        EntriesCurrent::Cached(_, block) => block.ts(e.pos),
                        EntriesCurrent::Span(_) => e.scratch.ts(e.pos),
                    };
                    if found.is_none() && better(t, self.ts) {
                        let w = match e.current.as_ref().expect("checked above") {
                            EntriesCurrent::Cached(_, block) => {
                                if block.is_put(e.pos) {
                                    let values = block
                                        .value_columns(e.pos, &self.slots)
                                        .map_err(|r| {
                                            e.runs[e.run]
                                                .corrupt_block(e.block.saturating_sub(1), r)
                                        })?
                                        .expect("a put of the row tree");
                                    self.stats.values_decoded += self.slots.len() as u64;
                                    self.stats.scan.values_boxed += self.slots.len() as u64;
                                    Winner::Values(
                                        values
                                            .into_iter()
                                            .zip(&self.reads)
                                            .map(|(v, (dropped, d))| {
                                                if *dropped {
                                                    Value::Null
                                                } else {
                                                    v.unwrap_or_else(|| d.clone())
                                                }
                                            })
                                            .collect(),
                                    )
                                } else {
                                    Winner::Hidden
                                }
                            }
                            EntriesCurrent::Span(range) => {
                                if let Some(raw) =
                                    e.scratch.put_bytes(&e.span[range.clone()], e.pos)
                                {
                                    let mut r = rizzdb_log::codec::Reader::new(raw);
                                    let values = rizzdb_log::codec::get_walked_row_slots(
                                        &mut r,
                                        &self.slots,
                                    )
                                    .map_err(|reason| {
                                        e.runs[e.run]
                                            .corrupt_block(e.block.saturating_sub(1), reason)
                                    })?;
                                    e.runs[e.run].count_entry_values_decoded(1);
                                    self.stats.values_decoded += self.slots.len() as u64;
                                    self.stats.scan.values_boxed += self.slots.len() as u64;
                                    Winner::Values(
                                        values
                                            .into_iter()
                                            .zip(&self.reads)
                                            .map(|(v, (dropped, d))| {
                                                if *dropped {
                                                    Value::Null
                                                } else {
                                                    v.unwrap_or_else(|| d.clone())
                                                }
                                            })
                                            .collect(),
                                    )
                                } else {
                                    Winner::Hidden
                                }
                            }
                        };
                        found = Some((t, w));
                    }
                    e.pos += 1;
                    self.fill_entries(i)?;
                }
                Ok(found)
            }
            Source::Groups(_) => self.consume_group(i, s, newer_than, out),
        }
    }

    /// [`LsmColumnScan::consume`] of a format-2 source, across a continuation: the group is
    /// loaded at its boundary; on reaching the end of a `continued` group the source moves
    /// into the next group, capturing a winner found in the group it leaves.
    fn consume_group(
        &mut self,
        i: usize,
        s: u64,
        newer_than: Option<Timestamp>,
        out: &mut Out,
    ) -> Result<Option<(Timestamp, Winner)>> {
        let mut found: Option<(Timestamp, Winner)> = None;
        loop {
            let at_boundary = matches!(&self.sources[i], Source::Groups(g) if g.loaded.is_none());
            if at_boundary {
                self.load(i)?;
            }
            let (n, continued, excluded) = {
                let Source::Groups(g) = &self.sources[i] else {
                    unreachable!()
                };
                let m = g.loaded.as_ref().expect("loaded").meta();
                (m.entries as usize, m.continued, self.excludes(m))
            };
            loop {
                let pos = match &self.sources[i] {
                    Source::Groups(g) => g.pos,
                    _ => unreachable!(),
                };
                if pos >= n || self.seq(i, pos)? != s {
                    break;
                }
                if found.is_none() {
                    let (t, put) = self.entry(i, pos)?;
                    debug_assert_no_tie(s, t, self.ts, newer_than);
                    if t <= self.ts && newer_than.is_none_or(|b| t > b) {
                        let w = match put {
                            None => Winner::Hidden,
                            Some(_) if excluded => {
                                // A put the zone excludes: not decoded.
                                self.stats.values_skipped += self.slots.len() as u64;
                                Winner::Hidden
                            }
                            Some(j) => Winner::Group { src: i, put: j },
                        };
                        found = Some((t, w));
                    }
                }
                if let Source::Groups(g) = &mut self.sources[i] {
                    g.pos += 1;
                }
            }
            let pos = match &self.sources[i] {
                Source::Groups(g) => g.pos,
                _ => unreachable!(),
            };
            // A continued sequence goes on in the next group (R2-M3): capture a winner of this
            // group, then leave it.
            if pos >= n && continued {
                found = match found.take() {
                    Some((t, Winner::Group { src, put })) => {
                        Some((t, Winner::Captured(self.capture(src, put)?)))
                    }
                    // A tombstone or an excluded put stays the source's decision.
                    other => other,
                };
                // Earlier merge winners of the group are gathered before it is left.
                self.flush(i, out)?;
                let Source::Groups(g) = &mut self.sources[i] else {
                    unreachable!()
                };
                self.stats.scan.fused_abandoned += g.next_group();
                if g.head()? == Some(s) {
                    continue;
                }
            }
            return Ok(found);
        }
    }

    /// Put `put` of source `i`'s loaded group as one-row typed columns per scan slot (a
    /// continued sequence's winner in a group the source leaves before the decision).
    fn capture(&mut self, i: usize, put: u32) -> Result<Vec<Column>> {
        let mut cols = Vec::with_capacity(self.slots.len());
        for k in 0..self.slots.len() {
            let t = self.types[self.slots[k]];
            let mut col = Column::with_capacity(t, 1);
            match self.slot(i, k)? {
                SlotRead::Constant(v) => col.push(&v),
                SlotRead::Chunk(chunk) => {
                    chunk
                        .slot()
                        .gather(&[put], &mut col)
                        .map_err(|r| self.corrupt_in(i, &r))?;
                    self.stats.values_decoded += 1;
                }
            }
            cols.push(col);
        }
        Ok(cols)
    }

    /// Emits the merge's winner of `s` if it passes the filter.
    fn emit_winner(&mut self, winner: Winner, s: u64, out: &mut Out) -> Result<()> {
        match winner {
            Winner::Hidden => Ok(()),
            Winner::Values(values) => {
                for (k, range) in self.filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !range.matches(&values[*k]) {
                        return Ok(());
                    }
                }
                for (k, tf) in self.text_filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !tf.matches(&values[*k]) {
                        return Ok(());
                    }
                }
                out.row_ids.push(row_id(s));
                self.stats.scan.rows_emitted += 1;
                for (col, v) in out.columns.iter_mut().zip(&values) {
                    col.push(v);
                }
                Ok(())
            }
            Winner::Captured(cols) => {
                for (k, range) in self.filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !range.matches(&cols[*k].get(0)) {
                        return Ok(());
                    }
                }
                for (k, tf) in self.text_filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !tf.matches(&cols[*k].get(0)) {
                        return Ok(());
                    }
                }
                out.row_ids.push(row_id(s));
                self.stats.scan.rows_emitted += 1;
                for (o, col) in out.columns.iter_mut().zip(&cols) {
                    o.push_from(col, 0);
                }
                Ok(())
            }
            Winner::Group { src, put } => {
                for (k, range) in self.filters.clone().iter() {
                    let k = *k;
                    let pass = match self.slot(src, k)? {
                        SlotRead::Constant(v) => range.matches(&v),
                        SlotRead::Chunk(chunk) => {
                            let vc = chunk.slot();
                            let mut sel = Vec::new();
                            self.stats.values_decoded += 1;
                            let p = put as usize;
                            self.stats.scan.filter_evaluations += vc
                                .select(range, p..p + 1, &mut sel, None)
                                .map_err(|r| self.corrupt_in(src, &r))?;
                            !sel.is_empty()
                        }
                    };
                    if !pass {
                        return Ok(());
                    }
                }
                for (k, tf) in self.text_filters.clone().iter() {
                    let k = *k;
                    let pass = match self.slot(src, k)? {
                        SlotRead::Constant(v) => {
                            self.stats.scan.filter_evaluations += 1;
                            tf.matches(&v)
                        }
                        SlotRead::Chunk(chunk) => {
                            let vc = chunk.slot();
                            let mut sel = Vec::new();
                            self.stats.values_decoded += 1;
                            self.stats.scan.filter_evaluations += vc
                                .select_text_candidates(&[put], tf, &mut sel, None)
                                .map_err(|r| self.corrupt_in(src, &r))?;
                            !sel.is_empty()
                        }
                    };
                    if !pass {
                        return Ok(());
                    }
                }
                let row = u32::try_from(out.row_ids.len()).expect("a chunk's rows fit u32");
                out.row_ids.push(row_id(s));
                self.stats.scan.rows_emitted += 1;
                // Reserve the row: constants now, chunk slots at the flush.
                for k in 0..self.columns {
                    match self.slot(src, k)? {
                        SlotRead::Constant(v) => out.columns[k].push(&v),
                        SlotRead::Chunk(_) => out.columns[k].push(&Value::Null),
                    }
                }
                let Source::Groups(g) = &mut self.sources[src] else {
                    unreachable!()
                };
                g.loaded
                    .as_mut()
                    .expect("the winner's group is loaded")
                    .pending
                    .push((row, put));
                Ok(())
            }
        }
    }

    /// Step 3: whether source `i`, at a boundary, skips its next group whole (isolated below
    /// `b`, no continuation, the filter excluded). Counts the skip.
    fn try_skip(&mut self, i: usize, b: u64) -> Result<bool> {
        let Source::Groups(g) = &self.sources[i] else {
            return Ok(false);
        };
        let h = g.runs[g.run].clone();
        let gi = g.g;
        let meta = &h.groups()[gi];
        // A `continues` group is never at its boundary: the merge of the previous group's
        // continued last sequence crosses into it and loads it.
        debug_assert!(!meta.continues, "a continues group at its boundary");
        if meta.last_seq >= b || meta.continued || !self.excludes(meta) {
            return Ok(false);
        }
        #[cfg(debug_assertions)]
        self.check_skipped(&h, gi)?;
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
    /// counters, finding M8).
    #[cfg(debug_assertions)]
    fn check_skipped(&self, h: &RunHandle, g: usize) -> Result<()> {
        let meta = &h.groups()[g];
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
                .map_err(|r| corrupt(h, g, &r))?;
            for j in 0..col.len() {
                assert!(
                    !range.matches(&col.get(j)),
                    "a skipped group of {} holds a matching value",
                    h.name()
                );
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
                .map_err(|r| corrupt(h, g, &r))?;
            for j in 0..col.len() {
                assert!(
                    !tf.matches(&col.get(j)),
                    "a skipped group of {} holds a matching text value",
                    h.name()
                );
            }
        }
        Ok(())
    }

    /// Step 4: source `i` is in its loaded group at `s` (not continued), every other head at or
    /// above `b`; examines the slice `[p, q)` within `units` sequences. Returns the sequences
    /// examined and the last one.
    fn slice(&mut self, i: usize, b: u64, units: usize, out: &mut Out) -> Result<(usize, u64)> {
        let (p, meta) = {
            let Source::Groups(g) = &self.sources[i] else {
                unreachable!()
            };
            let l = g.loaded.as_ref().expect("loaded");
            (g.pos, (l.run.clone(), l.g))
        };
        let meta = &meta.0.groups()[meta.1];
        let n = meta.entries as usize;
        let mut q = self.position(i, p, b)?.min(n);
        if meta.continued {
            // The last sequence is resolved by the merge across the boundary.
            let last_start = self.last_start(i)?;
            q = q.min(last_start);
        }
        // At most `units` sequences. A clean group holds one entry per sequence, so its slice
        // is counted without walking it (item A10b: the walk cost a sequence read a row).
        let (q, distinct, last) = if meta.clean {
            // No `p + units`: `units` is `max - examined`, up to `usize::MAX` (review of A10b).
            let q = p + units.min(q.saturating_sub(p));
            debug_assert!(
                q > p,
                "a slice holds a sequence: p {p} q {q} b {b} {meta:?}"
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
                "a slice holds a sequence: p {p} q {end} b {b} units {units} {meta:?}"
            );
            (end, seqs.len(), *seqs.last().expect("a sequence"))
        };
        if self.excludes(meta) {
            // Excluded slice (finding L1): nothing emitted, no further chunk read.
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
    fn continued_head(&self, i: usize, s: u64) -> bool {
        let Source::Groups(g) = &self.sources[i] else {
            return false;
        };
        let Some(h) = g.handle() else {
            return false;
        };
        match &g.loaded {
            // At the boundary the head is the group's first sequence: continued if it is also
            // its last and the group is continued.
            None => {
                let m = &h.groups()[g.g];
                debug_assert!(!m.continues, "a continues group at its boundary");
                m.continued && m.first_seq == m.last_seq
            }
            Some(l) => {
                debug_assert!(
                    !(l.meta().continues && s == l.meta().first_seq),
                    "a continues group's first sequence as a head"
                );
                l.meta().continued && s == l.meta().last_seq
            }
        }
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
        (Some((lo, hi)), ColumnVec::Int64(v)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| *ok && lo <= *x && *x <= hi)
            .collect(),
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

/// What a scan slot reads in a group: its chunk, or a constant (Phase 16).
enum SlotRead {
    Chunk(Arc<CheckedChunk>),
    Constant(Value),
}

impl ColumnChunks for LsmColumnScan {
    fn next_chunk(&mut self, max: usize) -> Result<ScanChunk> {
        // A chunk of no sequences would never end the scan.
        check_chunk_max(max)?;
        let cap = max.min(8_192);
        let mut out = Out {
            row_ids: Vec::with_capacity(cap),
            // Item A10b: sized for the chunk once (at most `max` rows are emitted), not grown.
            columns: self.slots[..self.columns]
                .iter()
                .enumerate()
                .map(|(k, c)| match &self.entries_dicts[k] {
                    EntriesTextDict::Active(dict, lookup) => Column::typed(
                        DataType::Text,
                        ColumnVec::Dict(rizzdb_core::Dict::with_lookup(
                            dict.clone(),
                            lookup.clone(),
                            cap,
                        )),
                        Vec::with_capacity(cap),
                    ),
                    EntriesTextDict::Off => Column::with_capacity(self.types[*c], cap),
                })
                .collect(),
        };
        let mut examined = 0;
        let mut more = true;
        let mut last = None;
        let single_entries =
            self.sources.len() == 1 && matches!(self.sources[0], Source::Entries(_));
        while examined < max {
            if single_entries {
                let Some(s) = self.head(0)? else {
                    more = false;
                    break;
                };
                let (units, through) = self.entries_run(0, u64::MAX, max - examined, &mut out)?;
                if units > 0 {
                    examined += units;
                    last = through;
                    continue;
                }
                self.merge(s, &mut out)?;
                examined += 1;
                last = Some(s);
                continue;
            }
            self.settle(&mut out)?;
            // Step 1: the smallest head and its holders.
            let mut heads = Vec::with_capacity(self.sources.len());
            for i in 0..self.sources.len() {
                heads.push(self.head(i)?);
            }
            let Some(s) = heads.iter().flatten().copied().min() else {
                more = false;
                break;
            };
            let holders: Vec<usize> = (0..heads.len()).filter(|i| heads[*i] == Some(s)).collect();
            let i = holders[0];
            let format2 = matches!(self.sources[i], Source::Groups(_));
            // A block of entries alone below the other heads: its rows in one run.
            if holders.len() == 1 && matches!(self.sources[i], Source::Entries(_)) {
                let below = (0..heads.len())
                    .filter(|j| *j != i)
                    .filter_map(|j| heads[j])
                    .min()
                    .unwrap_or(u64::MAX);
                let (units, through) = self.entries_run(i, below, max - examined, &mut out)?;
                if units > 0 {
                    examined += units;
                    last = through;
                    continue;
                }
            }
            if holders.len() > 1 || !format2 || self.continued_head(i, s) {
                self.merge(s, &mut out)?;
                examined += 1;
                last = Some(s);
                continue;
            }
            // Step 2: `b`, the smallest other head.
            let b = (0..heads.len())
                .filter(|j| *j != i)
                .filter_map(|j| heads[j])
                .min()
                .unwrap_or(u64::MAX);
            // Step 3: a boundary group isolated below `b`.
            let at_boundary = matches!(&self.sources[i], Source::Groups(g) if g.loaded.is_none());
            if at_boundary {
                let meta_last = match &self.sources[i] {
                    Source::Groups(g) => g.runs[g.run].groups()[g.g].last_seq,
                    _ => unreachable!(),
                };
                if self.try_skip(i, b)? {
                    examined += 1;
                    last = Some(meta_last);
                    continue;
                }
                // A chunk of dictionary codes ends before the next group, whose dictionary
                // is another: its values would be added string by string (a chunk examines
                // at most `max` rows, so it rarely holds more than one group's end).
                if !out.row_ids.is_empty()
                    && out
                        .columns
                        .iter()
                        .any(|c| matches!(c.data(), ColumnVec::Dict(_)))
                {
                    break;
                }
                self.load(i)?;
            }
            // Step 4: the slice below `b`.
            let (units, through) = self.slice(i, b, max - examined, &mut out)?;
            examined += units;
            last = Some(through);
        }
        // Every pending winner is gathered before the chunk is returned.
        for i in 0..self.sources.len() {
            self.flush(i, &mut out)?;
        }
        for (k, state) in self.entries_dicts.iter_mut().enumerate() {
            if !matches!(state, EntriesTextDict::Active(..)) {
                continue;
            }
            if out.columns[k].materialize_dict_if_over(MAX_ROW_SCAN_DICT) {
                *state = EntriesTextDict::Off;
                continue;
            }
            if let ColumnVec::Dict(d) = out.columns[k].data()
                && !d.extra().is_empty()
            {
                let mut merged: Vec<Arc<str>> = Vec::with_capacity(d.code_count());
                merged.extend(d.dict.iter().cloned());
                merged.extend(d.extra().iter().cloned());
                merged.sort_unstable();
                let lookup = (merged.len() > 16).then(|| rizzdb_core::Dict::build_lookup(&merged));
                *state = EntriesTextDict::Active(Arc::from(merged), lookup);
            }
        }
        Ok(ScanChunk {
            batch: Batch {
                row_ids: out.row_ids,
                columns: out.columns,
            },
            // The last sequence examined or skipped: a valid overlay point (the amended
            // `ChunkedRead` contract).
            examined_through: last.map(row_id),
            more,
        })
    }
}

impl Drop for LsmColumnScan {
    fn drop(&mut self) {
        // A scan dropped inside a group: its live checks are abandoned (R3-M2).
        for s in &self.sources {
            if let Source::Groups(g) = s
                && let Some(l) = &g.loaded
            {
                self.stats.scan.fused_abandoned += l.abandoned();
            }
        }
        self.stats.scan.values_decoded = self.stats.values_decoded;
        self.stats.scan.values_skipped = self.stats.values_skipped;
        (self.sink)(self.stats);
    }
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
