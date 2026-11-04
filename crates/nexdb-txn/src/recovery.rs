//! Engine recovery v2 (Phase 13a spec, "Recovery v2", item 5b; ADR 0013, 0018): `nexdb-log`
//! plans and replays, the engine opens its authorities from the manifest's components, replays
//! the WAL into them through [`EngineReplay`] (a [`ReplayTarget`] validating every record
//! against the authorities at `commit_ts − 1`), ends the replay, re-persists through the engine
//! checkpoint and finishes. No full `DurableState` is built: the authorities hold the only copy
//! of the rows.
//!
//! The steps (the spec's `Engine::open` sketch):
//!
//! 1. `recovery::plan`: the chosen manifest, the system component (catalog history,
//!    `next_txn_id`), the entry checks, the upgrade synthesis for a format 1 database;
//! 2. [`EngineReplay::open`]: every table's authority from its component
//!    ([`EngineInner::open_authority`], rows streamed from its file, or a P0 table's rows from
//!    the legacy checkpoint); then the pre-replay lease extension (format 2 only);
//! 3. `recovery::replay` into the authorities, under `config.durable.invalid_record`;
//! 4. `end_replay(visible_ts)` on every authority;
//! 5. the re-persist: if anything was replayed, the tail was torn, or the database was
//!    upgraded or truncated, the engine checkpoint at `visible_ts` (every component then at
//!    `visible_ts`); dirty tables are written, clean ones carried forward;
//! 6. `recovery::finish` (loss report and quarantine, the fresh WAL segment, orphan cleanup),
//!    then the engine starts with the catalog history the replay extended (not rebuilt from
//!    the meta state).

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{Error, Result, RowId, TableDef, TableId, Timestamp, Value};
use nexdb_log::files::corrupted;
use nexdb_log::recovery::{
    self, OwnedPrev, RecoveryPlan, ReplayTarget, RowLookup, extend_lease_before_replay,
    validate_commit_rows,
};
use nexdb_log::{Checkpointer, CommitRecord, Durable, Phase, Vfs};

use crate::authority::{Applied, Authority, Prev, lock_manifest};
use crate::locks::LockStats;
use crate::lsm::{LsmAuthority, LsmEnv};
use crate::{
    CapturedTable, CheckpointCapture, EngineConfig, EngineInner, TableAuthority, write_and_install,
};

/// One recovered table: its definition, its component's replay point (the creation timestamp
/// for a table created in the replayed tail) and its authority.
struct RecoveredTable {
    def: TableDef,
    replay_from: Timestamp,
    authority: Arc<dyn Authority>,
    /// The typed handle of an LSM table (replay spills).
    lsm: Option<Arc<LsmAuthority>>,
}

/// The engine's [`ReplayTarget`]: the authorities of every table, opened from their components.
pub(crate) struct EngineReplay<'a> {
    config: &'a EngineConfig,
    /// The chosen manifest's name (errors name it).
    manifest: String,
    locks: &'a Arc<LockStats>,
    env: &'a Arc<LsmEnv>,
    /// The recovery's checkpointer: spill ids come from the pre-replay lease.
    checkpointer: &'a std::sync::Mutex<Checkpointer>,
    /// The upgrade path has no durable lease (its ids are leased by the re-persist).
    upgrading: bool,
    tables: BTreeMap<TableId, RecoveredTable>,
    /// Per table, the last replayed commit that mutated it (Phase 14: the engine's
    /// last-mutation timestamps start here; 0 for a table without one).
    last_mutation: BTreeMap<TableId, Timestamp>,
}

impl<'a> EngineReplay<'a> {
    /// Recovery step 2: opens the authority of every table of the catalog at the chosen
    /// manifest's `checkpoint_ts` from its component (`plan` checked that each has one); a
    /// format 1 database's rows are taken from `plan.legacy`.
    ///
    /// # Errors
    ///
    /// The errors of [`EngineInner::open_authority`].
    pub(crate) fn open(
        plan: &mut RecoveryPlan,
        config: &'a EngineConfig,
        locks: &'a Arc<LockStats>,
        env: &'a Arc<LsmEnv>,
        checkpointer: &'a std::sync::Mutex<Checkpointer>,
        vfs: &dyn Vfs,
    ) -> Result<Self> {
        let catalog = plan.history.meta_at(plan.manifest.checkpoint_ts);
        let mut legacy = plan.legacy.take();
        let manifest = nexdb_log::checkpoint::manifest_name(plan.manifest.n);
        let mut tables = BTreeMap::new();
        for (&id, meta) in &catalog.tables {
            let component = plan
                .manifest
                .tables
                .get(&id)
                .ok_or_else(|| corrupted(&manifest, format!("table {id} has no entry")))?;
            let rows = legacy
                .as_mut()
                .and_then(|s| s.tables.remove(&id))
                .map(|t| t.rows);
            let TableAuthority { authority, lsm } = EngineInner::open_authority(
                config,
                locks,
                env,
                &meta.def,
                meta.created_at,
                component,
                rows,
                vfs,
                plan.names(),
            )?;
            let table = RecoveredTable {
                def: meta.def.clone(),
                replay_from: component.replay_from(),
                authority,
                lsm,
            };
            tables.insert(id, table);
        }
        Ok(Self {
            config,
            manifest,
            locks,
            env,
            checkpointer,
            upgrading: plan.upgrading(),
            tables,
            last_mutation: BTreeMap::new(),
        })
    }

