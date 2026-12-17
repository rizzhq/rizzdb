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

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{Error, Key, Result, RowId, TableDef, TableId, Timestamp};
#[cfg(feature = "testing")]
use rizzdb_log::Phase;
use rizzdb_log::files::corrupted;
use rizzdb_log::manifest::{DerivedState, RepKey};
use rizzdb_log::recovery::{
    self, OwnedPrev, RecoveryPlan, ReplayTarget, ResolvedRows, RowLookup,
    extend_lease_before_replay, validate_commit_rows,
};
use rizzdb_log::{Checkpointer, CommitRecord, Durable, Vfs};

use crate::authority::{Applied, Prev, lock_manifest};
use crate::lsm::LsmEnv;
use crate::{
    CapturedTable, CheckpointCapture, EngineConfig, EngineInner, Table, write_and_install,
};
use rizzdb_index::persist::{CapturedRep, PersistState, RepCapture};
use rizzdb_index::recovery::{DerivedReport, LoadOptions, LoadedRep, RepStates};
use rizzdb_sync::locks::LockStats;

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
    /// The recovery's checkpointer: spill ids come from the pre-replay lease.
    checkpointer: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
    tables: BTreeMap<TableId, RecoveredTable>,
    /// Per table, the last replayed commit that mutated it (the engine's last-mutation
    /// timestamps start here; 0 for a table without one).
    last_mutation: BTreeMap<TableId, Timestamp>,
    /// Recovery step 2: the representations loaded from kind 5 entries (private writers;
    /// replay feeds them, the engine start attaches them).
    loaded: BTreeMap<RepKey, LoadedRep>,
    /// The shared states of the catalog's representations (the loaded writers hold them).
    states: RepStates,
    /// Reasons and counters for `RecoveryReport`'s derived fields.
    derived: DerivedReport,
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
        vfs: &dyn Vfs,
    ) -> Result<Self> {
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
        // Recovery step 2: open the derived components (P3: a failed load makes that
        // representation rebuild, it never fails the open).
        let mut derived = DerivedReport::default();
        let (states, loaded) =
            rizzdb_index::recovery::load(plan, &load_options(config), vfs, &mut derived);
        Ok(Self {
            config,
            manifest,
            locks,
            env,
            checkpointer,
            tables,
            last_mutation: BTreeMap::new(),
            loaded,
            states,
            derived,
        })
    }

    /// Recovery step 4: every authority's coverage becomes `[visible_ts, visible_ts]`, and
    /// every version replay superseded is pruned at `visible_ts` (no pin exists before the
    /// engine starts, so nothing older is readable; without this the versions stayed until the
    /// first GC pass), in steps of `work_batch` until none is left.
    ///
    /// First attaches the indexes still pending (created above every replayed record of their
    /// table).
    ///
    /// # Errors
    ///
    /// A pending index's `index_added`.
    pub(crate) fn end_replay(&mut self, visible_ts: Timestamp) -> Result<()> {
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
        for t in self.tables.values() {
            t.table.durable.end_replay(visible_ts);
            while t.table.gc.prune(visible_ts, batch).more {}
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
        let fetched = t
            .table
            .reader
            .multi_get(at, &[id], crate::table::Projection::Rows)?;
        Ok(fetched.into_rows().pop().map(|(_, ts, old)| OwnedPrev {
            len: u32::try_from(rizzdb_log::codec::row_len(&old)).unwrap_or(u32::MAX),
            key: t.def.key_of(&old),
            ts,
            row: Some(old),
        }))
    }

    fn key_taken(&self, table: TableId, key: &Key) -> std::result::Result<bool, Self::Error> {
        let t = self.table(table);
        let at = t.table.sink.applied_through();
        Ok(t.table.reader.key_owner(at, key)?.is_some())
    }

    fn supports_updates(&self, table: TableId) -> bool {
        self.table(table).table.sink.supports_updates()
    }

    /// A table with attached ordered indexes keeps the superseded row of every mutation, so
    /// `apply` builds the old entries of its deltas.
    fn keep_row(&self, table: TableId) -> bool {
        let t = self.table(table);
        !t.indexes.is_empty() || !t.pending.is_empty()
    }
}

