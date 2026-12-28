//! The columnar scan of an LSM table over run format 2 (ADR-0034 decisions 6–7). Sources: each
//! memtable, each level-0 run, one per deeper level. Each `next_chunk` takes the smallest head
//! `s` of source `S` and decides it by one of four paths, each counted:
//!
//! - **merge**: several sources hold `s`, `S` is a memtable or an entries run, or `s` is a
//!   continued sequence of `S`. The newest entry `≤ T` across the holders decides (per-entry
//!   merge). A format-2 winner reserves its output position (a placeholder) and is gathered into
//!   it, one `gather` per (source, group), when the source leaves the group or at the chunk's
//!   end: no `Value` is built for a run cell.
//! - **skip**: `S` is at a group boundary, its next group `g` lies below every other head and
//!   has no continuation flag, and `g`'s zone (or a constant slot) excludes the filter: `g` is
//!   passed whole, no chunk read, one unit.
//! - **excluded slice**: a slice `[p, q)` of `S`'s group below every other head, whose zone
//!   excludes the filter: nothing emitted, no further chunk read.
//! - **bulk**: such a slice of a clean group with `max_ts ≤ T`: every entry is its row's only
//!   version, a visible put; emitted by `select` / `select_i64` / `decode_range` / `gather`.
//! - **local**: such a slice otherwise: per sequence its newest entry `≤ T` decides.
//!
//! Because no other source holds a sequence in `[s, b)` (`b` being the other heads' minimum),
//! the slice paths are equivalent to the per-entry merge. Dense groups (clean, no gaps) read no
//! sequences chunk: positions are `seq − first_seq`. Chunks are read through
//! `RunHandle::chunk_for_scan_read`: the cache peeked and never filled, or, for a scan of
//! columns small against the cache, read through it (`LsmColumnScan::keep_chunks`). The
//! per-entry merging scan is kept as `MergeAllScan` (with `testing`), the test oracle.
//!
//! **Checks.** A chunk read from the file is structurally checked (`chunks_checked_structural`,
//! `crc_bytes`); every value handed out is checked as it is decoded. Each slot chunk of a loaded
//! group carries a `Fold`: a structurally checked chunk's `FusedCheck`, folded by every
//! contiguous `decode_range`, `select` or `select_i64` of it across `next_chunk` calls and
//! finished, with the directory's zone, at the slice that ends the chunk
//! (`values_checked_fused`); a cached (fully checked) chunk's next put, counted in
//! `values_checked_cached` once decoded contiguously to its end. A gather, a local selection or
//! an excluded slice leaves a gap: the next contiguous slice meets it (`FusedCheck` abandons
//! itself), or the group ends with the check incomplete. Either way the check counts once in
//! `fused_abandoned` when the source leaves the group or the scan drops.

mod entries;
mod group;
#[cfg(feature = "testing")]
mod merge_all;

use std::sync::Arc;

#[cfg(feature = "testing")]
use crate::colblock::Zone;
use crate::colblock::{BlockFormat, ColumnSpec};
use crate::memtable::{DeltaCursor, DeltaRoot};
use crate::{RunHandle, Version};
use rizzdb_core::{
    Batch, Column, ColumnVec, DataType, JsonPathFilter, JsonPathProj, Result, RowId, TextFilter,
    Timestamp, Value, ValueRange,
};

#[cfg(feature = "testing")]
pub use merge_all::MergeAllScan;

use entries::{
    ENTRIES_SPAN_FIRST, EntriesCurrent, EntriesSource, EntriesTextDict, MAX_ROW_SCAN_DICT,
    MAX_ROW_SCAN_DICT_BYTES,
};
use group::{GroupSource, SlotRead};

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
    /// Scan counters (`crate::scan_stats`).
    pub scan: crate::scan_stats::ScanStats,
}

