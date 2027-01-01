//! Engine recovery (docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md): `rizzdb-log`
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
    ColumnId, Error, IndexDef, IndexId, Key, Result, RowId, TableDef, TableId, Timestamp,
};
#[cfg(feature = "testing")]
use rizzdb_log::Phase;
use rizzdb_log::files::{FileKind, corrupted};
use rizzdb_log::manifest::{EditOp, IndexSegmentFamily, IndexSegmentsEdit, ManifestEdit, RepKey};
use rizzdb_log::recovery::{
    self, OwnedPrev, RecoveryPlan, ReplayTarget, ResolvedRows, RowLookup,
    extend_lease_before_replay, validate_commit_rows,
};
use rizzdb_log::{CommitRecord, Durable, Vfs};

use crate::authority::{Applied, ManifestMutex, Prev, lock_manifest};
use crate::lsm::LsmEnv;
use crate::seg_store::{BlockCacheAdapter, DEFAULT_MAX_DELTA_BYTES, RecoveredSegMap};
use crate::{
    CapturedTable, CheckpointCapture, EngineConfig, EngineInner, Table,
    write_and_install_with_bitmaps,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_sync::locks::LockStats;

/// Reasons any derived index was rebuilt during recovery (mid-CREATE crash or P3 corrupt file).
#[derive(Default)]
struct DerivedReport {
    rebuilt: Vec<(RepKey, String)>,
    rebuilt_kinds: Vec<(RepKey, rizzdb_log::recovery::DerivedRebuildKind)>,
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
    /// Tracks live in-memory derived-index replay deltas under `MemoryClass::MaintenanceRecovery`.
    derived_replay_guard: rizzdb_core::MemoryGuard,
    /// The recovery's checkpointer: spill ids come from the pre-replay lease.
    checkpointer: &'a ManifestMutex,
    tables: BTreeMap<TableId, RecoveredTable>,
    /// Per table, the last replayed commit that mutated it (the engine's last-mutation
    /// timestamps start here; 0 for a table without one).
    last_mutation: BTreeMap<TableId, Timestamp>,
    /// Segmented bitmap indexes opened from `manifest.index_segments` (`docs/internals/indexes-and-segments.md`).
    bitmap_segs: RecoveredSegMap<crate::bitmap_segments::BitmapFamily>,
    /// Segmented JSON bitmap indexes opened from `manifest.index_segments` (`docs/internals/indexes-and-segments.md`).
    json_bitmap_segs: RecoveredSegMap<crate::json_bitmap::JsonBitmapFamily>,
    /// Segmented full-text indexes opened from `manifest.index_segments` (`docs/internals/indexes-and-segments.md`).
    fts_segs: RecoveredSegMap<crate::fts::FtsFamily>,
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
        checkpointer: &'a ManifestMutex,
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
            let next_replay = replay_from.checked_next().ok_or_else(|| {
                Error::storage_corrupted(
                    "MANIFEST".to_owned(),
                    0,
                    format!("table {} replay_from at u64::MAX", table.def.id.get()),
                )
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
            env.memory.clone(),
        ));
        let max_delta_bytes =
            ((config.lsm.memtable_bytes() as u64) / 2).clamp(64 * 1024, DEFAULT_MAX_DELTA_BYTES);
        let derived_replay_guard = rizzdb_core::MemoryGuard::empty(
            Arc::clone(&env.memory),
            rizzdb_core::MemoryClass::MaintenanceRecovery,
        );
        let mut derived = DerivedReport::default();
        let mut bitmap_segs = RecoveredSegMap::<crate::bitmap_segments::BitmapFamily>::new(
            Arc::clone(&env.vfs),
            Some(Arc::clone(env.files.pool())),
        );
        let mut json_bitmap_segs = RecoveredSegMap::<crate::json_bitmap::JsonBitmapFamily>::new(
            Arc::clone(&env.vfs),
            Some(Arc::clone(env.files.pool())),
        );
        let mut fts_segs = RecoveredSegMap::<crate::fts::FtsFamily>::new(
            Arc::clone(&env.vfs),
            Some(Arc::clone(env.files.pool())),
        );
        if config.test_load_representations() {
            for (&idx_id, entry) in &plan.manifest.index_segments {
                let catalog_def = catalog.indexes.get(&idx_id).map(|(d, _)| d);
                let is_dropped_or_failed = catalog.lifecycle.index_dropped.contains_key(&idx_id)
                    || catalog.lifecycle.index_failed.contains_key(&idx_id);
                let table_def = tables.get(&entry.table).map(|t| &t.def);
                match entry.family {
                    IndexSegmentFamily::Bitmap => bitmap_segs.load_manifest_entry(
                        idx_id,
                        entry,
                        catalog_def,
                        is_dropped_or_failed,
                        table_def,
                        vfs,
                        &seg_cache,
                        &mut derived.rebuilt,
                        &mut derived.rebuilt_kinds,
                    )?,
                    IndexSegmentFamily::JsonBitmap => json_bitmap_segs.load_manifest_entry(
                        idx_id,
                        entry,
                        catalog_def,
                        is_dropped_or_failed,
                        table_def,
                        vfs,
                        &seg_cache,
                        &mut derived.rebuilt,
                        &mut derived.rebuilt_kinds,
                    )?,
                    IndexSegmentFamily::Fulltext => fts_segs.load_manifest_entry(
                        idx_id,
                        entry,
                        catalog_def,
                        is_dropped_or_failed,
                        table_def,
                        vfs,
                        &seg_cache,
                        &mut derived.rebuilt,
                        &mut derived.rebuilt_kinds,
                    )?,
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
            derived_replay_guard,
            checkpointer,
            tables,
            last_mutation: BTreeMap::new(),
            bitmap_segs,
            json_bitmap_segs,
            fts_segs,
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
            None,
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
            || self.bitmap_segs.keep_row(table)
            || self.json_bitmap_segs.keep_row(table)
            || self.fts_segs.keep_row(table)
    }
}

impl ReplayTarget for EngineReplay<'_> {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.tables.get(&table).map(|t| t.replay_from)
    }

    /// The lowest `replay_from` of the loaded segmented bitmap/JSON-bitmap/FTS indexes over
    /// `table` (replay routing).
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        [
            self.bitmap_segs.min_replay_from(table),
            self.json_bitmap_segs.min_replay_from(table),
            self.fts_segs.min_replay_from(table),
        ]
        .into_iter()
        .flatten()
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
        let tdef = self.tables.get(&def.table).map(|t| t.def.clone());
        let load_reps = self.config.test_load_representations();
        self.bitmap_segs.on_create_index(
            def,
            tdef.as_ref(),
            load_reps,
            self.vfs,
            &self.seg_cache,
            &mut self.derived.rebuilt,
            &mut self.derived.rebuilt_kinds,
        )?;
        self.json_bitmap_segs.on_create_index(
            def,
            tdef.as_ref(),
            load_reps,
            self.vfs,
            &self.seg_cache,
            &mut self.derived.rebuilt,
            &mut self.derived.rebuilt_kinds,
        )?;
        self.fts_segs.on_create_index(
            def,
            tdef.as_ref(),
            load_reps,
            self.vfs,
            &self.seg_cache,
            &mut self.derived.rebuilt,
            &mut self.derived.rebuilt_kinds,
        )?;
        Ok(())
    }

    /// An index dropped in the replayed tail.
    fn drop_index(&mut self, index: rizzdb_core::IndexId, ts: Timestamp) {
        self.bitmap_segs.on_drop_index(index, self.vfs);
        self.json_bitmap_segs.on_drop_index(index, self.vfs);
        self.fts_segs.on_drop_index(index, self.vfs);
        self.sync_derived_replay_guard();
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
        self.bitmap_segs.on_drop_or_truncate_table(table, self.vfs);
        self.json_bitmap_segs
            .on_drop_or_truncate_table(table, self.vfs);
        self.fts_segs.on_drop_or_truncate_table(table, self.vfs);
        self.sync_derived_replay_guard();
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
    ) -> Result<std::result::Result<ResolvedRows, rizzdb_log::ReplayValidationError>> {
        validate_commit_rows(record, self.applies(ts), &*self)
    }

    fn validate_chunk(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
        pk_state: &mut rizzdb_log::recovery::ChunkPkState,
    ) -> Result<std::result::Result<ResolvedRows, rizzdb_log::ReplayValidationError>> {
        rizzdb_log::recovery::validate_chunked_rows(record, self.applies(ts), &*self, pk_state)
    }

    fn begin_chunked_commit(&mut self, ts: Timestamp) -> Result<()> {
        self.chunked_ts = Some(ts);
        self.derived_spill_blocked = false;
        self.chunked_builders.clear();
        let b1 = self.bitmap_segs.pre_spill_before_chunked(
            ts,
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
        )?;
        let b2 = self.json_bitmap_segs.pre_spill_before_chunked(
            ts,
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
        )?;
        let b3 = self.fts_segs.pre_spill_before_chunked(
            ts,
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
        )?;
        self.derived_spill_blocked = b1 || b2 || b3;
        self.sync_derived_replay_guard();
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
        // write-set order (docs/internals/storage-and-wal.md).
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
                for &c in ix.referenced_columns() {
                    if !idx_cols.contains(&c) {
                        idx_cols.push(c);
                    }
                }
            }
            let before_resolved = match before {
                // blob-budget: crash recovery index replay runs outside query ReadBudget
                Some(r) => Some(crate::blobs::resolve_row_slots(
                    r,
                    &idx_cols,
                    blob_reader.as_ref(),
                )?),
                None => None,
            };
            let after_resolved = match after {
                // blob-budget: crash recovery index replay runs outside query ReadBudget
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
            )?);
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
                            return Err(Error::wal_corrupted(
                                "wal".to_owned(),
                                0,
                                format!("chunked commit table {table} missing LSM storage"),
                            ));
                        };
                        e.insert(lsm.begin_chunked_l0(ts, true))
                    }
                };
                builder.push(&applied, cp)?;
            } else {
                let Some(t) = self.tables.get(&table) else {
                    return Err(Error::wal_corrupted(
                        "wal".to_owned(),
                        0,
                        format!("commit references missing table {table}"),
                    ));
                };
                t.table.sink.apply(ts, &applied);
                // A memtable apply froze at `memtable_bytes` is spilled to runs installed in
                // memory only (named by the re-persist; no manifest mid-replay), while the
                // pre-replay lease has ids for it (row + one per attached ordered index tree).
                if let Some(lsm) = t.table.storage() {
                    let needed = 1u64.saturating_add(lsm.index_tree_count() as u64);
                    let allowed = || {
                        let c = lock_manifest(self.checkpointer);
                        c.next_id().get().saturating_add(needed) <= c.current().next_file_id.get()
                    };
                    lsm.spill(self.checkpointer, &allowed)?;
                }
            }
        }
        // Recovery step 3 (segmented Bitmap / JsonBitmap / FTS): apply WAL tail mutations above
        // each index's `replay_from` into its in-memory delta, scaling the per-index spill
        // threshold dynamically across all currently active derived indexes and metering live
        // replay delta memory under `MemoryClass::MaintenanceRecovery`
        // (`docs/internals/indexes-and-segments.md`).
        let replay_spill_bytes = self.effective_replay_spill_bytes();
        let in_chunked = self.chunked_ts == Some(ts);
        let spill_blocked = in_chunked && self.derived_spill_blocked;
        let applies = |tid: TableId| self.tables.get(&tid).is_some_and(|t| ts > t.replay_from);
        let table_info = |tid: TableId| {
            self.tables
                .get(&tid)
                .map(|t| (t.def.clone(), t.table.reader.clone()))
        };
        self.bitmap_segs.apply_commit(
            record,
            prevs,
            &rows.images,
            applies,
            table_info,
            blob_reader.as_ref(),
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
            replay_spill_bytes,
            spill_blocked,
            in_chunked,
        )?;
        self.json_bitmap_segs.apply_commit(
            record,
            prevs,
            &rows.images,
            applies,
            table_info,
            blob_reader.as_ref(),
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
            replay_spill_bytes,
            spill_blocked,
            in_chunked,
        )?;
        self.fts_segs.apply_commit(
            record,
            prevs,
            &rows.images,
            applies,
            table_info,
            blob_reader.as_ref(),
            self.vfs,
            self.checkpointer,
            &self.seg_cache,
            replay_spill_bytes,
            spill_blocked,
            in_chunked,
        )?;
        self.sync_derived_replay_guard();
        Ok(())
    }
}