impl ReplayTarget for EngineReplay<'_> {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.tables.get(&table).map(|t| t.replay_from)
    }

    /// The lowest `replay_from` of the loaded representations over `table` (replay routing); a
    /// representation dropped by P3 holds nothing.
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        rizzdb_index::recovery::derived_replay_from(&self.loaded, table)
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

    /// An ordered index created in the replayed tail.
    fn create_index(&mut self, def: &rizzdb_core::IndexDef, ts: Timestamp) -> Result<()> {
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
        Ok(())
    }

    /// An index dropped in the replayed tail.
    fn drop_index(&mut self, index: rizzdb_core::IndexId, ts: Timestamp) {
        self.loaded.remove(&RepKey::Index(index));
        for table in self.tables.values_mut() {
            table.pending.retain(|(def, _, _)| def.id != index);
            table.missing_trees.retain(|(i, _)| *i != index);
            if let Some(at) = table.indexes.iter().position(|(ix, _)| ix.id == index) {
                table.indexes.remove(at);
                table.table.sink.index_dropped(index, ts);
            }
        }
    }

    /// A table dropped in the replayed tail: drop its authority and any loaded derived writers
    /// so recovery re-persist omits it and `open` never keeps memtables or spawns storage tasks
    /// for it.
    fn drop_table(&mut self, table: TableId, _ts: Timestamp) {
        self.loaded.retain(|_, r| r.table != table);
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

    fn apply(&mut self, record: &CommitRecord, rows: &ResolvedRows) -> Result<()> {
        let prevs = &rows.prevs;
        let ts = record.commit_ts;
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
        let deltas: Vec<Vec<crate::authority::IndexDelta>> = record
            .mutations
            .iter()
            .zip(prevs)
            .zip(&rows.images)
            .map(|((m, prev), image)| {
                let Some(t) = self.tables.get(&m.table) else {
                    return Vec::new();
                };
                let live: Vec<rizzdb_index::ordered::OrderedIx> = t
                    .indexes
                    .iter()
                    .filter(|(_, created)| *created < ts)
                    .map(|(ix, _)| ix.clone())
                    .collect();
                if live.is_empty() {
                    return Vec::new();
                }
                let after = Applied::new(m, image.as_ref(), None).row;
                // `keep_row` kept every superseded row of this table.
                debug_assert!(
                    prev.as_ref().is_none_or(|p| p.row.is_some()),
                    "engine bug: a superseded version of table {} without its row",
                    m.table
                );
                let before = prev.as_ref().and_then(|p| p.row.as_ref());
                rizzdb_index::ordered::replay_deltas(&live, &t.def, m.row_id, before, after)
            })
            .collect();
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
            let t = self.table(table);
            t.table.sink.apply(ts, &applied);
            // A memtable apply froze at `memtable_bytes` is spilled to runs installed in
            // memory only (named by the re-persist; no manifest mid-replay), while the
            // pre-replay lease has ids for it (row + key + one per attached ordered index tree).
            if let Some(lsm) = t.table.storage() {
                let needed = 2u64.saturating_add(lsm.index_tree_count() as u64);
                let allowed = || {
                    let (c, _rank) = lock_manifest(self.checkpointer);
                    c.next_id().get().saturating_add(needed) <= c.current().next_file_id.get()
                };
                lsm.spill(self.checkpointer, &allowed)?;
            }
        }
        // Recovery step 3: the loaded writers whose own `replay_from` is below `ts`.
        rizzdb_index::recovery::apply(
            &mut self.loaded,
            record,
            &rows.images,
            self.config.test_inject_rep_panic(),
            &mut self.derived,
        );
        Ok(())
    }
}

/// What loading the persisted representations takes from `config`.
fn load_options(config: &EngineConfig) -> LoadOptions {
    LoadOptions {
        load: config.test_load_representations(),
        max_codes: config.test_max_index_codes(),
        work_batch: config.test_work_batch().max(1),
    }
}