    /// Recovery step 4: every authority's coverage becomes `[visible_ts, visible_ts]`, and
    /// every version replay superseded is pruned at `visible_ts` (code review of item 5b: no
    /// pin exists before the engine starts, so nothing older is readable; without this the
    /// versions stayed until the first GC pass), in steps of `work_batch` until none is left.
    pub(crate) fn end_replay(&self, visible_ts: Timestamp) {
        let batch = self.config.work_batch.max(1);
        for t in self.tables.values() {
            t.authority.end_replay(visible_ts);
            while t.authority.prune(visible_ts, batch).more {}
        }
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

impl RowLookup for EngineReplay<'_> {
    // Authority reads are fallible (Phase 13b): a validation read error fails recovery with
    // it, whatever the invalid-record policy (13a's `ReplayTarget::validate`, outer error).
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
        let at = t.authority.coverage().upper;
        Ok(t.authority.get(at, id)?.map(|old| OwnedPrev {
            len: u32::try_from(nexdb_log::codec::row_len(&old)).unwrap_or(u32::MAX),
            key: t.def.key_of(&old).clone(),
        }))
    }

    fn key_taken(&self, table: TableId, key: &Value) -> std::result::Result<bool, Self::Error> {
        let t = self.table(table);
        let at = t.authority.coverage().upper;
        Ok(t.authority.key_owner(at, key)?.is_some())
    }

    fn supports_updates(&self, table: TableId) -> bool {
        self.table(table).authority.supports_updates()
    }
}

impl ReplayTarget for EngineReplay<'_> {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.tables.get(&table).map(|t| t.replay_from)
    }

    /// A table created in the replayed tail: an empty authority of the kind the record names
    /// (13a: `kind_version` 1, the reference authority or the configured columnar test
    /// authority), without a component (`needs_write`: the re-persist writes its file).
    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()> {
        // `CatalogHistory::push` admits only the next table id; checked in release builds too
        // (code review of item 5b): replacing an authority would drop its rows silently.
        if self.tables.contains_key(&def.id) {
            return Err(corrupted(
                &self.manifest,
                format!(
                    "replayed CreateTable at {ts} for table {} which already exists",
                    def.id
                ),
            ));
        }
        let TableAuthority { authority, lsm } =
            EngineInner::new_authority(self.config, self.locks, self.env, def, ts, 0, None)?;
        let table = RecoveredTable {
            def: def.clone(),
            replay_from: ts,
            authority,
            lsm,
        };
        self.tables.insert(def.id, table);
        Ok(())
    }

    fn validate(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
    ) -> Result<std::result::Result<Vec<Option<OwnedPrev>>, String>> {
        validate_commit_rows(record, self.applies(ts), &*self)
    }

    fn apply(&mut self, record: &CommitRecord, prevs: &[Option<OwnedPrev>]) -> Result<()> {
        let ts = record.commit_ts;
        // Every mutation of a replayed record counts, also one only a derived component
        // applies (Phase 14 routing): a persisted representation replays it.
        for m in &record.mutations {
            self.last_mutation.insert(m.table, ts);
        }
        let mut by_table: BTreeMap<TableId, Vec<Applied<'_>>> = BTreeMap::new();
        for (m, p) in record.mutations.iter().zip(prevs) {
            if !self.applies(ts)(m.table) {
                continue;
            }
            by_table.entry(m.table).or_default().push(Applied {
                mutation: m,
                prev: p.as_ref().map(|p| Prev {
                    len: p.len,
                    key: &p.key,
                }),
            });
        }
        for (table, applied) in by_table {
            let t = self.table(table);
            t.authority.apply(ts, &applied);
            // Phase 13b, "Replay": a memtable apply froze at `memtable_bytes` is spilled to runs
            // installed in memory only (named by the re-persist; no manifest mid-replay), while
            // the pre-replay lease has ids for it (two runs).
            if let Some(lsm) = &t.lsm {
                let allowed = || {
                    self.upgrading || {
                        let (c, _rank) = lock_manifest(self.checkpointer);
                        c.next_id().get().saturating_add(2) <= c.current().next_file_id.get()
                    }
                };
                lsm.spill(self.checkpointer, &allowed)?;
            }
        }
        Ok(())
    }
}

