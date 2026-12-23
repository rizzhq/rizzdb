//! Engine recovery (ADR-0013, ADR-0018): `rizzdb-log`
//! plans and replays, the engine opens its authorities from the manifest's components, replays
//! the WAL into them through [`EngineReplay`] (a [`ReplayTarget`] validating every record
//! against the authorities at `commit_ts − 1`), ends the replay, re-persists through the engine
//! checkpoint and finishes. No full `DurableState` is built: the authorities hold the only copy
//! of the rows.
//!
//! The steps (derived-component details in [`rizzdb_index::recovery`]):
//!
//! 1. `recovery::plan`: the chosen manifest, the system component (catalog history,
//!    `next_txn_id`), the entry checks; a manifest of another format is refused
//!    (`UnsupportedFormat`), before anything is written;
//! 2. [`EngineReplay::open`]: every table's authority from its component
//!    ([`EngineInner::open_authority`], rows streamed from its file), then every kind 5 entry's
//!    file into a private writer (P3: a failing file makes that representation rebuild); then
//!    the pre-replay lease extension;
//! 3. `recovery::replay` into the authorities and the loaded writers (each above its own
//!    `replay_from`, under `catch_unwind`), under `config.durable.invalid_record`;
//! 4. `end_replay(visible_ts)` on every authority, then the loaded writers' end of replay
//!    (`next_sequence` checks, index settles);
//! 5. the re-persist: if anything was replayed, the tail was torn, or the recovery was
//!    truncated, the engine checkpoint at `visible_ts` (every component then at
//!    `visible_ts`); dirty tables are written, clean ones carried forward; loaded
//!    representations that replayed a mutation are written, the others raised;
//! 6. `recovery::finish` (loss report and quarantine, the fresh WAL segment, orphan cleanup),
//!    then the engine starts with the catalog history the replay extended (not rebuilt from
//!    the meta state) and attaches the loaded writers (P4).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{
    ColumnId, Error, IndexDef, IndexId, Key, Result, RowId, TableDef, TableId, Timestamp, Value,
};
#[cfg(feature = "testing")]
use rizzdb_log::Phase;
use rizzdb_log::files::{FileKind, corrupted, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry,
    ManifestEdit, RepKey,
};
use rizzdb_log::record::MutationOp;
use rizzdb_log::recovery::{
    self, OwnedPrev, RecoveryPlan, ReplayTarget, ResolvedRows, RowLookup,
    extend_lease_before_replay, validate_commit_rows,
};
use rizzdb_log::{Checkpointer, CommitRecord, Durable, Vfs};

use crate::authority::{Applied, Prev, lock_manifest};
use crate::bitmap_segments::{
    BlockCacheAdapter, DEFAULT_MAX_DELTA_BYTES, RecoveredBitmapLive, alloc_segment_file_id,
    build_base_segment_with_cache,
};
use crate::fts::{
    RecoveredFtsLive, RecoveredFtsSeg, build_fts_base_segment_with_cache, extract_title_body_into,
    fts_max_delta_bytes, open_fts_entry,
};
use crate::json_bitmap::{
    RecoveredJsonBitmapLive, RecoveredJsonBitmapSeg, build_json_base_segment_with_cache,
    open_json_bitmap_entry,
};
use crate::lsm::LsmEnv;
use crate::table::Projection;
use crate::{
    CapturedTable, CheckpointCapture, EngineConfig, EngineInner, Table,
    write_and_install_with_bitmaps,
};
use rizzdb_index::fts::{FtsInsertScratch, PreparedFtsDoc};
use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::delta::{BitmapDelta, BitmapRowChange};
use rizzdb_index::segment::fulltext::{
    FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, flush_fts_delta_to_segment,
};
use rizzdb_index::segment::json_bitmap::{
    JsonBitmapDelta, JsonBitmapSegmentReader, JsonRowChange, JsonSegmentExpect, PreparedJsonKeySet,
    flush_json_delta_to_segment,
};
use rizzdb_index::segment::merge::flush_delta_to_segment;
use rizzdb_sync::locks::LockStats;

/// Reasons any derived index was rebuilt during recovery (mid-CREATE crash or P3 corrupt file).
#[derive(Default)]
struct DerivedReport {
    rebuilt: Vec<(RepKey, String)>,
}

/// One recovered segmented bitmap index (`ADR-0083`) loaded from `manifest.index_segments` before
/// WAL replay, accumulating replayed WAL tail mutations in `delta` (spilling to `.seg` if
/// `delta.approx_bytes() >= max_delta_bytes` while the pre-replay lease has room).
struct RecoveredBitmapSeg {
    def: IndexDef,
    positions: Vec<PositionHeader>,
    base: Option<Arc<BitmapSegmentReader>>,
    deltas: Vec<Arc<BitmapSegmentReader>>,
    delta: BitmapDelta,
    spilled: Vec<(IndexSegmentRef, Arc<BitmapSegmentReader>)>,
    replay_from: Timestamp,
    replayed: bool,
    lower: Timestamp,
    upper: Timestamp,
    bytes_read: u64,
}

fn open_bitmap_entry(
    def: &IndexDef,
    table_def: &TableDef,
    entry: &IndexSegmentsEntry,
    vfs: &dyn Vfs,
    cache: &Arc<dyn SegmentCache>,
) -> Result<RecoveredBitmapSeg> {
    let positions = PositionHeader::positions_of(def, table_def);
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };
    let mut bytes_read = 0u64;
    let mut lower = entry.replay_from;
    let base = match entry.base {
        Some(seg_ref) => {
            let r = Arc::new(BitmapSegmentReader::open(
                vfs,
                &seg_ref,
                &expect,
                Arc::clone(cache),
            )?);
            bytes_read = bytes_read.saturating_add(seg_ref.file.len);
            lower = r.meta().lower_ts;
            Some(r)
        }
        None => None,
    };
    let mut deltas = Vec::with_capacity(entry.deltas.len());
    for seg_ref in &entry.deltas {
        let r = Arc::new(BitmapSegmentReader::open(
            vfs,
            seg_ref,
            &expect,
            Arc::clone(cache),
        )?);
        bytes_read = bytes_read.saturating_add(seg_ref.file.len);
        if base.is_none() && deltas.is_empty() {
            lower = r.meta().lower_ts;
        }
        deltas.push(r);
    }
    let num_pos = positions.len();
    Ok(RecoveredBitmapSeg {
        def: def.clone(),
        positions,
        base,
        deltas,
        delta: BitmapDelta::empty(num_pos),
        spilled: Vec::new(),
        replay_from: entry.replay_from,
        replayed: false,
        lower,
        upper: entry.replay_from,
        bytes_read,
    })
}

/// One recovered table: its definition, its component's replay point (the creation timestamp
/// for a table created in the replayed tail) and its storage (`Table::storage` spills).
struct RecoveredTable {
    def: TableDef,
    replay_from: Timestamp,
    table: Arc<Table>,
    /// The table's ordered indexes with their creation timestamps, attached to its storage
    /// (`ApplySink::index_added`). A replayed record writes the entries of those created
    /// before it (attachment follows the catalog's `T0`, not the replay meeting the record).
    indexes: Vec<(rizzdb_index::ordered::OrderedIx, Timestamp)>,
    /// The checkpoint catalog's ordered indexes created above `replay_from`, each with the
    /// table's definition at its creation. Each is attached when replay passes its `T0`
    /// (before the first replayed record of the table above it, else at the end of replay),
    /// so the storage builds it from the table's state at `T0`.
    pending: Vec<(rizzdb_core::IndexDef, TableDef, Timestamp)>,
    /// The index trees an LSM table's manifest entry lists (`None`: no LSM entry).
    entry_indexes: Option<Vec<rizzdb_core::IndexId>>,
    /// Indexes created at or below `replay_from` whose tree the entry lacks. Valid only if
    /// replay meets their `DropIndex` (a flush after the drop leaves the tree out); any left
    /// at the end of replay is corruption.
    missing_trees: Vec<(rizzdb_core::IndexId, Timestamp)>,
    /// Index trees the entry lists for indexes created after the checkpoint (not in its
    /// catalog); replay must meet their `CreateIndex`.
    uncreated_trees: Vec<rizzdb_core::IndexId>,
}

impl RecoveredTable {
    /// Attaches the pending indexes created before `ts` (`None`: all of them).
    fn attach_pending(&mut self, ts: Option<Timestamp>) -> Result<()> {
        while let Some(at) = self
            .pending
            .iter()
            .position(|(_, _, created)| ts.is_none_or(|ts| *created < ts))
        {
            let (def, table, created) = self.pending.remove(at);
            self.table.sink.index_added(&def, &table, created)?;
            self.indexes
                .push((rizzdb_index::ordered::OrderedIx::new(&def, &table), created));
        }
        Ok(())
    }
}

/// The engine's [`ReplayTarget`]: the authorities of every table, opened from their components.
pub(crate) struct EngineReplay<'a> {
    config: &'a EngineConfig,
    /// The chosen manifest's name (errors name it).
    manifest: String,
    locks: &'a Arc<LockStats>,
    env: &'a Arc<LsmEnv>,
    vfs: &'a dyn Vfs,
    seg_cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    /// Spill threshold for derived index deltas during WAL replay (scaled with `memory_budget`
    /// so recovery avoids fragmenting disk space with many tiny unmerged `.seg` files).
    replay_spill_bytes: u64,
    /// The recovery's checkpointer: spill ids come from the pre-replay lease.
    checkpointer: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
    tables: BTreeMap<TableId, RecoveredTable>,
    /// Per table, the last replayed commit that mutated it (the engine's last-mutation
    /// timestamps start here; 0 for a table without one).
    last_mutation: BTreeMap<TableId, Timestamp>,
    /// Segmented bitmap indexes opened from `manifest.index_segments` (`ADR-0083`).
    bitmap_segs: BTreeMap<IndexId, RecoveredBitmapSeg>,
    /// Manifest `index_segments` entries for bitmap indexes created after `checkpoint_ts`
    /// (attached when WAL replay encounters their `CreateIndex`).
    uncreated_bitmap_segments: BTreeMap<IndexId, IndexSegmentsEntry>,
    /// Segmented JSON bitmap indexes opened from `manifest.index_segments` (`ADR-0083`).
    json_bitmap_segs: BTreeMap<IndexId, RecoveredJsonBitmapSeg>,
    /// Manifest `index_segments` entries for JSON bitmap indexes created after `checkpoint_ts`.
    uncreated_json_bitmap_segments: BTreeMap<IndexId, IndexSegmentsEntry>,
    /// Segmented full-text indexes opened from `manifest.index_segments` (`ADR-0083`).
    fts_segs: BTreeMap<IndexId, RecoveredFtsSeg>,
    /// Manifest `index_segments` entries for FTS indexes created after `checkpoint_ts`.
    uncreated_fts_segments: BTreeMap<IndexId, IndexSegmentsEntry>,
    /// Reasons any derived index was rebuilt during recovery.
    derived: DerivedReport,
    /// Out-of-row `.blb` files discovered in WAL records during replay (`ADR-0089`).
    wal_blobs: BTreeMap<rizzdb_log::files::FileId, (TableId, Timestamp)>,
    /// Active chunked-commit timestamp when inside `begin_chunked_commit..finish_chunked_commit`.
    chunked_ts: Option<Timestamp>,
    /// Set when `begin_chunked_commit` could not pre-spill an older derived delta (exhausted
    /// lease or I/O error), preventing mid-chunk derived spills from writing `[older, ts]` +
    /// `[ts, ts]` segments if `ChunkedL0Builder` extends the lease during Pass 2.
    derived_spill_blocked: bool,
    /// Direct sorted L0 builders accumulated across chunks of `chunked_ts` (`ADR-0081`).
    chunked_builders: BTreeMap<TableId, rizzdb_store::ChunkedL0Builder>,
}