#[cfg(feature = "testing")]
thread_local! {
    /// [`select_slices`]'s count.
    static SELECT_SLICES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// **Test only:** the slices whose filter the scans on the calling thread tested in
/// `ValueChunk::select_i64`'s unpack loop (the select path of the filter step), since the
/// thread started.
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

/// What a scan reads: the sources of one published root, and what keeps its runs. The sources
/// must be one root's, so that the scan reads one snapshot (README invariant 1). What the type
/// enforces: its fields are private, so no struct literal builds one outside `colscan` (and its
/// `merge_all` child), and [`ColumnScanInput::new`], the only constructor, holds the root it
/// hands to the caller's closure. What it does not check: that the closure reads the sources
/// only from that root (a closure that read another root's memtables or version would build a
/// torn input); that is the caller's obligation.
///
/// The order of the sources decides nothing on a tie, because one root has none: no two of its
/// sources hold an entry of one sequence at one timestamp. A flush removes the frozen memtable
/// and adds its run in one root swap; a compaction's inputs and outputs never share a version;
/// replay starts above the installed `freeze_ts`. Debug builds assert it in the merge.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct ColumnScanInput {
    /// Held for the scan's life: the runs are not retired while the scan reads them (README
    /// invariant 6). The first field of the scan too, so it drops before the sources.
    hold: Box<dyn Send>,
    /// The memtables' row roots: the active memtable, then the frozen ones, newest first.
    mems: Vec<DeltaRoot>,
    /// The version whose row runs the scan reads.
    version: Arc<Version>,
    /// Optional out-of-row [`rizzdb_core::BlobReader`] (`ADR-0089`).
    blobs: Option<Arc<dyn rizzdb_core::BlobReader>>,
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
            blobs: None,
        }
    }

    /// Attaches an out-of-row [`rizzdb_core::BlobReader`] (`ADR-0089`).
    #[must_use]
    pub fn with_blobs(mut self, blobs: Arc<dyn rizzdb_core::BlobReader>) -> Self {
        self.blobs = Some(blobs);
        self
    }
}

/// No second source offers sequence `s` at the timestamp `chosen` an earlier source won with
/// (`t` is a candidate entry's, `ts` the scan's). A published root never holds two such entries
/// (see [`ColumnScanInput`]), so the merge's choice on a tie is free; a debug build asserts it.
fn debug_assert_no_tie(s: u64, t: Timestamp, ts: Timestamp, chosen: Option<Timestamp>) {
    debug_assert!(
        !(t <= ts && chosen == Some(t)),
        "engine bug: two scan sources offer sequence {s} at {t:?}"
    );
}

/// One chunk of a column scan: what the engine's `ChunkedRead` returns, with the rows as a batch.
pub struct ScanChunk {
    /// The visible rows among the examined units that pass the filter.
    pub batch: Batch,
    /// The last sequence examined or skipped (the stream's overlay point; the `ChunkedRead`
    /// contract).
    pub examined_through: Option<RowId>,
    /// Rows may follow.
    pub more: bool,
}