/// `Engine::open`'s recovery (the steps in the module documentation).
pub(crate) fn open(vfs: Arc<dyn Vfs>, mut config: EngineConfig) -> Result<EngineInner> {
    let counters = Arc::<crate::storage::StorageCounters>::default();
    let vfs = crate::checked_vfs::CheckedVfs::wrap(vfs, counters.section_io.clone());
    let probe = config.durable.phase_probe.clone();
    let mark = |phase| {
        if let Some(p) = &probe {
            p.set(phase);
        }
    };
    mark(Phase::RecoveryRead);
    let locks = Arc::new(LockStats::new(config.lock_stats));
    let mut plan = recovery::plan(&vfs)?;
    let checkpointer = plan.checkpointer(vfs.clone(), None);
    let env = LsmEnv::with_engine(vfs.clone(), checkpointer.retire_queue(), &config, counters);
    let manifest = std::sync::Mutex::new(checkpointer);
    let mut target = EngineReplay::open(&mut plan, &config, &locks, &env, &manifest, vfs.as_ref())?;
    // Phase 13b: with LSM tables replay spills; the lease counts a quarter memtable of WAL
    // bytes per spill unit (4 ids each: two runs, with slack for memtables whose heap exceeds
    // their WAL bytes; decided by agent judgment (delegated 2026-11-02)). A spill the lease
    // cannot cover is skipped (the memtable stays frozen; `LsmStatus::spills_skipped`).
    let spilling = config.row_storage == crate::RowStorage::Lsm
        || target.tables.values().any(|t| t.lsm.is_some());
    // Replay reads one segment at a time: with LSM tables new segments are capped so a
    // reopen's memory stays within the budget (review 13b-14; older, larger segments are read
    // as written).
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
    let replayed = recovery::replay(
        vfs.as_ref(),
        &mut plan,
        &mut target,
        config.durable.invalid_record,
    )?;
    target.end_replay(replayed.visible_ts);
    let history = Arc::new(std::mem::take(&mut plan.history));

    // Step 5: the engine checkpoint at `visible_ts` (no pin: nothing runs concurrently).
    mark(Phase::RecoveryRepersist);
    let needed = replayed.replayed > 0
        || replayed.torn_tail
        || plan.upgrading()
        || replayed.truncated.is_some();
    let last_mutation = std::mem::take(&mut target.last_mutation);
    let tables: BTreeMap<TableId, TableAuthority> = target
        .tables
        .into_iter()
        .map(|(id, t)| {
            let table = TableAuthority {
                authority: t.authority,
                lsm: t.lsm,
            };
            (id, table)
        })
        .collect();
    if needed {
        let header = replayed.meta.clone();
        let captured = tables
            .iter()
            .map(|(&id, t)| {
                let next_sequence = header.tables.get(&id).map_or(0, |t| t.next_sequence);
                CapturedTable {
                    id,
                    authority: t.authority.clone(),
                    ticket: t
                        .authority
                        .begin_checkpoint(header.visible_ts, next_sequence),
                }
            })
            .collect();
        // Phase 14 recovery step 5 until work item 6 loads representations: none is loaded,
        // so every one is `rebuild-required` (the engine start rebuilds them through the
        // handover).
        let reps = header
            .projections
            .keys()
            .map(|&p| nexdb_log::manifest::RepKey::Projection(p))
            .chain(
                header
                    .indexes
                    .keys()
                    .map(|&i| nexdb_log::manifest::RepKey::Index(i)),
            )
            .map(|key| crate::persist::CapturedRep {
                key,
                decision: crate::persist::RepCapture::RebuildRequired,
                epoch: 0,
                persisted: crate::persist::PersistState::default(),
                persist: None,
            })
            .collect();
        let capture = CheckpointCapture::for_recovery(
            header,
            history.clone(),
            captured,
            reps,
            config.block_rows,
        );
        write_and_install(&manifest, &vfs, &capture, None)?;
    }
    plan.report.checkpointed = needed;
    mark(Phase::RecoveryRepersist);

    let mut checkpointer = manifest
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    checkpointer.set_probe(probe.clone());
    let (wal, report) = recovery::finish(
        &vfs,
        plan,
        &replayed,
        &mut checkpointer,
        segment_size,
        leased || needed,
    )?;
    config.durable.segment_size = segment_size;
    let durable = Durable::from_recovered(replayed.meta, wal.with_probe(probe), report);
    let engine = EngineInner::from_parts(
        durable,
        checkpointer,
        history,
        tables,
        locks,
        config,
        vfs,
        env,
    );
    // Recovery step 7 (Phase 14): the tables' last-mutation timestamps start at the last
    // replayed commit that mutated them. Every representation starts with `RepPersist` empty
    // (none is loaded before work item 6), so its first attached capture writes.
    let store = engine.store_read();
    for (table, ts) in last_mutation {
        store.set_last_mutation(table, ts);
    }
    drop(store);
    Ok(engine)
}
