//! Transaction commit pipeline: prepare, conflict validation, sequencing, and cross-checks
//! (split out of `txn/mod.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{ConflictTarget, Error, Key, Result, Row, RowId, TableId, Timestamp, Value};
use rizzdb_index::ordered::OrderedIx;
use rizzdb_log::recovery::OwnedPrev;
use rizzdb_log::{CommitRecord, MutationOp, Record, RowMutation};
use rizzdb_sync::sync::Ordering;

use super::{CommitTrace, Txn, TxnKind, WriteOp, prune_then_check_liveness};
#[cfg(doc)]
use crate::pipeline::Durability;
use crate::pipeline::Pending;
use crate::table::Table;

/// The verdict of [`Txn::cross_check`].
struct CrossCheck {
    /// P0's first conflict; `None` if an authority could not answer.
    p0: Option<Option<(TableId, ConflictTarget)>>,
    /// A row the transaction rewrites that is not visible at its snapshot (reclaimed).
    reclaimed: Option<RowId>,
}

impl CrossCheck {
    /// Panics if a live pin saw a reclaimed row, or if P0's checks and the recent-change table
    /// decide differently.
    fn assert_agrees(self, conflict: Option<&(TableId, ConflictTarget)>, read_ts: Timestamp) {
        // The pin keeps the horizon at or below read_ts, so GC never removes a row the
        // transaction saw as live.
        if let Some(id) = self.reclaimed {
            panic!("{id:?} reclaimed under a pin");
        }
        if let Some(p0) = self.p0 {
            assert_eq!(
                p0.as_ref(),
                conflict,
                "the recent-change table and P0's checks disagree at read_ts {read_ts}"
            );
        }
    }
}

/// Precomputed DML commit payloads built outside the commit lock (shared by ordinary DML
/// commits and mixed DDL+DML commits).
pub(super) struct PreparedDml {
    /// Each write's encoded key, in write-set order (`None` for a table without a primary key).
    pub(super) keys: Vec<Option<Key>>,
    /// The record's mutations, in write-set order.
    pub(super) mutations: Vec<RowMutation>,
    /// Per mutation, the superseded version (`None` for inserts): what the authorities'
    /// `apply` receives as `Applied::prev`.
    pub(super) prevs: Vec<Option<OwnedPrev>>,
    /// Per mutation, a patch's after-image (`Applied::row`); `None` for puts and
    /// deletes.
    pub(super) images: Vec<Option<Row>>,
    /// Per mutation, its ordered-index deltas (`Applied::index`).
    pub(super) deltas: Vec<Vec<crate::authority::IndexDelta>>,
    /// The unique-index tuples the commit takes and frees.
    pub(super) tuples: rizzdb_index::ordered::WriteIndexes,
    /// Precomputed segmented bitmap index deltas built outside the global commit lock.
    pub(super) bitmap_deltas: crate::bitmap_segments::PreparedBitmapCommit,
    /// Precomputed segmented full-text index deltas built outside the global commit lock.
    pub(super) fts_deltas: crate::fts::PreparedFtsCommit,
    /// Precomputed segmented JSON path bitmap index deltas built outside the global commit lock.
    pub(super) jbm_deltas: crate::json_bitmap::PreparedJsonCommit,
    /// `MemoryClass::TxnSpill` reservation metering the accumulated derived-index commit deltas
    /// until `PreparedDml` is published and dropped.
    pub(super) _derived_delta_mem: Option<rizzdb_core::MemoryGuard>,
}

/// Adapts `MemoryManager(MemoryClass::TxnSpill)` into [`rizzdb_core::Resources`] so
/// `reader.multi_get` (and its `BudgetedBlobReader`) always pre-reserves externalized blob reads
/// against `MemoryClass::TxnSpill` — even when `Txn::commit()` runs outside a metered SQL
/// statement — without latching permanent failure onto the caller's query statement during
/// adaptive sub-batch halving.
struct TxnSpillResources {
    memory: Arc<rizzdb_core::MemoryManager>,
    held: std::sync::atomic::AtomicU64,
    inner: rizzdb_core::ctx::SharedResources,
    weak: std::sync::Weak<Self>,
}

impl TxnSpillResources {
    fn new_shared(
        memory: Arc<rizzdb_core::MemoryManager>,
        inner: rizzdb_core::ctx::SharedResources,
    ) -> rizzdb_core::ctx::SharedResources {
        let this = Arc::new_cyclic(|weak| Self {
            memory,
            held: std::sync::atomic::AtomicU64::new(0),
            inner,
            weak: weak.clone(),
        });
        rizzdb_core::ctx::SharedResources::new(
            this as Arc<dyn rizzdb_core::ctx::Resources + Send + Sync>,
        )
    }

    fn try_claim_atomic(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let delta = bytes as u64;
        if !self
            .memory
            .try_claim_bounded(rizzdb_core::MemoryClass::TxnSpill, delta)
        {
            return false;
        }
        self.held
            .fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
        true
    }

    fn release_atomic(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let delta = bytes as u64;
        let mut cur = self.held.load(std::sync::atomic::Ordering::Relaxed);
        let released = loop {
            let take = cur.min(delta);
            if take == 0 {
                return;
            }
            match self.held.compare_exchange_weak(
                cur,
                cur - take,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => cur = actual,
            }
        };
        self.memory
            .sub_bytes(rizzdb_core::MemoryClass::TxnSpill, released);
    }
}

impl Drop for TxnSpillResources {
    fn drop(&mut self) {
        let held = *self.held.get_mut();
        if held > 0 {
            self.memory
                .sub_bytes(rizzdb_core::MemoryClass::TxnSpill, held);
        }
    }
}

impl rizzdb_core::ctx::Resources for TxnSpillResources {
    fn check_cancel(&self) -> Result<()> {
        self.inner.get().check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        if bytes == 0 {
            return Ok(());
        }
        #[cfg(feature = "testing")]
        let trips_before = self.memory.oom_failpoint_trips();
        if self.try_claim_atomic(bytes) {
            return Ok(());
        }
        #[cfg(feature = "testing")]
        let failpoint_tripped = self.memory.oom_failpoint_trips() > trips_before;
        #[cfg(not(feature = "testing"))]
        let failpoint_tripped = false;
        if !failpoint_tripped
            && self.try_reclaim_and_retry(bytes, &mut || self.try_claim_atomic(bytes))
        {
            return Ok(());
        }
        Err(self
            .memory
            .budget_exceeded_error(rizzdb_core::MemoryClass::TxnSpill, bytes as u64))
    }

