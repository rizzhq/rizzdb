//! The read side of the LSM table: `impl TableReader`, the row scan, `impl ChunkSource` and
//! the column-scan adapter, which read the published root (a column scan opens with one
//! `schema` lock for the row-tree format); the schema snapshot and `schema()`, which takes the
//! `schema` mutex; `storage_view`, which reads the published root and takes the `durability`
//! mutex; and the merge-all scan hook (tests).

use std::ops::Bound;

use rizzdb_core::{
    ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp, ValueRange,
};
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::colscan;
use rizzdb_lsm::colscan::ColumnChunks;
use rizzdb_lsm::memtable::MemSchema;
use rizzdb_lsm::{MergeCursor, RevMergeCursor, RunValue, Tree, multi_prefix_probe};

use crate::authority::assert_outside_commit_section;
use crate::table::{ChunkedRead, Fetched, Projection, ReadChunk, RowIdRange, TableReader};
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, LsmRoot};

/// Runs `f` with this thread's table-columns scans on the merge-all oracle (tests).
#[cfg(feature = "testing")]
pub fn with_merge_all_scan<R>(f: impl FnOnce() -> R) -> R {
    with_merge_all(f)
}

#[cfg(feature = "testing")]
thread_local! {
    /// Test hook: this thread's table-columns scans use the merge-all oracle
    /// ([`colscan::MergeAllScan`]).
    static MERGE_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// **Test only:** runs `f` with this thread's table-columns scans on the merge-all oracle.
#[cfg(feature = "testing")]
fn with_merge_all<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            MERGE_ALL.with(|m| m.set(self.0));
        }
    }
    let _reset = Reset(MERGE_ALL.with(|m| m.replace(true)));
    f()
}

/// Whether this thread's scans use the oracle.
#[cfg(feature = "testing")]
fn merge_all_forced() -> bool {
    MERGE_ALL.with(std::cell::Cell::get)
}

/// Releases a per-chunk [`rizzdb_core::BudgetedBlobReader`] reservation at chunk exit (both `Ok`
/// and `Err`), preventing cumulative reservation growth across already-yielded scan chunks.
pub(super) struct ReleaseBlobBudget<'a>(Option<&'a rizzdb_core::BudgetedBlobReader>);

impl Drop for ReleaseBlobBudget<'_> {
    fn drop(&mut self) {
        if let Some(b) = self.0 {
            b.release_all();
        }
    }
}

/// A column scan as the engine's table-read contract: its batch as
/// `Fetched::Columns`.
struct ColumnRead<S: ColumnChunks> {
    scan: S,
    budgeted_blobs: Option<std::sync::Arc<rizzdb_core::BudgetedBlobReader>>,
}

impl<S: ColumnChunks> ChunkedRead for ColumnRead<S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        let _release = ReleaseBlobBudget(self.budgeted_blobs.as_deref());
        let byte_limit = self
            .budgeted_blobs
            .as_ref()
            .and_then(|b| {
                b.resources()
                    .is_some()
                    .then(|| b.resources().get().remaining_bytes())
                    .flatten()
            })
            .map_or(usize::MAX, |rem| (rem / 2).max(1));
        let chunk = self.scan.next_chunk_bounded(max, byte_limit)?;
        Ok(ReadChunk {
            fetched: Fetched::Columns(chunk.batch),
            examined_through: chunk.examined_through,
            examined_key: None,
            more: chunk.more,
        })
    }
}

/// The row tree's block format of `def`: columns for a column-primary table.
pub fn block_format(def: &TableDef) -> BlockFormat {
    match def.storage {
        rizzdb_core::TableStorage::Column => BlockFormat::Columns(
            def.columns
                .iter()
                .enumerate()
                .map(|(i, c)| ColumnSpec {
                    data_type: c.data_type,
                    // A dropped slot holds `Null` in rows written after the drop.
                    nullable: def
                        .accepts_null(ColumnId::new(u16::try_from(i).expect("slots fit u16"))),
                })
                .collect(),
        ),
        _ => BlockFormat::Entries,
    }
}