/// A column scan read in chunks: the engine's `ChunkedRead` contract, with the rows as a batch.
pub trait ColumnChunks {
    /// Examines at most `max` units and returns the visible rows among them that pass the
    /// filter (the engine's `ChunkedRead::next_chunk`).
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0`; `Io`, `StorageCorrupted`.
    fn next_chunk(&mut self, max: usize) -> Result<ScanChunk>;

    /// Like [`ColumnChunks::next_chunk`], additionally stopping the chunk once emitted values
    /// reach about `byte_limit` bytes (clamped to the scan's internal ceiling) so budgeted scans
    /// yield chunks that fit inside a tight statement memory pool (`ADR-0067`, `ADR-0089`).
    ///
    /// # Errors
    ///
    /// As [`ColumnChunks::next_chunk`].
    fn next_chunk_bounded(&mut self, max: usize, byte_limit: usize) -> Result<ScanChunk> {
        let _ = byte_limit;
        self.next_chunk(max)
    }
}

/// `Unsupported` for `max == 0` (a chunk of no items would claim the end of the table). The
/// scan's copy of the engine's `check_chunk_max`.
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

// ---------------------------------------------------------------------------------------------
// The scan

/// The LSM's table-columns scan (`Projection::Columns` over the whole table): the rows of one
/// root visible at the scan's timestamp, the newest version at or below it deciding (README
/// invariant 1; the module documentation).
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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
    /// Typed JSON path range predicates, evaluated on shredded subcolumns when available.
    json_filters: Arc<[(usize, JsonPathFilter)]>,
    /// Extra projected JSON subcolumns appended after `0..columns` in each output `Batch`.
    json_projs: Arc<[(usize, JsonPathProj)]>,
    /// Per entry of `slots`: whether the reader drops it (reads `Null`), and its default (what a
    /// group without the slot reads).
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
    blobs: Option<Arc<dyn rizzdb_core::BlobReader>>,
    stats: ColumnScanStats,
    sink: Box<dyn Fn(ColumnScanStats) + Send>,
}

// Compile-time check that the scans are `Send`.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<LsmColumnScan>();
    #[cfg(feature = "testing")]
    assert_send::<MergeAllScan>();
};

/// The output of one `next_chunk`.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct Out {
    row_ids: Vec<RowId>,
    columns: Vec<Column>,
    /// About the bytes of the values emitted so far; a chunk ends once it reaches
    /// `byte_limit` (at most [`CHUNK_BYTES`]).
    bytes: usize,
    byte_limit: usize,
}

/// About the bytes of values a chunk holds before it ends, however few rows that is: wide rows
/// cannot make one chunk the whole table (ADR-0067).
const CHUNK_BYTES: usize = 4 << 20;

impl Out {
    /// Whether the chunk holds `byte_limit` (at most [`CHUNK_BYTES`]).
    fn full(&self) -> bool {
        self.bytes >= self.byte_limit
    }

    /// Counts the values of one emitted row.
    fn count_values<'v>(&mut self, values: impl IntoIterator<Item = &'v Value>) {
        let bytes: usize = values.into_iter().map(value_heap_bytes).sum();
        self.bytes = self.bytes.saturating_add(bytes + 16);
    }
}

/// About the bytes of the rows `from..` of `columns`: their variable-length payloads and 16 per
/// row, as [`Out::count_values`] counts (dictionary codes: the dictionary is bounded apart).
fn appended_bytes(columns: &[Column], from: usize) -> usize {
    let mut bytes = 0usize;
    let mut rows = 0;
    for col in columns {
        let heap: usize = match col.data() {
            ColumnVec::Text(v) => v.get(from..).unwrap_or(&[]).iter().map(|s| s.len()).sum(),
            ColumnVec::Json(v) => v
                .get(from..)
                .unwrap_or(&[])
                .iter()
                .map(|j| j.as_str().len())
                .sum(),
            ColumnVec::Bytes(v) => v.get(from..).unwrap_or(&[]).iter().map(|b| b.len()).sum(),
            ColumnVec::Array(v) => v
                .get(from..)
                .unwrap_or(&[])
                .iter()
                .map(|a| a.byte_len())
                .sum(),
            ColumnVec::Int16(_)
            | ColumnVec::Int32(_)
            | ColumnVec::Int64(_)
            | ColumnVec::Int128(_)
            | ColumnVec::Float32(_)
            | ColumnVec::Float64(_)
            | ColumnVec::Bool(_)
            | ColumnVec::Dict(_) => 0,
        };
        bytes = bytes.saturating_add(heap);
        rows = rows.max(col.len().saturating_sub(from));
    }
    bytes.saturating_add(rows * 16)
}

/// About the heap bytes of `v` (its inline size not counted).
fn value_heap_bytes(v: &Value) -> usize {
    if v.heap_bytes() > 0 {
        v.evolved_default_bytes()
    } else {
        0
    }
}

/// A sequence's deciding entry in one source (the merge).
// mem-bounded: O(batch/schema) single-row or batch merge winner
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
        Self::new_with_json(
            input,
            ts,
            format,
            def,
            columns,
            filters,
            text_filters,
            Vec::new(),
            Vec::new(),
            sink,
        )
    }

    /// Like [`LsmColumnScan::new_filtered`], additionally evaluating typed JSON path filters and
    /// projecting typed JSON subcolumns directly from `Encoding::JsonShredded` chunks (ADR-0049).
    ///
    /// # Errors
    ///
    /// A read error of a first entries block.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_json(
        input: ColumnScanInput,
        ts: Timestamp,
        format: &BlockFormat,
        def: &rizzdb_core::TableDef,
        columns: &[usize],
        filters: Vec<(usize, ValueRange)>,
        text_filters: Vec<(usize, TextFilter)>,
        json_filters: Vec<(usize, JsonPathFilter)>,
        json_projs: Vec<(usize, JsonPathProj)>,
        sink: Box<dyn Fn(ColumnScanStats) + Send>,
    ) -> Result<Self> {
        let types: Vec<DataType> = def.columns.iter().map(|c| c.data_type).collect();
        let mut slots = columns.to_vec();
        let mut filters: Vec<(usize, ValueRange)> = filters
            .into_iter()
            .map(|(c, r)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, r)
            })
            .collect();
        // Evaluate point-equality filters (`col = lit`) before open/range filters (`ts >= lit`)
        // so selective equalities prune groups before wide range columns are read.
        filters.sort_by_key(|(_, r)| {
            !matches!(
                (&r.lower, &r.upper),
                (std::ops::Bound::Included(a), std::ops::Bound::Included(b)) if a == b
            )
        });
        let filters: Arc<[(usize, ValueRange)]> = filters.into();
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
        let json_filters: Arc<[(usize, JsonPathFilter)]> = json_filters
            .into_iter()
            .map(|(c, f)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, f)
            })
            .collect();
        let json_projs: Arc<[(usize, JsonPathProj)]> = json_projs
            .into_iter()
            .map(|(c, p)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, p)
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
            blobs,
        } = input;
        let blobs = blobs.or_else(|| {
            version
                .rows()
                .runs()
                .find_map(|(_, r)| r.blob_reader().cloned())
        });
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
        let entries_count = if specs.is_none() {
            run_sources.len().max(1)
        } else {
            1
        };
        let span_cap = ((2 << 20) / entries_count).clamp(ENTRIES_SPAN_FIRST, entries::ENTRIES_SPAN);
        for runs in run_sources {
            if specs.is_some() {
                debug_assert!(
                    runs.iter().all(|r| r.is_grouped()),
                    "a column-primary table's row runs are format 2"
                );
                stats.scan.groups_total += runs.iter().map(|r| r.group_count() as u64).sum::<u64>();
                sources.push(Source::Groups(GroupSource {
                    runs,
                    run: 0,
                    g: 0,
                    dir: None,
                    loaded: None,
                    pos: 0,
                    hinted: (0, 0),
                    last_dicts: Vec::new(),
                    keep: false,
                    cluster_prefetch: rizzdb_core::FxMap::new(),
                    prefetch_cluster_end: 0,
                    prefetch_bytes: 0,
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
                    span_cap,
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
                    EntriesTextDict::Active {
                        dict: Arc::from([]),
                        lookup: None,
                        pending: Vec::new(),
                    }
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
            json_filters,
            json_projs,
            reads,
            entries_wanted,
            entries_dropped_out,
            entries_filter_order,
            entries_missing: Vec::new(),
            entries_dicts,
            sources,
            blobs,
            stats,
            sink,
        };
        // The table's entry runs against the cache, once for the scan. Use the larger of on-disk
        // bytes and estimated uncompressed block bytes so highly compressible LZ4 full-table scans
        // do not flood the block cache with decoded rows.
        let table_bytes: u64 = scan
            .sources
            .iter()
            .filter_map(|s| match s {
                Source::Entries(e) => Some(
                    e.runs
                        .iter()
                        .map(|r| {
                            r.data_bytes()
                                .max((r.block_count() as u64).saturating_mul(16 << 10))
                        })
                        .sum::<u64>(),
                ),
                _ => None,
            })
            .sum();
        for s in &mut scan.sources {
            if let Source::Entries(e) = s {
                e.keep = e.runs.first().is_some_and(|r| r.scan_keeps(table_bytes));
            }
        }
        let keep = scan.keep_chunks()?;
        for s in &mut scan.sources {
            if let Source::Groups(g) = s {
                g.keep = keep;
            }
        }
        Ok(scan)
    }

    /// Per-entry merging scan of the same read (the oracle; `#[doc(hidden)]` in spirit).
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