impl EngineReplay<'_> {
    /// Computes the per-index WAL replay spill threshold dynamically from the current number of
    /// active derived indexes across all three segment families so post-checkpoint `CreateIndex`
    /// records scale down per-index delta memory cleanly.
    fn effective_replay_spill_bytes(&self) -> u64 {
        let derived_count = (self.bitmap_segs.active.len()
            + self.json_bitmap_segs.active.len()
            + self.fts_segs.active.len())
        .max(1) as u64;
        if self.config.lsm.memory_budget == u64::MAX {
            self.max_delta_bytes.max(128 * 1024 * 1024)
        } else {
            (self.config.lsm.memory_budget / 2 / derived_count)
                .clamp(32 * 1024, 128 * 1024 * 1024)
                .min(self.max_delta_bytes.max(self.config.lsm.memory_budget / 2))
        }
    }

    fn sync_derived_replay_guard(&mut self) {
        let live = self
            .bitmap_segs
            .active_delta_bytes()
            .saturating_add(self.json_bitmap_segs.active_delta_bytes())
            .saturating_add(self.fts_segs.active_delta_bytes());
        if !self.derived_replay_guard.try_resize(live) {
            // mem-mandatory: startup WAL replay derived-index active deltas
            self.derived_replay_guard.resize_mandatory(live);
        }
    }
}

