//! Engine recovery v2 (Phase 13a spec, "Recovery v2", item 5b; ADR 0013, 0018): `nexdb-log`
//! plans and replays, the engine opens its authorities from the manifest's components, replays
//! the WAL into them through [`EngineReplay`] (a [`ReplayTarget`] validating every record
//! against the authorities at `commit_ts − 1`), ends the replay, re-persists through the engine
//! checkpoint and finishes. No full `DurableState` is built: the authorities hold the only copy
//! of the rows.
//!
//! The steps (the spec's `Engine::open` sketch, Phase 14 "Recovery" amendments in
//! [`crate::loaded`]):
//!
//! 1. `recovery::plan`: the chosen manifest, the system component (catalog history,
//!    `next_txn_id`), the entry checks; a P0 database is refused (`Unsupported`, Phase 19);
//! 2. [`EngineReplay::open`]: every table's authority from its component
//!    ([`EngineInner::open_authority`], rows streamed from its file), then every kind 5 entry's
//!    file into a private writer (P3: a failing file makes that representation rebuild); then
//!    the pre-replay lease extension;
//! 3. `recovery::replay` into the authorities and the loaded writers (each above its own
//!    `replay_from`, under `catch_unwind`), under `config.durable.invalid_record`;
//! 4. `end_replay(visible_ts)` on every authority, then the loaded writers' end of replay
//!    (`next_sequence` checks, index settles, projection run merges);
//! 5. the re-persist: if anything was replayed, the tail was torn, or the recovery was
//!    truncated, the engine checkpoint at `visible_ts` (every component then at
//!    `visible_ts`); dirty tables are written, clean ones carried forward; loaded
//!    representations that replayed a mutation are written, the others raised;
//! 6. `recovery::finish` (loss report and quarantine, the fresh WAL segment, orphan cleanup),
//!    then the engine starts with the catalog history the replay extended (not rebuilt from
//!    the meta state) and attaches the loaded writers (P4).

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{Error, Key, Result, RowId, TableDef, TableId, Timestamp};
use nexdb_log::files::corrupted;
use nexdb_log::manifest::{DerivedState, RepKey};
use nexdb_log::recovery::{
    self, OwnedPrev, RecoveryPlan, ReplayTarget, ResolvedRows, RowLookup,
    extend_lease_before_replay, validate_commit_rows,
};
use nexdb_log::{Checkpointer, CommitRecord, Durable, Phase, Vfs};

use crate::authority::{Applied, Prev, lock_manifest};
use crate::loaded::{self, DerivedReport, LoadedRep, RepStates};
use crate::locks::LockStats;
use crate::lsm::LsmEnv;
use crate::persist::{CapturedRep, PersistState, RepCapture};
use crate::{
    CapturedTable, CheckpointCapture, EngineConfig, EngineInner, Table, write_and_install,
};