    fn release(&self, bytes: usize) {
        self.release_atomic(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        if self.inner.get().check_cancel().is_err() {
            return false;
        }
        self.try_claim_atomic(bytes)
    }

    fn release_lock_free(&self, bytes: usize) {
        self.release_atomic(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.memory
            .try_reclaim_for_class(rizzdb_core::MemoryClass::TxnSpill, bytes as u64)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.memory
            .with_reclaim_retry(rizzdb_core::MemoryClass::TxnSpill, bytes as u64, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.memory.oom_failpoint_trips()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        let cap = self
            .memory
            .fair_budget(rizzdb_core::MemoryClass::TxnSpill, 0);
        let used = self.memory.used(rizzdb_core::MemoryClass::TxnSpill);
        Some(usize::try_from(cap.saturating_sub(used)).unwrap_or(usize::MAX))
    }

    fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        self.tracked_resources()
    }

    fn tracked_resources(&self) -> rizzdb_core::ctx::SharedResources {
        match self.weak.upgrade() {
            Some(this) => rizzdb_core::ctx::SharedResources::new(
                this as Arc<dyn rizzdb_core::ctx::Resources + Send + Sync>,
            ),
            None => rizzdb_core::ctx::SharedResources::default(),
        }
    }

    fn statement_micros(&self) -> i64 {
        self.inner.get().statement_micros()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.inner.get().hash_seed()
    }
}

impl<'e> Txn<'e> {
    /// The first conflict of the write set against the recent-change table: row conflicts of
    /// updates and deletes in write-set order, then key conflicts of inserts in key order (as
    /// in P0). `keys[i]` is the key of the `i`-th write (`None` for a keyless table).
    pub(super) fn find_conflict(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Option<Key>],
        read_ts: Timestamp,
    ) -> Option<(TableId, ConflictTarget)> {
        let writes = self.state.overlay.unspilled_writes();
        for ((t, id), op) in writes {
            let rewrites = op.rewrites();
            if rewrites && conflicts.row_changed_after(*t, *id, read_ts) {
                return Some((*t, ConflictTarget::Row(*id)));
            }
        }
        let inserted: BTreeSet<(TableId, &Key)> = writes
            .iter()
            .zip(keys)
            .filter_map(|(((t, _), op), key)| {
                matches!(op, WriteOp::Insert(_))
                    .then(|| key.as_ref().map(|k| (*t, k)))
                    .flatten()
            })
            .collect();
        inserted
            .into_iter()
            .find(|(t, key)| {
                self.def_of(*t)
                    .ok()
                    .and_then(|d| d.primary_key_index)
                    .is_some_and(|pk_id| conflicts.index_changed_after(*t, pk_id, key, read_ts))
            })
            .map(|(t, key)| (t, ConflictTarget::Key(key.clone())))
    }

    /// Debug cross-check: checks `changed_after` and `key_changed_after` on authorities that
    /// support them, and verifies whether a row the transaction rewrites was reclaimed. Runs
    /// under the read guard: the caller judges the verdict only if
    /// the pin is still live afterwards. Tables whose authority cannot answer are skipped.
    fn cross_check(&self, keys: &[Option<Key>]) -> CrossCheck {
        // Authority reads are allowed here, and report no work.
        let _cross_check = rizzdb_sync::locks::enter_cross_check();
        let read_ts = self.snapshot.read_ts;
        let writes = self.state.overlay.unspilled_writes();
        let authorities: BTreeMap<TableId, Arc<Table>> = writes
            .keys()
            .map(|(t, _)| (*t, self.authority_of(*t)))
            .collect();
        let mut verdict = CrossCheck {
            p0: Some(None),
            reclaimed: None,
        };
        for ((t, id), op) in writes {
            if op.rewrites() {
                // A read error cannot answer the reclaimed check (the commit itself does not
                // depend on it).
                if verdict.reclaimed.is_none()
                    && matches!(authorities[t].reader.get(read_ts, *id), Ok(None))
                {
                    verdict.reclaimed = Some(*id);
                }
                // Debug cross-check against authority row change tracking.
                match authorities[t].changed_after(*id, read_ts) {
                    None => {
                        verdict.p0 = None;
                        return verdict;
                    }
                    Some(true) => {
                        verdict.p0 = Some(Some((*t, ConflictTarget::Row(*id))));
                        return verdict;
                    }
                    Some(false) => {}
                }
            }
        }
        let inserted: BTreeSet<(TableId, &Key)> = writes
            .iter()
            .zip(keys)
            .filter_map(|(((t, _), op), key)| {
                matches!(op, WriteOp::Insert(_))
                    .then(|| key.as_ref().map(|k| (*t, k)))
                    .flatten()
            })
            .collect();
        for (t, key) in inserted {
            // Debug cross-check against authority key change tracking.
            match authorities[&t].key_changed_after(key, read_ts) {
                None => {
                    verdict.p0 = None;
                    return verdict;
                }
                Some(true) => {
                    verdict.p0 = Some(Some((t, ConflictTarget::Key(key.clone()))));
                    return verdict;
                }
                Some(false) => {}
            }
        }
        verdict
    }

    /// Aborts the transaction.
    pub fn abort(self) {}

    /// Commits. `Ok(None)` for a transaction whose net write set is empty, and for every
    /// read-only transaction, which never takes the commit mutex (ADR-0005, ADR-0017). A
    /// [`Durability::Sync`] commit returns once it is durable and visible, an
    /// [`Durability::Async`] one once it is visible (ADR-0023 decision 4).
    ///
    /// # Errors
    ///
    /// `SnapshotTooOld`, `WriteConflict`, `SchemaChanged`, `TransactionTooLarge` and admission
    /// errors with nothing written; `Poisoned` if the engine was poisoned before the commit was
    /// sequenced; `CommitOutcomeUnknown` for any failure after it was sequenced (its record is
    /// in the WAL, ADR-0023 decision 6); `Closed` after the engine's close (for an owned
    /// transaction), with nothing written, for every kind of transaction.
    pub fn commit(self) -> Result<Option<Timestamp>> {
        self.commit_traced().0
    }

    /// Like [`Txn::commit`], also returning the watermarks the commit was validated against
    /// (`None` if no validation happened). Test instrumentation for the stress test.
    pub fn commit_traced(mut self) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        // docs/internals/mvcc-and-transactions.md (point 1 of 3): after the close every commit returns
        // `Closed` with nothing written, and no stall help runs.
        if let Err(e) = self.engine.close.check() {
            return (Err(e), None);
        }
        if self.kind == TxnKind::ReadOnly {
            debug_assert!(self.state.overlay.is_empty());
            return (Ok(None), None);
        }
        if self.has_staged_ddl() {
            return self.commit_with_ddl();
        }
        if !self.has_any_writes() {
            // ADR-0017: "at commit past it" — the age limit applies to every read-write commit.
            return (self.enter().map(|()| None), None);
        }
        if self.state.overlay.is_spilled() || self.state.writes_bytes > rizzdb_log::wal::MAX_RECORD
        {
            return self.commit_chunked();
        }
        let unspilled = self.state.overlay.unspilled_writes();
        let external_blob_bytes: u64 = if unspilled.len() > 1 {
            unspilled
                .values()
                .map(|op| match op {
                    WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..)
                        if r.has_blobs() =>
                    {
                        (0..r.values().len())
                            .filter_map(|i| r.blob_at(i))
                            .map(|(_, bref)| u64::from(bref.len))
                            .sum::<u64>()
                    }
                    _ => 0,
                })
                .sum()
        } else {
            0
        };
        let index_delta_half = self
            .engine
            .lsm_env
            .memory
            .share(rizzdb_core::MemoryClass::IndexDelta)
            / 2;
        if unspilled.len() > 1
            && external_blob_bytes > 0
            && (self
                .state
                .writes_bytes
                .saturating_add(external_blob_bytes as usize)
                > rizzdb_log::wal::MAX_RECORD
                || external_blob_bytes > index_delta_half)
        {
            return self.commit_chunked();
        }
        if let Err(e) = self.finish_staged_blobs() {
            return (Err(e), None);
        }
        // The commit pipeline (ADR-0023): `prepare`
        // outside the commit section; the sequence step in it (validate, append unsynced,
        // record the keys, advance `assigned_ts`, queue); then outside it the wait for
        // durability and visibility, publishing what is ready under the section.
        // `prepare` fails before the commit mutex is taken and before anything is written
        // so the error is returned as is and nothing is poisoned.
        // Track where a commit spends its time (measurement only).
        let locks_enabled = self.engine.locks.enabled();
        #[allow(clippy::disallowed_methods)] // Clock seam: measurement only
        let now = || locks_enabled.then(std::time::Instant::now);
        let started = now();
        let (mut prepared, tables) = match self.prepare() {
            Ok(prepared) => prepared,
            Err(Error::MemoryBudgetExceeded { .. })
                if self.state.overlay.unspilled_writes().len() > 1 =>
            {
                return self.commit_chunked();
            }
            Err(e) => return (Err(e), None),
        };
        let prepared_at = now();
        let written_ids: BTreeSet<TableId> = tables.iter().map(|t| t.id).collect();
        // The written LSM tables, whose storage tasks this commit
        // wakes after publishing if a memtable froze (only with background maintenance).
        let written: Vec<crate::table::LsmStorage> = if self.engine.tasks.executor.is_some() {
            tables.iter().filter_map(|t| t.storage().cloned()).collect()
        } else {
            Vec::new()
        };
        // Declare `staged_blobs` BEFORE `section` so Rust's reverse drop order ALWAYS releases
        // `CommitFence` before `StagedBlobs::drop` can invoke `Vfs::remove` on error or unwind.
        let mut staged_blobs;
        let mut section = loop {
            let section = match crate::commit_fence::CommitFence::enter_txn(&self.engine) {
                Ok(section) => section,
                Err(e) => return (Err(e), None),
            };
            let need_derived_retry = self
                .engine
                .bitmap_segments
                .has_unprepared_indexes(&written_ids, &prepared.bitmap_deltas)
                || self
                    .engine
                    .json_bitmaps
                    .has_unprepared_indexes(&written_ids, &prepared.jbm_deltas)
                || self
                    .engine
                    .fts
                    .has_unprepared_indexes(&written_ids, &prepared.fts_deltas);
            if need_derived_retry {
                drop(section);
                prepared._derived_delta_mem = None;
                match self.prepare_derived_indexes() {
                    Ok((bm, fts, jbm, delta_mem)) => {
                        prepared.bitmap_deltas = bm;
                        prepared.fts_deltas = fts;
                        prepared.jbm_deltas = jbm;
                        prepared._derived_delta_mem = Some(delta_mem);
                        continue;
                    }
                    Err(Error::MemoryBudgetExceeded { .. })
                        if self.state.overlay.unspilled_writes().len() > 1 =>
                    {
                        return self.commit_chunked();
                    }
                    Err(e) => return (Err(e), None),
                }
            }
            break section;
        };
        staged_blobs = self.state.staged_blobs.take();
        let entered_at = now();
        let trace = CommitTrace {
            assigned: Timestamp::new(self.engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(self.engine.commit.visible_ts.load(Ordering::Acquire)),
        };
        let record = match self.validate_and_assign(
            &mut section,
            prepared.mutations,
            &prepared.keys,
            &prepared.tuples,
            &tables,
            trace,
        ) {
            Ok(record) => record,
            Err(e) => {
                // A failed validation is validate time, not publication (L2).
                section.mark(crate::anatomy::CommitPhase::Validate);
                drop(section);
                return (Err(e), Some(trace));
            }
        };
        section.mark(crate::anatomy::CommitPhase::Validate);
        let commit_ts = record.commit_ts();
        if let Err(e) = self.sequence(
            &mut section,
            record,
            prepared.keys,
            prepared.prevs,
            prepared.images,
            tables,
            prepared.deltas,
            prepared.tuples,
            prepared.bitmap_deltas,
            prepared.fts_deltas,
            prepared.jbm_deltas,
            staged_blobs.as_mut(),
        ) {
            drop(section);
            return (Err(e), Some(trace));
        }
        drop(section);
        let sequenced_at = now();
        let times = std::cell::Cell::new(Default::default());
        let engine = &*self.engine;
        let visible = engine.await_visible(commit_ts, started.map(|_| &times));
        if let (Some(t0), Some(t1), Some(t2), Some(t3)) =
            (started, prepared_at, entered_at, sequenced_at)
        {
            engine
                .commit
                .commit_times
                .record(&crate::anatomy::CommitBreakdown {
                    total: t0.elapsed(),
                    prepare: t1 - t0,
                    section_wait: t2 - t1,
                    sequence: t3 - t2,
                    visible_wait: t3.elapsed(),
                    publish: times.get().0,
                    own_sync: times.get().1,
                });
        }
        self.release_row_locks();
        drop(self.pin);
        if visible {
            // Outside the commit section and every tree lock (the pool's lock is a leaf).
            engine.reconcile_memory_budget();
            engine.wake_after_commit(&written);
            (Ok(Some(commit_ts)), Some(trace))
        } else {
            (Err(Error::CommitOutcomeUnknown), Some(trace))
        }
    }

    /// Pipeline phase 1, outside the commit section: the liveness check, each written table's
    /// admission check ([`ApplySink::admit_write`]), the liveness check again (an admission
    /// may wait, item 6's write stall: a transaction that expired meanwhile fails before it
    /// queues for the commit mutex; the commit section checks once more), then the record's
    /// mutations and each write's key (at the snapshot's catalog version, which the
    /// transaction's checks used).
    ///
    /// # Errors
    ///
    /// `SnapshotTooOld` if the pin is excluded or past the read-write age limit, before or
    /// after the admissions (so an expired transaction never reports an admission error); an
    /// admission check's error (`StorageCorrupted` for a table with a corrupt tree,
    /// `Io`, and from item 6 `WriteStalled`). Nothing was written and the commit mutex was
    /// not taken: the database is unchanged; after `Io` or `WriteStalled` the caller may retry
    /// with a new transaction.
    fn prepare(&self) -> Result<(PreparedDml, Vec<Arc<Table>>)> {
        self.enter()?;
        let writes = self.state.overlay.unspilled_writes();
        let ids: BTreeSet<TableId> = writes.keys().map(|(t, _)| *t).collect();
        let mut tables = Vec::with_capacity(ids.len());
        for t in ids {
            let table = self.authority_of(t);
            table.sink.admit_write()?;
            // The write stall (and, without an executor, its bounded help).
            self.engine.admit_storage(&table)?;
            tables.push(table);
        }
        self.enter()?;
        let dml = self.prepare_dml_payload()?;
        Ok((dml, tables))
    }