impl<'a> EngineReplay<'a> {
    /// Recovery step 2: opens the authority of every table of the catalog at the chosen
    /// manifest's `checkpoint_ts` from its component (`plan` checked that each has one).
    ///
    /// # Errors
    ///
    /// The errors of [`EngineInner::open_authority`].
    pub(crate) fn open(
        plan: &mut RecoveryPlan,
        config: &'a EngineConfig,
        locks: &'a Arc<LockStats>,
        env: &'a Arc<LsmEnv>,
        checkpointer: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
        vfs: &'a dyn Vfs,
    ) -> Result<Self> {
        for entry in plan.manifest.blobs.values() {
            rizzdb_log::blob::validate_blob_file(vfs, entry.file)?;
        }
        let catalog = plan.history.meta_at(plan.manifest.checkpoint_ts);
        let manifest = rizzdb_log::checkpoint::manifest_name(plan.manifest.n);
        let mut tables = BTreeMap::new();
        for (&id, meta) in &catalog.tables {
            if catalog.lifecycle.table_dropped.contains_key(&id) {
                continue;
            }
            let component = plan
                .manifest
                .tables
                .get(&id)
                .ok_or_else(|| corrupted(&manifest, format!("table {id} has no entry")))?;
            // Replay feeds an LSM table only records after its definition at `checkpoint_ts`,
            // so no shape change of it lies in `(replay_from, checkpoint_ts]`.
            if meta.def.storage.is_lsm() {
                let from = component.replay_from();
                let late =
                    plan.history
                        .records_through(plan.manifest.checkpoint_ts)
                        .iter()
                        .find(|r| {
                            r.commit_ts > from && r.change.ops().iter().any(|op| {
                                matches!(
                                    op,
                                    rizzdb_log::record::CatalogChange::AlterTable { table, change }
                                        if *table == id && change.changes_shape()
                                )
                            })
                        });
                if let Some(r) = late {
                    return Err(corrupted(
                        &manifest,
                        format!(
                            "table {id}: schema change at {} after its replay_from {from}",
                            r.commit_ts
                        ),
                    ));
                }
            }
            let authority = EngineInner::open_authority(
                config,
                locks,
                env,
                &meta.def,
                meta.created_at,
                component,
                vfs,
                plan.names(),
            )?;
            // The ordered indexes of the checkpoint's catalog (not dropped there). Those
            // created above the table's `replay_from` attach when replay passes their `T0`
            // (`RecoveredTable::pending`).
            let mut table = RecoveredTable {
                def: meta.def.clone(),
                replay_from: component.replay_from(),
                table: authority,
                indexes: Vec::new(),
                pending: Vec::new(),
                entry_indexes: match component {
                    rizzdb_log::manifest::TableComponent::Lsm(e) => {
                        Some(e.index_states().into_iter().map(|(i, _)| i).collect())
                    }
                    rizzdb_log::manifest::TableComponent::FullState(_) => None,
                },
                missing_trees: Vec::new(),
                uncreated_trees: Vec::new(),
            };
            for (def, created) in catalog.indexes.values() {
                if def.table != id
                    || !def.is_ordered()
                    || catalog.lifecycle.index_dropped.contains_key(&def.id)
                    || catalog.lifecycle.index_failed.contains_key(&def.id)
                {
                    continue;
                }
                let at = history_def(plan, id, *created).unwrap_or(&meta.def);
                table.pending.push((def.clone(), at.clone(), *created));
            }
            let replay_from = table.replay_from;
            // An LSM entry lists every index created at or below its `replay_from` (an
            // install at or above `T0` names every tree of the table). A tree left out
            // because the index was dropped or failed after the checkpoint is valid; the check
            // waits for the end of replay (`missing_trees`).
            if let rizzdb_log::manifest::TableComponent::Lsm(e) = component {
                table.missing_trees = table
                    .pending
                    .iter()
                    .filter(|(d, _, c)| *c <= replay_from && e.index_state(d.id).is_none())
                    .map(|(d, _, c)| (d.id, *c))
                    .collect();
            }
            let next_replay =
                replay_from
                    .checked_next()
                    .ok_or_else(|| Error::StorageCorrupted {
                        file: "MANIFEST".to_owned(),
                        offset: 0,
                        reason: format!("table {} replay_from at u64::MAX", table.def.id.get()),
                    })?;
            table.attach_pending(Some(next_replay))?;
            // The tree of an index dropped or failed at or below the checkpoint leaves the table
            // (the entry may still list it: the detach came after its last edit). An index the
            // checkpoint's catalog does not list at all was created after the checkpoint, and
            // an install at or above its `T0` named its tree: the tree stays (its flushed
            // entries with it) for the replayed `CreateIndex`, which the end of replay
            // requires.
            if let rizzdb_log::manifest::TableComponent::Lsm(e) = component {
                for (index, _) in e.index_states() {
                    let known = table.indexes.iter().any(|(ix, _)| ix.id == index)
                        || table.pending.iter().any(|(d, _, _)| d.id == index);
                    if known {
                        continue;
                    }
                    // Only a dropped or failed ordered index of this table leaves silently; a
                    // tree for an index the catalog holds for another table, or as a bitmap index,
                    // is corruption.
                    let ours = catalog
                        .indexes
                        .get(&index)
                        .is_some_and(|(def, _)| def.table == id && def.is_ordered());
                    if ours
                        && (catalog.lifecycle.index_dropped.contains_key(&index)
                            || catalog.lifecycle.index_failed.contains_key(&index))
                    {
                        table
                            .table
                            .sink
                            .index_dropped(index, plan.manifest.checkpoint_ts);
                    } else if catalog.indexes.contains_key(&index) {
                        return Err(corrupted(
                            &manifest,
                            format!(
                                "table {id}: the entry lists a tree of index {index}, which \
                                 the checkpoint's catalog does not hold as an ordered index of \
                                 this table"
                            ),
                        ));
                    } else {
                        table.uncreated_trees.push(index);
                    }
                }
            }
            tables.insert(id, table);
        }
        // Recovery step 2: open manifest-registered bitmap index segments (`ADR-0083`, P3: a
        // corrupt or missing `.seg` falls back to rebuilding that index from its table rather than
        // failing open).
        let seg_cache: Arc<dyn SegmentCache> = Arc::new(BlockCacheAdapter::new(
            env.cache.clone(),
            env.files.pool().clone(),
        ));
        let max_delta_bytes =
            ((config.lsm.memtable_bytes() as u64) / 2).clamp(64 * 1024, DEFAULT_MAX_DELTA_BYTES);
        let replay_spill_bytes =
            max_delta_bytes.max((config.lsm.memory_budget / 2).min(128 * 1024 * 1024));
        let mut derived = DerivedReport::default();
        let mut bitmap_segs = BTreeMap::new();
        let mut uncreated_bitmap_segments = BTreeMap::new();
        let mut json_bitmap_segs = BTreeMap::new();
        let mut uncreated_json_bitmap_segments = BTreeMap::new();
        let mut fts_segs = BTreeMap::new();
        let mut uncreated_fts_segments = BTreeMap::new();
        if config.test_load_representations() {
            for (&idx_id, entry) in &plan.manifest.index_segments {
                match entry.family {
                    IndexSegmentFamily::Bitmap => {
                        if let Some((def, _created)) = catalog.indexes.get(&idx_id) {
                            if catalog.lifecycle.index_dropped.contains_key(&idx_id)
                                || catalog.lifecycle.index_failed.contains_key(&idx_id)
                                || !matches!(def.kind, rizzdb_core::IndexKind::Bitmap { .. })
                                || def.table != entry.table
                            {
                                continue;
                            }
                            let Some(t) = tables.get(&entry.table) else {
                                continue;
                            };
                            match open_bitmap_entry(def, &t.def, entry, vfs, &seg_cache) {
                                Ok(seg) => {
                                    bitmap_segs.insert(idx_id, seg);
                                }
                                Err(e) => {
                                    derived.rebuilt.push((
                                        RepKey::Index(idx_id),
                                        format!("segment load failed: {e}"),
                                    ));
                                }
                            }
                        } else {
                            uncreated_bitmap_segments.insert(idx_id, entry.clone());
                        }
                    }
                    IndexSegmentFamily::JsonBitmap => {
                        if let Some((def, _created)) = catalog.indexes.get(&idx_id) {
                            let Some(col) = def.json_bitmap_column() else {
                                continue;
                            };
                            if catalog.lifecycle.index_dropped.contains_key(&idx_id)
                                || catalog.lifecycle.index_failed.contains_key(&idx_id)
                                || def.table != entry.table
                                || !tables.contains_key(&entry.table)
                            {
                                continue;
                            }
                            match open_json_bitmap_entry(def, col, entry, vfs, &seg_cache) {
                                Ok(seg) => {
                                    json_bitmap_segs.insert(idx_id, seg);
                                }
                                Err(e) => {
                                    derived.rebuilt.push((
                                        RepKey::Index(idx_id),
                                        format!("json segment load failed: {e}"),
                                    ));
                                }
                            }
                        } else {
                            uncreated_json_bitmap_segments.insert(idx_id, entry.clone());
                        }
                    }
                    IndexSegmentFamily::Fulltext => {
                        if let Some((def, _created)) = catalog.indexes.get(&idx_id) {
                            let rizzdb_core::IndexKind::Fulltext { columns } = &def.kind else {
                                continue;
                            };
                            if catalog.lifecycle.index_dropped.contains_key(&idx_id)
                                || catalog.lifecycle.index_failed.contains_key(&idx_id)
                                || def.table != entry.table
                                || !tables.contains_key(&entry.table)
                            {
                                continue;
                            }
                            match open_fts_entry(def, columns.clone(), entry, vfs, &seg_cache) {
                                Ok(seg) => {
                                    fts_segs.insert(idx_id, seg);
                                }
                                Err(e) => {
                                    derived.rebuilt.push((
                                        RepKey::Index(idx_id),
                                        format!("fts segment load failed: {e}"),
                                    ));
                                }
                            }
                        } else {
                            uncreated_fts_segments.insert(idx_id, entry.clone());
                        }
                    }
                }
            }
        }
        Ok(Self {
            config,
            manifest,
            locks,
            env,
            vfs,
            seg_cache,
            max_delta_bytes,
            replay_spill_bytes,
            checkpointer,
            tables,
            last_mutation: BTreeMap::new(),
            bitmap_segs,
            uncreated_bitmap_segments,
            json_bitmap_segs,
            uncreated_json_bitmap_segments,
            fts_segs,
            uncreated_fts_segments,
            derived,
            wal_blobs: BTreeMap::new(),
            chunked_ts: None,
            derived_spill_blocked: false,
            chunked_builders: BTreeMap::new(),
        })
    }

    /// Recovery step 4: advance every authority's `applied` to `visible_ts` while preserving
    /// versions down to each table's `prune_horizon` (`<= visible_ts`), and prune only superseded
    /// versions below that horizon.
    ///
    /// First attaches the indexes still pending (created above every replayed record of their
    /// table).
    ///
    /// # Errors
    ///
    /// A pending index's `index_added`.
    pub(crate) fn end_replay_at(
        &mut self,
        visible_ts: Timestamp,
        prune_horizons: &BTreeMap<TableId, Timestamp>,
    ) -> Result<()> {
        // An LSM entry lists every index created at or below its `replay_from` (an install at
        // or above `T0` names every tree of the table), unless the index was dropped since
        // (replayed `DropIndex`).
        for (id, t) in &self.tables {
            if let Some(index) = t.uncreated_trees.first() {
                return Err(corrupted(
                    &self.manifest,
                    format!(
                        "table {id}: the entry lists a tree of index {index}, which neither \
                         the checkpoint's catalog nor the replayed log creates"
                    ),
                ));
            }
            if let Some((index, created)) = t.missing_trees.first() {
                return Err(corrupted(
                    &self.manifest,
                    format!(
                        "table {id}: index {index} created at {created}, at or below \
                         replay_from {}, has no tree in the entry",
                        t.replay_from
                    ),
                ));
            }
        }
        for t in self.tables.values_mut() {
            t.attach_pending(None)?;
        }
        let batch = self.config.test_work_batch().max(1);
        for (&tid, t) in &self.tables {
            let h = prune_horizons
                .get(&tid)
                .copied()
                .unwrap_or(visible_ts)
                .min(visible_ts);
            t.table.durable.end_replay_at(visible_ts, h);
            while t.table.gc.prune(h, batch).more {}
        }
        Ok(())
    }

    fn applies(&self, ts: Timestamp) -> impl Fn(TableId) -> bool + '_ {
        move |t| self.tables.get(&t).is_some_and(|r| r.replay_from < ts)
    }

    fn table(&self, id: TableId) -> &RecoveredTable {
        self.tables
            .get(&id)
            .expect("the meta rules admit only tables of the catalog")
    }
}

/// Table `id`'s definition at `ts` in the plan's history (an ordered index encodes its columns
/// as the table had them when it was created).
fn history_def(plan: &RecoveryPlan, id: TableId, ts: Timestamp) -> Option<&TableDef> {
    plan.history.table_at(id, ts).map(|(def, _)| def)
}

impl RowLookup for EngineReplay<'_> {
    // Authority reads are fallible: a validation read error fails recovery with it, whatever
    // the invalid-record policy (`ReplayTarget::validate`, outer error).
    type Error = Error;

    fn def(&self, table: TableId) -> &TableDef {
        &self.table(table).def
    }

    /// Read at the authority's `applied_through`: every replayed record below `ts` touching the
    /// table was applied and none at or above it, so that is the table's state at `ts − 1`
    /// (reading at `ts − 1` itself would be above the coverage the authority asserts).
    fn live(
        &self,
        table: TableId,
        id: RowId,
    ) -> std::result::Result<Option<OwnedPrev>, Self::Error> {
        let t = self.table(table);
        let at = t.table.sink.applied_through();
        // Through `multi_get`, whose rows carry their version's commit timestamp (a patch's
        // `base_ts` is checked against it).
        let fetched = t.table.reader.multi_get(
            at,
            &[id],
            crate::table::Projection::Rows,
            crate::table::ReadCache::Fill,
        )?;
        Ok(fetched.into_rows().pop().map(|(_, ts, old)| OwnedPrev {
            len: u32::try_from(rizzdb_log::codec::row_len(&old)).unwrap_or(u32::MAX),
            key: t.def.key_of(&old),
            ts,
            row: Some(old),
        }))
    }

    fn key_taken(&self, table: TableId, key: &Key) -> std::result::Result<bool, Self::Error> {
        let t = self.table(table);
        let Some(pk) = t.def.primary_key_index else {
            return Ok(false);
        };
        let at = t.table.sink.applied_through();
        Ok(t.table.reader.index_probe(at, pk, key)?.is_some())
    }

    fn supports_updates(&self, table: TableId) -> bool {
        self.table(table).table.sink.supports_updates()
    }

    /// A table with attached ordered indexes or loaded segmented derived indexes keeps the
    /// superseded row of every mutation, so `apply` builds the old entries of its deltas without
    /// extra storage lookups.
    fn keep_row(&self, table: TableId) -> bool {
        let t = self.table(table);
        !t.indexes.is_empty()
            || !t.pending.is_empty()
            || self.bitmap_segs.values().any(|b| b.def.table == table)
            || self.json_bitmap_segs.values().any(|b| b.def.table == table)
            || self.fts_segs.values().any(|b| b.def.table == table)
    }
}