/// One recovered table: its definition, its component's replay point (the creation timestamp
/// for a table created in the replayed tail) and its storage (`Table::storage` spills).
struct RecoveredTable {
    def: TableDef,
    replay_from: Timestamp,
    table: Arc<Table>,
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
    tables: BTreeMap<TableId, RecoveredTable>,
    /// Per table, the last replayed commit that mutated it (Phase 14: the engine's
    /// last-mutation timestamps start here; 0 for a table without one).
    last_mutation: BTreeMap<TableId, Timestamp>,
    /// Phase 14 recovery step 2: the representations loaded from kind 5 entries (private
    /// writers; replay feeds them, the engine start attaches them).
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
        checkpointer: &'a std::sync::Mutex<Checkpointer>,
        vfs: &dyn Vfs,
    ) -> Result<Self> {
        let catalog = plan.history.meta_at(plan.manifest.checkpoint_ts);
        let manifest = nexdb_log::checkpoint::manifest_name(plan.manifest.n);
        let mut tables = BTreeMap::new();
        for (&id, meta) in &catalog.tables {
            let component = plan
                .manifest
                .tables
                .get(&id)
                .ok_or_else(|| corrupted(&manifest, format!("table {id} has no entry")))?;
            // Phase 16 ("Durability of a schema change"): replay feeds an LSM table only records
            // after its definition at `checkpoint_ts`, so no shape change of it lies in
            // `(replay_from, checkpoint_ts]`.
            if meta.def.storage.is_lsm() {
                let from = component.replay_from();
                let late = plan
                    .history
                    .records_through(plan.manifest.checkpoint_ts)
                    .iter()
                    .find(|r| {
                        r.commit_ts > from
                            && matches!(
                                &r.change,
                                nexdb_log::record::CatalogChange::AlterTable { table, change }
                                    if *table == id && change.changes_shape()
                            )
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
            let table = RecoveredTable {
                def: meta.def.clone(),
                replay_from: component.replay_from(),
                table: authority,
            };
            tables.insert(id, table);
        }
        // Phase 14 recovery step 2: open the derived components (P3: a failed load makes that
        // representation rebuild, it never fails the open).
        let mut derived = DerivedReport::default();
        let (states, loaded) = loaded::load(plan, config, vfs, &mut derived);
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
    /// every version replay superseded is pruned at `visible_ts` (code review of item 5b: no
    /// pin exists before the engine starts, so nothing older is readable; without this the
    /// versions stayed until the first GC pass), in steps of `work_batch` until none is left.
    pub(crate) fn end_replay(&self, visible_ts: Timestamp) {
        let batch = self.config.test.work_batch.max(1);
        for t in self.tables.values() {
            t.table.durable.end_replay(visible_ts);
            while t.table.gc.prune(visible_ts, batch).more {}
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
        let at = t.table.sink.applied_through();
        // Phase 22: through `multi_get`, whose rows carry their version's commit timestamp (a
        // patch's `base_ts` is checked against it).
        let fetched = t
            .table
            .reader
            .multi_get(at, &[id], crate::table::Projection::Rows)?;
        Ok(fetched.into_rows().pop().map(|(_, ts, old)| OwnedPrev {
            len: u32::try_from(nexdb_log::codec::row_len(&old)).unwrap_or(u32::MAX),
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
}

impl ReplayTarget for EngineReplay<'_> {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.tables.get(&table).map(|t| t.replay_from)
    }

    /// The lowest `replay_from` of the loaded representations over `table` (Phase 14 replay
    /// routing); a representation dropped by P3 holds nothing.
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        loaded::derived_replay_from(&self.loaded, table)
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
        let authority =
            EngineInner::new_authority(self.config, self.locks, self.env, def, ts, 0, None)?;
        let table = RecoveredTable {
            def: def.clone(),
            replay_from: ts,
            table: authority,
        };
        self.tables.insert(def.id, table);
        Ok(())
    }

    /// Phase 16: the table's definition from `ts` on (its authority's `schema_changed`).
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
        // Phase 22 items 8a–8b1: the engine's storages and representations apply puts and
        // deletes only until item 8b1 gives them after-images, and nothing writes a patch
        // before item 8b2, so a patch is refused here as a row-level violation.
        if let Some(m) = record
            .mutations
            .iter()
            .find(|m| matches!(m.op, nexdb_log::MutationOp::Patch { .. }))
        {
            return Ok(Err(format!(
                "table {}, {:?}: a patch, which this build does not replay yet (Phase 22 item 8b1)",
                m.table, m.row_id
            )));
        }
        validate_commit_rows(record, self.applies(ts), &*self)
    }

    fn apply(&mut self, record: &CommitRecord, rows: &ResolvedRows) -> Result<()> {
        // A derived-only record is not validated: refuse its patches here (items 8a–8b1).
        if record
            .mutations
            .iter()
            .any(|m| matches!(m.op, nexdb_log::MutationOp::Patch { .. }))
        {
            return Err(Error::Unsupported {
                message: format!(
                    "a patch in the record at {}, which this build does not replay yet (Phase 22 item 8b1)",
                    record.commit_ts
                ),
            });
        }
        let prevs = &rows.prevs;
        let ts = record.commit_ts;
        // Every mutation of a replayed record counts, also one only a derived component
        // applies (Phase 14 routing): a persisted representation replays it.
        for m in &record.mutations {
            self.last_mutation.insert(m.table, ts);
        }
        // Phase 21 (the publish step's apply, ADR 0024 decision 3): one `apply` per touched
        // table whose component replays the record, run by run in write-set order.
        debug_assert!(
            record
                .mutations
                .windows(2)
                .all(|w| (w[0].table, w[0].row_id) < (w[1].table, w[1].row_id)),
            "mutations in write-set order"
        );
        let mut applied: Vec<Applied<'_>> = Vec::new();
        let mut at = 0;
        for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
            let run_prevs = &prevs[at..at + run.len()];
            at += run.len();
            let table = run[0].table;
            if !self.applies(ts)(table) {
                continue;
            }
            applied.clear();
            applied.extend(run.iter().zip(run_prevs).map(|(m, p)| Applied {
                mutation: m,
                prev: p.as_ref().map(|p| Prev {
                    len: p.len,
                    key: &p.key,
                }),
            }));
            let t = self.table(table);
            t.table.sink.apply(ts, &applied);
            // Phase 13b, "Replay": a memtable apply froze at `memtable_bytes` is spilled to runs
            // installed in memory only (named by the re-persist; no manifest mid-replay), while
            // the pre-replay lease has ids for it (two runs).
            if let Some(lsm) = &t.table.storage {
                let allowed = || {
                    let (c, _rank) = lock_manifest(self.checkpointer);
                    c.next_id().get().saturating_add(2) <= c.current().next_file_id.get()
                };
                lsm.spill(self.checkpointer, &allowed)?;
            }
        }
        // Phase 14 recovery step 3: the loaded writers whose own `replay_from` is below `ts`.
        loaded::apply(
            &mut self.loaded,
            record,
            self.config.test.inject_rep_panic,
            &mut self.derived,
        );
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
    let spilling =
        config.row_storage.is_lsm() || target.tables.values().any(|t| t.table.storage.is_some());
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
    // Phase 14 recovery step 4, after the authorities: the after-replay sequence checks, the
    // index settles, the projections' run merges.
    let mut derived = std::mem::take(&mut target.derived);
    let ready = {
        let tables = &target.tables;
        let authority = |t: TableId| tables[&t].table.reader.clone();
        loaded::end_replay(
            std::mem::take(&mut target.loaded),
            &replayed.meta,
            &authority,
            &config,
            &mut derived,
        )
    };
    loaded::finish_report(&plan, &replayed.meta, &mut derived);
    let states = std::mem::take(&mut target.states);
    let history = Arc::new(std::mem::take(&mut plan.history));

    // Step 5: the engine checkpoint at `visible_ts` (no pin: nothing runs concurrently).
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
        // Phase 14 recovery step 5: a loaded writer that replayed a mutation is written from
        // its private root at `visible_ts`, one that replayed none is raised; every other
        // representation (kind 4, created in the tail, dropped by P3) is `rebuild-required`.
        let by_key: BTreeMap<RepKey, &loaded::Ready> = ready.iter().map(|r| (r.key, r)).collect();
        let reps = header
            .projections
            .keys()
            .map(|&p| RepKey::Projection(p))
            .chain(header.indexes.keys().map(|&i| RepKey::Index(i)))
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
        let capture = CheckpointCapture::for_recovery(
            header,
            history.clone(),
            captured,
            reps,
            config.block_rows,
        );
        write_and_install(&manifest, &vfs, &capture, None)?;
        let (c, _rank) = lock_manifest(&manifest);
        bytes_written = written
            .iter()
            .filter_map(|k| c.current().derived.get(k).and_then(|s| s.persisted()))
            .map(|e| e.file.len)
            .sum();
    }
    plan.report.checkpointed = needed;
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
    checkpointer.set_probe(probe.clone());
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
    let durable = Durable::from_recovered(replayed.meta, wal.with_probe(probe), report);
    Ok(EngineInner::from_parts(
        durable,
        checkpointer,
        history,
        tables,
        locks,
        config,
        vfs,
        env,
        loaded::Recovered {
            states,
            attach: attach.into_iter().map(|(_, w, p)| (w, p)).collect(),
            last_mutation,
        },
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
    ready: Vec<loaded::Ready>,
    derived: &BTreeMap<RepKey, DerivedState>,
    rebuilt: &mut Vec<(RepKey, String)>,
) -> Vec<(
    RepKey,
    Box<dyn crate::synchronous::SyncWriter>,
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
    use nexdb_core::{IndexId, ProjectionId, TableId, Timestamp};
    use nexdb_log::files::{FileId, FileRef};
    use nexdb_log::manifest::{DerivedEntry, DerivedState, RepKey};

    use crate::loaded::Ready;
    use crate::repr::RepId;
    use crate::synchronous::testing::{LogWriter, shared};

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
        let (kp, ki) = (
            RepKey::Projection(ProjectionId::ZERO),
            RepKey::Index(IndexId::ZERO),
        );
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
                ready(kp, RepId::Projection(ProjectionId::ZERO)),
                ready(ki, RepId::Index(IndexId::ZERO)),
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
}