    /// Builds mutations, keys, ordered-index deltas, and derived-index deltas for unspilled
    /// writes against `self.catalog_view()` at `self.effective_catalog_version()`, outside the
    /// commit lock (shared by ordinary DML commits and mixed DDL+DML commits).
    pub(super) fn prepare_dml_payload(&self) -> Result<PreparedDml> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        let writes = self.state.overlay.unspilled_writes();
        let keys: Vec<Option<Key>> = writes
            .iter()
            .map(|((t, _), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    let def = store.catalog.table_def(ver, *t).expect("validated table");
                    def.key_of(row)
                }
                WriteOp::Delete(key, _) => key.clone(),
                WriteOp::Cancelled => None,
            })
            .collect();
        let mutations: Vec<RowMutation> = writes
            .iter()
            .map(|((t, id), op)| RowMutation {
                table: *t,
                row_id: *id,
                op: match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) => MutationOp::Put(row.clone()),
                    // docs/internals/storage-and-wal.md: the changed slots' values of the after-image.
                    WriteOp::Patch(row, changed, _, base_ts) => MutationOp::Patch {
                        base_ts: *base_ts,
                        slots: changed
                            .iter()
                            .map(|c| (*c, row.get(*c).cloned().unwrap_or(Value::Null)))
                            .collect(),
                    },
                    WriteOp::Delete(..) => MutationOp::Delete,
                    WriteOp::Cancelled => unreachable!("Cancelled writes use commit_chunked"),
                },
            })
            .collect();
        let prevs = writes
            .values()
            .zip(&keys)
            .map(|(op, key)| {
                op.prev_len().map(|len| OwnedPrev {
                    len,
                    key: key.clone(),
                    // Read by replay only (a patch's base check).
                    ts: Timestamp::ZERO,
                    row: None,
                })
            })
            .collect();
        // A patch's after-image goes to the publish step (`Applied::row`), built
        // here, outside the commit section.
        let images: Vec<Option<Row>> = writes
            .values()
            .map(|op| match op {
                WriteOp::Patch(row, ..) => Some(row.clone()),
                _ => None,
            })
            .collect();
        // ADR-0029 decision 5 & ADR-0090: each write's ordered-index deltas (secondary ordered
        // indexes; PK deltas are derived directly from `WriteOp`), from recorded old entries and
        // its after-image; no read.
        let mut tuples = rizzdb_index::ordered::WriteIndexes::default();
        let mut ordered: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        let mut deltas = Vec::with_capacity(writes.len());
        let skip_tombstones = self.engine.config.test_skip_index_tombstones();
        for ((t, id), op) in writes {
            let def = store.catalog.table_def(ver, *t)?;
            if !ordered.contains_key(t) {
                ordered.insert(
                    *t,
                    crate::ordered::secondary_ordered_of_table(&store.catalog, ver, def),
                );
            }
            let ixs = &ordered[t];
            deltas.push(row_ordered_index_deltas(
                *t,
                *id,
                op,
                def,
                ixs,
                &self.state.indexes,
                Some(self.engine.blob_reader.as_ref()),
                Some(&mut tuples),
                skip_tombstones,
            )?);
        }
        let (bitmap_deltas, fts_deltas, jbm_deltas, derived_delta_mem) =
            self.prepare_derived_indexes()?;
        Ok(PreparedDml {
            keys,
            mutations,
            prevs,
            images,
            deltas,
            tuples,
            bitmap_deltas,
            fts_deltas,
            jbm_deltas,
            _derived_delta_mem: Some(derived_delta_mem),
        })
    }

    /// Prepares bitmap, FTS, and JSON bitmap deltas for all written tables in bounded,
    /// `MemoryClass::TxnSpill`-metered preimage sub-batches (zero storage reads on pure inserts
    /// or tables without derived indexes), coalescing deltas back to one entry per index so
    /// `apply_prepared` remains atomic per `commit_ts`.
    fn prepare_derived_indexes(
        &self,
    ) -> Result<(
        crate::bitmap_segments::PreparedBitmapCommit,
        crate::fts::PreparedFtsCommit,
        crate::json_bitmap::PreparedJsonCommit,
        rizzdb_core::MemoryGuard,
    )> {
        let mut bitmap_deltas = crate::bitmap_segments::PreparedBitmapCommit::default();
        let mut fts_deltas = crate::fts::PreparedFtsCommit::default();
        let mut jbm_deltas = crate::json_bitmap::PreparedJsonCommit::default();
        let mut delta_guard = rizzdb_core::MemoryGuard::empty(
            Arc::clone(&self.engine.lsm_env.memory),
            rizzdb_core::MemoryClass::TxnSpill,
        );
        let writes = self.state.overlay.unspilled_writes();
        if writes.is_empty() {
            return Ok((bitmap_deltas, fts_deltas, jbm_deltas, delta_guard));
        }

        // `writes` is keyed by `(TableId, RowId)`, so entries for each table are contiguous.
        let mut iter = writes.iter().peekable();
        while let Some(&(&(table_id, _), _)) = iter.peek() {
            let bm_ixs = self.engine.bitmap_segments.indexes_of_table(table_id);
            let fts_ixs = self.engine.fts.indexes_of(table_id);
            let jbm_ixs = self.engine.json_bitmaps.indexes_of(table_id);
            let has_any = !bm_ixs.is_empty() || !fts_ixs.is_empty() || !jbm_ixs.is_empty();

            if !has_any {
                while iter.peek().is_some_and(|&(&(t, _), _)| t == table_id) {
                    iter.next();
                }
                continue;
            }

            let mut ops: Vec<(RowId, &WriteOp)> = Vec::new();
            while iter.peek().is_some_and(|&(&(t, _), _)| t == table_id) {
                let (&(_, rid), op) = iter.next().expect("peeked entry");
                if !matches!(op, WriteOp::Cancelled) {
                    ops.push((rid, op));
                }
            }
            if ops.is_empty() {
                continue;
            }

            let def = self.table_def_unguarded(table_id)?;
            let mut ready_fts = Vec::new();
            let mut fallback_fts = Vec::new();
            for ix in fts_ixs {
                if let Some(snap) = ix.snapshot()
                    && snap.upper >= self.snapshot.read_ts
                {
                    ready_fts.push((ix, snap));
                } else {
                    fallback_fts.push(ix);
                }
            }

            let has_non_patch_old = ops
                .iter()
                .any(|(_, op)| matches!(op, WriteOp::Update(..) | WriteOp::Delete(..)));
            let col_touched_by_patch = |col: rizzdb_core::ColumnId| {
                ops.iter().any(|(_, op)| match op {
                    WriteOp::Patch(_, changed, ..) => changed.contains(&col),
                    _ => false,
                })
            };
            let mut proj_cols: Vec<rizzdb_core::ColumnId> = Vec::new();
            let mut all_derived_cols: Vec<rizzdb_core::ColumnId> = Vec::new();
            for live in &bm_ixs {
                for p in live.def.bitmap_positions() {
                    if has_non_patch_old || col_touched_by_patch(p.column) {
                        proj_cols.push(p.column);
                    }
                    all_derived_cols.push(p.column);
                }
            }
            for (ix, _) in &ready_fts {
                all_derived_cols.extend(ix.spec.iter().copied());
            }
            for ix in &fallback_fts {
                if has_non_patch_old || ix.spec.iter().any(|&c| col_touched_by_patch(c)) {
                    proj_cols.extend(ix.spec.iter().copied());
                }
                all_derived_cols.extend(ix.spec.iter().copied());
            }
            for ix in &jbm_ixs {
                all_derived_cols.push(ix.spec);
                let need_jbm_old = ops.iter().any(|(_, op)| match op {
                    WriteOp::Update(..) => true,
                    WriteOp::Patch(_, changed, ..) => changed.contains(&ix.spec),
                    _ => false,
                });
                if need_jbm_old {
                    proj_cols.push(ix.spec);
                }
            }
            proj_cols.sort();
            proj_cols.dedup();
            all_derived_cols.sort();
            all_derived_cols.dedup();

            // A concurrent `ALTER TABLE ADD COLUMN` + `CREATE [BITMAP|FTS|JSON_BITMAP] INDEX`
            // can add a live derived index referencing a column beyond this transaction's older
            // snapshot `TableDef`. Surface `SchemaChanged` so retry logic handles it cleanly.
            if all_derived_cols
                .iter()
                .any(|c| c.index() >= def.columns.len())
            {
                return Err(Error::SchemaChanged { table: table_id });
            }

            // Collect columns of derived indexes touched by a Patch so multi-column indexes
            // (e.g. FTS (title, body)) still resolve sibling columns when one column changes,
            // while completely untouched indexes (e.g. JSON_BITMAP on specs) resolve zero blobs.
            let patch_derived_cols = |changed: &[rizzdb_core::ColumnId]| {
                let mut cols = Vec::new();
                for live in &bm_ixs {
                    let positions = live.def.bitmap_positions();
                    if positions.iter().any(|p| changed.contains(&p.column)) {
                        cols.extend(positions.iter().map(|p| p.column));
                    }
                }
                for (ix, _) in &ready_fts {
                    if ix.spec.iter().any(|c| changed.contains(c)) {
                        cols.extend(ix.spec.iter().copied());
                    }
                }
                for ix in &fallback_fts {
                    if ix.spec.iter().any(|c| changed.contains(c)) {
                        cols.extend(ix.spec.iter().copied());
                    }
                }
                for ix in &jbm_ixs {
                    if changed.contains(&ix.spec) {
                        cols.push(ix.spec);
                    }
                }
                cols.sort();
                cols.dedup();
                cols
            };

            let try_grow_guard = |guard: &mut rizzdb_core::MemoryGuard, delta: u64| -> Result<()> {
                if delta == 0 || guard.try_grow(delta) {
                    Ok(())
                } else {
                    Err(guard.budget_exceeded_error(delta))
                }
            };
            let row_vals_bytes = |vals: &[Value]| -> u64 {
                vals.iter()
                    .map(|v| rizzdb_core::query_memory::value_bytes(v) as u64)
                    .sum::<u64>()
                    .saturating_add(64)
            };
            let blob_slots_bytes = |row: &Row, cols: &[rizzdb_core::ColumnId]| -> u64 {
                if !row.has_blobs() {
                    return 0;
                }
                cols.iter()
                    .filter_map(|c| row.blob_at(c.index()))
                    .map(|(_, bref)| {
                        (bref.len as u64).saturating_add(std::mem::size_of::<Value>() as u64)
                    })
                    .sum()
            };

            const DERIVED_PREIMAGE_SUB_BATCH: usize = 256;
            let blob_reader = self.engine.blob_reader.as_ref();
            let reader = (!proj_cols.is_empty()).then(|| self.reader_of(table_id));
            let mut old_guard = rizzdb_core::MemoryGuard::empty(
                Arc::clone(&self.engine.lsm_env.memory),
                rizzdb_core::MemoryClass::TxnSpill,
            );
            let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            let mut need_old: Vec<RowId> = Vec::with_capacity(DERIVED_PREIMAGE_SUB_BATCH);
            let mut resolved_owned: Vec<(RowId, WriteOp)> = Vec::new();
            let bm_start = bitmap_deltas.by_index.len();
            let fts_start = fts_deltas.by_index.len();
            let jbm_start = jbm_deltas.by_index.len();

            let mut pos = 0usize;
            let mut sub_batch = DERIVED_PREIMAGE_SUB_BATCH;
            while pos < ops.len() {
                let take = sub_batch.min(ops.len() - pos);
                let sub_ops = &ops[pos..pos + take];
                old_by_row.clear();
                resolved_owned.clear();
                old_guard.clear();
                need_old.clear();

                let prep_res: Result<()> = (|| {
                    if !proj_cols.is_empty() {
                        for &(rid, op) in sub_ops {
                            match op {
                                WriteOp::Insert(_) | WriteOp::Cancelled => {}
                                WriteOp::Update(..) => need_old.push(rid),
                                WriteOp::Delete(..) => {
                                    if let Some(row) =
                                        self.state.delete_preimages.get(&(table_id, rid))
                                    {
                                        let mut vals = Vec::with_capacity(proj_cols.len());
                                        try_grow_guard(&mut old_guard, 64)?;
                                        for &c in &proj_cols {
                                            if row.has_blobs()
                                                && !def.is_dropped(c)
                                                && let Some((_, bref)) = row.blob_at(c.index())
                                            {
                                                let est = (bref.len as u64).saturating_add(
                                                    std::mem::size_of::<Value>() as u64,
                                                );
                                                try_grow_guard(&mut old_guard, est)?;
                                                // blob-budget: pre-reserved in MemoryClass::TxnSpill above
                                                vals.push(
                                                    crate::blobs::resolve_slot_cow(
                                                        row,
                                                        &def,
                                                        c,
                                                        blob_reader,
                                                    )?
                                                    .into_owned(),
                                                );
                                            } else {
                                                // blob-budget: non-blob inline slot metered below
                                                let val = crate::blobs::resolve_slot_cow(
                                                    row,
                                                    &def,
                                                    c,
                                                    blob_reader,
                                                )?
                                                .into_owned();
                                                try_grow_guard(
                                                    &mut old_guard,
                                                    rizzdb_core::query_memory::value_bytes(&val)
                                                        as u64,
                                                )?;
                                                vals.push(val);
                                            }
                                        }
                                        old_by_row.insert(rid, vals);
                                    } else {
                                        need_old.push(rid);
                                    }
                                }
                                WriteOp::Patch(_, changed, ..) => {
                                    if changed.iter().any(|c| proj_cols.binary_search(c).is_ok()) {
                                        need_old.push(rid);
                                    }
                                }
                            }
                        }

                        if !need_old.is_empty()
                            && let Some(reader) = reader.as_ref()
                        {
                            let spill_stmt = TxnSpillResources::new_shared(
                                Arc::clone(&self.engine.lsm_env.memory),
                                self.statement(),
                            );
                            let batch = reader
                                .multi_get(
                                    self.snapshot.read_ts,
                                    &need_old,
                                    crate::table::Projection::Columns {
                                        def: &def,
                                        columns: &proj_cols,
                                    },
                                    crate::table::ReadCache::Fill,
                                    Some(&spill_stmt),
                                )?
                                .into_batch()
                                .expect("projected multi_get");
                            for (r_idx, &rid) in batch.row_ids.iter().enumerate() {
                                let vals: Vec<Value> =
                                    batch.columns.iter().map(|c| c.get(r_idx)).collect();
                                try_grow_guard(&mut old_guard, row_vals_bytes(&vals))?;
                                old_by_row.insert(rid, vals);
                            }
                        }
                    }

                    // Resolve any out-of-row blobs on derived-indexed columns in `sub_ops`
                    // (zero-copy when no indexed slot is externalized; patches only resolve
                    // touched derived indexes), pre-charging blob payload bytes under TxnSpill.
                    let any_indexed_blob = sub_ops.iter().any(|(_, op)| match op {
                        WriteOp::Insert(r) | WriteOp::Update(r, _) => {
                            r.has_blobs()
                                && all_derived_cols
                                    .iter()
                                    .any(|c| r.blob_at(c.index()).is_some())
                        }
                        WriteOp::Patch(r, changed, ..) => {
                            r.has_blobs()
                                && patch_derived_cols(changed)
                                    .iter()
                                    .any(|c| r.blob_at(c.index()).is_some())
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => false,
                    });
                    if any_indexed_blob {
                        resolved_owned.reserve(take.min(DERIVED_PREIMAGE_SUB_BATCH));
                        for &(rid, op) in sub_ops {
                            let resolved = match op {
                                WriteOp::Insert(r) => {
                                    let est = blob_slots_bytes(r, &all_derived_cols)
                                        .saturating_add(row_vals_bytes(r.values()));
                                    try_grow_guard(&mut old_guard, est)?;
                                    // blob-budget: pre-reserved in MemoryClass::TxnSpill above
                                    WriteOp::Insert(
                                        crate::blobs::resolve_row_slots(
                                            r,
                                            &all_derived_cols,
                                            blob_reader,
                                        )?
                                        .into_owned(),
                                    )
                                }
                                WriteOp::Update(r, len) => {
                                    let est = blob_slots_bytes(r, &all_derived_cols)
                                        .saturating_add(row_vals_bytes(r.values()));
                                    try_grow_guard(&mut old_guard, est)?;
                                    // blob-budget: pre-reserved in MemoryClass::TxnSpill above
                                    WriteOp::Update(
                                        crate::blobs::resolve_row_slots(
                                            r,
                                            &all_derived_cols,
                                            blob_reader,
                                        )?
                                        .into_owned(),
                                        *len,
                                    )
                                }
                                WriteOp::Patch(r, changed, len, base) => {
                                    let touched = patch_derived_cols(changed);
                                    let est = blob_slots_bytes(r, &touched)
                                        .saturating_add(row_vals_bytes(r.values()));
                                    try_grow_guard(&mut old_guard, est)?;
                                    // blob-budget: pre-reserved in MemoryClass::TxnSpill above
                                    WriteOp::Patch(
                                        crate::blobs::resolve_row_slots(r, &touched, blob_reader)?
                                            .into_owned(),
                                        changed.clone(),
                                        *len,
                                        *base,
                                    )
                                }
                                other => other.clone(),
                            };
                            resolved_owned.push((rid, resolved));
                        }
                    }
                    Ok(())
                })();

                match prep_res {
                    Ok(()) => {}
                    Err(Error::MemoryBudgetExceeded { .. }) if take > 1 => {
                        old_by_row.clear();
                        resolved_owned.clear();
                        old_guard.clear();
                        sub_batch = (take / 2).max(1);
                        continue;
                    }
                    Err(e) => return Err(e),
                }

                let effective_ops: Vec<(RowId, &WriteOp)> = if !resolved_owned.is_empty() {
                    resolved_owned.iter().map(|(rid, op)| (*rid, op)).collect()
                } else {
                    sub_ops.to_vec()
                };

                let seg_ops: Vec<(RowId, crate::seg_store::SegWriteOp<'_>)> = effective_ops
                    .iter()
                    .map(|&(rid, op)| (rid, op.as_seg_op()))
                    .collect();

                let bm_before = bitmap_deltas.by_index.len();
                let fts_before = fts_deltas.by_index.len();
                let jbm_before = jbm_deltas.by_index.len();

                if !bm_ixs.is_empty() {
                    self.engine.bitmap_segments.prepare_table_with_preimages(
                        &bm_ixs,
                        &seg_ops,
                        &def,
                        &proj_cols,
                        &old_by_row,
                        &mut bitmap_deltas,
                    );
                }
                for (ix, snap) in &ready_fts {
                    crate::fts::prepare_index_with_snapshot(
                        ix,
                        snap,
                        &effective_ops,
                        &def,
                        &mut fts_deltas,
                    )?;
                }
                if !fallback_fts.is_empty() {
                    self.engine.fts.prepare_table_with_preimages(
                        &fallback_fts,
                        &seg_ops,
                        &def,
                        &proj_cols,
                        &old_by_row,
                        &mut fts_deltas,
                    );
                }
                if !jbm_ixs.is_empty() {
                    self.engine.json_bitmaps.prepare_table_with_preimages(
                        &jbm_ixs,
                        &seg_ops,
                        &def,
                        &proj_cols,
                        &old_by_row,
                        &mut jbm_deltas,
                    );
                }

                // Release per-sub-batch preimage/resolved buffers before charging the accumulated
                // prepared deltas so peak TxnSpill accounting does not double-count transient I/O.
                drop(seg_ops);
                drop(effective_ops);
                resolved_owned.clear();
                old_by_row.clear();
                old_guard.clear();

                let mut added_delta_bytes = 0u64;
                for (_, changes, _) in &bitmap_deltas.by_index[bm_before..] {
                    for c in changes {
                        added_delta_bytes = added_delta_bytes
                            .saturating_add(std::mem::size_of_val(c) as u64)
                            .saturating_add(c.old_codes.as_deref().map_or(0, &row_vals_bytes))
                            .saturating_add(c.new_codes.as_deref().map_or(0, &row_vals_bytes));
                    }
                }
                for (_, changes, _) in &fts_deltas.by_index[fts_before..] {
                    for c in changes {
                        added_delta_bytes = added_delta_bytes
                            .saturating_add(std::mem::size_of_val(c) as u64)
                            .saturating_add(
                                c.new_doc.as_ref().map_or(0, |d| d.approx_bytes as u64),
                            );
                    }
                }
                for (_, changes, _) in &jbm_deltas.by_index[jbm_before..] {
                    for c in changes {
                        let ks_bytes =
                            |ks: &rizzdb_index::segment::json_bitmap::PreparedJsonKeySet| {
                                ks.keys
                                    .iter()
                                    .map(|k| (std::mem::size_of_val(k) + k.path.len() + 32) as u64)
                                    .sum::<u64>()
                            };
                        added_delta_bytes = added_delta_bytes
                            .saturating_add(std::mem::size_of_val(c) as u64)
                            .saturating_add(c.old.as_ref().map_or(0, ks_bytes))
                            .saturating_add(c.new.as_ref().map_or(0, ks_bytes));
                    }
                }
                if added_delta_bytes > 0 {
                    let mem = &self.engine.lsm_env.memory;
                    let per_txn_cap = mem
                        .share(rizzdb_core::MemoryClass::IndexDelta)
                        .max(mem.share(rizzdb_core::MemoryClass::TxnSpill));
                    let next_txn = delta_guard.bytes().saturating_add(added_delta_bytes);
                    if next_txn > per_txn_cap {
                        return Err(Error::MemoryBudgetExceeded {
                            used: usize::try_from(next_txn).unwrap_or(usize::MAX),
                            budget: usize::try_from(per_txn_cap).unwrap_or(usize::MAX),
                        });
                    }
                    if !delta_guard.try_grow(added_delta_bytes) {
                        let fits_total = || {
                            mem.total_budget() == u64::MAX
                                || mem.total_used().saturating_add(added_delta_bytes)
                                    <= mem.total_budget()
                        };
                        if !fits_total() {
                            mem.reclaim();
                        }
                        if !fits_total() {
                            return Err(delta_guard.budget_exceeded_error(added_delta_bytes));
                        }
                        // mem-mandatory: per-txn prepared derived deltas verified <= max(IndexDelta, TxnSpill) and total_used + added <= total_budget
                        delta_guard.grow_mandatory(added_delta_bytes);
                    }
                }

                pos += take;
                if sub_batch < DERIVED_PREIMAGE_SUB_BATCH {
                    sub_batch = sub_batch.saturating_mul(2).min(DERIVED_PREIMAGE_SUB_BATCH);
                }
            }
            drop(resolved_owned);
            drop(old_by_row);
            drop(old_guard);

            coalesce_prepared_by_index(&mut bitmap_deltas.by_index, bm_start, |dst, src| {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d = d.saturating_add(s);
                }
            });
            coalesce_prepared_by_index(&mut fts_deltas.by_index, fts_start, |_, _| {});
            coalesce_prepared_by_index(&mut jbm_deltas.by_index, jbm_start, |_, _| {});
        }

        Ok((bitmap_deltas, fts_deltas, jbm_deltas, delta_guard))
    }

    /// The sequence step's validation, in the commit section: prune the recent-change table,
    /// check liveness, validate (against every commit up to `trace.assigned`, in-flight ones
    /// included: their keys were recorded when they were sequenced), assign `commit_ts`
    /// (`assigned + 1`) and build the record.
    fn validate_and_assign(
        &self,
        section: &mut crate::CommitGuard<'_>,
        mutations: Vec<RowMutation>,
        keys: &[Option<Key>],
        tuples: &rizzdb_index::ordered::WriteIndexes,
        tables: &[Arc<Table>],
        trace: CommitTrace,
    ) -> Result<Record> {
        let engine = &*self.engine;
        let taken = &tuples.taken;
        // Steps 2–3: prune the recent-change table up to the published conflict horizon
        // (budget: twice the entries this commit records, at least the batch — scaled up 4×
        // while `ConflictTable` exceeds `memory_budget / 16` — so the table stays bounded at any
        // commit size and drains faster under memory pressure), then liveness:
        // an expired or excluded transaction fails with `SnapshotTooOld`, not counted as a
        // conflict.
        let recorded = crate::conflict::ConflictTable::entries_of(
            keys.len(),
            tuples.taken.len(),
            tuples.freed.len(),
            self.state.key_refs.len(),
        );
        let budget = pressure_scaled_prune_budget(engine, recorded);
        let live_res = prune_then_check_liveness(
            &mut section.conflicts,
            &engine.snapshots.conflict_horizon,
            budget,
            || self.enter(),
        );
        engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        live_res?;
        // Step 4: validation against the recent-change table (ADR-0017), row conflicts first,
        // then key conflicts.
        let conflict = self.find_conflict(&section.conflicts, keys, self.snapshot.read_ts);
        if cfg!(debug_assertions) {
            // Under the read guard: an exclusion during the cross-check voids its verdict, and
            // the commit fails as too old.
            let mut verdict = self.cross_check(keys);
            self.pin.check_live()?;
            // ADR-0023 consequences: the authorities hold the commits up to
            // `visible_ts` only (stable here: publication needs the section). If an in-flight
            // commit changed one of the write set's rows or keys, P0's checks cannot see it:
            // the comparison is skipped (the reclaimed check still applies).
            if self
                .find_conflict(&section.conflicts, keys, trace.visible)
                .is_some()
                || self.state.overlay.unspilled_writes().keys().any(|(t, _)| {
                    section
                        .conflicts
                        .table_bulk_loaded_after(*t, self.snapshot.read_ts)
                })
            {
                verdict.p0 = None;
            }
            verdict.assert_agrees(conflict.as_ref(), self.snapshot.read_ts);
        }
        if let Some((table, target)) = conflict {
            return Err(Error::WriteConflict { table, target });
        }
        self.validate_index_and_key_ref_conflicts(&section.conflicts, tuples)?;
        let catalog_version = {
            // Review finding 1: the section's snapshot, never the transaction's own (the check
            // exists to see DDL committed after the transaction began).
            let store = &*section.catalog;
            let latest = store.catalog.latest_catalog_version();
            // ADR-0020: checked inside the section, so no DDL can interleave after the check; a
            // writer whose snapshot predates an ADD or DROP of a table it wrote would write rows
            // of the old slot count.
            if latest != self.snapshot.catalog_version {
                // Every written table — including delete-only transactions — must still exist in
                // the latest catalog, and puts must match its shape before checking ordered index
                // versions (matching the normative model order; ADR-0020, ADR-0029 decision 5).
                let writes = self.state.overlay.unspilled_writes();
                let written: BTreeSet<TableId> = writes.keys().map(|(t, _)| *t).collect();
                for &t in &written {
                    let _ = store.catalog.table_def(latest, t)?;
                }
                let mut last = None;
                // Deletes carry no row, so only puts are exposed to a slot-count change.
                for (&(t, _), op) in writes {
                    if last == Some(t) || matches!(op, WriteOp::Delete(..)) {
                        continue;
                    }
                    last = Some(t);
                    let def = store.catalog.table_def(latest, t)?;
                    if def.evolution.shape_version > self.snapshot.catalog_version.get() {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
                for &t in &written {
                    if store.catalog.index_version(latest, t)
                        != store
                            .catalog
                            .index_version(self.snapshot.catalog_version, t)
                    {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
                // Referenced parent tables must also remain live (catching concurrent DROP or
                // TRUNCATE of a parent table, or DROP INDEX of a referenced unique index).
                for (t, index) in self
                    .state
                    .key_refs
                    .iter()
                    .map(|(t, idx, _)| (*t, *idx))
                    .chain(self.state.key_ref_overflow.iter().copied())
                {
                    let def = store.catalog.table_def(latest, t)?;
                    if def.primary_key_index != Some(index)
                        && store.catalog.index_version(latest, t)
                            != store
                                .catalog
                                .index_version(self.snapshot.catalog_version, t)
                    {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
            }
            if !section.staged_unique_building.is_empty() {
                for &(t, _) in self.state.overlay.unspilled_writes().keys() {
                    if section.staged_unique_building.contains_key(&t) {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
            }
            latest
        };
        // docs/internals/indexes-and-segments.md: on every commit, after the `index_version` rule, a secondary
        // unique-index tuple taken by a probe that ran before its index completed is refused once
        // it has. (Primary-key indexes are always complete from creation.)
        for t in taken {
            if self.is_pk_index(t.table, t.index) {
                continue;
            }
            let table = tables
                .iter()
                .find(|h| h.id == t.table)
                .expect("a written table has a handle");
            if table.sink.index_complete(t.index)
                && !self.state.indexes.probed_complete(t.table, t.row, t.index)
            {
                return Err(Error::SchemaChanged { table: t.table });
            }
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        assert_eq!(
            commit_ts,
            trace.assigned.next(),
            "the durable meta is appended through assigned_ts"
        );
        Ok(Record::Commit(CommitRecord {
            commit_ts,
            txn_id: self.txn_id,
            catalog_version,
            mutations,
        }))
    }

    #[inline]
    fn is_pk_index(&self, table: TableId, index: rizzdb_core::IndexId) -> bool {
        self.def_of(table).ok().and_then(|d| d.primary_key_index) == Some(index)
    }

    /// Validates secondary unique-index writes (`ADR-0029` decision 4) and symmetric parent/child
    /// key-existence references (`ADR-0017`, `ADR-0090`) against `conflicts` after `read_ts`.
    pub(super) fn validate_index_and_key_ref_conflicts(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        tuples: &rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        if let Some(t) = tuples.taken.iter().find(|t| {
            !self.is_pk_index(t.table, t.index)
                && conflicts.index_changed_after(t.table, t.index, &t.prefix, self.snapshot.read_ts)
        }) {
            return Err(Error::WriteConflict {
                table: t.table,
                target: ConflictTarget::IndexKey {
                    index: t.index,
                    key: Box::new(t.prefix.clone()),
                },
            });
        }
        // 1. Child side: any referenced parent key freed after `read_ts` aborts this commit.
        for (table, index, key) in &self.state.key_refs {
            if conflicts.index_freed_after(*table, *index, key, self.snapshot.read_ts) {
                let target = if self.is_pk_index(*table, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: Box::new(key.clone()),
                    }
                };
                return Err(Error::WriteConflict {
                    table: *table,
                    target,
                });
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if conflicts.any_index_freed_after(table, index, self.snapshot.read_ts) {
                return Err(Error::WriteConflict {
                    table,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }
        // 2. Parent side: deleting a primary key or freeing a unique-index tuple conflicts if a
        //    concurrent commit asserted existence of that key after `read_ts`.
        for (t, index, key) in &tuples.freed {
            if conflicts.index_referenced_after(*t, *index, key, self.snapshot.read_ts) {
                let target = if self.is_pk_index(*t, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: Box::new(key.clone()),
                    }
                };
                return Err(Error::WriteConflict { table: *t, target });
            }
        }
        Ok(())
    }

    /// Records a sequenced commit's written rows, unique-index tuples, key references, and any
    /// overflow markers into `section.conflicts` and updates the conflict-table byte counter.
    pub(super) fn record_commit_conflicts(
        &self,
        section: &mut crate::CommitGuard<'_>,
        commit_ts: Timestamp,
        tuples: rizzdb_index::ordered::WriteIndexes,
    ) {
        section.conflicts.record_with_refs(
            commit_ts,
            self.state.overlay.unspilled_writes().keys().copied(),
            tuples
                .taken
                .into_iter()
                .map(|t| (t.table, t.index, t.prefix)),
            tuples.freed,
            self.state.key_refs.iter().cloned(),
        );
        if !self.state.key_ref_overflow.is_empty() {
            let mut overflow = crate::conflict::ChunkedCommitConflict::new(commit_ts);
            for &(t, idx) in &self.state.key_ref_overflow {
                overflow.ref_indexes.insert((t, idx));
            }
            overflow.finalize_bytes();
            section.conflicts.record_chunked(overflow);
        }
        self.engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
    }

    /// The rest of the sequence step, in the commit section (ADR-0023 decision 2.2): append
    /// the record unsynced (`TransactionTooLarge` returns with nothing changed; any other error
    /// poisons and returns `CommitOutcomeUnknown`), record the keys in the recent-change table,
    /// publish the sync point, advance `durable_ts` past a rollover's sync and `assigned_ts` to
    /// `commit_ts`, and push the commit to the publish queue.
    #[allow(clippy::too_many_arguments)] // the parts of `Prepared` the section consumes
    fn sequence(
        &self,
        section: &mut crate::CommitGuard<'_>,
        record: Record,
        _keys: Vec<Option<Key>>,
        prevs: Vec<Option<OwnedPrev>>,
        images: Vec<Option<Row>>,
        tables: Vec<Arc<Table>>,
        deltas: Vec<Vec<crate::authority::IndexDelta>>,
        tuples: rizzdb_index::ordered::WriteIndexes,
        bitmap_deltas: crate::bitmap_segments::PreparedBitmapCommit,
        fts_deltas: crate::fts::PreparedFtsCommit,
        jbm_deltas: crate::json_bitmap::PreparedJsonCommit,
        staged_blobs: Option<&mut crate::blobs::StagedBlobs>,
    ) -> Result<()> {
        let engine = &*self.engine;
        // Review of items 3–4c, finding 5: one handle per table the record mutates, in
        // `TableId` order (the publish step asserts it per run, here it fails before the WAL).
        debug_assert!(
            match &record {
                Record::Commit(c) => {
                    let mut ids: Vec<TableId> = c.mutations.iter().map(|m| m.table).collect();
                    ids.dedup();
                    ids.len() == tables.len() && ids.iter().zip(&tables).all(|(t, h)| *t == h.id)
                }
                Record::Catalog(_) => tables.is_empty(),
            },
            "engine bug: the commit's table handles do not match its mutations"
        );
        let commit_ts = record.commit_ts();
        match section.durable.append(&record) {
            Ok(()) => {
                if let Some(staged) = staged_blobs {
                    staged.mark_handed_off();
                    engine.blobs.record_committed(staged.entries_at(commit_ts));
                }
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            // An earlier WAL failure, nothing written: not sequenced (`Poisoned` before
            // sequencing).
            Err(Error::Poisoned) => {
                engine.poison();
                return Err(Error::Poisoned);
            }
            Err(Error::CommitOutcomeUnknown) => {
                if let Some(staged) = staged_blobs {
                    staged.mark_handed_off();
                }
                engine.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e) => panic!("engine bug: durable layer rejected a validated commit: {e}"),
        }
        section.mark_wal();
        self.record_commit_conflicts(section, commit_ts, tuples);
        section.mark(crate::anatomy::CommitPhase::Record);
        // The point first: a waiter that sees `assigned_ts` or `lowest_pending_sync` cover
        // this commit finds a point that covers it.
        match section.durable.sync_point() {
            Ok(point) => engine.commit.leader.set_point(&engine.locks, point),
            Err(_) => {
                engine.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
        }
        // A rollover synced the old segment.
        engine
            .commit
            .durable_ts
            .fetch_max(section.durable.synced_through().get(), Ordering::AcqRel);
        engine
            .commit
            .assigned_ts
            .store(commit_ts.get(), Ordering::Release);
        section.queue.push_back(Pending {
            record,
            prevs,
            images,
            deltas,
            bitmap_deltas,
            fts_deltas,
            jbm_deltas,
            tables,
            durability: self.durability,
            chunked: None,
        });
        crate::pipeline::refresh_pending_sync(&section.queue, &engine.commit.lowest_pending_sync);
        section.mark(crate::anatomy::CommitPhase::Sequence);
        Ok(())
    }

    /// Commits a chunked transaction (`ADR-0081`): streams the merged write set into
    /// `KIND_TXN_CHUNK` frames outside the commit lock, validates against `ConflictTable` in
    /// `O(concurrent commits)` under the lock, appends `KIND_TXN_COMMIT`, and queues streaming
    /// publication with bounded-memory L0 flushes.
    fn commit_chunked(mut self) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        // Target encoded payload size per WAL chunk (3 MiB, safely below `MAX_CHUNK = 4 MiB`).
        const CHUNK_TARGET_BYTES: usize = 3 * 1024 * 1024;

        if let Err(e) = self.finish_staged_blobs() {
            return (Err(e), None);
        }
        let engine = &*self.engine;
        let locks_enabled = engine.locks.enabled();
        #[allow(clippy::disallowed_methods)] // Clock seam: measurement only
        let now = || locks_enabled.then(std::time::Instant::now);
        let started = now();
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }

        // Collect touched tables from both in-memory and spilled write sets.
        let mut ids = self.state.overlay.touched_tables();

        let mut tables: Vec<Arc<Table>> = Vec::with_capacity(ids.len());
        let mut defs: BTreeMap<TableId, rizzdb_core::TableDef> = BTreeMap::new();
        let mut ordered_ixs: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        for &t in &ids {
            let def = match self.def_of(t) {
                Ok(d) => d.clone(),
                Err(e) => return (Err(e), None),
            };
            let ixs = match self.ordered_of(t) {
                Ok(v) => v,
                Err(e) => return (Err(e), None),
            };
            tables.push(self.authority_of(t));
            defs.insert(t, def);
            ordered_ixs.insert(t, ixs);
        }

        for table in &tables {
            if let Err(e) = table
                .sink
                .admit_write()
                .and_then(|()| engine.admit_storage(table))
            {
                return (Err(e), None);
            }
        }
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }

        // Pin WAL segments before appending the first chunk so checkpoint cleanup and online
        // backups cannot drop the active segment holding chunk 0 (`ADR-0081`). Acquire
        // `bulk_gate` shared while registering the in-flight `WalHold` so a concurrent direct
        // `bulk_load` holding `bulk_gate` exclusively either observes this hold (and falls back
        // to WAL-logged load) or finishes rolling the WAL before chunk 0 is written (`docs/internals/storage-and-wal.md`).
        let wal_hold = {
            let _bulk_read = engine.commit.bulk_gate.read();
            let wal_pin_ts = engine
                .commit
                .wal_segments
                .current_segment_first_ts()
                .map(|ts| Timestamp::new(ts.get().saturating_sub(1)))
                .unwrap_or_else(|| {
                    Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire))
                });
            engine.commit.wal_holds.hold_wal(wal_pin_ts)
        };

        let mut conflict_summary = crate::conflict::ChunkedCommitConflict::new(Timestamp::ZERO);
        let mut has_puts: BTreeSet<TableId> = BTreeSet::new();
        let mut max_seqs: BTreeMap<TableId, u64> = BTreeMap::new();
        let mut chunk_mutations: Vec<RowMutation> = Vec::new();
        let mut chunk_bytes: usize = 32;
        let mut chunk_index: u32 = 0;
        let mut chunks_crc: u32 = 0;

        let append_wal_abort = || {
            if matches!(
                engine.commit.wal_appender.append_abort(self.txn_id),
                Err(Error::CommitOutcomeUnknown | Error::Poisoned)
            ) {
                engine.poison();
            }
        };

        let flush_chunk = |chunk_mutations: &mut Vec<RowMutation>,
                           chunk_bytes: &mut usize,
                           chunk_index: &mut u32,
                           chunks_crc: &mut u32|
         -> Result<()> {
            if chunk_mutations.is_empty() {
                return Ok(());
            }
            let chunk = rizzdb_log::TxnChunkRecord {
                txn_id: self.txn_id,
                chunk_no: *chunk_index,
                mutations: std::mem::take(chunk_mutations),
            };
            let (crc, _seg_ts) = match engine.commit.wal_appender.append_chunk(&chunk) {
                Ok(v) => v,
                Err(e @ (Error::CommitOutcomeUnknown | Error::Poisoned)) => {
                    engine.poison();
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            *chunks_crc = rizzdb_log::codec::accumulate_chunks_crc(*chunks_crc, crc);
            *chunk_index = chunk_index
                .checked_add(1)
                .ok_or(Error::TransactionTooLarge { size: usize::MAX })?;
            *chunk_bytes = 32;
            Ok(())
        };

        let mut append_err: Option<Error> = None;
        let mut feed_entry = |t: TableId, id: RowId, op: WriteOp| -> bool {
            if matches!(op, WriteOp::Cancelled) {
                return true;
            }
            let def = &defs[&t];
            let ixs = ordered_ixs.get(&t).map_or(&[][..], Vec::as_slice);
            if let Err(e) = check_write_encoded_key_lens(
                t,
                id,
                &op,
                def,
                ixs,
                &self.state.indexes,
                engine.blob_reader.as_ref(),
            ) {
                append_err = Some(e);
                return false;
            }
            let est = super::write::estimate_write_op_bytes(&op);
            if !chunk_mutations.is_empty()
                && chunk_bytes.saturating_add(est) > CHUNK_TARGET_BYTES
                && let Err(e) = flush_chunk(
                    &mut chunk_mutations,
                    &mut chunk_bytes,
                    &mut chunk_index,
                    &mut chunks_crc,
                )
            {
                append_err = Some(e);
                return false;
            }
            if !matches!(op, WriteOp::Delete(..)) {
                has_puts.insert(t);
            }
            conflict_summary.note_row(t, id);
            if def.has_primary_key() || ixs.iter().any(|ix| ix.unique) {
                conflict_summary.note_key_table(t);
            }
            let next_seq = id.sequence.saturating_add(1);
            max_seqs
                .entry(t)
                .and_modify(|s| *s = (*s).max(next_seq))
                .or_insert(next_seq);
            let (m, _, _, _) =
                build_chunk_mutation(t, id, op, def, &[], &self.state.indexes, None, false)
                    .expect("build_deltas=false never reads blobs");
            chunk_mutations.push(m);
            chunk_bytes = chunk_bytes.saturating_add(est);
            true
        };

        match self.state.overlay.merged_all_iter() {
            Ok(Some(mut iter)) => loop {
                match iter.next_entry() {
                    Ok(Some((t, id, op))) => {
                        if !feed_entry(t, id, op) {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        append_err = Some(e);
                        break;
                    }
                }
            },
            Ok(None) => {
                for (&(t, id), op) in self.state.overlay.unspilled_writes() {
                    if !feed_entry(t, id, op.clone()) {
                        break;
                    }
                }
            }
            Err(e) => append_err = Some(e),
        }
        if append_err.is_none()
            && let Err(e) = flush_chunk(
                &mut chunk_mutations,
                &mut chunk_bytes,
                &mut chunk_index,
                &mut chunks_crc,
            )
        {
            append_err = Some(e);
        }

        if let Some(e) = append_err {
            if chunk_index > 0 {
                append_wal_abort();
            }
            drop(wal_hold);
            return (Err(e), None);
        }

        // All buffered/spilled writes cancelled out (e.g. spilled inserts later deleted).
        if chunk_index == 0 {
            drop(wal_hold);
            return (self.enter().map(|()| None), None);
        }

        // Drop tables whose buffered/spilled writes all cancelled out so post-chunk schema checks
        // and derived-index preparation only inspect tables with live mutations.
        ids.retain(|t| max_seqs.contains_key(t));
        tables.retain(|t| max_seqs.contains_key(&t.id));
        defs.retain(|t, _| max_seqs.contains_key(t));
        ordered_ixs.retain(|t, _| max_seqs.contains_key(t));
        let written: Vec<crate::table::LsmStorage> = if engine.tasks.executor.is_some() {
            tables.iter().filter_map(|t| t.storage().cloned()).collect()
        } else {
            Vec::new()
        };

        for (t, idx, k) in &self.state.key_refs {
            conflict_summary.note_key_ref(*t, *idx, k.clone());
        }
        for &(t, idx) in &self.state.key_ref_overflow {
            conflict_summary.ref_indexes.insert((t, idx));
        }
        conflict_summary.finalize_bytes();
        let unprobed_unique = self.state.indexes.unprobed_unique_indexes();
        let prepared_at = now();

        // Sequence step: enter commit section, validate, append `KIND_TXN_COMMIT`, and queue.
        let mut section = match crate::commit_fence::CommitFence::enter_txn(engine) {
            Ok(section) => section,
            Err(e) => {
                append_wal_abort();
                drop(wal_hold);
                return (Err(e), None);
            }
        };
        let entered_at = now();
        let trace = CommitTrace {
            assigned: Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(engine.commit.visible_ts.load(Ordering::Acquire)),
        };

        let abort_and_return = |mut section: crate::CommitGuard<'_>,
                                wal_hold: rizzdb_log::checkpoint::WalHold,
                                err: Error|
         -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
            section.mark(crate::anatomy::CommitPhase::Validate);
            drop(section);
            append_wal_abort();
            drop(wal_hold);
            (Err(err), Some(trace))
        };

        let budget = pressure_scaled_prune_budget(engine, self.state.key_refs.len());
        let live_res = prune_then_check_liveness(
            &mut section.conflicts,
            &engine.snapshots.conflict_horizon,
            budget,
            || self.enter(),
        );
        engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        if let Err(e) = live_res {
            return abort_and_return(section, wal_hold, e);
        }

        if let Some((table, target)) = section
            .conflicts
            .find_chunked_conflict(&conflict_summary, self.snapshot.read_ts)
        {
            return abort_and_return(section, wal_hold, Error::WriteConflict { table, target });
        }

        for (table, index, key) in &self.state.key_refs {
            if section
                .conflicts
                .index_freed_after(*table, *index, key, self.snapshot.read_ts)
            {
                let target =
                    if self.def_of(*table).ok().and_then(|d| d.primary_key_index) == Some(*index) {
                        ConflictTarget::Key(key.clone())
                    } else {
                        ConflictTarget::IndexKey {
                            index: *index,
                            key: Box::new(key.clone()),
                        }
                    };
                return abort_and_return(
                    section,
                    wal_hold,
                    Error::WriteConflict {
                        table: *table,
                        target,
                    },
                );
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if section
                .conflicts
                .any_index_freed_after(table, index, self.snapshot.read_ts)
            {
                return abort_and_return(
                    section,
                    wal_hold,
                    Error::WriteConflict {
                        table,
                        target: ConflictTarget::Row(RowId::new(0)),
                    },
                );
            }
        }

        // Schema checks against latest catalog (written tables and referenced FK parents).
        let catalog_version = {
            let store = &*section.catalog;
            let latest = store.catalog.latest_catalog_version();
            if latest != self.snapshot.catalog_version {
                for &t in &ids {
                    if let Err(e) = store.catalog.table_def(latest, t) {
                        return abort_and_return(section, wal_hold, e);
                    }
                }
                for &t in &has_puts {
                    let def = match store.catalog.table_def(latest, t) {
                        Ok(d) => d,
                        Err(e) => return abort_and_return(section, wal_hold, e),
                    };
                    if def.evolution.shape_version > self.snapshot.catalog_version.get() {
                        return abort_and_return(
                            section,
                            wal_hold,
                            Error::SchemaChanged { table: t },
                        );
                    }
                }
                for &t in &ids {
                    if store.catalog.index_version(latest, t)
                        != store
                            .catalog
                            .index_version(self.snapshot.catalog_version, t)
                    {
                        return abort_and_return(
                            section,
                            wal_hold,
                            Error::SchemaChanged { table: t },
                        );
                    }
                }
                // Referenced parent tables must remain live and keep their referenced unique
                // index version (matching `validate_and_assign`).
                for (t, index) in self
                    .state
                    .key_refs
                    .iter()
                    .map(|(t, idx, _)| (*t, *idx))
                    .chain(self.state.key_ref_overflow.iter().copied())
                {
                    let def = match store.catalog.table_def(latest, t) {
                        Ok(d) => d,
                        Err(e) => return abort_and_return(section, wal_hold, e),
                    };
                    if def.primary_key_index != Some(index)
                        && store.catalog.index_version(latest, t)
                            != store
                                .catalog
                                .index_version(self.snapshot.catalog_version, t)
                    {
                        return abort_and_return(
                            section,
                            wal_hold,
                            Error::SchemaChanged { table: t },
                        );
                    }
                }
            }
            if !section.staged_unique_building.is_empty() {
                for &t in &ids {
                    if section.staged_unique_building.contains_key(&t) {
                        return abort_and_return(
                            section,
                            wal_hold,
                            Error::SchemaChanged { table: t },
                        );
                    }
                }
            }
            latest
        };

        // docs/internals/indexes-and-segments.md: reject if any secondary unique index that was not complete when
        // probed has completed by commit time.
        for &(t, idx) in &unprobed_unique {
            if defs.get(&t).and_then(|d| d.primary_key_index) == Some(idx) {
                continue;
            }
            if let Some(table) = tables.iter().find(|h| h.id == t)
                && table.sink.index_complete(idx)
            {
                return abort_and_return(section, wal_hold, Error::SchemaChanged { table: t });
            }
        }

        section.mark(crate::anatomy::CommitPhase::Validate);
        let commit_ts = section.durable.meta().visible_ts.next();
        assert_eq!(
            commit_ts,
            trace.assigned.next(),
            "the durable meta is appended through assigned_ts"
        );

        let txn_commit = rizzdb_log::TxnCommitRecord {
            commit_ts,
            txn_id: self.txn_id,
            catalog_version,
            chunk_count: chunk_index,
            chunks_crc,
            mutations: Vec::new(),
        };
        let max_seqs_slice: Vec<(TableId, u64)> = max_seqs.into_iter().collect();
        match section
            .durable
            .append_txn_commit(&txn_commit, &max_seqs_slice)
        {
            Ok(()) => {
                if let Some(staged) = self.state.staged_blobs.as_mut() {
                    staged.mark_handed_off();
                    engine.blobs.record_committed(staged.entries_at(commit_ts));
                }
            }
            Err(e @ Error::TransactionTooLarge { .. }) => {
                return abort_and_return(section, wal_hold, e);
            }
            Err(Error::Poisoned) => {
                engine.poison();
                drop(section);
                drop(wal_hold);
                return (Err(Error::Poisoned), Some(trace));
            }
            Err(Error::CommitOutcomeUnknown) => {
                if let Some(staged) = self.state.staged_blobs.as_mut() {
                    staged.mark_handed_off();
                }
                engine.poison();
                drop(section);
                drop(wal_hold);
                return (Err(Error::CommitOutcomeUnknown), Some(trace));
            }
            Err(e) => panic!("engine bug: durable layer rejected validated chunked commit: {e}"),
        }
        section.mark_wal();

        conflict_summary.commit_ts = commit_ts;
        section.conflicts.record_chunked(conflict_summary);
        engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        section.mark(crate::anatomy::CommitPhase::Record);

        match section.durable.sync_point() {
            Ok(point) => engine.commit.leader.set_point(&engine.locks, point),
            Err(_) => {
                engine.poison();
                drop(section);
                drop(wal_hold);
                return (Err(Error::CommitOutcomeUnknown), Some(trace));
            }
        }
        engine
            .commit
            .durable_ts
            .fetch_max(section.durable.synced_through().get(), Ordering::AcqRel);
        engine
            .commit
            .assigned_ts
            .store(commit_ts.get(), Ordering::Release);

        // Placeholder commit record with `commit_ts` so `Pending::ts()` and queue ordering work
        // identically; `Pending::chunked` carries the actual streaming write set.
        let placeholder = Record::Commit(CommitRecord {
            commit_ts,
            txn_id: self.txn_id,
            catalog_version,
            mutations: Vec::new(),
        });
        let (spilled, writes) = self.state.overlay.take_for_chunked_commit();
        section.queue.push_back(Pending {
            record: placeholder,
            prevs: Vec::new(),
            images: Vec::new(),
            deltas: Vec::new(),
            bitmap_deltas: Default::default(),
            fts_deltas: Default::default(),
            jbm_deltas: Default::default(),
            tables,
            durability: self.durability,
            chunked: Some(Box::new(crate::pipeline::PendingChunked {
                commit_ts,
                txn_id: self.txn_id,
                catalog_version,
                spilled,
                writes,
                indexes: std::mem::take(&mut self.state.indexes),
                defs,
                ordered_ixs,
                wal_hold: Some(wal_hold),
            })),
        });
        crate::pipeline::refresh_pending_sync(&section.queue, &engine.commit.lowest_pending_sync);
        section.mark(crate::anatomy::CommitPhase::Sequence);
        drop(section);
        let sequenced_at = now();

        let times = std::cell::Cell::new(Default::default());
        let visible = engine.await_visible(commit_ts, started.map(|_| &times));
        if let (Some(t0), Some(t1), Some(t2), Some(t3)) =
            (started, prepared_at, entered_at, sequenced_at)
        {
            engine
                .commit
                .commit_times
                .record(&crate::anatomy::CommitBreakdown {
                    total: t0.elapsed(),
                    prepare: t1 - t0,
                    section_wait: t2 - t1,
                    sequence: t3 - t2,
                    visible_wait: t3.elapsed(),
                    publish: times.get().0,
                    own_sync: times.get().1,
                });
        }
        self.release_row_locks();
        self.state.write_mem_guard.clear();
        self.state.spill_consumer = None;
        drop(self.pin);
        if visible {
            engine.reconcile_memory_budget();
            engine.wake_after_commit(&written);
            (Ok(Some(commit_ts)), Some(trace))
        } else {
            (Err(Error::CommitOutcomeUnknown), Some(trace))
        }
    }
}

/// Builds the primary-key `IndexDelta` (and optionally records taken/freed tuples for conflict
/// tracking) directly from a `WriteOp` (`ADR-0090`).
///
/// Primary keys are immutable and always complete from table creation, so only `Insert` (adds
/// `pk || seq_be_8` and records `taken`) and `Delete` (tombstones `pk || seq_be_8` and records
/// `freed`) emit a PK delta.
pub(super) fn pk_index_delta(
    def: &rizzdb_core::TableDef,
    id: RowId,
    op: &WriteOp,
    tuples: Option<&mut rizzdb_index::ordered::WriteIndexes>,
) -> Option<crate::authority::IndexDelta> {
    let pk_id = def.primary_key_index?;
    let entry_key = |pk: &Key| {
        let mut bytes = Vec::with_capacity(pk.as_bytes().len() + rizzdb_core::key::ROW_SUFFIX);
        bytes.extend_from_slice(pk.as_bytes());
        bytes.extend_from_slice(&id.sequence.to_be_bytes());
        Key::from_bytes(&bytes)
    };
    match op {
        WriteOp::Insert(row) => {
            let pk = def.key_of(row)?;
            let full = entry_key(&pk);
            if let Some(tuples) = tuples {
                tuples.taken.push(rizzdb_index::ordered::Taken {
                    table: def.id,
                    row: id,
                    index: pk_id,
                    prefix: pk,
                });
            }
            Some(crate::authority::IndexDelta {
                index: pk_id,
                old: None,
                new: Some(full),
            })
        }
        WriteOp::Delete(Some(pk), _) => {
            let full = entry_key(pk);
            if let Some(tuples) = tuples {
                tuples.freed.push((def.id, pk_id, pk.clone()));
            }
            Some(crate::authority::IndexDelta {
                index: pk_id,
                old: Some(full),
                new: None,
            })
        }
        WriteOp::Update(..)
        | WriteOp::Patch(..)
        | WriteOp::Delete(None, _)
        | WriteOp::Cancelled => None,
    }
}

/// Computes the `ConflictTable` prune budget scaled up under `ResidentMeta` memory pressure
/// (`ADR-0019`, `ADR-0014`), shared across normal, chunked, and DDL commits.
///
/// Under `ResidentMeta` / `ConflictTable` pressure (for example between background GC ticks or
/// under `Maintenance::Manual`), also refreshes `conflict_horizon` with an O(1) non-expiring
/// peek of the oldest active read-write snapshot pin so aggressive pruning actually reclaims
/// obsolete entries rather than spinning against a stale horizon.
pub(super) fn pressure_scaled_prune_budget(engine: &crate::EngineInner, recorded: usize) -> usize {
    let base_batch = engine.config.test_conflict_prune_batch();
    let resident_share = engine
        .lsm_env
        .memory
        .share(rizzdb_core::MemoryClass::ResidentMeta);
    let conflict_bytes = engine.lsm_env.counters.conflict_bytes();
    let over_half = conflict_bytes > resident_share / 2
        || engine
            .lsm_env
            .memory
            .is_over_share(rizzdb_core::MemoryClass::ResidentMeta);
    if over_half && conflict_bytes > 0 {
        let conflict = engine
            .snapshots
            .registry
            .current_horizons(&engine.commit.visible_ts)
            .conflict;
        engine
            .snapshots
            .conflict_horizon
            .fetch_max(conflict.get(), std::sync::atomic::Ordering::Release);
    }
    let batch = if conflict_bytes > resident_share {
        base_batch.saturating_mul(16)
    } else if over_half {
        base_batch.saturating_mul(4)
    } else {
        base_batch
    };
    crate::conflict::ConflictTable::prune_budget(batch, recorded)
}

/// Validates encoded primary-key and secondary ordered-index key lengths for one write operation
/// before appending a chunked WAL frame (`docs/internals/storage-and-wal.md`, `ADR-0081`).
fn check_write_encoded_key_lens(
    t: TableId,
    id: RowId,
    op: &WriteOp,
    def: &rizzdb_core::TableDef,
    ixs: &[OrderedIx],
    indexes: &rizzdb_index::ordered::TxnIndexes,
    blob_reader: &dyn rizzdb_core::BlobReader,
) -> Result<()> {
    if let WriteOp::Insert(row) = op
        && def.primary_key_index.is_some()
        && let Some(pk) = def.key_of(row)
    {
        rizzdb_core::check_encoded_key_len(
            pk.as_bytes()
                .len()
                .saturating_add(rizzdb_core::key::ROW_SUFFIX),
        )?;
    }
    let active_ixs: Vec<OrderedIx>;
    let ixs: &[OrderedIx] = if let WriteOp::Patch(_, changed, ..) = op {
        active_ixs = ixs
            .iter()
            .filter(|ix| {
                ix.referenced_columns().iter().any(|c| changed.contains(c))
                    || indexes.has_old_for(t, id, ix.id)
            })
            .cloned()
            .collect();
        &active_ixs
    } else {
        ixs
    };
    if ixs.is_empty()
        || !ixs
            .iter()
            .any(|ix| ix.has_variable_key_column() || ix.is_partial() || ix.has_expressions())
    {
        return Ok(());
    }
    let after = match op {
        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => row,
        WriteOp::Delete(..) | WriteOp::Cancelled => return Ok(()),
    };
    let resolved = if after.has_blobs() {
        let mut ix_cols: Vec<rizzdb_core::ColumnId> = Vec::new();
        let mut plain_var_cols: Vec<rizzdb_core::ColumnId> = Vec::new();
        for ix in ixs {
            if ix.has_variable_key_column() || ix.is_partial() || ix.has_expressions() {
                for &c in ix.referenced_columns() {
                    if !ix_cols.contains(&c) {
                        ix_cols.push(c);
                    }
                }
                if let Some(plain) = ix.plain_full_columns()
                    && ix.has_variable_key_column()
                {
                    for &c in plain {
                        if !plain_var_cols.contains(&c) {
                            plain_var_cols.push(c);
                        }
                    }
                }
            }
        }
        for &c in &plain_var_cols {
            if let Some((_, bref)) = after.blob_at(c.index()) {
                rizzdb_core::check_encoded_key_len(bref.len as usize)?;
            }
        }
        // blob-budget: commit-path index validation runs outside query ReadBudget
        Some(crate::blobs::resolve_row_slots(
            after,
            &ix_cols,
            blob_reader,
        )?)
    } else {
        None
    };
    let row = resolved.as_deref().unwrap_or(after);
    for ix in ixs {
        if ix.has_variable_key_column() || ix.is_partial() || ix.has_expressions() {
            ix.check_row_key_len(def, row)?;
        }
    }
    Ok(())
}

/// Builds primary-key and secondary ordered-index deltas for one row mutation, enforcing the
/// per-index `Patch` skip guard, blob slot resolution, and encoded key-length checks
/// (`ADR-0029`, `ADR-0090`, `docs/internals/indexes-and-segments.md`). Shared across normal, chunked, and DDL commits.
#[allow(clippy::too_many_arguments)]
pub(super) fn row_ordered_index_deltas(
    t: TableId,
    id: RowId,
    op: &WriteOp,
    def: &rizzdb_core::TableDef,
    ixs: &[OrderedIx],
    indexes: &rizzdb_index::ordered::TxnIndexes,
    blob_reader: Option<&dyn rizzdb_core::BlobReader>,
    mut tuples: Option<&mut rizzdb_index::ordered::WriteIndexes>,
    skip_tombstones_for_test: bool,
) -> Result<Vec<crate::authority::IndexDelta>> {
    let pk_delta = pk_index_delta(def, id, op, tuples.as_deref_mut());
    if let Some(d) = &pk_delta
        && let Some(new) = &d.new
    {
        rizzdb_core::check_encoded_key_len(new.as_bytes().len())?;
    }
    if ixs.is_empty() {
        return Ok(pk_delta.into_iter().collect());
    }
    // Only evaluate secondary indexes touched by a `Patch` (or already carrying a pre-image in
    // `indexes`), leaving untouched unique and non-unique ordered indexes completely uninvolved.
    let active_ixs: Vec<OrderedIx>;
    let ixs: &[OrderedIx] = if let WriteOp::Patch(_, changed, ..) = op {
        active_ixs = ixs
            .iter()
            .filter(|ix| {
                ix.referenced_columns().iter().any(|c| changed.contains(c))
                    || indexes.has_old_for(t, id, ix.id)
            })
            .cloned()
            .collect();
        if active_ixs.is_empty() {
            return Ok(pk_delta.into_iter().collect());
        }
        &active_ixs
    } else {
        ixs
    };
    let after = match op {
        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => Some(row),
        WriteOp::Delete(..) | WriteOp::Cancelled => None,
    };
    let resolved_after = match (after, blob_reader) {
        (Some(row), Some(reader)) if row.has_blobs() => {
            let mut ix_cols: Vec<rizzdb_core::ColumnId> = Vec::new();
            for ix in ixs {
                for &c in ix.referenced_columns() {
                    if !ix_cols.contains(&c) {
                        ix_cols.push(c);
                    }
                }
            }
            // blob-budget: commit-path ordered-index delta runs outside query ReadBudget
            Some(crate::blobs::resolve_row_slots(row, &ix_cols, reader)?)
        }
        _ => None,
    };
    let after_ref = resolved_after.as_deref().or(after);
    let mut local_tuples;
    let tuples_ref = match tuples {
        Some(t) => t,
        None => {
            local_tuples = rizzdb_index::ordered::WriteIndexes::default();
            &mut local_tuples
        }
    };
    let mut row_deltas = indexes.deltas(ixs, def, id, after_ref, tuples_ref)?;
    if let Some(d) = pk_delta {
        row_deltas.insert(0, d);
    }
    for d in &row_deltas {
        if let Some(new) = &d.new {
            rizzdb_core::check_encoded_key_len(new.as_bytes().len())?;
        }
    }
    if skip_tombstones_for_test {
        for d in &mut row_deltas {
            if d.new.is_some() {
                d.old = None;
            }
        }
    }
    Ok(row_deltas)
}

/// Built mutation tuple returned by [`build_chunk_mutation`].
pub(crate) type BuiltChunkMutation = (
    RowMutation,
    Option<OwnedPrev>,
    Option<Row>,
    Vec<crate::authority::IndexDelta>,
);

/// Builds one chunked WAL mutation along with its rollback-free `OwnedPrev` metadata,
/// optional patch after-image, and ordered-index deltas (shared by chunked WAL prepare and
/// chunked publish, `ADR-0081`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_chunk_mutation(
    t: TableId,
    id: RowId,
    op: WriteOp,
    def: &rizzdb_core::TableDef,
    ixs: &[OrderedIx],
    indexes: &rizzdb_index::ordered::TxnIndexes,
    blob_reader: Option<&dyn rizzdb_core::BlobReader>,
    build_deltas: bool,
) -> Result<BuiltChunkMutation> {
    let deltas = if !build_deltas {
        Vec::new()
    } else {
        row_ordered_index_deltas(t, id, &op, def, ixs, indexes, blob_reader, None, false)?
    };
    let prev = op.prev_len().map(|len| {
        let key = match &op {
            WriteOp::Delete(key, _) => key.clone(),
            _ => None,
        };
        OwnedPrev {
            len,
            key,
            ts: Timestamp::ZERO,
            row: None,
        }
    });
    let (wal_op, image) = match op {
        WriteOp::Insert(row) | WriteOp::Update(row, _) => (MutationOp::Put(row), None),
        WriteOp::Patch(row, changed, _, base_ts) => {
            let slots = changed
                .iter()
                .map(|c| (*c, row.get(*c).cloned().unwrap_or(Value::Null)))
                .collect();
            (MutationOp::Patch { base_ts, slots }, Some(row))
        }
        WriteOp::Delete(..) => (MutationOp::Delete, None),
        WriteOp::Cancelled => {
            unreachable!("Cancelled writes are filtered before build_chunk_mutation")
        }
    };
    Ok((
        RowMutation {
            table: t,
            row_id: id,
            op: wal_op,
        },
        prev,
        image,
        deltas,
    ))
}

/// Coalesces sub-batch `(IndexId, Vec<C>, M)` entries appended at `start..` so each derived
/// index appears at most once per commit, keeping `apply_prepared` snapshot publication and
/// delta-freeze boundaries atomic per `commit_ts`.
fn coalesce_prepared_by_index<C, M>(
    entries: &mut Vec<(rizzdb_core::IndexId, Vec<C>, M)>,
    start: usize,
    merge_meta: impl Fn(&mut M, M),
) {
    if entries.len().saturating_sub(start) <= 1 {
        return;
    }
    let tail = entries.split_off(start);
    let mut index_pos: BTreeMap<rizzdb_core::IndexId, usize> = BTreeMap::new();
    for (idx_id, mut changes, meta) in tail {
        if let Some(&pos) = index_pos.get(&idx_id) {
            entries[pos].1.append(&mut changes);
            merge_meta(&mut entries[pos].2, meta);
        } else {
            let pos = entries.len();
            index_pos.insert(idx_id, pos);
            entries.push((idx_id, changes, meta));
        }
    }
}

#[cfg(test)]
mod txn_spill_resources_tests {
    use super::TxnSpillResources;
    use rizzdb_core::ctx::SharedResources;
    use rizzdb_core::{Error, MemoryClass, MemoryManager, MemoryShares, TrackedVec};

    #[test]
    fn txn_spill_resources_lock_free_contract() {
        let shares = MemoryShares::from_budget(64 * 1024).with_txn_spill(4_096);
        let mgr = MemoryManager::with_shares(64 * 1024, shares);
        let shared = TxnSpillResources::new_shared(mgr.clone(), SharedResources::default());
        let res = shared.get();

        assert!(res.statement().is_some());
        assert!(res.tracked_resources().is_some());
        assert!(res.metered());
        assert_eq!(res.remaining_bytes(), Some(4_096));

        res.reserve(1_024).unwrap();
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 1_024);
        assert!(matches!(
            res.reserve(4_000),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 1_024);
        res.release(5_000);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);

        {
            let mut tv: TrackedVec<u8> = TrackedVec::new_query(res.tracked_resources());
            tv.try_reserve_exact(1_024).unwrap();
            assert!(mgr.used(MemoryClass::TxnSpill) >= 1_024);
            assert!(tv.try_reserve_exact(8_192).is_err());
        }
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);

        // Residual bytes held in TxnSpillResources are refunded on Drop.
        res.reserve(512).unwrap();
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 512);
        drop(shared);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
    }
}
