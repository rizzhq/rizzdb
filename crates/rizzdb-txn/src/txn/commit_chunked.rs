//! Chunked transaction commit path (`ADR-0081`) and `TxnSpillResources` adapter (split out of
//! `txn/commit.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{ConflictTarget, Error, Result, RowId, TableId, Timestamp, Value};
use rizzdb_index::ordered::OrderedIx;
use rizzdb_log::recovery::OwnedPrev;
use rizzdb_log::{CommitRecord, MutationOp, Record, RowMutation};
use rizzdb_sync::sync::Ordering;

use super::commit::{BuiltChunkMutation, row_ordered_index_deltas};
use super::commit_validator::{CommitValidator, pressure_scaled_prune_budget};
use super::{CommitTrace, Txn, WriteOp, prune_then_check_liveness};
use crate::catalog::CommittedTableId;
use crate::pipeline::Pending;
use crate::table::Table;

/// Adapts `MemoryManager(MemoryClass::TxnSpill)` into [`rizzdb_core::Resources`] so
/// `reader.multi_get` (and its `BudgetedBlobReader`) always pre-reserves externalized blob reads
/// against `MemoryClass::TxnSpill` — even when `Txn::commit()` runs outside a metered SQL
/// statement — without latching permanent failure onto the caller's query statement during
/// adaptive sub-batch halving.
pub(super) struct TxnSpillResources {
    memory: Arc<rizzdb_core::MemoryManager>,
    held: std::sync::atomic::AtomicU64,
    inner: rizzdb_core::ctx::SharedResources,
    weak: std::sync::Weak<Self>,
}

impl TxnSpillResources {
    pub(super) fn new_shared(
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

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.check_cancel()?;
        if bytes == 0 {
            return Ok(true);
        }
        #[cfg(feature = "testing")]
        let trips_before = self.memory.oom_failpoint_trips();
        if self.try_claim_atomic(bytes) {
            return Ok(true);
        }
        #[cfg(feature = "testing")]
        let failpoint_tripped = self.memory.oom_failpoint_trips() > trips_before;
        #[cfg(not(feature = "testing"))]
        let failpoint_tripped = false;
        Ok(!failpoint_tripped
            && self.try_reclaim_and_retry(bytes, &mut || self.try_claim_atomic(bytes)))
    }

    fn metered(&self) -> bool {
        true
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.inner.get().observe_scan_batch(bytes);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.inner.get().scan_batch_headroom()
    }

    fn is_active_statement(&self) -> bool {
        true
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

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.get().as_any()
    }

    fn statement_micros(&self) -> i64 {
        self.inner.get().statement_micros()
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        self.inner.get().time_zone()
    }

    fn is_read_only(&self) -> bool {
        self.inner.get().is_read_only()
    }

    fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.inner.get().enum_def(id)
    }

    fn sequence_def(&self, id: rizzdb_core::SequenceId) -> Option<Arc<rizzdb_core::SequenceDef>> {
        self.inner.get().sequence_def(id)
    }

    fn random_u64(&self) -> u64 {
        self.inner.get().random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.inner.get().hash_seed()
    }

    fn enter_speculative_raw(&self) {
        self.inner.get().enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.inner.get().exit_speculative_raw();
    }
}

impl<'e> Txn<'e> {
    /// Commits a chunked transaction (`ADR-0081`): streams the merged write set into
    /// `KIND_TXN_CHUNK` frames outside the commit lock, validates against `ConflictTable` in
    /// `O(concurrent commits)` under the lock, appends `KIND_TXN_COMMIT`, and queues streaming
    /// publication with bounded-memory L0 flushes.
    pub(super) fn commit_chunked(mut self) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        // Target encoded payload size per WAL chunk (3 MiB, safely below `MAX_CHUNK = 4 MiB`).
        const CHUNK_TARGET_BYTES: usize = 3 * 1024 * 1024;

        if let Err(e) = self.finish_staged_blobs() {
            return (Err(e), None);
        }
        let engine = &*self.engine;
        let locks_enabled = engine.locks.enabled();
        let now = || locks_enabled.then(super::commit::measure_now);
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
        // to WAL-logged load) or finishes rolling the WAL before chunk 0 is written (docs/internals/storage-and-wal.md).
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
            let ct = CommittedTableId::assert_committed(t);
            conflict_summary.note_row(ct, id);
            if def.has_primary_key() || ixs.iter().any(|ix| ix.unique) {
                conflict_summary.note_key_table(ct);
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
            conflict_summary.note_key_ref(CommittedTableId::assert_committed(*t), *idx, k.clone());
        }
        for &(t, idx) in &self.state.key_ref_overflow {
            conflict_summary
                .ref_indexes
                .insert((CommittedTableId::assert_committed(t), idx));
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
            if section.conflicts.index_freed_after(
                CommittedTableId::assert_committed(*table),
                *index,
                key,
                self.snapshot.read_ts,
            ) {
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
            if section.conflicts.any_index_freed_after(
                CommittedTableId::assert_committed(table),
                index,
                self.snapshot.read_ts,
            ) {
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

        // Schema and constraint/FK DML fence checks via the unified `CommitValidator`.
        let catalog_version = {
            let store = &*section.catalog;
            let latest = store.catalog.latest_catalog_version();
            if let Err(e) = CommitValidator::validate_dml_table_fences(
                store,
                latest,
                self.snapshot.catalog_version,
                &ids,
                &has_puts,
                &section.staged_unique_building,
                &self.state.key_refs,
                &self.state.key_ref_overflow,
            ) {
                return abort_and_return(section, wal_hold, e);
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

/// Validates encoded primary-key and secondary ordered-index key lengths for one write operation
/// before appending a chunked WAL frame (docs/internals/storage-and-wal.md, `ADR-0081`).
pub(super) fn check_write_encoded_key_lens(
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
            WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => def.key_of(row),
            WriteOp::Insert(_) | WriteOp::Cancelled => None,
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
