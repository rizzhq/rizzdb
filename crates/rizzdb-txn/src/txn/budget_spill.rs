//! Transaction write-set / undo spill budgeting and overlay materialization (split out of `txn/mod.rs`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{FxMap, Key, Result, Row, RowId, TableId, Value};

use super::{Txn, UndoEntry, WriteOp, spill};

impl<'e> Txn<'e> {
    /// Effective write-set / auxiliary spill threshold bounded by `MemoryManager::fair_budget`
    /// across active `TxnSpill` consumers (`ADR-0113`).
    fn effective_spill_bytes(&self) -> usize {
        let configured = self.engine.config.write_set_spill_bytes;
        let fair = self
            .engine
            .lsm_env
            .memory
            .fair_budget(rizzdb_core::MemoryClass::TxnSpill, 64 << 10);
        if fair == u64::MAX {
            configured
        } else {
            configured.min(usize::try_from(fair).unwrap_or(usize::MAX))
        }
    }

    /// Creates a bounded-memory [`RowId`] spill buffer backed by this engine's VFS (`ADR-0081`).
    pub fn id_spill_buffer(&self) -> spill::IdSpillBuffer {
        static AUX_SEQ: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0x8000_0000);
        let seq = AUX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        spill::IdSpillBuffer::new(
            Arc::clone(self.engine.lsm_env.files.pool()),
            self.txn_id,
            seq,
            self.engine.config.write_set_spill_bytes,
            self.engine.lsm_env.memory.clone(),
        )
    }

    /// Creates a bounded-memory row spill buffer backed by this engine's VFS (`ADR-0081`).
    pub fn row_spill_buffer(&self) -> spill::RowSpillBuffer {
        static AUX_SEQ: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0xC000_0000);
        let seq = AUX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        spill::RowSpillBuffer::new(
            Arc::clone(self.engine.lsm_env.files.pool()),
            self.txn_id,
            seq,
            self.engine.config.write_set_spill_bytes,
            self.engine.lsm_env.memory.clone(),
        )
    }

    /// Creates a private VFS-backed query spill file (`query-spill-*.tmp`, `ADR-0080`), deleted
    /// automatically when dropped.
    pub fn create_spill_file(&self) -> spill::SpillFile {
        static QUERY_SPILL_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let seq = QUERY_SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = self.engine.vfs.random_u64() ^ self.txn_id.get();
        spill::SpillFile::with_pool(Arc::clone(self.engine.lsm_env.files.pool()), id, seq)
    }

    /// Whether this transaction has any buffered or spilled writes.
    #[inline]
    pub(super) fn has_any_writes(&self) -> bool {
        !self.state.overlay.is_empty()
    }

    /// Whether this transaction has any buffered or spilled writes for `t`.
    #[inline]
    pub(crate) fn has_writes_for_table(&self, t: TableId) -> bool {
        self.state.overlay.has_table(t)
    }

    /// Looks up `(t, id)` in the in-memory write set first, then in private spill runs.
    /// Returns `Ok(None)` if unwritten or masked by `WriteOp::Cancelled`.
    pub(super) fn get_write(&self, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        Ok(self
            .state
            .overlay
            .get(t, id)?
            .map(std::borrow::Cow::into_owned))
    }

    /// Whether `(t, id)` has an active (non-cancelled) write in memory or on disk.
    pub(crate) fn has_write(&self, t: TableId, id: RowId) -> Result<bool> {
        self.state.overlay.contains(t, id)
    }

    /// Looks up primary key `(t, key)` in `own_keys` first, then in spilled key runs.
    /// Returns `Ok(None)` if absent or tombstoned (`count == 0`).
    pub(super) fn get_own_key(&self, t: TableId, key: &Key) -> Result<Option<(u32, RowId)>> {
        if let Some(&(cnt, id)) = self.state.own_keys.get(&t).and_then(|keys| keys.get(key)) {
            return Ok((cnt > 0).then_some((cnt, id)));
        }
        Ok(self
            .state
            .overlay
            .spilled_get_own_key(t, key)?
            .filter(|(cnt, _)| *cnt > 0))
    }

    #[inline]
    pub(super) fn key_ref_entry_bytes(key: &Key) -> usize {
        64usize.saturating_add(key.as_bytes().len())
    }

    /// Promotes `(table, index)` from exact `key_refs` to conservative `key_ref_overflow`
    /// (`ADR-0081`), dropping exact entries and any `UndoEntry::KeyRefAdded` records for that
    /// `(table, index)` while keeping `key_refs_bytes`, `undo_bytes`, savepoint marks, and
    /// `write_mem_guard` exact.
    fn promote_key_ref_overflow(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        self.state.key_ref_overflow.insert((table, index));
        self.state.key_ref_counts.remove(&(table, index));
        let mut removed_bytes = 0usize;
        self.state.key_refs.retain(|(et, ei, k)| {
            if *et == table && *ei == index {
                removed_bytes = removed_bytes.saturating_add(Self::key_ref_entry_bytes(k));
                false
            } else {
                true
            }
        });
        self.state.key_refs_bytes = self.state.key_refs_bytes.saturating_sub(removed_bytes);

        if !self.state.undo.is_empty() {
            let mut new_undo = Vec::with_capacity(self.state.undo.len());
            let mut next_sp = 0usize;
            let mut dropped_undo_bytes = 0usize;
            for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
                while next_sp < self.state.savepoints.len()
                    && self.state.savepoints[next_sp].undo_len == old_idx
                {
                    let mark = &mut self.state.savepoints[next_sp];
                    mark.undo_len = new_undo.len();
                    mark.undo_bytes = mark.undo_bytes.saturating_sub(dropped_undo_bytes);
                    next_sp += 1;
                }
                match entry {
                    UndoEntry::KeyRefAdded((et, ei, ref k)) if et == table && ei == index => {
                        dropped_undo_bytes =
                            dropped_undo_bytes.saturating_add(Self::key_ref_entry_bytes(k));
                    }
                    other => new_undo.push(other),
                }
            }
            while next_sp < self.state.savepoints.len() {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = mark.undo_bytes.saturating_sub(dropped_undo_bytes);
                next_sp += 1;
            }
            self.state.undo = new_undo;
            self.state.undo_bytes = self.state.undo_bytes.saturating_sub(dropped_undo_bytes);
        }

        let post_heap = self.current_tracked_write_heap() as u64;
        let cur = self.state.write_mem_guard.bytes();
        if post_heap < cur {
            self.state.write_mem_guard.shrink(cur - post_heap);
        }
    }

    /// Spills existing in-memory writes and `own_keys` to private disk runs **before** buffering
    /// a new write of `additional_bytes` when approximate in-memory heap bytes would reach the
    /// effective spill budget and no staged DDL is active (`ADR-0081`).
    ///
    /// Records a cross-table FK key-existence dependency, promoting `(table, index)` to
    /// conservative index-level tracking (`key_ref_overflow`) once exact entries exceed
    /// `MAX_TXN_KEY_REFS_PER_INDEX` or `TxnSpill` budget (even under active savepoints, since
    /// conservative overflow is monotonic and SI-safe across savepoint rollback).
    pub(super) fn record_key_ref(&mut self, table: TableId, index: rizzdb_core::IndexId, key: Key) {
        // Transaction-private staged tables have zero committed rows and cannot be concurrently
        // mutated or deleted by any other transaction; skipping them prevents unrolled-back
        // `key_ref_overflow` entries for rolled-back staged tables from ever leaking into commit.
        if table.is_staged() {
            return;
        }
        const MAX_TXN_KEY_REFS_PER_INDEX: usize = 4_096;
        if self.state.key_ref_overflow.contains(&(table, index)) {
            return;
        }
        let entry = (table, index, key);
        if self.state.key_refs.contains(&entry) {
            return;
        }
        if self.state.spill_consumer.is_none() {
            self.state.spill_consumer = Some(
                self.engine
                    .lsm_env
                    .memory
                    .register_consumer(rizzdb_core::MemoryClass::TxnSpill),
            );
        }
        let entry_bytes = Self::key_ref_entry_bytes(&entry.2);
        let has_savepoints = !self.state.savepoints.is_empty();
        let added_undo = if has_savepoints { entry_bytes } else { 0 };
        let next_cnt = self
            .state
            .key_ref_counts
            .get(&(table, index))
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        let needed = self
            .current_tracked_write_heap()
            .saturating_add(entry_bytes)
            .saturating_add(added_undo) as u64;
        let budget_ok = needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(needed);
        if next_cnt > MAX_TXN_KEY_REFS_PER_INDEX || !budget_ok {
            self.promote_key_ref_overflow(table, index);
            return;
        }
        if has_savepoints {
            self.state.key_refs.insert(entry.clone());
            self.state.undo.push(UndoEntry::KeyRefAdded(entry));
            self.state.undo_bytes = self.state.undo_bytes.saturating_add(entry_bytes);
        } else {
            self.state.key_refs.insert(entry);
        }
        self.state.key_refs_bytes = self.state.key_refs_bytes.saturating_add(entry_bytes);
        *self.state.key_ref_counts.entry((table, index)).or_default() = next_cnt;
    }

    /// Returns the total in-memory write-set heap estimate currently tracked against
    /// `write_mem_guard`, including `delete_preimages_bytes`, `key_refs_bytes`, and `undo_bytes`.
    pub(super) fn current_tracked_write_heap(&self) -> usize {
        const WRITE_ENTRY_OVERHEAD: usize = 96;
        const OWN_KEY_ENTRY_OVERHEAD: usize = 32;
        let own_key_entries: usize = self.state.own_keys.values().map(FxMap::len).sum();
        let undo_vec_bytes = if self.state.undo.is_empty() {
            0
        } else {
            self.state
                .undo
                .capacity()
                .saturating_mul(std::mem::size_of::<UndoEntry>())
        };
        self.state
            .writes_bytes
            .saturating_add(
                self.state
                    .overlay
                    .mem_len()
                    .saturating_mul(WRITE_ENTRY_OVERHEAD),
            )
            .saturating_add(own_key_entries.saturating_mul(OWN_KEY_ENTRY_OVERHEAD))
            .saturating_add(self.state.delete_preimages_bytes)
            .saturating_add(self.state.key_refs_bytes)
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes)
            .saturating_add(undo_vec_bytes)
    }

    /// Ensures `write_mem_guard` covers an impending `added_undo` byte growth in `self.state.undo`
    /// under an active savepoint, compacting the top savepoint level before failing with
    /// `MemoryBudgetExceeded`.
    pub(super) fn reserve_undo_growth(&mut self, added_undo: usize) -> Result<()> {
        if added_undo == 0 {
            return Ok(());
        }
        let needed = self.current_tracked_write_heap().saturating_add(added_undo) as u64;
        if needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(needed)
        {
            return Ok(());
        }
        self.compact_top_undo();
        let compacted_needed = self.current_tracked_write_heap().saturating_add(added_undo) as u64;
        if compacted_needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(compacted_needed)
        {
            return Ok(());
        }
        let delta = compacted_needed.saturating_sub(self.state.write_mem_guard.bytes());
        Err(self.state.write_mem_guard.budget_exceeded_error(delta))
    }

    /// Caches a committed delete pre-image when it fits inside the `TxnSpill` budget, tracking
    /// exact `Row::heap_bytes() + 64`. On budget refusal the pre-image is simply skipped because
    /// `prepare_derived_indexes` falls back to `multi_get` on cache misses.
    pub(super) fn record_delete_preimage(&mut self, t: TableId, id: RowId, row: Row) {
        let row_bytes = |r: &Row| -> usize {
            r.values()
                .iter()
                .map(|v| v.heap_bytes().saturating_add(std::mem::size_of::<Value>()))
                .fold(64usize, usize::saturating_add)
        };
        let entry_bytes = row_bytes(&row);
        let prev_bytes = self
            .state
            .delete_preimages
            .get(&(t, id))
            .map_or(0, row_bytes);
        let next_preimages = self
            .state
            .delete_preimages_bytes
            .saturating_sub(prev_bytes)
            .saturating_add(entry_bytes);
        if next_preimages > self.state.delete_preimages_bytes {
            let needed = self
                .current_tracked_write_heap()
                .saturating_sub(self.state.delete_preimages_bytes)
                .saturating_add(next_preimages) as u64;
            if needed > self.state.write_mem_guard.bytes()
                && !self.state.write_mem_guard.try_resize(needed)
            {
                return;
            }
        }
        self.state.delete_preimages.insert((t, id), row);
        self.state.delete_preimages_bytes = next_preimages;
    }

    pub(super) fn clear_delete_preimages(&mut self) {
        self.state.delete_preimages.clear();
        self.state.delete_preimages_bytes = 0;
    }

    /// Running the spill before mutating `self.state.overlay` / `self.state.own_keys` / `self.state.indexes` ensures
    /// that a spill I/O error (`ENOSPC`, `EMFILE`, disk write failure) or `MemoryBudgetExceeded`
    /// leaves the failing DML call completely unapplied rather than half-buffered.
    pub(super) fn maybe_spill_before(&mut self, additional_bytes: usize) -> Result<()> {
        // Count per-entry `BTreeMap` + `WriteOp`/`Row` heap overhead, `own_keys` `HashMap`
        // bucket overhead, and auxiliary transaction state (`delete_preimages_bytes`, `key_refs_bytes`,
        // `TxnIndexes`, `undo_bytes`) alongside encoded payload bytes so the spill trigger and
        // `MemoryManager` reservation reflect actual RAM without over-splitting into tiny runs.
        const WRITE_ENTRY_OVERHEAD: usize = 96;
        const OWN_KEY_ENTRY_OVERHEAD: usize = 32;
        const CHARGE_QUANTUM: usize = 16 * 1024;

        // Register lazily on first write so read-only and idle transactions never hoard
        // `TxnSpill` fair_budget (`ADR-0113`).
        if self.state.spill_consumer.is_none() {
            self.state.spill_consumer = Some(
                self.engine
                    .lsm_env
                    .memory
                    .register_consumer(rizzdb_core::MemoryClass::TxnSpill),
            );
        }

        let own_key_entries: usize = self.state.own_keys.values().map(FxMap::len).sum();
        let spillable_heap = self
            .state
            .writes_bytes
            .saturating_add(
                self.state
                    .overlay
                    .mem_len()
                    .saturating_mul(WRITE_ENTRY_OVERHEAD),
            )
            .saturating_add(own_key_entries.saturating_mul(OWN_KEY_ENTRY_OVERHEAD))
            .saturating_add(self.state.delete_preimages_bytes);
        let undo_vec_bytes = if self.state.undo.is_empty() {
            0
        } else {
            self.state
                .undo
                .capacity()
                .saturating_mul(std::mem::size_of::<UndoEntry>())
        };
        let non_spillable_aux = self
            .state
            .key_refs_bytes
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes)
            .saturating_add(undo_vec_bytes);
        let approx_heap = spillable_heap.saturating_add(non_spillable_aux);
        let projected_total = approx_heap
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        let projected_spillable = spillable_heap
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        let spill_threshold = self.effective_spill_bytes();

        // Reserve space for `projected_total` before mutating the write set. Batch small
        // increments into `CHARGE_QUANTUM` chunks so hot-path row writes avoid per-row CAS loops
        // while staying strictly bounded within `fair_budget` and `TxnSpill` share (`ADR-0113`).
        let mut need_spill = projected_spillable >= spill_threshold;
        if !need_spill {
            let held = self.state.write_mem_guard.bytes() as usize;
            if projected_total > held {
                let quantum = CHARGE_QUANTUM.min(spill_threshold.max(1));
                let target =
                    projected_total.saturating_add(quantum.saturating_sub(1)) / quantum * quantum;
                let desired = target.min(spill_threshold.max(projected_total)) as u64;
                if !self.state.write_mem_guard.try_resize(desired)
                    && !self
                        .state
                        .write_mem_guard
                        .try_resize(projected_total as u64)
                {
                    need_spill = true;
                }
            } else if held.saturating_sub(projected_total) >= CHARGE_QUANTUM {
                let _ = self
                    .state
                    .write_mem_guard
                    .try_resize(projected_total as u64);
            }
        }

        if !need_spill {
            return Ok(());
        }

        if self.state.overlay.mem_is_empty() || self.has_staged_ddl() {
            // Nothing in memory to spill (or staged DDL forbids spilling): try exact growth and
            // fail cleanly with `MemoryBudgetExceeded` if the class or global budget is exhausted.
            if self
                .state
                .write_mem_guard
                .try_resize(projected_total as u64)
            {
                return Ok(());
            }
            let delta = (projected_total as u64).saturating_sub(self.state.write_mem_guard.bytes());
            return Err(self.state.write_mem_guard.budget_exceeded_error(delta));
        }

        if !self.state.savepoints.is_empty() {
            self.spill_with_savepoints()?;
        } else {
            let pool = Arc::clone(self.engine.lsm_env.files.pool());
            let txn_id = self.txn_id;
            self.state
                .overlay
                .spill_mem(pool, txn_id, &mut self.state.own_keys)?;
            self.clear_delete_preimages();
            self.state.writes_bytes = 31;
        }

        let post_spill_aux = self
            .state
            .key_refs_bytes
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes);
        let post_spill_projected = post_spill_aux
            .saturating_add(31)
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        // Resize directly without prematurely releasing owned headroom (avoids TOCTOU starvation
        // from concurrent writers and spurious failure under simulated OOM when shrinking).
        if !self
            .state
            .write_mem_guard
            .try_resize(post_spill_projected as u64)
        {
            self.state.write_mem_guard.shrink(
                self.state
                    .write_mem_guard
                    .bytes()
                    .saturating_sub(post_spill_aux as u64),
            );
            let delta =
                (post_spill_projected as u64).saturating_sub(self.state.write_mem_guard.bytes());
            return Err(self.state.write_mem_guard.budget_exceeded_error(delta));
        }
        Ok(())
    }

    /// Spills in-memory writes/own_keys while one or more savepoints are open (`ADR-0081`).
    ///
    /// Already-pinned savepoints keep their run watermarks untouched and spill only the current
    /// level above the topmost savepoint. Any unpinned savepoints are split backward via
    /// `self.state.undo` into per-level runs without mutating `self` until every spill file succeeds.
    fn spill_with_savepoints(&mut self) -> Result<()> {
        let first_unpinned = self
            .state
            .savepoints
            .iter()
            .position(|m| !m.pinned_to_spill)
            .unwrap_or(self.state.savepoints.len());

        if first_unpinned == self.state.savepoints.len() {
            let top = *self.state.savepoints.last().expect("savepoints non-empty");
            let pool = Arc::clone(self.engine.lsm_env.files.pool());
            let txn_id = self.txn_id;
            self.state.overlay.spill_mem_above(
                pool,
                txn_id,
                &mut self.state.own_keys,
                top.spilled_write_runs,
                top.spilled_key_runs,
            )?;
            self.clear_delete_preimages();
            self.state.writes_bytes = 31;
            // All savepoints are pinned to spill runs: drop every Write/OwnKey undo entry
            // (including cancelled keyless insert+delete pairs between earlier pinned savepoints)
            // while keeping KeyRefAdded and Ddl entries intact with exact `undo_bytes`.
            let mut new_undo = Vec::with_capacity(self.state.undo.len());
            let mut next_sp = 0usize;
            let mut retained_undo_bytes = 0usize;
            for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
                while next_sp < self.state.savepoints.len()
                    && self.state.savepoints[next_sp].undo_len == old_idx
                {
                    let mark = &mut self.state.savepoints[next_sp];
                    mark.undo_len = new_undo.len();
                    mark.undo_bytes = retained_undo_bytes;
                    next_sp += 1;
                }
                match entry {
                    UndoEntry::Write { .. } | UndoEntry::OwnKey { .. } => {}
                    UndoEntry::KeyRefAdded(kr) => {
                        retained_undo_bytes =
                            retained_undo_bytes.saturating_add(Self::key_ref_entry_bytes(&kr.2));
                        new_undo.push(UndoEntry::KeyRefAdded(kr));
                    }
                    other => new_undo.push(other),
                }
            }
            while next_sp < self.state.savepoints.len() {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = retained_undo_bytes;
                next_sp += 1;
            }
            self.state.undo = new_undo;
            self.state.undo_bytes = retained_undo_bytes;
            return Ok(());
        }

        type OwnKeysMap = FxMap<TableId, FxMap<Key, (u32, RowId)>>;
        type KeyEndEntry = ((TableId, Key), Option<(u32, RowId)>);
        let k = self.state.savepoints.len();
        let m = k - first_unpinned;
        let mut cur_writes = self.state.overlay.clone_mem();
        let mut cur_keys = self.state.own_keys.clone();
        let mut level_writes: Vec<BTreeMap<(TableId, RowId), WriteOp>> =
            (0..=m).map(|_| BTreeMap::new()).collect();
        let mut level_keys: Vec<OwnKeysMap> = (0..=m).map(|_| FxMap::new()).collect();

        for j in (1..=m).rev() {
            let sp_idx = first_unpinned + j - 1;
            let start_undo = self.state.savepoints[sp_idx].undo_len;
            let end_undo = if sp_idx + 1 < k {
                self.state.savepoints[sp_idx + 1].undo_len
            } else {
                self.state.undo.len()
            };
            let mut touched_writes: std::collections::BTreeSet<(TableId, RowId)> =
                std::collections::BTreeSet::new();
            let mut touched_keys: std::collections::BTreeSet<(TableId, Key)> =
                std::collections::BTreeSet::new();
            for entry in &self.state.undo[start_undo..end_undo] {
                match entry {
                    UndoEntry::Write { table, id, .. } => {
                        touched_writes.insert((*table, *id));
                    }
                    UndoEntry::OwnKey { table, key, .. } => {
                        touched_keys.insert((*table, key.clone()));
                    }
                    UndoEntry::KeyRefAdded(_) | UndoEntry::Ddl(_) => {}
                }
            }
            let end_writes: Vec<((TableId, RowId), Option<WriteOp>)> = touched_writes
                .iter()
                .map(|&key| (key, cur_writes.get(&key).cloned()))
                .collect();
            let end_keys: Vec<KeyEndEntry> = touched_keys
                .iter()
                .map(|(t, key)| {
                    (
                        (*t, key.clone()),
                        cur_keys.get(t).and_then(|m| m.get(key)).copied(),
                    )
                })
                .collect();

            for entry in self.state.undo[start_undo..end_undo].iter().rev() {
                match entry {
                    UndoEntry::Write { table, id, prev } => match prev {
                        Some(op) => {
                            cur_writes.insert((*table, *id), op.clone());
                        }
                        None => {
                            cur_writes.remove(&(*table, *id));
                        }
                    },
                    UndoEntry::OwnKey { table, key, prev } => match prev {
                        Some(val) => {
                            cur_keys
                                .entry(*table)
                                .or_default()
                                .insert(key.clone(), *val);
                        }
                        None => {
                            if let Some(keys) = cur_keys.get_mut(table) {
                                keys.remove(key);
                                if keys.is_empty() {
                                    cur_keys.remove(table);
                                }
                            }
                        }
                    },
                    UndoEntry::KeyRefAdded(_) | UndoEntry::Ddl(_) => {}
                }
            }

            for ((t, id), end_val) in end_writes {
                match end_val {
                    Some(op) => {
                        level_writes[j].insert((t, id), op);
                    }
                    None => {
                        let existed_before = cur_writes.contains_key(&(t, id))
                            || self.state.overlay.spilled_has_active_checked(t, id)?;
                        if existed_before {
                            level_writes[j].insert((t, id), WriteOp::Cancelled);
                        }
                    }
                }
            }
            for ((t, key), end_val) in end_keys {
                match end_val {
                    Some(val) => {
                        level_keys[j].entry(t).or_default().insert(key, val);
                    }
                    None => {
                        let before_val =
                            if let Some(v) = cur_keys.get(&t).and_then(|m| m.get(&key)).copied() {
                                Some(v)
                            } else {
                                self.state
                                    .overlay
                                    .spilled_get_own_key(t, &key)?
                                    .filter(|(c, _)| *c > 0)
                            };
                        if let Some((_, rid)) = before_val {
                            level_keys[j].entry(t).or_default().insert(key, (0, rid));
                        }
                    }
                }
            }
        }
        level_writes[0] = cur_writes;
        level_keys[0] = cur_keys;

        let had_spilled = self.state.overlay.is_spilled();
        let pool = Arc::clone(self.engine.lsm_env.files.pool());
        let txn_id = self.txn_id;
        let spilled = self.state.overlay.ensure_spilled(pool, txn_id);
        let orig_w = spilled.write_run_count();
        let orig_k = spilled.key_run_count();
        let mut new_marks: Vec<(usize, usize)> = Vec::with_capacity(m.min(1024));

        for b in 0..=m {
            if let Err(e) = spilled.spill_no_compact(&mut level_writes[b], &mut level_keys[b]) {
                spilled.truncate_to(orig_w, orig_k);
                if !had_spilled {
                    self.state.overlay.clear_spilled_if_empty();
                }
                return Err(e);
            }
            if b < m {
                new_marks.push((spilled.write_run_count(), spilled.key_run_count()));
            }
        }
        if let Some(&(min_w, min_k)) = new_marks.last() {
            spilled.compact_above(min_w, min_k);
        }

        // All level runs succeeded: clear in-memory maps and compact undo/savepoint marks.
        self.state.overlay.clear_mem();
        self.state.own_keys.clear();
        self.clear_delete_preimages();
        self.state.writes_bytes = 31;

        let mut new_undo = Vec::with_capacity(self.state.undo.len());
        let mut next_sp = 0usize;
        let mut retained_undo_bytes = 0usize;
        for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
            while next_sp < self.state.savepoints.len()
                && self.state.savepoints[next_sp].undo_len == old_idx
            {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = retained_undo_bytes;
                if next_sp >= first_unpinned {
                    let (wr, kr) = new_marks[next_sp - first_unpinned];
                    mark.writes_bytes = 31;
                    mark.spilled_write_runs = wr;
                    mark.spilled_key_runs = kr;
                    mark.pinned_to_spill = true;
                }
                next_sp += 1;
            }
            match entry {
                UndoEntry::Write { .. } | UndoEntry::OwnKey { .. } => {}
                UndoEntry::KeyRefAdded(kr) => {
                    retained_undo_bytes =
                        retained_undo_bytes.saturating_add(Self::key_ref_entry_bytes(&kr.2));
                    new_undo.push(UndoEntry::KeyRefAdded(kr));
                }
                other => new_undo.push(other),
            }
        }
        while next_sp < self.state.savepoints.len() {
            let mark = &mut self.state.savepoints[next_sp];
            mark.undo_len = new_undo.len();
            mark.undo_bytes = retained_undo_bytes;
            if next_sp >= first_unpinned {
                let (wr, kr) = new_marks[next_sp - first_unpinned];
                mark.writes_bytes = 31;
                mark.spilled_write_runs = wr;
                mark.spilled_key_runs = kr;
                mark.pinned_to_spill = true;
            }
            next_sp += 1;
        }
        self.state.undo = new_undo;
        self.state.undo_bytes = retained_undo_bytes;
        Ok(())
    }

    /// Overlays committed rows for `table` with both in-memory writes and any spilled runs.
    pub(super) fn overlay_table(
        &self,
        committed: Vec<(RowId, Row)>,
        table: TableId,
        keep: impl Fn(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        if !self.state.overlay.has_table(table) {
            return Ok(committed);
        }
        let mut rows: BTreeMap<RowId, Row> = committed.into_iter().collect();
        let mut iter = self.state.overlay.table_iter(table)?;
        while let Some((id, op)) = iter.next_entry()? {
            rows.remove(&id);
            match op.into_owned() {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                    if keep(&row) =>
                {
                    rows.insert(id, row);
                }
                _ => {}
            }
        }
        Ok(rows.into_iter().collect())
    }
}
