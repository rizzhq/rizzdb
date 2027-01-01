//! Shared commit and manifest-install durability barrier (`CommitFence`).
//!
//! Mediates every commit, DDL, and direct manifest-install path in `rizzdb-txn` so the
//! close-state barrier (`docs/internals/mvcc-and-transactions.md`), poisoning checks, durable WAL sync / ambiguous-outcome
//! handling (`ADR-0003`, `docs/internals/storage-and-wal.md`, `ADR-0060`), and exclusive `bulk_gate` rank discipline
//! cannot diverge across `Txn::commit`, transactional/autocommit DDL, and `bulk_load`.

use rizzdb_core::{CatalogVersion, Error, Result, TableId, Timestamp, TxnId};
use rizzdb_log::checkpoint::{Checkpointer, InstallOutcome};
use rizzdb_log::manifest::ManifestEdit;
use rizzdb_log::{CatalogRecord, CommitRecord, Record};
use rizzdb_sync::locks::RankedRwLockWriteGuard;
use rizzdb_sync::sync::Ordering;

use crate::authority::lock_manifest;
use crate::{CommitGuard, EngineInner, anatomy, locks};

/// Shared entry point for all durable commit and manifest-install barriers.
pub(crate) struct CommitFence;

impl CommitFence {
    /// Enters the commit section for a normal MVCC write transaction (`Txn::commit_traced`).
    ///
    /// Acquires shared `bulk_gate` + `CommitSection` without draining the pipeline, marks
    /// [`anatomy::SectionKind::Commit`], and enforces the post-lock `poisoned` and `CloseState`
    /// barrier (`docs/internals/mvcc-and-transactions.md` point 3) before a commit timestamp can be assigned.
    pub(crate) fn enter_txn(engine: &EngineInner) -> Result<CommitGuard<'_>> {
        let Some(mut section) = engine.txn_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Commit);
        engine.close.check_live()?;
        Ok(section)
    }

    /// Enters the drained DDL commit section (`Txn::commit_with_ddl` and engine-level index
    /// lifecycle transitions), rejecting poisoned or closed engines inside the section so no DDL
    /// record can append to a sealed WAL (`docs/internals/mvcc-and-transactions.md`, `ADR-0060`).
    pub(crate) fn enter_ddl(engine: &EngineInner) -> Result<CommitGuard<'_>> {
        let Some(mut section) = engine.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        engine.close.check_live()?;
        Ok(section)
    }

    /// Appends and syncs a single WAL record inside a drained section, advancing durable
    /// watermarks on success and poisoning the engine on `CommitOutcomeUnknown` or `Poisoned`
    /// (`ADR-0003`, `ADR-0023`).
    pub(crate) fn durable_commit(
        engine: &EngineInner,
        section: &mut CommitGuard<'_>,
        record: &Record,
        what: &str,
    ) -> Result<()> {
        engine.close.check()?;
        match section.durable.commit(record) {
            Ok(()) => {
                engine.note_durable_append(section, record.commit_ts());
                Ok(())
            }
            Err(Error::CommitOutcomeUnknown) => {
                engine.poison();
                Err(Error::CommitOutcomeUnknown)
            }
            // A sync failure of a leader that has not poisoned the engine yet.
            Err(Error::Poisoned) => {
                engine.poison();
                Err(Error::Poisoned)
            }
            Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated {what}: {e}"),
        }
    }

    /// Appends and syncs a transactional DDL + DML pair in a single atomic CRC32C WAL frame
    /// (`ADR-0060`), advancing durable watermarks on success and poisoning the engine on
    /// `CommitOutcomeUnknown` or `Poisoned` (`ADR-0003`).
    pub(crate) fn durable_commit_pair(
        engine: &EngineInner,
        section: &mut CommitGuard<'_>,
        cat_rec: &CatalogRecord,
        commit_rec: &CommitRecord,
    ) -> Result<()> {
        engine.close.check()?;
        match section.durable.commit_pair(cat_rec, commit_rec) {
            Ok(()) => {
                engine.note_durable_append(section, commit_rec.commit_ts);
                Ok(())
            }
            Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
            Err(Error::CommitOutcomeUnknown) => {
                engine.poison();
                Err(Error::CommitOutcomeUnknown)
            }
            Err(Error::Poisoned) => {
                engine.poison();
                Err(Error::Poisoned)
            }
            Err(e) => {
                panic!("engine bug: durable layer rejected validated transactional DDL: {e}")
            }
        }
    }

    /// Appends and syncs an atomic chunked transactional DDL + DML pair in a single CRC32C WAL
    /// frame (`KIND_CATALOG_AND_COMMIT` v2, `ADR-0060`, `ADR-0081`), advancing durable watermarks
    /// on success and poisoning the engine on `CommitOutcomeUnknown` or `Poisoned` (`ADR-0003`).
    pub(crate) fn durable_commit_pair_chunked(
        engine: &EngineInner,
        section: &mut CommitGuard<'_>,
        cat_rec: &CatalogRecord,
        commit_rec: &rizzdb_log::TxnCommitRecord,
        max_seqs: &[(TableId, u64)],
    ) -> Result<()> {
        engine.close.check()?;
        match section
            .durable
            .commit_pair_chunked(cat_rec, commit_rec, max_seqs)
        {
            Ok(()) => {
                engine.note_durable_append(section, commit_rec.commit_ts);
                Ok(())
            }
            Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
            Err(Error::CommitOutcomeUnknown) => {
                engine.poison();
                Err(Error::CommitOutcomeUnknown)
            }
            Err(Error::Poisoned) => {
                engine.poison();
                Err(Error::Poisoned)
            }
            Err(e) => {
                panic!(
                    "engine bug: durable layer rejected validated chunked transactional DDL: {e}"
                )
            }
        }
    }

    /// Acquires `bulk_gate` exclusively (rank 4), drains all in-flight commits, and verifies
    /// liveness (`!poisoned`, `!durable.poisoned()`, `!closed`) so a direct manifest install and
    /// subsequent watermark publication cannot interleave with concurrent commits (`docs/internals/storage-and-wal.md`).
    pub(crate) fn enter_exclusive_manifest(
        engine: &EngineInner,
    ) -> Result<(ExclusiveCommitFence<'_>, ExclusiveFenceSnapshot)> {
        loop {
            let bulk_write = engine.commit.bulk_gate.write();
            match engine.try_commit_section_under_bulk_gate() {
                crate::BulkDrain::Drained(mut section) => {
                    if engine.close.is_poisoned() || section.durable.poisoned() {
                        return Err(Error::Poisoned);
                    }
                    engine.close.check()?;
                    section.subscriptions.retain(|sub| !sub.disconnected());
                    let snapshot = ExclusiveFenceSnapshot {
                        has_live_subs: !section.subscriptions.is_empty(),
                        catalog_version: section.durable.meta().catalog_version,
                    };
                    drop(section);
                    return Ok((
                        ExclusiveCommitFence {
                            engine,
                            _bulk_write: bulk_write,
                        },
                        snapshot,
                    ));
                }
                crate::BulkDrain::PublishChunked(pending, has_consumers) => {
                    drop(bulk_write);
                    rizzdb_log::probe::code_probe("commit_fence.bulk_gate_yield_publish_chunked");
                    engine.publish_chunked_unlocked(*pending, has_consumers);
                }
                crate::BulkDrain::WaitChunked => {
                    drop(bulk_write);
                    rizzdb_log::probe::code_probe("commit_fence.bulk_gate_yield_wait_chunked");
                    engine.wait_chunked_publish_done();
                }
                crate::BulkDrain::Poisoned => return Err(Error::Poisoned),
            }
        }
    }
}