/// `Engine::open`'s recovery (the steps in the module documentation), returning the initial
/// directory listing captured by `recovery::plan` so sidecar orphan sweeps avoid extra `list` ops.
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
    let checkpointer = plan.checkpointer(vfs.clone());
    let env = LsmEnv::with_engine(vfs.clone(), checkpointer.retire_queue(), &config, counters);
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
    let leased = {
        let (mut c, _rank) = lock_manifest(&manifest);
        extend_lease_before_replay(&plan, &mut c, spill_unit)?
    };
    // Cap caches during WAL replay so sequential recovery reads do not occupy the full
    // steady-state cache budget alongside the active WAL segment buffer and replay spills.
    let replay_block_cap = (config.lsm.block_cache_bytes() / 4).min(16 << 20);
    env.cache.set_effective_capacity(replay_block_cap);
    env.row_cache.set_effective_capacity(0);
    let replayed = recovery::replay(
        vfs.as_ref(),
        &mut plan,
        &mut target,
        config.durable.invalid_record,
    )?;
    target.end_replay(replayed.visible_ts)?;
    let overage = env.counters.resident_overage(&config.lsm);
    let total_cache = config.lsm.cache_bytes().saturating_sub(overage);
    let target_row_cache = config.lsm.effective_row_cache_bytes().min(total_cache / 2);
    let target_block_cache = total_cache.saturating_sub(target_row_cache);
    env.row_cache.set_effective_capacity(target_row_cache);
    env.cache.set_effective_capacity(target_block_cache);
    // Recovery step 4, after the authorities: the after-replay sequence checks and the index
    // settles.
    let mut derived = std::mem::take(&mut target.derived);
    let ready = {
        let tables = &target.tables;
        let authority = |t: TableId| tables[&t].table.reader.clone();
        rizzdb_index::recovery::end_replay(
            std::mem::take(&mut target.loaded),
            &replayed.meta,
            &authority,
            &load_options(&config),
            &mut derived,
        )
    };
    rizzdb_index::recovery::finish_report(&plan, &replayed.meta, &mut derived);
    let states = std::mem::take(&mut target.states);
    let history = Arc::new(std::mem::take(&mut plan.history));

    // Step 5: the engine checkpoint at `visible_ts` (no pin: nothing runs concurrently).
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRepersist);
    let needed = replayed.replayed > 0 || replayed.torn_tail || replayed.truncated.is_some();
    let last_mutation = std::mem::take(&mut target.last_mutation);
    let tables: BTreeMap<TableId, Arc<Table>> = target
        .tables
        .into_iter()
        .map(|(id, t)| (id, t.table))
        .collect();
    let mut bytes_written = 0;
    if needed {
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
        // Recovery step 5: a loaded writer that replayed a mutation is written from its
        // private root at `visible_ts`, one that replayed none is raised; every other
        // representation (kind 4, created in the tail, dropped by P3) is `rebuild-required`.
        let by_key: BTreeMap<RepKey, &rizzdb_index::recovery::Ready> =
            ready.iter().map(|r| (r.key, r)).collect();
        let reps = header
            .bitmap_indexes()
            .map(|(&i, _)| RepKey::Index(i))
            .map(|key| {
                // The writer-side mark agrees with the table's last replayed mutation (code
                // review of item 6, L4): the per-writer filter hands a writer exactly the
                // records above its `replay_from` that mutate its table.
                if let Some(r) = by_key.get(&key) {
                    debug_assert_eq!(
                        r.replayed,
                        last_mutation
                            .get(&r.table)
                            .is_some_and(|m| *m > r.replay_from),
                        "{key:?}: replayed mark vs the table's last mutation"
                    );
                }
                let (decision, replay_from) = match by_key.get(&key) {
                    Some(r) if r.replayed => (
                        RepCapture::Write(r.writer.persist_root().expect("loaded writers persist")),
                        r.replay_from,
                    ),
                    Some(r) => (RepCapture::Raise, r.replay_from),
                    None => (RepCapture::RebuildRequired, Timestamp::ZERO),
                };
                CapturedRep {
                    key,
                    decision,
                    epoch: 0,
                    persisted: PersistState {
                        replay_from,
                        ..PersistState::default()
                    },
                    persist: None,
                }
            })
            .collect::<Vec<_>>();
        let written: Vec<RepKey> = reps
            .iter()
            .filter(|r| matches!(r.decision, RepCapture::Write(_)))
            .map(|r| r.key)
            .collect();
        let capture = CheckpointCapture::for_recovery(header, history.clone(), captured, reps);
        write_and_install(&manifest, &vfs, &capture, None)?;
        let (c, _rank) = lock_manifest(&manifest);
        bytes_written = written
            .iter()
            .filter_map(|k| c.current().derived.get(k).and_then(|s| s.persisted()))
            .map(|e| e.file.len)
            .sum();
    }
    plan.report.checkpointed = needed;
    #[cfg(feature = "testing")]
    mark(Phase::RecoveryRepersist);

    // Recovery step 7's inputs: each loaded writer with its entry in the manifest now current
    // (the re-persist's, else the chosen one).
    let attach = {
        let (c, _rank) = lock_manifest(&manifest);
        attach_inputs(ready, &c.current().derived, &mut derived.rebuilt)
    };
    let report = &mut plan.report;
    report.derived_loaded = attach.iter().map(|(k, _, _)| *k).collect();
    report.derived_rebuilt = derived.rebuilt;
    report.derived_bytes_read = derived.bytes_read;
    report.derived_bytes_written = bytes_written;
    report.settle_rows = derived.settle_rows;
    report.load_nanos = derived.load_nanos;
    report.settle_nanos = derived.settle_nanos;

    let mut checkpointer = manifest
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(feature = "testing")]
    checkpointer.set_probe(probe.clone());
    let initial_names = plan.names().to_vec();
    let (wal, report) = recovery::finish(
        &vfs,
        plan,
        &replayed,
        &mut checkpointer,
        segment_size,
        config.durable.preallocate,
        leased || needed,
    )?;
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
            rizzdb_index::recovery::Recovered {
                states,
                attach: attach.into_iter().map(|(_, w, p)| (w, p)).collect(),
                last_mutation,
            },
        ),
        initial_names,
    ))
}