/// `Engine::open`'s recovery with cooperative cancellation across recovery planning,
/// WAL replay, and Step 5b derived-index finalization/rebuilds.
pub(crate) fn open_cancellable(
    vfs: Arc<dyn Vfs>,
    mut config: EngineConfig,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<(EngineInner, Vec<String>)> {
    check_cancel()?;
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
    let mut plan = recovery::plan_cancellable(&vfs, check_cancel)?;
    // Reclaim any preallocated leftover WAL spare segments before replay spills runs or index
    // segments so recovery after an `ENOSPC` crash does not fail while dead spare space sits on
    // disk. Spare files are never referenced by any manifest or WAL record.
    for name in plan.names() {
        check_cancel()?;
        if rizzdb_log::wal::is_spare_name(name) {
            let _ = vfs.remove(name);
        }
    }
    let checkpointer = plan.checkpointer(vfs.clone());
    let env = crate::open::lsm_env(vfs.clone(), checkpointer.retire_queue(), &config, counters);
    let manifest = ManifestMutex::new(checkpointer);
    check_cancel()?;
    let mut target = EngineReplay::open(&mut plan, &config, &locks, &env, &manifest, vfs.as_ref())?;
    check_cancel()?;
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
        let mut c = lock_manifest(&manifest);
        let leased = extend_lease_before_replay(&plan, &mut c, spill_unit)?;
        if leased && !plan.newer_manifest_exists {
            // `extend_lease_before_replay` durably installed a new manifest (`docs/internals/storage-and-wal.md`), so dead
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
    // replay and return to steady-state capacity once replay drops its guard. When `total_budget`
    // is finite, cap the advisory reservation so `WriteBuffer`, `IndexDelta`, `Query`, and
    // `ResidentMeta` shares remain available inside `total_budget` for memtables and segment/run
    // metadata opens (`on_create_index`, `FtsSegmentReader::open`, `RunHandle`) during replay
    // (`ADR-0113`).
    let raw_replay_work_bytes = segment_size
        .saturating_mul(2)
        .saturating_add(config.lsm.write_buffer_bytes());
    let replay_work_bytes = if env.memory.total_budget() == u64::MAX {
        raw_replay_work_bytes
    } else {
        let reserved_replay_shares = env
            .memory
            .share(rizzdb_core::MemoryClass::WriteBuffer)
            .saturating_add(env.memory.share(rizzdb_core::MemoryClass::IndexDelta))
            .saturating_add(env.memory.share(rizzdb_core::MemoryClass::Query))
            .saturating_add(env.memory.share(rizzdb_core::MemoryClass::ResidentMeta));
        let max_replay_guard = env
            .memory
            .total_budget()
            .saturating_sub(reserved_replay_shares)
            .saturating_sub(env.memory.total_used());
        raw_replay_work_bytes.min(max_replay_guard)
    };
    // mem-mandatory: startup WAL replay working state cannot fail on budget exhaustion
    let replay_guard = env.memory.reserve_mandatory(
        rizzdb_core::MemoryClass::MaintenanceRecovery,
        replay_work_bytes,
    );
    env.reconcile_caches();
    let replayed = recovery::replay_cancellable(
        vfs.as_ref(),
        &mut plan,
        &mut target,
        config.durable.invalid_record,
        check_cancel,
    )?;
    // Preserve every row version >= each table's earliest loaded derived index `replay_from`
    // across Step 5a table persistence so a crash or `ENOSPC` before Step 5b still leaves every
    // `ts - 1` pre-image readable on the next reopen (`ADR-0083`). Final pruning to each table's
    // post-Step-5b horizon runs only after Step 5b's manifest install succeeds.
    let preserve_horizons: BTreeMap<TableId, Timestamp> = target
        .tables
        .keys()
        .map(|&tid| {
            let mut h = target
                .derived_replay_from(tid)
                .map_or(replayed.visible_ts, |d| d.min(replayed.visible_ts));
            for (&idx_id, entry) in &plan.manifest.index_segments {
                if entry.table == tid
                    && !replayed.meta.lifecycle.index_dropped.contains_key(&idx_id)
                    && !replayed.meta.lifecycle.index_failed.contains_key(&idx_id)
                {
                    h = h.min(entry.replay_from);
                }
            }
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
        let c = lock_manifest(&manifest);
        let current_blobs = &c.current().blobs;
        let mut discovered = std::mem::take(&mut target.wal_blobs);
        for (&table_id, recovered) in &target.tables {
            let mut live_ids = rizzdb_core::FxSet::new();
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
    let bitmap_segs = std::mem::take(&mut target.bitmap_segs);
    let json_bitmap_segs = std::mem::take(&mut target.json_bitmap_segs);
    let fts_segs = std::mem::take(&mut target.fts_segs);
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
            let mut c = lock_manifest(&manifest);
            c.set_segments(seg_list);
            c.cleanup();
        }
        if rizzdb_log::probe::buggify("recovery.fail_after_step5a") {
            return Err(Error::io(
                "step5a_buggify_crash",
                "MANIFEST".to_owned(),
                "injected crash between Step 5a and Step 5b".to_owned(),
            ));
        }
    }

    // Finalize every live bitmap index: flush replayed deltas to `.seg` (no full rebuild) or
    // build a fresh base `.seg` for any index absent from `manifest.index_segments` (mid-CREATE
    // crash, P3 corrupt-segment fallback, legacy DB, or `load_representations = false`), with
    // unified tight-disk `Error::Io` (`ENOSPC`) fallback across all 3 families (`docs/internals/indexes-and-segments.md`).
    let mut acc = crate::seg_store::recovery::Step5bAcc {
        extra_ops: Vec::new(),
        staged_seg_files: Vec::new(),
        derived_loaded: Vec::new(),
        derived_rebuilt: std::mem::take(&mut derived.rebuilt),
        derived_rebuild_kinds: std::mem::take(&mut derived.rebuilt_kinds),
        bytes_read: 0,
        bytes_written: 0,
    };
    if !recovered_blobs.is_empty() {
        acc.extra_ops.push(EditOp::AddBlobs {
            blobs: recovered_blobs,
        });
    }

    let live_bitmaps: Vec<(IndexId, IndexDef)> = replayed
        .meta
        .bitmap_indexes()
        .map(|(&id, (def, _))| (id, def.clone()))
        .collect();
    let live_jbms: Vec<(IndexId, IndexDef)> = replayed
        .meta
        .indexes
        .iter()
        .filter_map(|(&id, (def, _))| {
            def.json_bitmap_column()?;
            if replayed.meta.lifecycle.index_dropped.contains_key(&id)
                || replayed.meta.lifecycle.index_failed.contains_key(&id)
                || !tables.contains_key(&def.table)
            {
                return None;
            }
            Some((id, def.clone()))
        })
        .collect();
    let live_fts: Vec<(IndexId, IndexDef)> = replayed
        .meta
        .indexes
        .iter()
        .filter_map(|(&id, (def, _))| {
            if !matches!(def.kind, rizzdb_core::IndexKind::Fulltext { .. })
                || replayed.meta.lifecycle.index_dropped.contains_key(&id)
                || replayed.meta.lifecycle.index_failed.contains_key(&id)
                || !tables.contains_key(&def.table)
            {
                return None;
            }
            Some((id, def.clone()))
        })
        .collect();

    let table_lookup = |tid: TableId| {
        tables.get(&tid).map(|t| {
            (
                t.reader.clone(),
                t.storage().map(|s| Arc::clone(s.authority())),
            )
        })
    };
    let work_batch = config.test_work_batch().max(1);
    let load_reps = config.test_load_representations();
    let jbm_max_delta = crate::json_bitmap::json_max_delta_bytes(
        config.lsm.memtable_bytes() as u64,
        config.lsm.memory_budget,
    );
    let fts_max_delta = crate::fts::fts_max_delta_bytes(
        config.lsm.memtable_bytes() as u64,
        config.lsm.memory_budget,
    );

    check_cancel()?;
    let recovered_bitmaps = bitmap_segs.finalize_step_5b_cancellable(
        &live_bitmaps,
        &table_defs,
        table_lookup,
        visible_ts,
        needed,
        load_reps,
        &plan.manifest,
        vfs.as_ref(),
        &manifest,
        &seg_cache,
        max_delta_bytes,
        work_batch,
        check_cancel,
        &mut acc,
    )?;
    check_cancel()?;
    let recovered_json_bitmaps = json_bitmap_segs.finalize_step_5b_cancellable(
        &live_jbms,
        &table_defs,
        table_lookup,
        visible_ts,
        needed,
        load_reps,
        &plan.manifest,
        vfs.as_ref(),
        &manifest,
        &seg_cache,
        jbm_max_delta,
        work_batch,
        check_cancel,
        &mut acc,
    )?;
    check_cancel()?;
    let recovered_fts = fts_segs.finalize_step_5b_cancellable(
        &live_fts,
        &table_defs,
        table_lookup,
        visible_ts,
        needed,
        load_reps,
        &plan.manifest,
        vfs.as_ref(),
        &manifest,
        &seg_cache,
        fts_max_delta,
        work_batch,
        check_cancel,
        &mut acc,
    )?;
    check_cancel()?;

    // Drop any stale manifest `index_segments` entries for derived indexes no longer live.
    if !needed {
        let live_jbm_ids: BTreeSet<IndexId> = live_jbms.iter().map(|(id, _)| *id).collect();
        let live_fts_ids: BTreeSet<IndexId> = live_fts.iter().map(|(id, _)| *id).collect();
        for (&idx_id, entry) in &plan.manifest.index_segments {
            let stale = match entry.family {
                IndexSegmentFamily::Bitmap => {
                    !replayed.meta.bitmap_indexes().any(|(&id, _)| id == idx_id)
                }
                IndexSegmentFamily::JsonBitmap => !live_jbm_ids.contains(&idx_id),
                IndexSegmentFamily::Fulltext => !live_fts_ids.contains(&idx_id),
            };
            if stale {
                acc.extra_ops.push(EditOp::IndexSegments {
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
            &manifest,
            &vfs,
            &capture,
            None,
            None,
            None,
            None,
            None,
            false,
            visible_ts,
            acc.extra_ops,
        ) {
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            let mut c = lock_manifest(&manifest);
            c.retire_queue().retire_all(
                acc.staged_seg_files
                    .iter()
                    .copied()
                    .map(|id| (id, FileKind::IndexSegment)),
            );
            c.cleanup();
            return Err(e);
        }
        manifest_updated = true;
    } else if !acc.extra_ops.is_empty() {
        if !acc.staged_seg_files.is_empty()
            && let Err(e) = vfs.sync_dir()
        {
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            crate::seg_store::recovery::cleanup_file_ids(vfs.as_ref(), &acc.staged_seg_files);
            return Err(e);
        }
        let install_res = {
            let mut c = lock_manifest(&manifest);
            match c.install_edit(&ManifestEdit::new(acc.extra_ops)) {
                Ok(outcome) => {
                    c.retire_queue().retire_all(outcome.unreferenced);
                    c.cleanup();
                    Ok(())
                }
                Err(e) => Err(e),
            }
        };
        if let Err(e) = install_res {
            drop(recovered_fts);
            drop(recovered_json_bitmaps);
            drop(recovered_bitmaps);
            let mut c = lock_manifest(&manifest);
            c.retire_queue().retire_all(
                acc.staged_seg_files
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
    // table (`visible_ts` unless tight-disk `ENOSPC` left a delta unflushed in memory).
    {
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
            while t.gc.prune(h, work_batch).more {}
        }
    }
    plan.report.checkpointed = needed;
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRepersist);

    acc.derived_rebuilt.sort_by_key(|(k, _)| *k);
    acc.derived_rebuild_kinds.sort_by_key(|(k, _)| *k);
    let report = &mut plan.report;
    report.derived_loaded = acc.derived_loaded;
    report.derived_rebuilt = acc.derived_rebuilt;
    report.derived_rebuild_kinds = acc.derived_rebuild_kinds;
    report.derived_bytes_read = acc.bytes_read;
    report.derived_bytes_written = acc.bytes_written;
    report.settle_rows = 0;
    report.load_nanos = 0;
    report.settle_nanos = 0;

    let mut checkpointer = manifest.into_inner();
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

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::{
        CatalogVersion, ColumnDef, DataType, IndexKind, Row, TableStorage, TxnId, Value,
    };
    use rizzdb_log::recovery::{ChunkPkState, FullStateTarget};
    use rizzdb_log::{MutationOp, RowMutation, SimVfs};

    #[allow(clippy::unwrap_used)]
    fn verify_replay_target_contract<T: ReplayTarget>(
        label: &str,
        target: &mut T,
        storage: TableStorage,
    ) {
        let tid = TableId::new(1);
        let pk_ix = IndexId::new(0);
        let sec_ix = IndexId::new(1);
        let mut def = TableDef {
            id: tid,
            name: rizzdb_core::ObjectName::in_public("rt_items"),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "v".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(pk_ix),
            storage,
            evolution: Default::default(),
            constraints: Default::default(),
        };

        // 1. Before CreateTable: replay_from is None; AlterTable for unknown table errors.
        assert_eq!(
            target.replay_from(tid),
            None,
            "{label}: unknown table replay_from"
        );
        assert!(
            matches!(
                target.alter_table(&def, Timestamp::new(1)),
                Err(Error::CheckpointCorrupted(_))
            ),
            "{label}: alter_table on unknown table must fail CheckpointCorrupted"
        );

        // 2. CreateTable + PK CreateIndex registers component at ts(1) (CreateTableWithIndexes).
        target.create_table(&def, Timestamp::new(1)).unwrap();
        let pk_def = IndexDef {
            id: pk_ix,
            name: "rt_items_pkey".to_owned(),
            table: tid,
            kind: IndexKind::ordered_plain(vec![ColumnId::ZERO], vec![false], true),
        };
        target.create_index(&pk_def, Timestamp::new(1)).unwrap();
        assert_eq!(
            target.replay_from(tid),
            Some(Timestamp::new(1)),
            "{label}: replay_from after create_table"
        );

        // 3. Valid insert commit at ts(2): validate succeeds with prev = None, apply succeeds.
        let r1 = Row::new(vec![Value::Int64(10), Value::Int64(1)]);
        let insert_rec = CommitRecord {
            txn_id: TxnId::new(1),
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(0),
                op: MutationOp::Put(r1),
            }],
        };
        let resolved = target
            .validate(Timestamp::new(2), &insert_rec)
            .unwrap()
            .unwrap_or_else(|e| panic!("{label}: insert validate failed: {e}"));
        assert_eq!(resolved.prevs.len(), 1);
        assert!(resolved.prevs[0].is_none(), "{label}: insert prev is None");
        target.apply(&insert_rec, &resolved).unwrap();

        // 4. Duplicate PK insert at ts(3) is rejected as a row-level rule error (Ok(Err(_))).
        let dup_rec = CommitRecord {
            txn_id: TxnId::new(2),
            commit_ts: Timestamp::new(3),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(10), Value::Int64(2)])),
            }],
        };
        let dup_res = target.validate(Timestamp::new(3), &dup_rec).unwrap();
        assert!(
            dup_res.is_err(),
            "{label}: duplicate PK insert must return Ok(Err(rule))"
        );

        // 5. Same-record delete + re-insert of freed PK at ts(3) succeeds (self-context rule).
        let replace_rec = CommitRecord {
            txn_id: TxnId::new(3),
            commit_ts: Timestamp::new(3),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![
                RowMutation {
                    table: tid,
                    row_id: RowId::new(0),
                    op: MutationOp::Delete,
                },
                RowMutation {
                    table: tid,
                    row_id: RowId::new(1),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(10), Value::Int64(99)])),
                },
            ],
        };
        let rep_resolved = target
            .validate(Timestamp::new(3), &replace_rec)
            .unwrap()
            .unwrap_or_else(|e| panic!("{label}: delete+reinsert failed: {e}"));
        assert!(rep_resolved.prevs[0].is_some());
        assert!(rep_resolved.prevs[1].is_none());
        target.apply(&replace_rec, &rep_resolved).unwrap();

        // 5b. Deleting an absent RowId is rejected as a row-level rule error; Patch resolves image.
        let absent_del = CommitRecord {
            txn_id: TxnId::new(30),
            commit_ts: Timestamp::new(4),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(999),
                op: MutationOp::Delete,
            }],
        };
        assert!(
            target
                .validate(Timestamp::new(4), &absent_del)
                .unwrap()
                .is_err(),
            "{label}: deleting absent row must return Ok(Err(rule))"
        );
        let patch_rec = CommitRecord {
            txn_id: TxnId::new(31),
            commit_ts: Timestamp::new(4),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(1),
                op: MutationOp::Patch {
                    base_ts: Timestamp::new(3),
                    slots: vec![(ColumnId::new(1), Value::Int64(123))],
                },
            }],
        };
        let patch_res = target
            .validate(Timestamp::new(4), &patch_rec)
            .unwrap()
            .unwrap_or_else(|e| panic!("{label}: patch validate failed: {e}"));
        assert_eq!(
            patch_res.images[0],
            Some(Row::new(vec![Value::Int64(10), Value::Int64(123)])),
            "{label}: patch resolved after-image"
        );
        target.apply(&patch_rec, &patch_res).unwrap();

        // 6. Chunked commit validation across slices detects cross-slice duplicate PK.
        let mut pk_state = ChunkPkState::default();
        let slice1 = CommitRecord {
            txn_id: TxnId::new(4),
            commit_ts: Timestamp::new(5),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(2),
                op: MutationOp::Put(Row::new(vec![Value::Int64(20), Value::Int64(1)])),
            }],
        };
        let s1_res = target
            .validate_chunk(Timestamp::new(5), &slice1, &mut pk_state)
            .unwrap()
            .unwrap_or_else(|e| panic!("{label}: chunk slice 1 failed: {e}"));

        let bad_slice2 = CommitRecord {
            txn_id: TxnId::new(4),
            commit_ts: Timestamp::new(5),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(3),
                op: MutationOp::Put(Row::new(vec![Value::Int64(20), Value::Int64(2)])),
            }],
        };
        assert!(
            target
                .validate_chunk(Timestamp::new(5), &bad_slice2, &mut pk_state)
                .unwrap()
                .is_err(),
            "{label}: cross-chunk duplicate PK must be rejected"
        );

        let ok_slice2 = CommitRecord {
            txn_id: TxnId::new(4),
            commit_ts: Timestamp::new(5),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid,
                row_id: RowId::new(3),
                op: MutationOp::Put(Row::new(vec![Value::Int64(30), Value::Int64(3)])),
            }],
        };
        let s2_res = target
            .validate_chunk(Timestamp::new(5), &ok_slice2, &mut pk_state)
            .unwrap()
            .unwrap_or_else(|e| panic!("{label}: chunk slice 2 failed: {e}"));
        target.begin_chunked_commit(Timestamp::new(5)).unwrap();
        target.apply(&slice1, &s1_res).unwrap();
        target.apply(&ok_slice2, &s2_res).unwrap();
        target.finish_chunked_commit(Timestamp::new(5)).unwrap();

        // 7. AlterTable + CreateIndex + DropIndex + DropTable lifecycle.
        def.columns.push(ColumnDef {
            name: "extra".to_owned(),
            data_type: DataType::Int64,
            nullable: true,
        });
        target.alter_table(&def, Timestamp::new(6)).unwrap();
        let ix_def = IndexDef {
            id: sec_ix,
            name: "rt_v".to_owned(),
            table: tid,
            kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
        };
        target.create_index(&ix_def, Timestamp::new(7)).unwrap();
        target.drop_index(sec_ix, Timestamp::new(8));
        target.drop_table(tid, Timestamp::new(9));
    }

    #[test]
    fn replay_target_conformance_full_state_and_engine_replay() {
        for (storage, row_storage) in [
            (TableStorage::Lsm, crate::RowStorage::Lsm),
            (TableStorage::Column, crate::RowStorage::Column),
        ] {
            // 1. FullStateTarget
            {
                let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(601));
                let _cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
                let mut plan = recovery::plan(&vfs).unwrap();
                let mut full = FullStateTarget::open(&mut plan, vfs.as_ref()).unwrap();
                verify_replay_target_contract(
                    &format!("FullStateTarget({storage:?})"),
                    &mut full,
                    storage,
                );
            }

            // 2. EngineReplay
            {
                let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(602));
                let cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
                let mut plan = recovery::plan(&vfs).unwrap();
                let config = EngineConfig {
                    maintenance: crate::Maintenance::Manual,
                    row_storage,
                    ..EngineConfig::default()
                };
                let locks = Arc::new(LockStats::new(false));
                let counters = Arc::new(crate::storage::StorageCounters::default());
                let env = crate::open::lsm_env(vfs.clone(), cp.retire_queue(), &config, counters);
                let checkpointer = ManifestMutex::new(cp);
                let mut engine_replay = EngineReplay::open(
                    &mut plan,
                    &config,
                    &locks,
                    &env,
                    &checkpointer,
                    vfs.as_ref(),
                )
                .unwrap();
                verify_replay_target_contract(
                    &format!("EngineReplay({storage:?})"),
                    &mut engine_replay,
                    storage,
                );
            }
        }
    }
}