    // ----- heads ----------------------------------------------------------------------

    /// Source `i`'s head sequence, `None` at its end.
    fn head(&mut self, i: usize) -> Result<Option<u64>> {
        Ok(match &mut self.sources[i] {
            Source::Mem(m) => m.current.map(|(s, _, _)| s),
            Source::Entries(e) => return e.head_seq(),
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
                        let mut vals = Vec::with_capacity(self.slots.len());
                        for (c, (dropped, d)) in self.slots.iter().zip(&self.reads) {
                            if *dropped {
                                vals.push(Value::Null);
                            } else if *c < width {
                                vals.push(m.root.value_of_with_blobs(
                                    *c,
                                    e,
                                    self.blobs.as_deref(),
                                )?);
                            } else {
                                vals.push(d.clone());
                            }
                        }
                        Winner::Values(vals)
                    }
                };
                Ok(Some((t, w)))
            }
            Source::Entries(_) => {
                let mut found = None;
                loop {
                    let need_load = {
                        let Source::Entries(e) = &self.sources[i] else {
                            unreachable!()
                        };
                        if e.current.is_none() {
                            if e.head_seq()? != Some(s) {
                                break;
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if need_load {
                        self.fill_entries(i)?;
                    }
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
                                        .value_columns_with_blobs(
                                            e.pos,
                                            &self.slots,
                                            self.blobs.as_deref(),
                                        )
                                        .map_err(|r| {
                                            e.runs[e.run]
                                                .decode_err_block(e.block.saturating_sub(1), r)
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
                                    let values =
                                        rizzdb_log::codec::get_walked_row_slots_with_blobs(
                                            &mut r,
                                            &self.slots,
                                            self.blobs.as_deref(),
                                        )
                                        .map_err(
                                            |reason| {
                                                e.runs[e.run].decode_err_block(
                                                    e.block.saturating_sub(1),
                                                    reason,
                                                )
                                            },
                                        )?;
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
                    self.advance_entries_block(i)?;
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
                        .gather_with_blobs(&[put], &mut col, self.blobs.as_deref())
                        .map_err(|r| r.into_error(|m| self.corrupt_in(i, &m)))?;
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
                for (k, jf) in self.json_filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !jf.matches(&values[*k]) {
                        return Ok(());
                    }
                }
                out.row_ids.push(row_id(s));
                self.stats.scan.rows_emitted += 1;
                out.count_values(&values[..self.columns]);
                for (out_col, val) in out.columns.iter_mut().zip(&values[..self.columns]) {
                    out_col.try_push(val).map_err(|reason| {
                        rizzdb_core::Error::StorageCorrupted {
                            file: "rows".to_owned(),
                            offset: 0,
                            reason,
                        }
                    })?;
                }
                for (p_idx, (sk, jp)) in self.json_projs.iter().enumerate() {
                    let v = jp.eval(&values[*sk])?;
                    out.columns[self.columns + p_idx]
                        .try_push(&v)
                        .map_err(|reason| rizzdb_core::Error::StorageCorrupted {
                            file: "rows".to_owned(),
                            offset: 0,
                            reason,
                        })?;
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
                for (k, jf) in self.json_filters.iter() {
                    self.stats.scan.filter_evaluations += 1;
                    if !jf.matches(&cols[*k].get(0)) {
                        return Ok(());
                    }
                }
                out.row_ids.push(row_id(s));
                self.stats.scan.rows_emitted += 1;
                let bytes: usize = cols[..self.columns]
                    .iter()
                    .map(|c| value_heap_bytes(&c.get(0)))
                    .sum();
                out.bytes = out.bytes.saturating_add(bytes + 16);
                for (out_col, src_col) in out.columns.iter_mut().zip(&cols[..self.columns]) {
                    out_col.push_from(src_col, 0);
                }
                for (p_idx, (sk, jp)) in self.json_projs.iter().enumerate() {
                    let v = jp.eval(&cols[*sk].get(0))?;
                    out.columns[self.columns + p_idx].push(&v);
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
                                .select_with_blobs(
                                    range,
                                    p..p + 1,
                                    &mut sel,
                                    None,
                                    self.blobs.as_deref(),
                                )
                                .map_err(|err| self.decode_err_in(src, err))?;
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
                                .select_text_candidates_with_blobs(
                                    &[put],
                                    tf,
                                    &mut sel,
                                    None,
                                    self.blobs.as_deref(),
                                )
                                .map_err(|err| self.decode_err_in(src, err))?;
                            !sel.is_empty()
                        }
                    };
                    if !pass {
                        return Ok(());
                    }
                }
                for (k, jf) in self.json_filters.clone().iter() {
                    let k = *k;
                    let pass = match self.slot(src, k)? {
                        SlotRead::Constant(v) => {
                            self.stats.scan.filter_evaluations += 1;
                            jf.matches(&v)
                        }
                        SlotRead::Chunk(chunk) => {
                            let vc = chunk.slot();
                            let mut sel = Vec::new();
                            self.stats.values_decoded += 1;
                            self.stats.scan.filter_evaluations += vc
                                .select_json_subcolumn_candidates_with_blobs(
                                    &jf.path,
                                    jf.target_type,
                                    &jf.range,
                                    &[put],
                                    &mut sel,
                                    None,
                                    self.blobs.as_deref(),
                                )
                                .map_err(|err| self.decode_err_in(src, err))?;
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
                for (k, out_col) in out.columns.iter_mut().enumerate().take(self.columns) {
                    match self.slot(src, k)? {
                        SlotRead::Constant(v) => out_col.push(&v),
                        SlotRead::Chunk(_) => out_col.push(&Value::Null),
                    }
                }
                let json_projs = self.json_projs.clone();
                for (p_idx, (sk, jp)) in json_projs.iter().enumerate() {
                    let out_c = self.columns + p_idx;
                    match self.slot(src, *sk)? {
                        SlotRead::Constant(v) => {
                            let val = jp.eval(&v)?;
                            out.columns[out_c].push(&val);
                        }
                        SlotRead::Chunk(_) => out.columns[out_c].push(&Value::Null),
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
}

impl ColumnChunks for LsmColumnScan {
    fn next_chunk(&mut self, max: usize) -> Result<ScanChunk> {
        self.next_chunk_bounded(max, CHUNK_BYTES)
    }

    fn next_chunk_bounded(&mut self, max: usize, byte_limit: usize) -> Result<ScanChunk> {
        // A chunk of no sequences would never end the scan.
        check_chunk_max(max)?;
        // Promote any new strings observed in the previous chunk now that the caller has dropped
        // the previous `Batch`, avoiding holding two dictionaries + lookup tables simultaneously.
        for state in &mut self.entries_dicts {
            if let EntriesTextDict::Active {
                dict,
                lookup,
                pending,
            } = state
                && !pending.is_empty()
            {
                *lookup = None;
                let mut new_dict: Arc<[Arc<str>]> =
                    dict.iter().chain(pending.iter()).cloned().collect();
                pending.clear();
                pending.shrink_to_fit();
                Arc::get_mut(&mut new_dict)
                    .expect("fresh Arc<[Arc<str>]> is unique")
                    .sort_unstable();
                *dict = new_dict;
                *lookup = (dict.len() > 16).then(|| rizzdb_core::Dict::build_lookup(dict));
            }
        }
        let cap = max.min(8_192);
        let mut columns: Vec<Column> = self.slots[..self.columns]
            .iter()
            .enumerate()
            .map(|(k, c)| match &self.entries_dicts[k] {
                EntriesTextDict::Active { dict, lookup, .. } => Column::typed(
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
            .collect();
        for (_, jp) in self.json_projs.iter() {
            columns.push(Column::with_capacity(jp.target_type, cap));
        }
        let mut out = Out {
            row_ids: Vec::with_capacity(cap),
            columns,
            bytes: 0,
            byte_limit: byte_limit.clamp(1, CHUNK_BYTES),
        };
        let mut examined = 0;
        let mut more = true;
        let mut last = None;
        let has_json = !self.json_filters.is_empty() || !self.json_projs.is_empty();
        let single_entries =
            !has_json && self.sources.len() == 1 && matches!(self.sources[0], Source::Entries(_));
        while examined < max && !out.full() {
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
            if !has_json && holders.len() == 1 && matches!(self.sources[i], Source::Entries(_)) {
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
            if holders.len() > 1 || !format2 || self.continued_head(i, s)? {
                self.merge(s, &mut out)?;
                examined += 1;
                last = Some(s);
                continue;
            }
            // Step 2: `b`, the smallest other head (`None` when no other source remains).
            let b = (0..heads.len())
                .filter(|j| *j != i)
                .filter_map(|j| heads[j])
                .min();
            // Step 3: a boundary group isolated below `b`.
            let at_boundary = matches!(&self.sources[i], Source::Groups(g) if g.loaded.is_none());
            if at_boundary {
                let meta_last = match &mut self.sources[i] {
                    Source::Groups(g) => {
                        let gi = g.g;
                        g.current_dir()?.expect("dir for active group")[gi].last_seq
                    }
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
            // Step 4: the slice below `b`, of at most the sequences whose output values fit in
            // the chunk (a group of wide rows is sliced, not decoded whole).
            let room = self
                .slice_room(i, out.bytes, out.byte_limit)?
                .unwrap_or(usize::MAX);
            let before = out.row_ids.len();
            let (units, through) = self.slice(i, b, (max - examined).min(room), &mut out)?;
            out.bytes = out
                .bytes
                .saturating_add(appended_bytes(&out.columns, before));
            examined += units;
            last = Some(through);
        }
        // Every pending winner is gathered before the chunk is returned.
        for i in 0..self.sources.len() {
            self.flush(i, &mut out)?;
        }
        for (k, state) in self.entries_dicts.iter_mut().enumerate() {
            let EntriesTextDict::Active { pending, .. } = state else {
                continue;
            };
            if out.columns[k]
                .materialize_dict_if_over_limits(MAX_ROW_SCAN_DICT, MAX_ROW_SCAN_DICT_BYTES)
            {
                *state = EntriesTextDict::Off;
                continue;
            }
            if more
                && let ColumnVec::Dict(d) = out.columns[k].data()
                && !d.extra().is_empty()
            {
                pending.extend(d.extra().iter().cloned());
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