impl ReplayTarget for EngineReplay<'_> {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.tables.get(&table).map(|t| t.replay_from)
    }

    /// The lowest `replay_from` of the loaded segmented bitmap/JSON-bitmap/FTS indexes over
    /// `table` (replay routing).
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.bitmap_segs
            .values()
            .filter(|b| b.def.table == table)
            .map(|b| b.replay_from)
            .chain(
                self.json_bitmap_segs
                    .values()
                    .filter(|b| b.def.table == table)
                    .map(|b| b.replay_from),
            )
            .chain(
                self.fts_segs
                    .values()
                    .filter(|b| b.def.table == table)
                    .map(|b| b.replay_from),
            )
            .min()
    }

    /// A table created in the replayed tail: an empty authority of the kind the record names
    /// (for `kind_version` 1, the reference authority or the configured columnar test
    /// authority), without a component (`needs_write`: the re-persist writes its file).
    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()> {
        // `CatalogHistory::push` admits only the next table id; checked in release builds too:
        // replacing an authority would drop its rows silently.
        if self.tables.contains_key(&def.id) {
            return Err(corrupted(
                &self.manifest,
                format!(
                    "replayed CreateTable at {ts} for table {} which already exists",
                    def.id
                ),
            ));
        }
        let authority =
            EngineInner::new_authority(self.config, self.locks, self.env, def, ts, 0, None)?;
        let table = RecoveredTable {
            def: def.clone(),
            replay_from: ts,
            table: authority,
            indexes: Vec::new(),
            pending: Vec::new(),
            entry_indexes: None,
            missing_trees: Vec::new(),
            uncreated_trees: Vec::new(),
        };
        self.tables.insert(def.id, table);
        Ok(())
    }

    /// An index created in the replayed tail.
    fn create_index(&mut self, def: &rizzdb_core::IndexDef, ts: Timestamp) -> Result<()> {
        if def.is_ordered() {
            let manifest = self.manifest.clone();
            let table = self.tables.get_mut(&def.table).ok_or_else(|| {
                corrupted(
                    &manifest,
                    format!("replayed CreateIndex for unknown table {}", def.table),
                )
            })?;
            // An install at or above `T0` named every tree of the table, so an LSM entry with
            // `replay_from ≥ T0` that lacks the index's tree is corrupt (an empty tree would lose
            // the flushed entries), unless replay meets its `DropIndex` (the end of replay checks).
            if ts <= table.replay_from
                && table
                    .entry_indexes
                    .as_ref()
                    .is_some_and(|listed| !listed.contains(&def.id))
            {
                table.missing_trees.push((def.id, ts));
            }
            table.uncreated_trees.retain(|i| *i != def.id);
            table.table.sink.index_added(def, &table.def, ts)?;
            table
                .indexes
                .push((rizzdb_index::ordered::OrderedIx::new(def, &table.def), ts));
            return Ok(());
        }
        if matches!(def.kind, rizzdb_core::IndexKind::Bitmap { .. })
            && self.config.test_load_representations()
            && let Some(entry) = self.uncreated_bitmap_segments.remove(&def.id)
            && entry.table == def.table
            && let Some(table) = self.tables.get(&def.table)
        {
            match open_bitmap_entry(def, &table.def, &entry, self.vfs, &self.seg_cache) {
                Ok(seg) => {
                    self.bitmap_segs.insert(def.id, seg);
                }
                Err(e) => {
                    self.derived
                        .rebuilt
                        .push((RepKey::Index(def.id), format!("segment load failed: {e}")));
                }
            }
        }
        if let Some(col) = def.json_bitmap_column()
            && self.config.test_load_representations()
            && let Some(entry) = self.uncreated_json_bitmap_segments.remove(&def.id)
            && entry.table == def.table
            && self.tables.contains_key(&def.table)
        {
            match open_json_bitmap_entry(def, col, &entry, self.vfs, &self.seg_cache) {
                Ok(seg) => {
                    self.json_bitmap_segs.insert(def.id, seg);
                }
                Err(e) => {
                    self.derived.rebuilt.push((
                        RepKey::Index(def.id),
                        format!("json segment load failed: {e}"),
                    ));
                }
            }
        }
        if let rizzdb_core::IndexKind::Fulltext { columns } = &def.kind
            && self.config.test_load_representations()
            && let Some(entry) = self.uncreated_fts_segments.remove(&def.id)
            && entry.table == def.table
            && self.tables.contains_key(&def.table)
        {
            match open_fts_entry(def, columns.clone(), &entry, self.vfs, &self.seg_cache) {
                Ok(seg) => {
                    self.fts_segs.insert(def.id, seg);
                }
                Err(e) => {
                    self.derived.rebuilt.push((
                        RepKey::Index(def.id),
                        format!("fts segment load failed: {e}"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// An index dropped in the replayed tail.
    fn drop_index(&mut self, index: rizzdb_core::IndexId, ts: Timestamp) {
        if let Some(seg) = self.bitmap_segs.remove(&index) {
            let fids: Vec<rizzdb_log::files::FileId> =
                seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                    fid,
                    rizzdb_log::files::FileKind::IndexSegment,
                ));
            }
        }
        self.uncreated_bitmap_segments.remove(&index);
        if let Some(seg) = self.json_bitmap_segs.remove(&index) {
            let fids: Vec<rizzdb_log::files::FileId> =
                seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                    fid,
                    rizzdb_log::files::FileKind::IndexSegment,
                ));
            }
        }
        self.uncreated_json_bitmap_segments.remove(&index);
        if let Some(seg) = self.fts_segs.remove(&index) {
            let fids: Vec<rizzdb_log::files::FileId> =
                seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                    fid,
                    rizzdb_log::files::FileKind::IndexSegment,
                ));
            }
        }
        self.uncreated_fts_segments.remove(&index);
        for table in self.tables.values_mut() {
            table.pending.retain(|(def, _, _)| def.id != index);
            table.missing_trees.retain(|(i, _)| *i != index);
            if let Some(at) = table.indexes.iter().position(|(ix, _)| ix.id == index) {
                table.indexes.remove(at);
                table.table.sink.index_dropped(index, ts);
            }
        }
    }

    /// A table dropped in the replayed tail: drop its authority and any loaded derived segments
    /// so recovery re-persist omits it and `open` never keeps memtables or spawns storage tasks
    /// for it.
    fn drop_table(&mut self, table: TableId, _ts: Timestamp) {
        let dropped_ids: Vec<rizzdb_core::IndexId> = self
            .bitmap_segs
            .iter()
            .filter(|(_, b)| b.def.table == table)
            .map(|(&id, _)| id)
            .collect();
        for id in dropped_ids {
            if let Some(seg) = self.bitmap_segs.remove(&id) {
                let fids: Vec<rizzdb_log::files::FileId> =
                    seg.spilled.iter().map(|(r, _)| r.file.id).collect();
                drop(seg);
                for fid in fids {
                    let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                        fid,
                        rizzdb_log::files::FileKind::IndexSegment,
                    ));
                }
            }
        }
        self.uncreated_bitmap_segments
            .retain(|_, e| e.table != table);
        let dropped_jbm_ids: Vec<rizzdb_core::IndexId> = self
            .json_bitmap_segs
            .iter()
            .filter(|(_, b)| b.def.table == table)
            .map(|(&id, _)| id)
            .collect();
        for id in dropped_jbm_ids {
            if let Some(seg) = self.json_bitmap_segs.remove(&id) {
                let fids: Vec<rizzdb_log::files::FileId> =
                    seg.spilled.iter().map(|(r, _)| r.file.id).collect();
                drop(seg);
                for fid in fids {
                    let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                        fid,
                        rizzdb_log::files::FileKind::IndexSegment,
                    ));
                }
            }
        }
        self.uncreated_json_bitmap_segments
            .retain(|_, e| e.table != table);
        let dropped_fts_ids: Vec<rizzdb_core::IndexId> = self
            .fts_segs
            .iter()
            .filter(|(_, b)| b.def.table == table)
            .map(|(&id, _)| id)
            .collect();
        for id in dropped_fts_ids {
            if let Some(seg) = self.fts_segs.remove(&id) {
                let fids: Vec<rizzdb_log::files::FileId> =
                    seg.spilled.iter().map(|(r, _)| r.file.id).collect();
                drop(seg);
                for fid in fids {
                    let _ = self.vfs.remove(&rizzdb_log::files::file_name(
                        fid,
                        rizzdb_log::files::FileKind::IndexSegment,
                    ));
                }
            }
        }
        self.uncreated_fts_segments.retain(|_, e| e.table != table);
        self.tables.remove(&table);
    }

    /// The table's definition from `ts` on (its authority's `schema_changed`).
    fn alter_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()> {
        let table = self.tables.get_mut(&def.id).ok_or_else(|| {
            corrupted(
                &self.manifest,
                format!("replayed AlterTable for unknown table {}", def.id),
            )
        })?;
        table.def = def.clone();
        table.table.sink.schema_changed(def, ts);
        Ok(())
    }

    fn validate(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
    ) -> Result<std::result::Result<ResolvedRows, String>> {
        validate_commit_rows(record, self.applies(ts), &*self)
    }

    fn validate_chunk(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
        pk_state: &mut rizzdb_log::recovery::ChunkPkState,
    ) -> Result<std::result::Result<ResolvedRows, String>> {
        rizzdb_log::recovery::validate_chunked_rows(record, self.applies(ts), &*self, pk_state)
    }

    fn begin_chunked_commit(&mut self, ts: Timestamp) -> Result<()> {
        self.chunked_ts = Some(ts);
        self.derived_spill_blocked = false;
        self.chunked_builders.clear();
        // Pre-spill any non-empty derived index delta carrying commits strictly older than `ts`
        // so mid-chunk spills during `ts` emit clean `[ts, ts]` delta segments rather than
        // `[older, ts]` followed by `[ts, ts]`. If any pre-spill is skipped (exhausted lease or
        // transient I/O error), block mid-chunk derived spills for this commit.
        let can_spill = |cp: &rizzdb_sync::sync::EngineMutex<Checkpointer>| {
            let (c, _rank) = lock_manifest(cp);
            c.next_id().get() < c.current().next_file_id.get()
        };
        for seg in self.bitmap_segs.values_mut() {
            if !seg.delta.is_empty() && seg.delta.min_ts.is_some_and(|m| m < ts) {
                if !can_spill(self.checkpointer) {
                    self.derived_spill_blocked = true;
                    continue;
                }
                let fid = alloc_segment_file_id(self.checkpointer)?;
                let as_base = seg.base.is_none()
                    && seg.deltas.is_empty()
                    && seg.spilled.is_empty()
                    && seg.delta.live_del.is_empty()
                    && seg.delta.positions.iter().all(|p| p.del.is_empty());
                let spill_ts = seg.delta.max_ts;
                match flush_delta_to_segment(
                    self.vfs,
                    fid,
                    seg.def.id,
                    seg.def.table,
                    seg.positions.clone(),
                    &seg.delta,
                    as_base,
                    seg.lower,
                    spill_ts,
                ) {
                    Ok(seg_ref) => {
                        let expect = BitmapSegmentExpect {
                            def: seg.def.clone(),
                            positions: seg.positions.clone(),
                        };
                        match BitmapSegmentReader::open(
                            self.vfs,
                            &seg_ref,
                            &expect,
                            Arc::clone(&self.seg_cache),
                        ) {
                            Ok(r) => {
                                seg.spilled.push((seg_ref, Arc::new(r)));
                                seg.delta = BitmapDelta::empty(seg.positions.len());
                                seg.lower = seg.lower.max(spill_ts);
                            }
                            Err(e) => {
                                let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                                if !matches!(e, Error::Io { .. }) {
                                    return Err(e);
                                }
                                self.derived_spill_blocked = true;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        if !matches!(e, Error::Io { .. }) {
                            return Err(e);
                        }
                        self.derived_spill_blocked = true;
                    }
                }
            }
        }
        for seg in self.json_bitmap_segs.values_mut() {
            if !seg.active.is_empty() && seg.active.min_ts < ts {
                if !can_spill(self.checkpointer) {
                    self.derived_spill_blocked = true;
                    continue;
                }
                let fid = alloc_segment_file_id(self.checkpointer)?;
                let as_base = seg.base.is_none()
                    && seg.deltas.is_empty()
                    && seg.spilled.is_empty()
                    && seg.active.live_del.is_empty()
                    && seg.active.overflow_any_del.is_empty()
                    && seg.active.del.is_empty();
                let spill_ts = seg.active.max_ts;
                match flush_json_delta_to_segment(
                    self.vfs,
                    fid,
                    seg.def.id,
                    seg.def.table,
                    seg.column,
                    &seg.active,
                    as_base,
                    seg.lower,
                    spill_ts,
                ) {
                    Ok(seg_ref) => {
                        let expect = JsonSegmentExpect {
                            index: seg.def.id,
                            table: seg.def.table,
                            column: seg.column,
                            is_base: seg_ref.is_base,
                        };
                        match JsonBitmapSegmentReader::open(
                            self.vfs,
                            &seg_ref,
                            &expect,
                            Arc::clone(&self.seg_cache),
                        ) {
                            Ok(r) => {
                                seg.spilled.push((seg_ref, Arc::new(r)));
                                seg.active = JsonBitmapDelta::empty();
                                seg.lower = seg.lower.max(spill_ts);
                            }
                            Err(e) => {
                                let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                                if !matches!(e, Error::Io { .. }) {
                                    return Err(e);
                                }
                                self.derived_spill_blocked = true;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        if !matches!(e, Error::Io { .. }) {
                            return Err(e);
                        }
                        self.derived_spill_blocked = true;
                    }
                }
            }
        }
        for seg in self.fts_segs.values_mut() {
            if !seg.active.is_empty() && seg.active.min_ts < ts {
                if !can_spill(self.checkpointer) {
                    self.derived_spill_blocked = true;
                    continue;
                }
                let fid = alloc_segment_file_id(self.checkpointer)?;
                let as_base = seg.base.is_none()
                    && seg.deltas.is_empty()
                    && seg.spilled.is_empty()
                    && seg.active.deleted.is_empty()
                    && seg.active.doc_count_delta >= 0;
                let spill_ts = seg.active.max_ts;
                match flush_fts_delta_to_segment(
                    self.vfs,
                    fid,
                    seg.def.id,
                    seg.def.table,
                    &seg.columns,
                    &seg.active,
                    as_base,
                    seg.lower,
                    spill_ts,
                ) {
                    Ok(seg_ref) => {
                        let expect = FtsSegmentExpect {
                            index: seg.def.id,
                            table: seg.def.table,
                            columns: seg.columns.clone(),
                            is_base: seg_ref.is_base,
                        };
                        match FtsSegmentReader::open(
                            self.vfs,
                            &seg_ref,
                            &expect,
                            Arc::clone(&self.seg_cache),
                        ) {
                            Ok(r) => {
                                seg.spilled.push((seg_ref, Arc::new(r)));
                                seg.active = FtsDelta::empty();
                                seg.lower = seg.lower.max(spill_ts);
                            }
                            Err(e) => {
                                let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                                if !matches!(e, Error::Io { .. }) {
                                    return Err(e);
                                }
                                self.derived_spill_blocked = true;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        if !matches!(e, Error::Io { .. }) {
                            return Err(e);
                        }
                        self.derived_spill_blocked = true;
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_chunked_commit(&mut self, _ts: Timestamp) -> Result<()> {
        self.chunked_ts = None;
        self.derived_spill_blocked = false;
        let builders = std::mem::take(&mut self.chunked_builders);
        for (_, builder) in builders {
            builder.finish(self.checkpointer)?;
        }
        Ok(())
    }

    fn apply(&mut self, record: &CommitRecord, rows: &ResolvedRows) -> Result<()> {
        let prevs = &rows.prevs;
        let ts = record.commit_ts;
        let mut blob_refs = Vec::new();
        record.collect_blob_ids(&mut blob_refs);
        for (table, fid) in blob_refs {
            self.wal_blobs
                .entry(rizzdb_log::files::FileId(fid))
                .or_insert((table, ts));
        }
        let blob_reader = self.env.files.blob_reader();
        // Every mutation of a replayed record counts, including one only a derived component
        // applies (replay routing): a persisted representation replays it.
        for m in &record.mutations {
            self.last_mutation.insert(m.table, ts);
        }
        // The indexes created below `ts` attach before the record applies.
        for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
            if let Some(t) = self.tables.get_mut(&run[0].table) {
                t.attach_pending(Some(ts))?;
            }
        }
        // One `apply` per touched table whose component replays the record, run by run in
        // write-set order (ADR-0024 decision 3).
        debug_assert!(
            record
                .mutations
                .windows(2)
                .all(|w| (w[0].table, w[0].row_id) < (w[1].table, w[1].row_id)),
            "mutations in write-set order"
        );
        let mut applied: Vec<Applied<'_>> = Vec::new();
        // Each mutation's deltas over the indexes created before the record, from the
        // superseded version and the after-image (ADR-0029 decision 5).
        let mut deltas: Vec<Vec<crate::authority::IndexDelta>> =
            Vec::with_capacity(record.mutations.len());
        for ((m, prev), image) in record.mutations.iter().zip(prevs).zip(&rows.images) {
            let Some(t) = self.tables.get(&m.table) else {
                deltas.push(Vec::new());
                continue;
            };
            let live: Vec<rizzdb_index::ordered::OrderedIx> = t
                .indexes
                .iter()
                .filter(|(_, created)| *created < ts)
                .map(|(ix, _)| ix.clone())
                .collect();
            if live.is_empty() {
                deltas.push(Vec::new());
                continue;
            }
            let after = Applied::new(m, image.as_ref(), None).row;
            // `keep_row` kept every superseded row of this table.
            debug_assert!(
                prev.as_ref().is_none_or(|p| p.row.is_some()),
                "engine bug: a superseded version of table {} without its row",
                m.table
            );
            let before = prev.as_ref().and_then(|p| p.row.as_ref());
            let mut idx_cols: Vec<ColumnId> = Vec::new();
            for ix in &live {
                for &c in ix.columns() {
                    if !idx_cols.contains(&c) {
                        idx_cols.push(c);
                    }
                }
            }
            let before_resolved = match before {
                Some(r) => Some(crate::blobs::resolve_row_slots(
                    r,
                    &idx_cols,
                    blob_reader.as_ref(),
                )?),
                None => None,
            };
            let after_resolved = match after {
                Some(r) => Some(crate::blobs::resolve_row_slots(
                    r,
                    &idx_cols,
                    blob_reader.as_ref(),
                )?),
                None => None,
            };
            deltas.push(rizzdb_index::ordered::replay_deltas(
                &live,
                &t.def,
                m.row_id,
                before_resolved.as_deref(),
                after_resolved.as_deref(),
            ));
        }
        let mut at = 0;
        for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
            let run_prevs = &prevs[at..at + run.len()];
            let run_images = &rows.images[at..at + run.len()];
            let run_deltas = &deltas[at..at + run.len()];
            at += run.len();
            let table = run[0].table;
            if !self.applies(ts)(table) {
                continue;
            }
            applied.clear();
            // A patch applies its resolved after-image (`ResolvedRows::images`), as the
            // publish step does.
            applied.extend(
                run.iter()
                    .zip(run_prevs)
                    .zip(run_images)
                    .zip(run_deltas)
                    .map(|(((m, p), image), index)| {
                        let prev = p.as_ref().map(|p| Prev {
                            len: p.len,
                            key: p.key.as_ref(),
                        });
                        Applied::new(m, image.as_ref(), prev).with_index(index)
                    }),
            );
            let chunked_lsm = self.chunked_ts == Some(ts)
                && self
                    .tables
                    .get(&table)
                    .and_then(|t| t.table.storage())
                    .is_some();
            if chunked_lsm {
                let cp = self.checkpointer;
                let builder = match self.chunked_builders.entry(table) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        let Some(lsm) = self.tables.get(&table).and_then(|t| t.table.storage())
                        else {
                            return Err(Error::WalCorrupted {
                                file: "wal".to_owned(),
                                offset: 0,
                                reason: format!("chunked commit table {table} missing LSM storage"),
                            });
                        };
                        e.insert(lsm.begin_chunked_l0(ts, true))
                    }
                };
                builder.push(&applied, cp)?;
            } else {
                let Some(t) = self.tables.get(&table) else {
                    return Err(Error::WalCorrupted {
                        file: "wal".to_owned(),
                        offset: 0,
                        reason: format!("commit references missing table {table}"),
                    });
                };
                t.table.sink.apply(ts, &applied);
                // A memtable apply froze at `memtable_bytes` is spilled to runs installed in
                // memory only (named by the re-persist; no manifest mid-replay), while the
                // pre-replay lease has ids for it (row + one per attached ordered index tree).
                if let Some(lsm) = t.table.storage() {
                    let needed = 1u64.saturating_add(lsm.index_tree_count() as u64);
                    let allowed = || {
                        let (c, _rank) = lock_manifest(self.checkpointer);
                        c.next_id().get().saturating_add(needed) <= c.current().next_file_id.get()
                    };
                    lsm.spill(self.checkpointer, &allowed)?;
                }
            }
        }
        // Recovery step 3 (segmented bitmaps): apply WAL tail mutations above each index's
        // `replay_from` into its in-memory `BitmapDelta`, spilling if it reaches `max_delta_bytes`.
        if !self.bitmap_segs.is_empty() {
            let mut run_at = 0;
            for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
                let run_prevs = &prevs[run_at..run_at + run.len()];
                let run_images = &rows.images[run_at..run_at + run.len()];
                run_at += run.len();
                let table_id = run[0].table;
                let target_ids: Vec<IndexId> = self
                    .bitmap_segs
                    .iter()
                    .filter(|(_, b)| b.def.table == table_id && b.replay_from < ts)
                    .map(|(&id, _)| id)
                    .collect();
                if target_ids.is_empty() {
                    continue;
                }
                let table_replayed = self.applies(ts)(table_id);
                let Some(t) = self.tables.get(&table_id) else {
                    continue;
                };
                let table_def = t.def.clone();
                let reader = t.table.reader.clone();

                // When the table itself already flushed `ts` (`idx.replay_from < ts <= table.replay_from`),
                // read pre-images (at `ts - 1`) and patch after-images (at `ts`) via projected
                // `multi_get` over the union of bitmap-indexed columns.
                let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
                for &idx_id in &target_ids {
                    let Some(seg) = self.bitmap_segs.get(&idx_id) else {
                        continue;
                    };
                    for p in seg.def.bitmap_positions() {
                        col_set.insert(p.column);
                    }
                }
                let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();
                let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                let mut after_patch_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                if !table_replayed {
                    let prev_ts = Timestamp::new(ts.get().saturating_sub(1));
                    let all_ids: Vec<RowId> = run.iter().map(|m| m.row_id).collect();
                    if prev_ts > Timestamp::ZERO {
                        for chunk in all_ids.chunks(4096) {
                            let batch = reader
                                .multi_get(
                                    prev_ts,
                                    chunk,
                                    Projection::Columns {
                                        def: &table_def,
                                        columns: &proj_cols,
                                    },
                                    crate::table::ReadCache::Fill,
                                )?
                                .into_batch()
                                .ok_or_else(|| Error::CheckpointCorrupted {
                                    file: format!("table {table_id}"),
                                    reason: "projected multi_get did not return column batch"
                                        .to_owned(),
                                })?;
                            for (j, &rid) in batch.row_ids.iter().enumerate() {
                                old_by_row
                                    .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                            }
                        }
                    }
                    let patch_ids: Vec<RowId> = run
                        .iter()
                        .filter(|m| matches!(m.op, MutationOp::Patch { .. }))
                        .map(|m| m.row_id)
                        .collect();
                    for chunk in patch_ids.chunks(4096) {
                        let batch = reader
                            .multi_get(
                                ts,
                                chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &proj_cols,
                                },
                                crate::table::ReadCache::Fill,
                            )?
                            .into_batch()
                            .ok_or_else(|| Error::CheckpointCorrupted {
                                file: format!("table {table_id}"),
                                reason: "projected multi_get did not return column batch"
                                    .to_owned(),
                            })?;
                        for (j, &rid) in batch.row_ids.iter().enumerate() {
                            after_patch_by_row
                                .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                        }
                    }
                }

                for idx_id in target_ids {
                    let Some(seg) = self.bitmap_segs.get_mut(&idx_id) else {
                        continue;
                    };
                    let positions = seg.def.bitmap_positions();
                    let mut pos_proj_idx = Vec::with_capacity(positions.len());
                    for p in positions {
                        let idx = proj_cols.binary_search(&p.column).map_err(|_| {
                            Error::CheckpointCorrupted {
                                file: format!("index {idx_id}"),
                                reason: format!(
                                    "bitmap column {} missing from projection",
                                    p.column
                                ),
                            }
                        })?;
                        pos_proj_idx.push(idx);
                    }
                    let mut changes = Vec::with_capacity(run.len());
                    for (i, m) in run.iter().enumerate() {
                        let old_codes = if table_replayed {
                            if let Some(r) = run_prevs[i].as_ref().and_then(|p| p.row.as_ref()) {
                                let mut codes = Vec::with_capacity(positions.len());
                                for p in positions {
                                    let val = crate::blobs::resolve_slot_cow(
                                        r,
                                        &table_def,
                                        p.column,
                                        blob_reader.as_ref(),
                                    )?;
                                    codes.push(p.code_of(val.as_ref()));
                                }
                                Some(codes)
                            } else {
                                None
                            }
                        } else {
                            old_by_row.get(&m.row_id).map(|vals| {
                                positions
                                    .iter()
                                    .zip(&pos_proj_idx)
                                    .map(|(p, &pi)| p.code_of(&vals[pi]))
                                    .collect::<Vec<Value>>()
                            })
                        };
                        let new_codes = if table_replayed {
                            if let Some(r) = Applied::new(m, run_images[i].as_ref(), None).row {
                                let mut codes = Vec::with_capacity(positions.len());
                                for p in positions {
                                    let val = crate::blobs::resolve_slot_cow(
                                        r,
                                        &table_def,
                                        p.column,
                                        blob_reader.as_ref(),
                                    )?;
                                    codes.push(p.code_of(val.as_ref()));
                                }
                                Some(codes)
                            } else {
                                None
                            }
                        } else {
                            match &m.op {
                                MutationOp::Put(r) => {
                                    let mut codes = Vec::with_capacity(positions.len());
                                    for p in positions {
                                        let val = crate::blobs::resolve_slot_cow(
                                            r,
                                            &table_def,
                                            p.column,
                                            blob_reader.as_ref(),
                                        )?;
                                        codes.push(p.code_of(val.as_ref()));
                                    }
                                    Some(codes)
                                }
                                MutationOp::Delete => None,
                                MutationOp::Patch { .. } => {
                                    after_patch_by_row.get(&m.row_id).map(|vals| {
                                        positions
                                            .iter()
                                            .zip(&pos_proj_idx)
                                            .map(|(p, &pi)| p.code_of(&vals[pi]))
                                            .collect::<Vec<Value>>()
                                    })
                                }
                            }
                        };
                        if old_codes == new_codes {
                            continue;
                        }
                        changes.push(BitmapRowChange {
                            row_seq: m.row_id.sequence,
                            old_codes,
                            new_codes,
                        });
                    }
                    if !changes.is_empty() {
                        seg.delta.apply_batch(ts, &changes);
                        seg.replayed = true;
                        seg.upper = seg.upper.max(ts);
                        if seg.delta.approx_bytes() >= self.replay_spill_bytes
                            && !(self.chunked_ts == Some(ts) && self.derived_spill_blocked)
                        {
                            let can_spill = {
                                let (c, _rank) = lock_manifest(self.checkpointer);
                                c.next_id().get() < c.current().next_file_id.get()
                            };
                            if can_spill {
                                let fid = alloc_segment_file_id(self.checkpointer)?;
                                let as_base = self.chunked_ts != Some(ts)
                                    && seg.base.is_none()
                                    && seg.deltas.is_empty()
                                    && seg.spilled.is_empty()
                                    && seg.delta.live_del.is_empty()
                                    && seg.delta.positions.iter().all(|p| p.del.is_empty());
                                match flush_delta_to_segment(
                                    self.vfs,
                                    fid,
                                    seg.def.id,
                                    seg.def.table,
                                    seg.positions.clone(),
                                    &seg.delta,
                                    as_base,
                                    seg.lower,
                                    ts,
                                ) {
                                    Ok(seg_ref) => {
                                        let expect = BitmapSegmentExpect {
                                            def: seg.def.clone(),
                                            positions: seg.positions.clone(),
                                        };
                                        match BitmapSegmentReader::open(
                                            self.vfs,
                                            &seg_ref,
                                            &expect,
                                            Arc::clone(&self.seg_cache),
                                        ) {
                                            Ok(r) => {
                                                seg.spilled.push((seg_ref, Arc::new(r)));
                                                seg.delta = BitmapDelta::empty(seg.positions.len());
                                                seg.lower = seg.lower.max(ts);
                                            }
                                            Err(e) => {
                                                let _ = self.vfs.remove(&file_name(
                                                    fid,
                                                    FileKind::IndexSegment,
                                                ));
                                                if !matches!(e, Error::Io { .. }) {
                                                    return Err(e);
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = self
                                            .vfs
                                            .remove(&file_name(fid, FileKind::IndexSegment));
                                        if !matches!(e, Error::Io { .. }) {
                                            return Err(e);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Recovery step 3b (segmented JSON bitmaps): apply WAL tail mutations above each index's
        // `replay_from` into its in-memory `JsonBitmapDelta`, spilling if it reaches
        // `max_delta_bytes`.
        if !self.json_bitmap_segs.is_empty() {
            let mut run_at = 0;
            for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
                let run_prevs = &prevs[run_at..run_at + run.len()];
                let run_images = &rows.images[run_at..run_at + run.len()];
                run_at += run.len();
                let table_id = run[0].table;
                let target_ids: Vec<IndexId> = self
                    .json_bitmap_segs
                    .iter()
                    .filter(|(_, b)| b.def.table == table_id && b.replay_from < ts)
                    .map(|(&id, _)| id)
                    .collect();
                if target_ids.is_empty() {
                    continue;
                }
                let table_replayed = self.applies(ts)(table_id);
                let Some(t) = self.tables.get(&table_id) else {
                    continue;
                };
                let table_def = t.def.clone();
                let reader = t.table.reader.clone();

                let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
                for &idx_id in &target_ids {
                    if let Some(seg) = self.json_bitmap_segs.get(&idx_id) {
                        col_set.insert(seg.column);
                    }
                }
                let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();
                let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                let mut after_patch_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                if !table_replayed {
                    let prev_ts = Timestamp::new(ts.get().saturating_sub(1));
                    let all_ids: Vec<RowId> = run.iter().map(|m| m.row_id).collect();
                    if prev_ts > Timestamp::ZERO {
                        for chunk in all_ids.chunks(4096) {
                            let batch = reader
                                .multi_get(
                                    prev_ts,
                                    chunk,
                                    Projection::Columns {
                                        def: &table_def,
                                        columns: &proj_cols,
                                    },
                                    crate::table::ReadCache::Fill,
                                )?
                                .into_batch()
                                .ok_or_else(|| Error::CheckpointCorrupted {
                                    file: format!("table {table_id}"),
                                    reason: "projected multi_get did not return column batch"
                                        .to_owned(),
                                })?;
                            for (j, &rid) in batch.row_ids.iter().enumerate() {
                                old_by_row
                                    .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                            }
                        }
                    }
                    let patch_ids: Vec<RowId> = run
                        .iter()
                        .filter(|m| matches!(m.op, MutationOp::Patch { .. }))
                        .map(|m| m.row_id)
                        .collect();
                    for chunk in patch_ids.chunks(4096) {
                        let batch = reader
                            .multi_get(
                                ts,
                                chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &proj_cols,
                                },
                                crate::table::ReadCache::Fill,
                            )?
                            .into_batch()
                            .ok_or_else(|| Error::CheckpointCorrupted {
                                file: format!("table {table_id}"),
                                reason: "projected multi_get did not return column batch"
                                    .to_owned(),
                            })?;
                        for (j, &rid) in batch.row_ids.iter().enumerate() {
                            after_patch_by_row
                                .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                        }
                    }
                }

                for idx_id in target_ids {
                    let Some(seg) = self.json_bitmap_segs.get_mut(&idx_id) else {
                        continue;
                    };
                    let col = seg.column;
                    let col_proj_idx =
                        proj_cols
                            .binary_search(&col)
                            .map_err(|_| Error::CheckpointCorrupted {
                                file: format!("index {idx_id}"),
                                reason: format!("json bitmap column {col} missing from projection"),
                            })?;
                    let mut changes = Vec::with_capacity(run.len());
                    for (i, m) in run.iter().enumerate() {
                        let old_val = if table_replayed {
                            if let Some(r) = run_prevs[i].as_ref().and_then(|p| p.row.as_ref()) {
                                Some(
                                    crate::blobs::resolve_slot_cow(
                                        r,
                                        &table_def,
                                        col,
                                        blob_reader.as_ref(),
                                    )?
                                    .into_owned(),
                                )
                            } else {
                                None
                            }
                        } else {
                            old_by_row
                                .get(&m.row_id)
                                .map(|vals| vals[col_proj_idx].clone())
                        };
                        let new_val = if table_replayed {
                            if let Some(r) = Applied::new(m, run_images[i].as_ref(), None).row {
                                Some(
                                    crate::blobs::resolve_slot_cow(
                                        r,
                                        &table_def,
                                        col,
                                        blob_reader.as_ref(),
                                    )?
                                    .into_owned(),
                                )
                            } else {
                                None
                            }
                        } else {
                            match &m.op {
                                MutationOp::Put(r) => Some(
                                    crate::blobs::resolve_slot_cow(
                                        r,
                                        &table_def,
                                        col,
                                        blob_reader.as_ref(),
                                    )?
                                    .into_owned(),
                                ),
                                MutationOp::Delete => None,
                                MutationOp::Patch { .. } => after_patch_by_row
                                    .get(&m.row_id)
                                    .map(|vals| vals[col_proj_idx].clone()),
                            }
                        };
                        if old_val == new_val {
                            continue;
                        }
                        changes.push(JsonRowChange {
                            row_id: m.row_id.sequence,
                            old: old_val.as_ref().map(PreparedJsonKeySet::from_value),
                            new: new_val.as_ref().map(PreparedJsonKeySet::from_value),
                        });
                    }
                    if !changes.is_empty() {
                        seg.active.apply_batch(ts, &changes);
                        if seg.active.approx_bytes() >= self.replay_spill_bytes
                            && !(self.chunked_ts == Some(ts) && self.derived_spill_blocked)
                        {
                            let can_spill = {
                                let (c, _rank) = lock_manifest(self.checkpointer);
                                c.next_id().get() < c.current().next_file_id.get()
                            };
                            if can_spill {
                                let fid = alloc_segment_file_id(self.checkpointer)?;
                                let as_base = self.chunked_ts != Some(ts)
                                    && seg.base.is_none()
                                    && seg.deltas.is_empty()
                                    && seg.spilled.is_empty()
                                    && seg.active.live_del.is_empty()
                                    && seg.active.overflow_any_del.is_empty()
                                    && seg.active.del.is_empty();
                                match flush_json_delta_to_segment(
                                    self.vfs,
                                    fid,
                                    seg.def.id,
                                    seg.def.table,
                                    seg.column,
                                    &seg.active,
                                    as_base,
                                    seg.lower,
                                    ts,
                                ) {
                                    Ok(seg_ref) => {
                                        let expect = JsonSegmentExpect {
                                            index: seg.def.id,
                                            table: seg.def.table,
                                            column: seg.column,
                                            is_base: seg_ref.is_base,
                                        };
                                        match JsonBitmapSegmentReader::open(
                                            self.vfs,
                                            &seg_ref,
                                            &expect,
                                            Arc::clone(&self.seg_cache),
                                        ) {
                                            Ok(r) => {
                                                seg.spilled.push((seg_ref, Arc::new(r)));
                                                seg.active = JsonBitmapDelta::empty();
                                                seg.lower = seg.lower.max(ts);
                                            }
                                            Err(e) => {
                                                let _ = self.vfs.remove(&file_name(
                                                    fid,
                                                    FileKind::IndexSegment,
                                                ));
                                                if !matches!(e, Error::Io { .. }) {
                                                    return Err(e);
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = self
                                            .vfs
                                            .remove(&file_name(fid, FileKind::IndexSegment));
                                        if !matches!(e, Error::Io { .. }) {
                                            return Err(e);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Recovery step 3c (segmented FTS): apply WAL tail mutations above each index's
        // `replay_from` into its in-memory `FtsDelta`, spilling if it reaches `max_delta_bytes`.
        if !self.fts_segs.is_empty() {
            let mut run_at = 0;
            let mut old_title = String::new();
            let mut old_body = String::new();
            let mut new_title = String::new();
            let mut new_body = String::new();
            let mut scratch = FtsInsertScratch::default();
            for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
                let run_prevs = &prevs[run_at..run_at + run.len()];
                let run_images = &rows.images[run_at..run_at + run.len()];
                run_at += run.len();
                let table_id = run[0].table;
                let target_ids: Vec<IndexId> = self
                    .fts_segs
                    .iter()
                    .filter(|(_, b)| b.def.table == table_id && b.replay_from < ts)
                    .map(|(&id, _)| id)
                    .collect();
                if target_ids.is_empty() {
                    continue;
                }
                let table_replayed = self.applies(ts)(table_id);
                let Some(t) = self.tables.get(&table_id) else {
                    continue;
                };
                let table_def = t.def.clone();
                let reader = t.table.reader.clone();

                let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
                for &idx_id in &target_ids {
                    let Some(seg) = self.fts_segs.get(&idx_id) else {
                        continue;
                    };
                    for &c in &seg.columns {
                        col_set.insert(c);
                    }
                }
                let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();
                let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                let mut after_patch_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
                if !table_replayed {
                    let prev_ts = Timestamp::new(ts.get().saturating_sub(1));
                    let all_ids: Vec<RowId> = run.iter().map(|m| m.row_id).collect();
                    if prev_ts > Timestamp::ZERO {
                        for chunk in all_ids.chunks(4096) {
                            let batch = reader
                                .multi_get(
                                    prev_ts,
                                    chunk,
                                    Projection::Columns {
                                        def: &table_def,
                                        columns: &proj_cols,
                                    },
                                    crate::table::ReadCache::Fill,
                                )?
                                .into_batch()
                                .ok_or_else(|| Error::CheckpointCorrupted {
                                    file: format!("table {table_id}"),
                                    reason: "projected multi_get did not return column batch"
                                        .to_owned(),
                                })?;
                            for (j, &rid) in batch.row_ids.iter().enumerate() {
                                old_by_row
                                    .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                            }
                        }
                    }
                    let patch_ids: Vec<RowId> = run
                        .iter()
                        .filter(|m| matches!(m.op, MutationOp::Patch { .. }))
                        .map(|m| m.row_id)
                        .collect();
                    for chunk in patch_ids.chunks(4096) {
                        let batch = reader
                            .multi_get(
                                ts,
                                chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &proj_cols,
                                },
                                crate::table::ReadCache::Fill,
                            )?
                            .into_batch()
                            .ok_or_else(|| Error::CheckpointCorrupted {
                                file: format!("table {table_id}"),
                                reason: "projected multi_get did not return column batch"
                                    .to_owned(),
                            })?;
                        for (j, &rid) in batch.row_ids.iter().enumerate() {
                            after_patch_by_row
                                .insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
                        }
                    }
                }

                for idx_id in target_ids {
                    let Some(seg) = self.fts_segs.get_mut(&idx_id) else {
                        continue;
                    };
                    let mut col_proj_indices = Vec::with_capacity(seg.columns.len());
                    for c in &seg.columns {
                        let idx =
                            proj_cols
                                .binary_search(c)
                                .map_err(|_| Error::CheckpointCorrupted {
                                    file: format!("index {idx_id}"),
                                    reason: format!("fts column {c} missing from projection"),
                                })?;
                        col_proj_indices.push(idx);
                    }
                    let mut changes = Vec::with_capacity(run.len());
                    for (i, m) in run.iter().enumerate() {
                        let old_exists = if table_replayed {
                            if let Some(r) = run_prevs[i].as_ref().and_then(|p| p.row.as_ref()) {
                                let resolved = crate::blobs::resolve_row_slots(
                                    r,
                                    &seg.columns,
                                    blob_reader.as_ref(),
                                )?;
                                extract_title_body_into(
                                    resolved.as_ref(),
                                    &table_def,
                                    &seg.columns,
                                    &mut old_title,
                                    &mut old_body,
                                );
                                true
                            } else {
                                old_title.clear();
                                old_body.clear();
                                false
                            }
                        } else if let Some(vals) = old_by_row.get(&m.row_id) {
                            extract_vals_title_body(
                                vals,
                                &col_proj_indices,
                                &mut old_title,
                                &mut old_body,
                            );
                            true
                        } else {
                            old_title.clear();
                            old_body.clear();
                            false
                        };

                        let new_exists = if table_replayed {
                            if let Some(r) = Applied::new(m, run_images[i].as_ref(), None).row {
                                let resolved = crate::blobs::resolve_row_slots(
                                    r,
                                    &seg.columns,
                                    blob_reader.as_ref(),
                                )?;
                                extract_title_body_into(
                                    resolved.as_ref(),
                                    &table_def,
                                    &seg.columns,
                                    &mut new_title,
                                    &mut new_body,
                                );
                                true
                            } else {
                                new_title.clear();
                                new_body.clear();
                                false
                            }
                        } else {
                            match &m.op {
                                MutationOp::Put(r) => {
                                    let resolved = crate::blobs::resolve_row_slots(
                                        r,
                                        &seg.columns,
                                        blob_reader.as_ref(),
                                    )?;
                                    extract_title_body_into(
                                        resolved.as_ref(),
                                        &table_def,
                                        &seg.columns,
                                        &mut new_title,
                                        &mut new_body,
                                    );
                                    true
                                }
                                MutationOp::Delete => {
                                    new_title.clear();
                                    new_body.clear();
                                    false
                                }
                                MutationOp::Patch { .. } => {
                                    if let Some(vals) = after_patch_by_row.get(&m.row_id) {
                                        extract_vals_title_body(
                                            vals,
                                            &col_proj_indices,
                                            &mut new_title,
                                            &mut new_body,
                                        );
                                        true
                                    } else {
                                        new_title.clear();
                                        new_body.clear();
                                        false
                                    }
                                }
                            }
                        };

                        if old_exists == new_exists
                            && (!old_exists || (old_title == new_title && old_body == new_body))
                        {
                            continue;
                        }
                        let old_doc_len = old_exists.then(|| {
                            PreparedFtsDoc::doc_len_of_text(&old_title, &old_body, &mut scratch)
                        });
                        let new_doc = new_exists.then(|| {
                            PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch)
                        });
                        changes.push(FtsRowChange {
                            row_id: m.row_id.sequence,
                            old_doc_len,
                            new_doc,
                        });
                    }
                    if !changes.is_empty() {
                        seg.active.apply_batch(ts, &changes);
                        if seg.active.approx_bytes() >= self.replay_spill_bytes
                            && !(self.chunked_ts == Some(ts) && self.derived_spill_blocked)
                        {
                            let can_spill = {
                                let (c, _rank) = lock_manifest(self.checkpointer);
                                c.next_id().get() < c.current().next_file_id.get()
                            };
                            if can_spill {
                                let fid = alloc_segment_file_id(self.checkpointer)?;
                                let as_base = self.chunked_ts != Some(ts)
                                    && seg.base.is_none()
                                    && seg.deltas.is_empty()
                                    && seg.spilled.is_empty()
                                    && seg.active.deleted.is_empty()
                                    && seg.active.doc_count_delta >= 0;
                                match flush_fts_delta_to_segment(
                                    self.vfs,
                                    fid,
                                    seg.def.id,
                                    seg.def.table,
                                    &seg.columns,
                                    &seg.active,
                                    as_base,
                                    seg.lower,
                                    ts,
                                ) {
                                    Ok(seg_ref) => {
                                        let expect = FtsSegmentExpect {
                                            index: seg.def.id,
                                            table: seg.def.table,
                                            columns: seg.columns.clone(),
                                            is_base: seg_ref.is_base,
                                        };
                                        match FtsSegmentReader::open(
                                            self.vfs,
                                            &seg_ref,
                                            &expect,
                                            Arc::clone(&self.seg_cache),
                                        ) {
                                            Ok(r) => {
                                                seg.spilled.push((seg_ref, Arc::new(r)));
                                                seg.active = FtsDelta::empty();
                                                seg.lower = seg.lower.max(ts);
                                            }
                                            Err(e) => {
                                                let _ = self.vfs.remove(&file_name(
                                                    fid,
                                                    FileKind::IndexSegment,
                                                ));
                                                if !matches!(e, Error::Io { .. }) {
                                                    return Err(e);
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = self
                                            .vfs
                                            .remove(&file_name(fid, FileKind::IndexSegment));
                                        if !matches!(e, Error::Io { .. }) {
                                            return Err(e);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// `Engine::open`'s recovery, returning the initial directory listing captured by `recovery::plan`.
pub(crate) fn open(
    vfs: Arc<dyn Vfs>,
    mut config: EngineConfig,
) -> Result<(EngineInner, Vec<String>)> {
    let counters = Arc::<crate::storage::StorageCounters>::default();
    let vfs = crate::checked_vfs::CheckedVfs::wrap(vfs, counters.vfs_counters());
    #[cfg(feature = "testing")]
    let probe = config.durable.phase_probe.clone();
    // The phase probe exists only with the `testing` feature.
    #[cfg(feature = "testing")]
    let mark = |phase: Phase| {
        if let Some(p) = &probe {
            p.set(phase);
        }
    };
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRead);
    let locks = Arc::new(LockStats::new(config.lock_stats));
    let mut plan = recovery::plan(&vfs)?;
    // Reclaim any preallocated leftover WAL spare segments before replay spills runs or index
    // segments so recovery after an `ENOSPC` crash does not fail while dead spare space sits on
    // disk. Spare files are never referenced by any manifest or WAL record.
    for name in plan.names() {
        if rizzdb_log::wal::is_spare_name(name) {
            let _ = vfs.remove(name);
        }
    }
    let checkpointer = plan.checkpointer(vfs.clone());
    let env = crate::open::lsm_env(vfs.clone(), checkpointer.retire_queue(), &config, counters);
    // lock: rank::MANIFEST (recovery checkpointer)
    let manifest = rizzdb_sync::sync::EngineMutex::new(checkpointer);
    let mut target = EngineReplay::open(&mut plan, &config, &locks, &env, &manifest, vfs.as_ref())?;
    // With LSM tables replay spills; the lease counts a quarter memtable of WAL bytes per
    // spill unit (4 ids each: two runs, with slack for memtables whose heap exceeds their WAL
    // bytes). A spill the lease cannot cover is skipped (the memtable stays frozen;
    // `LsmStatus::spills_skipped`).
    let spilling =
        config.row_storage.is_lsm() || target.tables.values().any(|t| t.table.storage().is_some());
    // Replay reads one segment at a time: with LSM tables new segments are capped so a
    // reopen's memory stays within the budget (older, larger segments are read as written).
    let segment_size = if spilling {
        config.durable.segment_size.min(config.lsm.segment_cap())
    } else {
        config.durable.segment_size
    };
    let spill_unit = spilling.then(|| (config.lsm.memtable_bytes() as u64 / 4).max(1));
    let mut pre_replay_orphans = Vec::new();
    let leased = {
        let (mut c, _rank) = lock_manifest(&manifest);
        let leased = extend_lease_before_replay(&plan, &mut c, spill_unit)?;
        if leased && !plan.newer_manifest_exists {
            // `extend_lease_before_replay` durably installed a new manifest (`ADR-0018`), so dead
            // pre-crash orphans and `.tmp` leftovers can be reclaimed before WAL replay writes
            // new runs or index segments (preserving headroom after an `ENOSPC` crash).
            // Skip `.blb` orphans until after WAL replay registers any WAL-committed blobs
            // (`ADR-0089`).
            let _ = c.remove_leftovers(plan.names());
            if let Ok(removed) = c.remove_non_blob_orphans() {
                pre_replay_orphans = removed;
            }
        }
        leased
    };
    // Account for WAL replay's active segment buffer and replay working state against
    // `MemoryManager` (`MaintenanceRecovery`) so evictable caches shrink proportionally during
    // replay and return to steady-state capacity once replay drops its guard.
    let replay_work_bytes = segment_size
        .saturating_mul(2)
        .saturating_add(config.lsm.write_buffer_bytes());
    let replay_guard = env.memory.reserve_tracked(
        rizzdb_core::MemoryClass::MaintenanceRecovery,
        replay_work_bytes,
    );
    env.reconcile_caches();
    let replayed = recovery::replay(
        vfs.as_ref(),
        &mut plan,
        &mut target,
        config.durable.invalid_record,
    )?;
    // Preserve every row version >= each table's earliest loaded derived index `replay_from`
    // across Step 5a table persistence so a crash or `ENOSPC` before Step 5b still leaves every
    // `ts - 1` pre-image readable on the next reopen (`ADR-0083`). Final pruning to each table's
    // post-Step-5b horizon runs only after Step 5b's manifest install succeeds.
    let preserve_horizons: BTreeMap<TableId, Timestamp> = target
        .tables
        .keys()
        .map(|&tid| {
            let h = target
                .derived_replay_from(tid)
                .map_or(replayed.visible_ts, |d| d.min(replayed.visible_ts));
            (tid, h)
        })
        .collect();
    let step5a_horizon = preserve_horizons
        .values()
        .copied()
        .min()
        .unwrap_or(replayed.visible_ts);
    target.end_replay_at(replayed.visible_ts, &preserve_horizons)?;
    drop(replay_guard);
    env.reconcile_caches();

    // Validate every `.blb` file referenced by replayed WAL records or manifested LSM runs that
    // is not yet in the manifest (`ADR-0089`), so Step 5 registers them before `recovery::finish`
    // sweeps orphans.
    let mut recovered_blobs: Vec<rizzdb_log::manifest::BlobEntry> = Vec::new();
    {
        let (c, _rank) = lock_manifest(&manifest);
        let current_blobs = &c.current().blobs;
        let mut discovered = std::mem::take(&mut target.wal_blobs);
        for (&table_id, recovered) in &target.tables {
            let mut live_ids = std::collections::HashSet::new();
            recovered.table.gc.collect_live_blob_ids(&mut live_ids);
            for fid in live_ids {
                discovered
                    .entry(fid)
                    .or_insert((table_id, replayed.visible_ts));
            }
        }
        for (fid, (table, created_ts)) in discovered {
            if current_blobs.contains_key(&fid) {
                continue;
            }
            let (file, _) = rizzdb_log::blob::validate_blob_file_unreferenced(vfs.as_ref(), fid)?;
            recovered_blobs.push(rizzdb_log::manifest::BlobEntry {
                table,
                file,
                created_ts,
            });
        }
    }

    let visible_ts = replayed.visible_ts;
    let mut derived = std::mem::take(&mut target.derived);
    let mut bitmap_segs = std::mem::take(&mut target.bitmap_segs);
    let mut json_bitmap_segs = std::mem::take(&mut target.json_bitmap_segs);
    let mut fts_segs = std::mem::take(&mut target.fts_segs);
    let seg_cache = Arc::clone(&target.seg_cache);
    let max_delta_bytes = target.max_delta_bytes;
    let history = Arc::new(std::mem::take(&mut plan.history));

    // Step 5: the engine checkpoint at `visible_ts` (no pin: nothing runs concurrently).
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRepersist);
    let needed = replayed.replayed > 0 || replayed.torn_tail || replayed.truncated.is_some();
    let last_mutation = std::mem::take(&mut target.last_mutation);
    let table_defs: BTreeMap<TableId, TableDef> = target
        .tables
        .iter()
        .map(|(&id, t)| (id, t.def.clone()))
        .collect();
    let tables: BTreeMap<TableId, Arc<Table>> = target
        .tables
        .into_iter()
        .map(|(id, t)| (id, t.table))
        .collect();

    // Step 5a: when both table replay checkpointing and live derived indexes are present,
    // persist the tables first and immediately reclaim WAL segments already covered by
    // `min(tables=visible_ts, existing_index_segments)`. This frees obsolete WAL space before
    // derived index deltas write new `.seg` files (critical after an `ENOSPC` crash).
    let has_live_derived = replayed.meta.indexes.iter().any(|(&id, (def, _))| {
        !replayed.meta.lifecycle.index_dropped.contains_key(&id)
            && !replayed.meta.lifecycle.index_failed.contains_key(&id)
            && tables.contains_key(&def.table)
            && matches!(
                def.kind,
                rizzdb_core::IndexKind::Bitmap { .. }
                    | rizzdb_core::IndexKind::JsonBitmap { .. }
                    | rizzdb_core::IndexKind::Fulltext { .. }
            )
    });
    let mut manifest_updated = false;
    let mut tables_persisted = false;
    let mut step5a_blob_ops = Vec::new();
    if needed && has_live_derived {
        if step5a_horizon < visible_ts {
            rizzdb_log::probe::code_probe("recovery.step5a_preserved_preimages");
        }
        if !recovered_blobs.is_empty() {
            step5a_blob_ops.push(EditOp::AddBlobs {
                blobs: std::mem::take(&mut recovered_blobs),
            });
        }
        let header = replayed.meta.clone();
        let captured = tables
            .iter()
            .map(|(&id, t)| {
                let next_sequence = header.tables.get(&id).map_or(0, |t| t.next_sequence);
                CapturedTable {
                    id,
                    table: (*t).clone(),
                    ticket: t.durable.begin_checkpoint(header.visible_ts, next_sequence),
                }
            })
            .collect();
        let capture = CheckpointCapture::for_recovery(header, history.clone(), captured);
        write_and_install_with_bitmaps(
            &manifest,
            &vfs,
            &capture,
            None,
            None,
            None,
            None,
            None,
            false,
            step5a_horizon,
            step5a_blob_ops,
        )?;
        tables_persisted = true;
        manifest_updated = true;
        if replayed.truncated.is_none()
            && let Ok(segs) = rizzdb_log::wal::list_segments(vfs.as_ref())
        {
            let seg_list = rizzdb_log::wal::SegmentList::new(segs);
            for &(first_seg_ts, commit_ts) in &replayed.chunk_segment_pins {
                seg_list.pin_chunk_span(first_seg_ts, commit_ts);
            }
            let (mut c, _rank) = lock_manifest(&manifest);
            c.set_segments(seg_list);
            c.cleanup();
        }
        if rizzdb_log::probe::buggify("recovery.fail_after_step5a") {
            return Err(Error::Io {
                op: "step5a_buggify_crash",
                file: "MANIFEST".to_owned(),
                message: "injected crash between Step 5a and Step 5b".to_owned(),
            });
        }
    }

    // Finalize every live bitmap index: flush replayed deltas to `.seg` (no full rebuild) or
    // build a fresh base `.seg` for any index absent from `manifest.index_segments` (mid-CREATE
    // crash, P3 corrupt-segment fallback, legacy DB, or `load_representations = false`).
    let mut extra_ops: Vec<EditOp> = Vec::new();
    if !recovered_blobs.is_empty() {
        extra_ops.push(EditOp::AddBlobs {
            blobs: recovered_blobs,
        });
    }
    let mut staged_seg_files: Vec<rizzdb_log::files::FileId> = Vec::new();
    let mut recovered_bitmaps: Vec<RecoveredBitmapLive> = Vec::new();
    let mut derived_loaded: Vec<RepKey> = Vec::new();
    let mut bytes_read: u64 = 0;
    let mut bytes_written: u64 = 0;

    let live_bitmaps: Vec<(IndexId, IndexDef)> = replayed
        .meta
        .bitmap_indexes()
        .map(|(&id, (def, _))| (id, def.clone()))
        .collect();

    let cleanup_staged = |vfs: &dyn Vfs, files: &[rizzdb_log::files::FileId]| {
        for &fid in files {
            let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
        }
    };

    for (idx_id, def) in live_bitmaps {
        let key = RepKey::Index(idx_id);
        if let Some(mut seg) = bitmap_segs.remove(&idx_id) {
            bytes_read = bytes_read.saturating_add(seg.bytes_read);
            let mut has_base = seg.base.is_some();
            let mut has_deltas = !seg.deltas.is_empty();
            for (seg_ref, seg_reader) in seg.spilled.drain(..) {
                staged_seg_files.push(seg_ref.file.id);
                bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                if seg_ref.is_base {
                    seg.base = Some(seg_reader);
                    has_base = true;
                } else {
                    seg.deltas.push(seg_reader);
                    has_deltas = true;
                }
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Flush {
                        table: def.table,
                        family: IndexSegmentFamily::Bitmap,
                        segment: seg_ref,
                        replay_from: seg_ref.max_ts,
                    },
                });
                seg.replay_from = seg.replay_from.max(seg_ref.max_ts);
            }
            if !seg.delta.is_empty() {
                let fid = match alloc_segment_file_id(&manifest) {
                    Ok(fid) => fid,
                    Err(e) => {
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                let as_base = !has_base
                    && !has_deltas
                    && seg.delta.live_del.is_empty()
                    && seg.delta.positions.iter().all(|p| p.del.is_empty());
                let seg_ref = match flush_delta_to_segment(
                    vfs.as_ref(),
                    fid,
                    idx_id,
                    def.table,
                    seg.positions.clone(),
                    &seg.delta,
                    as_base,
                    visible_ts,
                    visible_ts,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                staged_seg_files.push(fid);
                let expect = BitmapSegmentExpect {
                    def: seg.def.clone(),
                    positions: seg.positions.clone(),
                };
                let seg_reader = match BitmapSegmentReader::open(
                    vfs.as_ref(),
                    &seg_ref,
                    &expect,
                    Arc::clone(&seg_cache),
                ) {
                    Ok(r) => Arc::new(r),
                    Err(e) => {
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                if seg_ref.is_base {
                    seg.base = Some(seg_reader);
                } else {
                    seg.deltas.push(seg_reader);
                }
                seg.delta = BitmapDelta::empty(seg.positions.len());
                seg.replay_from = visible_ts;
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Flush {
                        table: def.table,
                        family: IndexSegmentFamily::Bitmap,
                        segment: seg_ref,
                        replay_from: visible_ts,
                    },
                });
            } else if seg.replay_from < visible_ts {
                seg.replay_from = visible_ts;
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: visible_ts,
                    },
                });
            }
            derived_loaded.push(key);
            recovered_bitmaps.push(RecoveredBitmapLive {
                def: seg.def,
                positions: seg.positions,
                base: seg.base,
                deltas: seg.deltas,
                active: seg.delta,
                replay_from: seg.replay_from,
                lower: visible_ts,
                upper: visible_ts,
            });
        } else {
            if !derived.rebuilt.iter().any(|(k, _)| *k == key) {
                let reason = if !config.test_load_representations() {
                    "loading disabled"
                } else {
                    "no manifest segment entry"
                };
                derived.rebuilt.push((key, reason.to_owned()));
            }
            let Some(table_def) = table_defs.get(&def.table) else {
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!("bitmap index references missing table def {}", def.table),
                });
            };
            let Some(tbl) = tables.get(&def.table) else {
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!("bitmap index references missing table {}", def.table),
                });
            };
            let positions = PositionHeader::positions_of(&def, table_def);
            let base_reader = match build_base_segment_with_cache(
                &def,
                table_def,
                tbl.reader.as_ref(),
                visible_ts,
                vfs.as_ref(),
                &manifest,
                &seg_cache,
                max_delta_bytes,
                config.test_work_batch().max(1),
            ) {
                Ok(r) => r,
                Err(e) => {
                    cleanup_staged(vfs.as_ref(), &staged_seg_files);
                    return Err(e);
                }
            };
            let base_ref = base_reader.as_ref().map(|r| {
                let sr = r.segment_ref();
                staged_seg_files.push(sr.file.id);
                bytes_written = bytes_written.saturating_add(sr.file.len);
                sr
            });
            extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                    index: idx_id,
                    table: def.table,
                    family: IndexSegmentFamily::Bitmap,
                    replay_from: visible_ts,
                    base: base_ref,
                    deltas: Vec::new(),
                }),
            });
            if !needed && plan.manifest.derived.contains_key(&key) {
                extra_ops.push(EditOp::Derived { key, state: None });
            }
            let num_pos = positions.len();
            recovered_bitmaps.push(RecoveredBitmapLive {
                def,
                positions,
                base: base_reader,
                deltas: Vec::new(),
                active: BitmapDelta::empty(num_pos),
                replay_from: visible_ts,
                lower: visible_ts,
                upper: visible_ts,
            });
        }
    }
    // Finalize every live JSON bitmap index: flush replayed deltas to `.seg` (no full rebuild)
    // or build a fresh base `.seg` ONLY for any index absent from `manifest.index_segments`
    // (mid-CREATE crash, P3 corrupt-segment fallback, or `load_representations = false`).
    let mut recovered_json_bitmaps: Vec<RecoveredJsonBitmapLive> = Vec::new();
    let live_jbms: Vec<(IndexId, IndexDef, ColumnId)> = replayed
        .meta
        .indexes
        .iter()
        .filter_map(|(&id, (def, _))| {
            let col = def.json_bitmap_column()?;
            if replayed.meta.lifecycle.index_dropped.contains_key(&id)
                || replayed.meta.lifecycle.index_failed.contains_key(&id)
                || !tables.contains_key(&def.table)
            {
                return None;
            }
            Some((id, def.clone(), col))
        })
        .collect();
    let live_jbm_ids: BTreeSet<IndexId> = live_jbms.iter().map(|(id, _, _)| *id).collect();

    for (idx_id, def, col) in live_jbms {
        let key = RepKey::Index(idx_id);
        if let Some(mut seg) = json_bitmap_segs.remove(&idx_id) {
            bytes_read = bytes_read.saturating_add(seg.bytes_read);
            let mut has_base = seg.base.is_some();
            let mut has_deltas = !seg.deltas.is_empty();
            for (seg_ref, seg_reader) in seg.spilled.drain(..) {
                staged_seg_files.push(seg_ref.file.id);
                bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                if seg_ref.is_base {
                    seg.base = Some(seg_reader);
                    has_base = true;
                } else {
                    seg.deltas.push(seg_reader);
                    has_deltas = true;
                }
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Flush {
                        table: def.table,
                        family: IndexSegmentFamily::JsonBitmap,
                        segment: seg_ref,
                        replay_from: seg_ref.max_ts,
                    },
                });
                seg.replay_from = seg.replay_from.max(seg_ref.max_ts);
            }
            if !seg.active.is_empty() {
                let fid = match alloc_segment_file_id(&manifest) {
                    Ok(fid) => fid,
                    Err(e) => {
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                let as_base = !has_base
                    && !has_deltas
                    && seg.active.live_del.is_empty()
                    && seg.active.overflow_any_del.is_empty()
                    && seg.active.del.is_empty();
                let seg_ref = match flush_json_delta_to_segment(
                    vfs.as_ref(),
                    fid,
                    idx_id,
                    def.table,
                    col,
                    &seg.active,
                    as_base,
                    visible_ts,
                    visible_ts,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                staged_seg_files.push(fid);
                let expect = JsonSegmentExpect {
                    index: idx_id,
                    table: def.table,
                    column: col,
                    is_base: seg_ref.is_base,
                };
                let seg_reader = match JsonBitmapSegmentReader::open(
                    vfs.as_ref(),
                    &seg_ref,
                    &expect,
                    Arc::clone(&seg_cache),
                ) {
                    Ok(r) => Arc::new(r),
                    Err(e) => {
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                if seg_ref.is_base {
                    seg.base = Some(seg_reader);
                } else {
                    seg.deltas.push(seg_reader);
                }
                seg.active = JsonBitmapDelta::empty();
                seg.replay_from = visible_ts;
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Flush {
                        table: def.table,
                        family: IndexSegmentFamily::JsonBitmap,
                        segment: seg_ref,
                        replay_from: visible_ts,
                    },
                });
            } else if seg.replay_from < visible_ts {
                seg.replay_from = visible_ts;
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: visible_ts,
                    },
                });
            }
            derived_loaded.push(key);
            recovered_json_bitmaps.push(RecoveredJsonBitmapLive {
                def: seg.def,
                column: col,
                base: seg.base,
                deltas: seg.deltas,
                active: seg.active,
                replay_from: seg.replay_from,
                lower: visible_ts,
                upper: visible_ts,
            });
        } else {
            if !derived.rebuilt.iter().any(|(k, _)| *k == key) {
                let reason = if !config.test_load_representations() {
                    "loading disabled"
                } else {
                    "no manifest json segment entry"
                };
                derived.rebuilt.push((key, reason.to_owned()));
            }
            let Some(table_def) = table_defs.get(&def.table) else {
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!(
                        "json bitmap index references missing table def {}",
                        def.table
                    ),
                });
            };
            let Some(tbl) = tables.get(&def.table) else {
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!("json bitmap index references missing table {}", def.table),
                });
            };
            let base_reader = match build_json_base_segment_with_cache(
                &def,
                col,
                table_def,
                tbl.reader.as_ref(),
                tbl.storage(),
                visible_ts,
                vfs.as_ref(),
                &manifest,
                &seg_cache,
                max_delta_bytes,
                config.test_work_batch().max(1),
            ) {
                Ok(r) => r,
                Err(e) => {
                    cleanup_staged(vfs.as_ref(), &staged_seg_files);
                    return Err(e);
                }
            };
            let base_ref = base_reader.as_ref().map(|r| {
                let sr = r.segment_ref();
                staged_seg_files.push(sr.file.id);
                bytes_written = bytes_written.saturating_add(sr.file.len);
                sr
            });
            extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                    index: idx_id,
                    table: def.table,
                    family: IndexSegmentFamily::JsonBitmap,
                    replay_from: visible_ts,
                    base: base_ref,
                    deltas: Vec::new(),
                }),
            });
            recovered_json_bitmaps.push(RecoveredJsonBitmapLive {
                def,
                column: col,
                base: base_reader,
                deltas: Vec::new(),
                active: JsonBitmapDelta::empty(),
                replay_from: visible_ts,
                lower: visible_ts,
                upper: visible_ts,
            });
        }
    }
    // Finalize every live FTS index: flush replayed deltas to `.seg` (no full rebuild) or build
    // a fresh base `.seg` ONLY for any index absent from `manifest.index_segments` (mid-CREATE
    // crash, P3 corrupt-segment fallback, or `load_representations = false`).
    let mut recovered_fts: Vec<RecoveredFtsLive> = Vec::new();
    let fts_delta_cap =
        fts_max_delta_bytes(config.lsm.memtable_bytes() as u64, config.lsm.memory_budget);
    let live_fts: Vec<(IndexId, IndexDef, Vec<ColumnId>)> = replayed
        .meta
        .indexes
        .iter()
        .filter_map(|(&id, (def, _))| {
            let rizzdb_core::IndexKind::Fulltext { columns } = &def.kind else {
                return None;
            };
            if replayed.meta.lifecycle.index_dropped.contains_key(&id)
                || replayed.meta.lifecycle.index_failed.contains_key(&id)
                || !tables.contains_key(&def.table)
            {
                return None;
            }
            Some((id, def.clone(), columns.clone()))
        })
        .collect();
    let live_fts_ids: BTreeSet<IndexId> = live_fts.iter().map(|(id, _, _)| *id).collect();

    for (idx_id, def, columns) in live_fts {
        let key = RepKey::Index(idx_id);
        if let Some(mut seg) = fts_segs.remove(&idx_id) {
            bytes_read = bytes_read.saturating_add(seg.bytes_read);
            let mut has_base = seg.base.is_some();
            let mut has_deltas = !seg.deltas.is_empty();
            for (seg_ref, seg_reader) in seg.spilled.drain(..) {
                staged_seg_files.push(seg_ref.file.id);
                bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                if seg_ref.is_base {
                    seg.base = Some(seg_reader);
                    has_base = true;
                } else {
                    seg.deltas.push(seg_reader);
                    has_deltas = true;
                }
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Flush {
                        table: def.table,
                        family: IndexSegmentFamily::Fulltext,
                        segment: seg_ref,
                        replay_from: seg_ref.max_ts,
                    },
                });
                seg.replay_from = seg.replay_from.max(seg_ref.max_ts);
            }
            if !seg.active.is_empty() {
                let fid = match alloc_segment_file_id(&manifest) {
                    Ok(fid) => fid,
                    Err(e) => {
                        drop(seg);
                        drop(fts_segs);
                        drop(recovered_fts);
                        drop(recovered_json_bitmaps);
                        drop(recovered_bitmaps);
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                };
                let as_base = !has_base
                    && !has_deltas
                    && seg.active.deleted.is_empty()
                    && seg.active.doc_count_delta >= 0;
                match flush_fts_delta_to_segment(
                    vfs.as_ref(),
                    fid,
                    idx_id,
                    def.table,
                    &columns,
                    &seg.active,
                    as_base,
                    visible_ts,
                    visible_ts,
                ) {
                    Ok(seg_ref) => {
                        staged_seg_files.push(fid);
                        let expect = FtsSegmentExpect {
                            index: idx_id,
                            table: def.table,
                            columns: columns.clone(),
                            is_base: seg_ref.is_base,
                        };
                        let seg_reader = match FtsSegmentReader::open(
                            vfs.as_ref(),
                            &seg_ref,
                            &expect,
                            Arc::clone(&seg_cache),
                        ) {
                            Ok(r) => Arc::new(r),
                            Err(e) => {
                                drop(seg);
                                drop(fts_segs);
                                drop(recovered_fts);
                                drop(recovered_json_bitmaps);
                                drop(recovered_bitmaps);
                                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                                return Err(e);
                            }
                        };
                        bytes_written = bytes_written.saturating_add(seg_ref.file.len);
                        if seg_ref.is_base {
                            seg.base = Some(seg_reader);
                        } else {
                            seg.deltas.push(seg_reader);
                        }
                        seg.active = FtsDelta::empty();
                        seg.replay_from = visible_ts;
                        extra_ops.push(EditOp::IndexSegments {
                            index: idx_id,
                            edit: IndexSegmentsEdit::Flush {
                                table: def.table,
                                family: IndexSegmentFamily::Fulltext,
                                segment: seg_ref,
                                replay_from: visible_ts,
                            },
                        });
                    }
                    Err(e)
                        if matches!(e, Error::Io { .. })
                            && !replayed.torn_tail
                            && replayed.truncated.is_none() =>
                    {
                        // Tight-disk recovery (e.g. after ENOSPC): leave the replayed delta
                        // resident in memory and keep `seg.replay_from` unchanged so its WAL
                        // segments stay retained until background maintenance flushes it.
                        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                    }
                    Err(e) => {
                        drop(seg);
                        drop(fts_segs);
                        drop(recovered_fts);
                        drop(recovered_json_bitmaps);
                        drop(recovered_bitmaps);
                        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        cleanup_staged(vfs.as_ref(), &staged_seg_files);
                        return Err(e);
                    }
                }
            } else if seg.replay_from < visible_ts {
                seg.replay_from = visible_ts;
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: visible_ts,
                    },
                });
            }
            derived_loaded.push(key);
            recovered_fts.push(RecoveredFtsLive {
                def: seg.def,
                columns,
                base: seg.base,
                deltas: seg.deltas,
                active: seg.active,
                replay_from: seg.replay_from,
                lower: visible_ts,
                upper: visible_ts,
            });
        } else {
            if !derived.rebuilt.iter().any(|(k, _)| *k == key) {
                let reason = if !config.test_load_representations() {
                    "loading disabled"
                } else {
                    "no manifest fts segment entry"
                };
                derived.rebuilt.push((key, reason.to_owned()));
            }
            let Some(table_def) = table_defs.get(&def.table) else {
                drop(fts_segs);
                drop(recovered_fts);
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!("fts index references missing table def {}", def.table),
                });
            };
            let Some(tbl) = tables.get(&def.table) else {
                drop(fts_segs);
                drop(recovered_fts);
                cleanup_staged(vfs.as_ref(), &staged_seg_files);
                return Err(Error::CheckpointCorrupted {
                    file: format!("index {}", def.id),
                    reason: format!("fts index references missing table {}", def.table),
                });
            };
            let base_reader = match build_fts_base_segment_with_cache(
                &def,
                &columns,
                table_def,
                tbl.reader.as_ref(),
                tbl.storage(),
                None,
                visible_ts,
                vfs.as_ref(),
                &manifest,
                &seg_cache,
                fts_delta_cap,
            ) {
                Ok(r) => r,
                Err(e) => {
                    drop(fts_segs);
                    drop(recovered_fts);
                    drop(recovered_json_bitmaps);
                    drop(recovered_bitmaps);
                    cleanup_staged(vfs.as_ref(), &staged_seg_files);
                    return Err(e);
                }
            };
            let base_ref = base_reader.as_ref().map(|r| {
                let sr = r.segment_ref();
                staged_seg_files.push(sr.file.id);
                bytes_written = bytes_written.saturating_add(sr.file.len);
                sr
            });
            extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                    index: idx_id,
                    table: def.table,
                    family: IndexSegmentFamily::Fulltext,
                    replay_from: visible_ts,
                    base: base_ref,
                    deltas: Vec::new(),
                }),
            });
            recovered_fts.push(RecoveredFtsLive {
                def,
                columns,
                base: base_reader,
                deltas: Vec::new(),
                active: FtsDelta::empty(),
                replay_from: visible_ts,
                lower: visible_ts,
                upper: visible_ts,
            });
        }
    }
    // Drop any stale manifest `index_segments` entries for derived indexes no longer live.
    if !needed {
        for (&idx_id, entry) in &plan.manifest.index_segments {
            let stale = match entry.family {
                IndexSegmentFamily::Bitmap => {
                    !replayed.meta.bitmap_indexes().any(|(&id, _)| id == idx_id)
                }
                IndexSegmentFamily::JsonBitmap => !live_jbm_ids.contains(&idx_id),
                IndexSegmentFamily::Fulltext => !live_fts_ids.contains(&idx_id),
            };
            if stale {
                extra_ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: IndexSegmentsEdit::Remove,
                });
            }
        }
    }
    if needed && !tables_persisted {
        let header = replayed.meta.clone();
        let captured = tables
            .iter()
            .map(|(&id, t)| {
                let next_sequence = header.tables.get(&id).map_or(0, |t| t.next_sequence);
                CapturedTable {
                    id,
                    table: (*t).clone(),
                    ticket: t.durable.begin_checkpoint(header.visible_ts, next_sequence),
                }
            })
            .collect();
        let capture = CheckpointCapture::for_recovery(header, history.clone(), captured);
        if let Err(e) = write_and_install_with_bitmaps(
            &manifest, &vfs, &capture, None, None, None, None, None, false, visible_ts, extra_ops,
        ) {
            // Drop all open segment readers before retiring, and route through `Checkpointer`'s
            // retire queue so `stranded` / `suspended` guards prevent removing files that an
            // ambiguous manifest write may already reference (`ADR-0036` decision 5).
            drop(fts_segs);
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            let (mut c, _rank) = lock_manifest(&manifest);
            c.retire_queue().retire_all(
                staged_seg_files
                    .iter()
                    .copied()
                    .map(|id| (id, FileKind::IndexSegment)),
            );
            c.cleanup();
            return Err(e);
        }
        manifest_updated = true;
    } else if !extra_ops.is_empty() {
        if !staged_seg_files.is_empty()
            && let Err(e) = vfs.sync_dir()
        {
            drop(fts_segs);
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            cleanup_staged(vfs.as_ref(), &staged_seg_files);
            return Err(e);
        }
        let install_res = {
            let (mut c, _rank) = lock_manifest(&manifest);
            match c.install_edit(&ManifestEdit::new(extra_ops)) {
                Ok(outcome) => {
                    c.retire_queue().retire_all(outcome.unreferenced);
                    c.cleanup();
                    Ok(())
                }
                Err(e) => Err(e),
            }
        };
        if let Err(e) = install_res {
            drop(fts_segs);
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            let (mut c, _rank) = lock_manifest(&manifest);
            c.retire_queue().retire_all(
                staged_seg_files
                    .iter()
                    .copied()
                    .map(|id| (id, FileKind::IndexSegment)),
            );
            c.cleanup();
            return Err(e);
        }
        manifest_updated = true;
    }
    // Now that Step 5b's manifest install succeeded, advance each table's `lower` horizon and
    // prune superseded versions up to the earliest remaining derived-index `replay_from` on that
    // table (`visible_ts` unless tight-disk `ENOSPC` left an FTS delta unflushed in memory).
    {
        let batch = config.test_work_batch().max(1);
        for (&tid, t) in &tables {
            let mut h = visible_ts;
            for b in &recovered_bitmaps {
                if b.def.table == tid {
                    h = h.min(b.replay_from);
                }
            }
            for j in &recovered_json_bitmaps {
                if j.def.table == tid {
                    h = h.min(j.replay_from);
                }
            }
            for f in &recovered_fts {
                if f.def.table == tid {
                    h = h.min(f.replay_from);
                }
            }
            t.durable.end_replay_at(visible_ts, h);
            while t.gc.prune(h, batch).more {}
        }
    }
    plan.report.checkpointed = needed;
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRepersist);

    derived.rebuilt.sort_by_key(|(k, _)| *k);
    let report = &mut plan.report;
    report.derived_loaded = derived_loaded;
    report.derived_rebuilt = derived.rebuilt;
    report.derived_bytes_read = bytes_read;
    report.derived_bytes_written = bytes_written;
    report.settle_rows = 0;
    report.load_nanos = 0;
    report.settle_nanos = 0;

    let mut checkpointer = manifest
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(feature = "testing")]
    checkpointer.set_probe(probe.clone());
    let initial_names = plan.names().to_vec();
    let (wal, mut report) = recovery::finish(
        &vfs,
        plan,
        &replayed,
        &mut checkpointer,
        segment_size,
        config.durable.preallocate,
        leased || manifest_updated,
    )?;
    if !pre_replay_orphans.is_empty() {
        report.orphans_deleted.extend(pre_replay_orphans);
        report.orphans_deleted.sort();
        report.orphans_deleted.dedup();
    }
    config.durable.segment_size = segment_size;
    #[cfg(feature = "testing")]
    let wal = wal.with_probe(probe);
    let durable = Durable::from_recovered(replayed.meta, wal, report);
    Ok((
        EngineInner::from_parts(
            durable,
            checkpointer,
            history,
            tables,
            locks,
            config,
            vfs,
            env,
            last_mutation,
            recovered_bitmaps,
            recovered_json_bitmaps,
            recovered_fts,
        ),
        initial_names,
    ))
}

fn extract_vals_title_body(
    vals: &[Value],
    col_proj_indices: &[usize],
    title: &mut String,
    body: &mut String,
) {
    title.clear();
    body.clear();
    if let Some(&idx) = col_proj_indices.first()
        && let Some(v) = vals.get(idx)
    {
        crate::fts::append_value_text(v, title);
    }
    for &idx in col_proj_indices.iter().skip(1) {
        if let Some(v) = vals.get(idx) {
            crate::fts::append_value_text(v, body);
        }
    }
}