/// Quiescent state captured under [`ExclusiveCommitFence`] after draining in-flight commits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExclusiveFenceSnapshot {
    pub(crate) has_live_subs: bool,
    pub(crate) catalog_version: CatalogVersion,
}

/// Exclusive manifest-install fence holding `bulk_gate` (rank 4) while allowing callers to acquire
/// `MANIFEST` (rank 8) and then `CommitSection` (rank 5) in strict lock-rank order.
pub(crate) struct ExclusiveCommitFence<'a> {
    engine: &'a EngineInner,
    _bulk_write: RankedRwLockWriteGuard<'a, (), { locks::rank::BULK_GATE }>,
}

impl<'a> ExclusiveCommitFence<'a> {
    /// Installs a direct-commit manifest edit under `MANIFEST` (rank 8).
    ///
    /// `build_edit` runs with the manifest lock held and returns `Some(edit)` if all install
    /// invariants still hold, or `None` to abort cleanly without modifying the manifest.
    ///
    /// On a failed `manifest.install_edit`, enforces the `ADR-0003` / `docs/internals/storage-and-wal.md` durability
    /// contract: poisons the engine and returns `Err(Error::CommitOutcomeUnknown)` whenever
    /// `manifest.deletions_suspended()` indicates ambiguous persistence (callers keep stranded
    /// files unretired on `CommitOutcomeUnknown`).
    pub(crate) fn install_manifest<T>(
        &self,
        build_edit: impl FnOnce(&Checkpointer) -> Option<ManifestEdit>,
        on_installed: impl FnOnce(&mut Checkpointer, InstallOutcome) -> T,
    ) -> Result<Option<T>> {
        let mut manifest = lock_manifest(&self.engine.checkpoint.manifest);
        let Some(edit) = build_edit(&manifest) else {
            return Ok(None);
        };
        let outcome = match manifest.install_edit(&edit) {
            Ok(outcome) => outcome,
            Err(e) => {
                let ambiguous = manifest.deletions_suspended();
                drop(manifest);
                self.engine.poison();
                if ambiguous {
                    return Err(Error::CommitOutcomeUnknown);
                }
                return Err(e);
            }
        };
        let _poison = self.engine.poison_on_unwind();
        let result = on_installed(&mut manifest, outcome);
        Ok(Some(result))
    }