/// What the storage rules read of one table (one root load; `LsmAuthority::storage_view`).
#[derive(Clone, Copy, Debug)]
pub struct StorageView {
    /// Frozen memtables.
    pub frozen: usize,
    /// Heap bytes of the active memtable.
    pub active_bytes: usize,
    /// Heap bytes of the active and frozen memtables.
    pub memtable_bytes: usize,
    /// The WAL append counter when the active memtable's oldest entry was applied (the
    /// WAL-retention rule; docs/internals/storage-and-wal.md; `Durable::appended_counter`).
    pub active_wal_from: Option<u64>,
    /// The tree with the highest level-0 run count among trees holding at least `l0_stop` runs
    /// (tie-broken by list order).
    pub l0_full: Option<Tree>,
    /// When no tree reaches `l0_stop`, the tree with the highest level-0 run count among trees at
    /// or above `effective_l0_slowdown()`, with its run count (tie-broken by list order).
    pub l0_slowdown: Option<(Tree, usize)>,
    /// Whether compactions can run (an entry and no uninstalled runs).
    pub compactable: bool,
    /// Flushes installed in memory only.
    pub uninstalled: usize,
    /// Whether the table has a manifest entry.
    pub has_entry: bool,
    /// Whether a tree's compaction met corrupt data.
    pub corrupt: bool,
    /// Whether the current definition is newer than the durable system file (flush installs
    /// stay in memory until a checkpoint).
    pub schema_pending: bool,
}

/// One definition of an LSM table with what its storage derives from it.
#[derive(Debug)]
pub(crate) struct SchemaSnapshot {
    /// The definition.
    pub(crate) def: TableDef,
    /// The row tree's block format: entries for an LSM table, columns for a column-primary
    /// table, one spec per slot, dropped slots nullable.
    pub(crate) format: BlockFormat,
    /// The definition's column types: what a memtable generation's `DeltaWriter` is built
    /// over.
    pub(crate) mem_schema: std::sync::Arc<MemSchema>,
    /// The commit timestamp of the DDL that produced it (0 for the definition at creation or
    /// open, durable by construction).
    pub(crate) changed_at: Timestamp,
}

impl SchemaSnapshot {
    pub(super) fn new(def: &TableDef, changed_at: Timestamp) -> Self {
        let types: Vec<_> = def.columns.iter().map(|c| c.data_type).collect();
        Self {
            def: def.clone(),
            format: block_format(def),
            mem_schema: std::sync::Arc::new(MemSchema::new(&types)),
            changed_at,
        }
    }

    /// The definition's slot count (a run's `schema_columns`).
    pub(crate) fn slot_count(&self) -> u32 {
        u32::try_from(self.def.columns.len()).unwrap_or(u32::MAX)
    }
}

pub(super) fn row_id(sequence: u64) -> RowId {
    RowId::new(sequence)
}