/// Recovery step 7's inputs: each ready writer with the `RepPersist` of its entry in the
/// manifest now current (`derived`: the re-persist's, else the chosen one; `replay_wal = 0`,
/// the epoch set at the attach). A writer whose entry is not persisted there is dropped and
/// recorded in `rebuilt` with the reason `"rebuild-required (re-persist fallback)"`, the list
/// kept sorted by key: that happens only when the re-persist's install fell back to kind 4 for
/// an engine bug (release builds, code review of item 5a, L4), and the representation is then
/// rebuilt through the handover instead of attaching a writer without an entry (code review of
/// item 6, L1).
fn attach_inputs(
    ready: Vec<rizzdb_index::recovery::Ready>,
    derived: &BTreeMap<RepKey, DerivedState>,
    rebuilt: &mut Vec<(RepKey, String)>,
) -> Vec<(
    RepKey,
    Box<dyn rizzdb_index::sync_rep::SyncWriter>,
    PersistState,
)> {
    let mut attach = Vec::with_capacity(ready.len());
    for r in ready {
        match derived.get(&r.key) {
            Some(DerivedState::Persisted(e)) => {
                let persisted = PersistState {
                    replay_from: e.replay_from,
                    file_bytes: e.file.len,
                    replay_wal: 0,
                    epoch: 0,
                };
                attach.push((r.key, r.writer, persisted));
            }
            _ => rebuilt.push((r.key, "rebuild-required (re-persist fallback)".to_owned())),
        }
    }
    rebuilt.sort_by_key(|(k, _)| *k);
    attach
}

#[cfg(all(test, not(loom)))]
mod tests {
    use rizzdb_core::{IndexId, TableId, Timestamp};
    use rizzdb_log::files::{FileId, FileRef};
    use rizzdb_log::manifest::{DerivedEntry, DerivedState, RepKey};

    use crate::repr::RepId;
    use rizzdb_index::recovery::Ready;
    use rizzdb_index::testing::{LogWriter, shared};

    /// Code review of item 6, L1: a loaded writer whose entry the re-persist's install turned
    /// into kind 4 (the release fallback of item 5a L4) is dropped and listed as rebuilt, in key
    /// order, instead of reaching an `unreachable!`; the others attach with their entry.
    #[test]
    fn a_writer_without_a_persisted_entry_is_rebuilt_not_attached() {
        let ready = |key: RepKey, rep: RepId| Ready {
            key,
            table: TableId::ZERO,
            replay_from: Timestamp::new(3),
            replayed: false,
            writer: Box::new(LogWriter::new(
                rep,
                TableId::ZERO,
                shared(),
                Timestamp::new(3),
            )),
        };
        let (kp, ki) = (RepKey::Index(IndexId::ZERO), RepKey::Index(IndexId::new(1)));
        let file = FileRef {
            id: FileId(9),
            len: 77,
            footer_crc: 1,
        };
        let derived = [
            (kp, DerivedState::RebuildRequired),
            (
                ki,
                DerivedState::Persisted(DerivedEntry {
                    replay_from: Timestamp::new(5),
                    file,
                }),
            ),
        ]
        .into_iter()
        .collect();
        let mut rebuilt = vec![(ki, "z".to_owned())];
        let attach = super::attach_inputs(
            vec![
                ready(kp, RepId::Index(IndexId::ZERO)),
                ready(ki, RepId::Index(IndexId::new(1))),
            ],
            &derived,
            &mut rebuilt,
        );
        assert_eq!(attach.len(), 1);
        let (key, _, persisted) = &attach[0];
        assert_eq!(*key, ki);
        assert_eq!(
            (persisted.replay_from, persisted.file_bytes),
            (Timestamp::new(5), 77)
        );
        assert_eq!(
            rebuilt,
            vec![
                (kp, "rebuild-required (re-persist fallback)".to_owned()),
                (ki, "z".to_owned())
            ]
        );
    }

    /// The loading options come from the reopening engine's three accessors, with the chunk
    /// size at least 1.
    #[test]
    fn load_options_are_the_configurations() {
        use crate::{EngineConfig, TestHooks};
        use rizzdb_index::recovery::LoadOptions;
        let config = |work_batch| EngineConfig {
            test: TestHooks {
                load_representations: false,
                max_index_codes: 7,
                work_batch,
                ..TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let expected = |work_batch| LoadOptions {
            load: false,
            max_codes: 7,
            work_batch,
        };
        assert_eq!(super::load_options(&config(3)), expected(3));
        assert_eq!(super::load_options(&config(0)), expected(1));
        assert!(
            super::load_options(&EngineConfig {
                maintenance: crate::Maintenance::Manual,
                ..EngineConfig::default()
            })
            .load
        );
    }
}