    /// Publishes an already-durable direct bulk-load manifest install into live in-memory state,
    /// advancing WAL metadata, conflict horizon, commit-stream notifications, and `visible_ts`
    /// atomically under `CommitSection` (`ADR-0003`, `docs/internals/storage-and-wal.md`).
    ///
    /// Because `MANIFEST-*` has already committed `load_ts` on disk, live state is always updated
    /// to `load_ts` even if acquiring the section or rolling the next empty WAL segment fails
    /// (which poisons the engine for subsequent writes while keeping live readers consistent with
    /// durable media).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_bulk_load(
        &self,
        table: TableId,
        load_ts: Timestamp,
        row_count: u64,
        sys_next_txn_id: TxnId,
        published_record: Option<&Record>,
        install_in_memory: impl FnOnce(u64),
    ) {
        let _poison = self.engine.poison_on_unwind();
        let committed_table = crate::catalog::CommittedTableId::assert_committed(table);
        let table_handle = self.engine.table(committed_table);
        let wal_now = self.engine.commit.wal_appended.load(Ordering::Relaxed);
        let Some(mut section) = self.engine.commit_section_under_bulk_gate() else {
            install_in_memory(wal_now);
            if let Some(t) = &table_handle {
                t.note_mutation(load_ts);
            }
            self.engine
                .commit
                .assigned_ts
                .store(load_ts.get(), Ordering::Release);
            self.engine
                .commit
                .durable_ts
                .fetch_max(load_ts.get(), Ordering::AcqRel);
            self.engine
                .commit
                .visible_ts
                .store(load_ts.get(), Ordering::Release);
            self.engine.poison();
            return;
        };
        let wal_advance =
            section
                .durable
                .advance_for_bulk_load(table, load_ts, row_count, sys_next_txn_id);
        section.conflicts.record_bulk_load(committed_table, load_ts);
        self.engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        install_in_memory(wal_now);
        if let Some(t) = &table_handle {
            t.note_mutation(load_ts);
        }
        self.engine.note_durable_append(&section, load_ts);
        if let Some(rec) = published_record {
            let imgs = match &rec {
                rizzdb_log::Record::Commit(c) => vec![None; c.mutations.len()],
                _ => Vec::new(),
            };
            section.publish(rec, &imgs);
        }
        self.engine
            .commit
            .visible_ts
            .store(load_ts.get(), Ordering::Release);
        if wal_advance.is_err() {
            self.engine.poison();
        }
        drop(section);
        self.engine.reconcile_memory_budget();
    }
}