/// A key-range bound as key-tree bytes: the key tree's keys are `Key` bytes (docs/internals/storage-and-wal.md), so a
/// range of encoded keys is a range of tree keys as it is.
pub(super) fn bound_key(b: Bound<&Key>) -> Bound<&[u8]> {
    match b {
        Bound::Included(k) => Bound::Included(k.as_bytes()),
        Bound::Excluded(k) => Bound::Excluded(k.as_bytes()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

pub(super) fn in_upper_bound(upper: &Bound<Key>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u.as_bytes(),
        Bound::Excluded(u) => key < u.as_bytes(),
    }
}

pub(super) fn in_lower_bound(lower: &Bound<Key>, key: &[u8]) -> bool {
    match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => key >= l.as_bytes(),
        Bound::Excluded(l) => key > l.as_bytes(),
    }
}

mod chunk_source;
mod point;
mod scan;

pub use chunk_source::clean_group_doc_ids;
use scan::{LsmFilteredRowScan, LsmRowScan};

impl TableReader for LsmAuthority {
    fn estimate(&self, req: crate::table::EstimateRequest<'_>) -> Option<u64> {
        match req {
            crate::table::EstimateRequest::RunRows => {
                let root = self.load();
                let levels = root.version.get(Tree::Rows)?;
                Some(levels.runs().map(|(_, r)| r.props().distinct_keys).sum())
            }
            crate::table::EstimateRequest::MemtableRows => Some(
                self.load()
                    .row_mems()
                    .iter()
                    .map(|m| match m {
                        rizzdb_lsm::Mem::Rows(d) => d.len() as u64,
                        _ => 0,
                    })
                    .sum(),
            ),
            crate::table::EstimateRequest::IndexEntries { index, range } => {
                if range.is_empty() {
                    return Some(0);
                }
                let root = self.load();
                let levels = root.version.get(Tree::Index(index))?;
                Some(levels.estimate_entries(
                    bound_key(range.lower.as_ref()),
                    bound_key(range.upper.as_ref()),
                ))
            }
        }
    }

    fn lower(&self) -> Timestamp {
        Timestamp::new(self.lower.load(Ordering::Acquire))
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        assert_outside_commit_section();
        let root = self.load();
        Self::row_in(&root, id.sequence, ts)
    }

    fn index_get(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        prefix: &Key,
        slots: Option<&[usize]>,
    ) -> Result<Option<(RowId, Row)>> {
        assert_outside_commit_section();
        let is_pk = self.def.primary_key_index == Some(index);
        let key_bytes = prefix.as_bytes();
        // A RowCache hit returns the Arc-backed Row in O(1) with zero decoding.
        if is_pk && let Some(hit) = self.row_cache.get(key_bytes, ts) {
            return Ok(Some(hit));
        }
        let wgen = if is_pk {
            self.write_gen.load(Ordering::Acquire)
        } else {
            0
        };
        // One root for both trees.
        let root = self.load();
        let Some(seq) = Self::index_owner_in(&root, index, key_bytes, ts)? else {
            return Ok(None);
        };
        match slots {
            None => {
                let will_cache = is_pk && self.row_cache.enabled() && (wgen & 1) == 0;
                let applied = if will_cache {
                    Timestamp::new(self.applied.load(Ordering::Acquire))
                } else {
                    Timestamp::ZERO
                };
                if will_cache && ts >= applied {
                    match Self::row_in_versioned(&root, seq, ts)? {
                        Some((commit_ts, row)) => {
                            let rid = row_id(seq);
                            {
                                let _pause = rizzdb_core::QueryAllocScope::pause();
                                self.row_cache.insert_if_clean(
                                    key_bytes,
                                    applied,
                                    commit_ts,
                                    rid,
                                    row.clone(),
                                    &self.write_gen,
                                    wgen,
                                );
                            }
                            Ok(Some((rid, row)))
                        }
                        None => Err(self.missing_row(ts, prefix, seq)),
                    }
                } else {
                    match Self::row_in(&root, seq, ts)? {
                        Some(row) => Ok(Some((row_id(seq), row))),
                        None => Err(self.missing_row(ts, prefix, seq)),
                    }
                }
            }
            Some(slots) => {
                // When RowCache is enabled and this is a current-snapshot read on a row-primary
                // table (or a full-row read on a column-primary table), load the full row once so
                // subsequent reads hit the O(1) RowCache. For partial projections on a
                // column-primary table, read only the requested column chunks instead of every
                // column.
                let fills_row_cache = is_pk
                    && (self.def.storage != rizzdb_core::TableStorage::Column
                        || self
                            .def
                            .live_columns()
                            .all(|(c, _)| slots.contains(&c.index())));
                if fills_row_cache && self.row_cache.enabled() && (wgen & 1) == 0 {
                    let applied = Timestamp::new(self.applied.load(Ordering::Acquire));
                    if ts >= applied {
                        return match Self::row_in_versioned(&root, seq, ts)? {
                            Some((commit_ts, row)) => {
                                let rid = row_id(seq);
                                {
                                    let _pause = rizzdb_core::QueryAllocScope::pause();
                                    self.row_cache.insert_if_clean(
                                        key_bytes,
                                        applied,
                                        commit_ts,
                                        rid,
                                        row.clone(),
                                        &self.write_gen,
                                        wgen,
                                    );
                                }
                                Ok(Some((rid, row)))
                            }
                            None => Err(self.missing_row(ts, prefix, seq)),
                        };
                    }
                }
                match Self::row_in_projected(&root, seq, ts, slots)? {
                    Some(row) => Ok(Some((row_id(seq), row))),
                    None => Err(self.missing_row(ts, prefix, seq)),
                }
            }
        }
    }

    fn index_probes(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        prefixes: &[Key],
        out: &mut [Option<RowId>],
    ) -> Result<()> {
        assert_outside_commit_section();
        debug_assert_eq!(out.len(), prefixes.len());
        let is_pk = self.def.primary_key_index == Some(index);
        if prefixes.is_empty() {
            let root = self.load();
            if root.version.get(Tree::Index(index)).is_none() {
                return Err(Error::UnknownIndex { index });
            }
            return Ok(());
        }
        if prefixes.len() == 1 {
            let key_bytes = prefixes[0].as_bytes();
            if is_pk && let Some((id, _)) = self.row_cache.get(key_bytes, ts) {
                out[0] = Some(id);
                return Ok(());
            }
            let root = self.load();
            out[0] = Self::index_owner_in(&root, index, key_bytes, ts)?.map(row_id);
            return Ok(());
        }
        out.fill(None);
        let mut misses = Vec::with_capacity(prefixes.len());
        if is_pk {
            for (i, key) in prefixes.iter().enumerate() {
                if let Some((id, _)) = self.row_cache.get(key.as_bytes(), ts) {
                    out[i] = Some(id);
                } else {
                    misses.push(i);
                }
            }
        } else {
            misses.extend(0..prefixes.len());
        }
        if misses.is_empty() {
            return Ok(());
        }
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if misses.len() == 1 {
            let idx = misses[0];
            out[idx] =
                Self::index_owner_in(&root, index, prefixes[idx].as_bytes(), ts)?.map(row_id);
            return Ok(());
        }
        misses.sort_unstable_by(|&a, &b| prefixes[a].as_bytes().cmp(prefixes[b].as_bytes()));
        let mut unique: Vec<&[u8]> = Vec::with_capacity(misses.len());
        let mut group_of: Vec<usize> = Vec::with_capacity(misses.len());
        for &m in &misses {
            let kb = prefixes[m].as_bytes();
            if unique.last().copied() != Some(kb) {
                unique.push(kb);
            }
            group_of.push(unique.len() - 1);
        }
        let mut found = Vec::new();
        if root.frozen.is_empty() {
            if let Some(log) = root.mem.log(tree) {
                let mem = [rizzdb_lsm::Mem::Keys(log)];
                multi_prefix_probe(&mem, levels, &unique, ts, &mut found)?;
            } else {
                multi_prefix_probe(&[], levels, &unique, ts, &mut found)?;
            }
        } else {
            multi_prefix_probe(&root.log_mems(tree), levels, &unique, ts, &mut found)?;
        }
        for (m, u) in misses.into_iter().zip(group_of) {
            if let Some(seq) = found[u] {
                out[m] = Some(row_id(seq));
            }
        }
        Ok(())
    }

    /// One root; at most `max` keys of the merged index tree walked from `resume` (or the range's
    /// start/end) in `dir` order, the visible ones kept.
    fn index_entries(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        resume: Option<&Key>,
        dir: crate::table::ScanDir,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(chunk);
        }
        let limit = max.max(1);
        match dir {
            crate::table::ScanDir::Forward => {
                let from = match resume {
                    Some(key) => Bound::Excluded(key.as_bytes()),
                    None => bound_key(range.lower.as_ref()),
                };
                let upper = bound_key(range.upper.as_ref());
                let mut cursor =
                    MergeCursor::with_bounds(&root.log_mems(tree), levels, from, upper)?;
                let mut key_buf = Vec::new();
                let mut last_key_buf = Vec::new();
                let mut walked = 0;
                while let Some(version) = cursor.next_key_into(ts, &mut key_buf)? {
                    if !in_upper_bound(&range.upper, &key_buf) {
                        break; // past the upper bound (the walk starts inside the range)
                    }
                    walked += 1;
                    if let Some((_, Some(RunValue::Owner(seq)))) = version {
                        chunk.entries.push((Key::from_bytes(&key_buf), row_id(seq)));
                    }
                    std::mem::swap(&mut last_key_buf, &mut key_buf);
                    if walked == limit {
                        chunk.more = true;
                        break;
                    }
                }
                if walked > 0 {
                    chunk.last = Some(Key::from_bytes(&last_key_buf));
                }
            }
            crate::table::ScanDir::Reverse => {
                let lower = bound_key(range.lower.as_ref());
                let upper = match resume {
                    Some(key) => Bound::Excluded(key.as_bytes()),
                    None => bound_key(range.upper.as_ref()),
                };
                let mut cursor = RevMergeCursor::new(&root.log_mems(tree), levels, lower, upper)?;
                let mut key_buf = Vec::new();
                let mut last_key_buf = Vec::new();
                let mut walked = 0;
                while let Some(version) = cursor.prev_key_into(ts, &mut key_buf)? {
                    if !in_lower_bound(&range.lower, &key_buf) {
                        break; // below the lower bound (the walk starts inside the range)
                    }
                    walked += 1;
                    if let Some((_, Some(RunValue::Owner(seq)))) = version {
                        chunk.entries.push((Key::from_bytes(&key_buf), row_id(seq)));
                    }
                    std::mem::swap(&mut last_key_buf, &mut key_buf);
                    if walked == limit {
                        chunk.more = true;
                        break;
                    }
                }
                if walked > 0 {
                    chunk.last = Some(Key::from_bytes(&last_key_buf));
                }
            }
        }
        Ok(chunk)
    }

    /// Counts visible entries of ordered index `index` in `range` at `ts` in a single merged
    /// cursor pass without allocating `Key` or `RowId` vectors.
    fn index_entries_count(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        shadowed: Option<&rizzdb_core::FxSet<RowId>>,
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<u64> {
        assert_outside_commit_section();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(0);
        }
        let from = bound_key(range.lower.as_ref());
        let upper = bound_key(range.upper.as_ref());
        let mut cursor = MergeCursor::with_bounds(&root.log_mems(tree), levels, from, upper)?;
        let mut key_buf = Vec::new();
        let mut count = 0u64;
        let mut steps = 0u64;
        while let Some(version) = cursor.next_key_into(ts, &mut key_buf)? {
            if steps & 0x3ff == 0 {
                res.check_cancel()?;
            }
            steps = steps.wrapping_add(1);
            if !in_upper_bound(&range.upper, &key_buf) {
                break;
            }
            if let Some((_, Some(RunValue::Owner(seq)))) = version
                && shadowed.is_none_or(|s| !s.contains(&row_id(seq)))
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// One root for the call and one batched point read of the row tree
    /// (`multi_point_read`; the table holds no lock, so no work bound splits it), projected
    /// for `Projection::Columns`.
    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
        cache: crate::table::ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched> {
        assert_outside_commit_section();
        // A real check: one pass, cheaper than sorting.
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        let slots = crate::chunked::projected_slots(projection)?;
        let root = self.load();
        let fill_cache = cache == crate::table::ReadCache::Fill;
        if let Projection::Columns { def, columns } = projection {
            return Self::columns_in(
                &root,
                ids,
                ts,
                def,
                columns,
                fill_cache,
                self.env.files.blob_reader(),
                res,
            );
        }
        let rows = Self::rows_in_with_cache(&root, ids, ts, slots.as_deref(), fill_cache)?;
        Ok(crate::chunked::shape(rows, projection, &[]))
    }

    fn multi_get_columns_with_json(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        cache: crate::table::ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<rizzdb_core::Batch> {
        assert_outside_commit_section();
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        let _ = crate::chunked::projected_slots(Projection::Columns { def, columns })?;
        for jp in json_projs {
            if jp.column.index() >= def.columns.len() {
                return Err(Error::UnknownColumnName {
                    name: format!("#{}", jp.column.index()),
                });
            }
        }
        let root = self.load();
        Self::columns_in_with_json(
            &root,
            ids,
            ts,
            def,
            columns,
            json_projs,
            cache == crate::table::ReadCache::Fill,
            self.env.files.blob_reader(),
            res,
        )
    }

    /// `Projection::Columns` over the whole table uses the columnar merge over the memtables
    /// and runs of one root (`colscan`), for column-format runs and entries runs alike;
    /// `Projection::FilteredRows` over the whole table uses `LsmFilteredRowScan`; every
    /// other shape walks the row tree with one merge cursor of one root (`LsmRowScan`).
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        req: crate::table::ScanRequest<'a, '_>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        assert_outside_commit_section();
        let has_extra = !req.text_filters.is_empty()
            || !req.json_filters.is_empty()
            || !req.json_projs.is_empty();
        match req.projection {
            Projection::FilteredRows { def } => {
                if has_extra {
                    return Err(Error::Unsupported {
                        message: "text/JSON filter pushdown on a whole-row scan".to_owned(),
                    });
                }
                if req.range != RowIdRange::all() {
                    return LsmRowScan::open(
                        self,
                        ts,
                        req.range,
                        req.projection,
                        req.filter,
                        req.resources.as_ref(),
                    );
                }
                LsmFilteredRowScan::open(self, ts, def, req.filter, req.resources.as_ref())
            }
            Projection::Rows => {
                if has_extra {
                    return Err(Error::Unsupported {
                        message: "a filtered read of whole rows (the filter needs a projection's \
                                  definition)"
                            .to_owned(),
                    });
                }
                LsmRowScan::open(
                    self,
                    ts,
                    req.range,
                    req.projection,
                    req.filter,
                    req.resources.as_ref(),
                )
            }
            Projection::Columns { def, columns } => {
                if req.range != RowIdRange::all() {
                    if has_extra {
                        return Err(Error::Unsupported {
                            message: "text/JSON filter pushdown on a row-id range scan".to_owned(),
                        });
                    }
                    return LsmRowScan::open(
                        self,
                        ts,
                        req.range,
                        req.projection,
                        req.filter,
                        req.resources.as_ref(),
                    );
                }
                let positions = crate::chunked::column_positions(def, columns, req.filter)?;
                crate::chunked::validate_text_filters(def, req.text_filters)?;
                crate::chunked::validate_json_pushdown(def, req.json_filters, req.json_projs)?;
                let counters = self.env.counters.clone();
                let sink = Box::new(move |s: colscan::ColumnScanStats| {
                    use std::sync::atomic::Ordering::Relaxed;
                    counters
                        .column_blocks_read
                        .fetch_add(s.blocks_read, Relaxed);
                    counters.column_bytes_read.fetch_add(s.bytes_read, Relaxed);
                    counters
                        .column_values_decoded
                        .fetch_add(s.values_decoded, Relaxed);
                    counters
                        .column_values_skipped
                        .fetch_add(s.values_skipped, Relaxed);
                    counters.scan.add(&s.scan);
                });
                let filter: Vec<(usize, ValueRange)> = req
                    .filter
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let text_filters_vec: Vec<(usize, rizzdb_core::TextFilter)> = req
                    .text_filters
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let json_filters_vec: Vec<(usize, rizzdb_core::JsonPathFilter)> = req
                    .json_filters
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let json_projs_vec: Vec<(usize, rizzdb_core::JsonPathProj)> = req
                    .json_projs
                    .iter()
                    .map(|p| (p.column.index(), p.clone()))
                    .collect();
                let budgeted_blobs = req.resources.map(|r| {
                    std::sync::Arc::new(rizzdb_core::BudgetedBlobReader::new(
                        self.env.files.blob_reader(),
                        r,
                    ))
                });
                let scan_blobs: std::sync::Arc<dyn rizzdb_core::BlobReader> = match &budgeted_blobs
                {
                    Some(b) => {
                        std::sync::Arc::clone(b) as std::sync::Arc<dyn rizzdb_core::BlobReader>
                    }
                    None => self.env.files.blob_reader(),
                };
                #[cfg(feature = "testing")]
                if merge_all_forced()
                    && text_filters_vec.is_empty()
                    && json_filters_vec.is_empty()
                    && json_projs_vec.is_empty()
                {
                    // The merge-all oracle for the columnar scan (tests only).
                    return Ok(Box::new(ColumnRead {
                        scan: colscan::LsmColumnScan::merge_all(
                            LsmRoot::column_scan_input(self.load()).with_blobs(scan_blobs),
                            ts,
                            &self.schema().format,
                            def,
                            &positions,
                            filter,
                            sink,
                        )?,
                        budgeted_blobs,
                    }));
                }
                Ok(Box::new(ColumnRead {
                    scan: colscan::LsmColumnScan::new_with_json(
                        LsmRoot::column_scan_input(self.load()).with_blobs(scan_blobs),
                        ts,
                        &self.schema().format,
                        def,
                        &positions,
                        filter,
                        text_filters_vec,
                        json_filters_vec,
                        json_projs_vec,
                        sink,
                    )?,
                    budgeted_blobs,
                }))
            }
        }
    }

    fn scan_columns_owned(
        &self,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Box<dyn ChunkedRead + Send>> {
        assert_outside_commit_section();
        let positions = crate::chunked::column_positions(def, columns, &[])?;
        // A build's read: not counted among the queries' scans.
        let sink = Box::new(|_: colscan::ColumnScanStats| {});
        Ok(Box::new(ColumnRead {
            scan: colscan::LsmColumnScan::new(
                LsmRoot::column_scan_input(self.load()).with_blobs(self.env.files.blob_reader()),
                ts,
                &self.schema().format,
                def,
                &positions,
                Vec::new(),
                sink,
            )?,
            budgeted_blobs: None,
        }))
    }

    fn index_range<'a>(
        &'a self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &'a KeyRange,
        projection: Projection<'a>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        let cursor = crate::chunked::index_range(self, ts, index, range, projection, res)?;
        if self.load().version.get(Tree::Index(index)).is_none() {
            return Err(Error::UnknownIndex { index });
        }
        Ok(cursor)
    }
}
