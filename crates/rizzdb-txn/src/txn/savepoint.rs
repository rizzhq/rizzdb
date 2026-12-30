//! Transaction savepoints and incremental undo rollback (split out of `txn/mod.rs`).

use rizzdb_core::{Key, RowId, TableId, TxnId};

use super::{SavepointMark, Txn, UndoEntry, write};

/// Opaque handle to a [`Txn`] savepoint ($O(1)$ creation and release, $O(\Delta)$ rollback).
#[derive(Debug)]
pub struct TxnSavepoint {
    txn_id: TxnId,
    generation: u64,
    depth: usize,
}

impl<'e> Txn<'e> {
    /// Captures an $O(1)$ savepoint mark in the transaction's incremental undo log so a failing
    /// statement or `ROLLBACK TO SAVEPOINT` can unwind only the mutations performed since the
    /// savepoint. Marks the transaction snapshot as used immediately so a subsequent lock-wait
    /// conflict cannot replace the transaction state even after `RELEASE SAVEPOINT`.
    pub fn savepoint(&mut self) -> TxnSavepoint {
        self.mark_snapshot_used();
        let depth = self.state.savepoints.len();
        let generation = self.state.next_savepoint_gen;
        self.state.next_savepoint_gen += 1;
        let (spilled_write_runs, spilled_key_runs) = self
            .state
            .overlay
            .spilled_ref()
            .map_or((0, 0), |s| (s.write_run_count(), s.key_run_count()));
        // Maintain the monotonic prefix invariant: a savepoint is pinned only if every outer
        // savepoint is also pinned and no uncommitted writes/keys currently sit in memory.
        let parent_pinned = self
            .state
            .savepoints
            .last()
            .is_none_or(|m| m.pinned_to_spill);
        let pinned_to_spill =
            parent_pinned && self.state.overlay.mem_is_empty() && self.state.own_keys.is_empty();
        self.state.savepoints.push(SavepointMark {
            generation,
            undo_len: self.state.undo.len(),
            undo_bytes: self.state.undo_bytes,
            index_undo_len: self.state.indexes.undo_len(),
            writes_bytes: self.state.writes_bytes,
            total_write_bytes: self.state.total_write_bytes,
            spilled_write_runs,
            spilled_key_runs,
            pinned_to_spill,
            blobs: self.staged_blob_mark(),
        });
        TxnSavepoint {
            txn_id: self.txn_id,
            generation,
            depth,
        }
    }

    /// Releases `sp` and any inner savepoints established after it, keeping their writes in the
    /// active transaction and discarding undo history once no savepoints remain open.
    pub fn release_savepoint(&mut self, sp: TxnSavepoint) {
        if sp.txn_id == self.txn_id
            && self
                .state
                .savepoints
                .get(sp.depth)
                .is_some_and(|m| m.generation == sp.generation)
        {
            self.state.savepoints.truncate(sp.depth);
            if let Some(spilled) = self.state.overlay.spilled_mut() {
                let (min_w, min_k) = self
                    .state
                    .savepoints
                    .last()
                    .map_or((0, 0), |m| (m.spilled_write_runs, m.spilled_key_runs));
                spilled.compact_above(min_w, min_k);
            }
            if self.state.savepoints.is_empty() {
                self.clear_undo();
            } else if self.state.undo_bytes > rizzdb_log::wal::MAX_RECORD {
                self.compact_top_undo();
            }
        }
    }

    /// Restores the transaction's uncommitted write state to a previously captured [`TxnSavepoint`]
    /// in $O(\Delta)$ time proportional only to mutations since the savepoint.
    pub fn rollback_to(&mut self, sp: TxnSavepoint) {
        assert!(
            sp.txn_id == self.txn_id
                && self
                    .state
                    .savepoints
                    .get(sp.depth)
                    .is_some_and(|m| m.generation == sp.generation),
            "engine bug: rollback_to called with an invalid, foreign, or already-released savepoint"
        );
        let mark = self.state.savepoints[sp.depth];
        self.state.savepoints.truncate(sp.depth);
        while self.state.undo.len() > mark.undo_len {
            match self.state.undo.pop().expect("len > undo_len") {
                UndoEntry::Write { table, id, prev } => {
                    if !mark.pinned_to_spill {
                        match prev {
                            Some(op) => {
                                self.state.overlay.insert_mem(table, id, op);
                            }
                            None => {
                                self.state.overlay.remove_mem(table, id);
                            }
                        }
                    }
                }
                UndoEntry::OwnKey { table, key, prev } => {
                    if !mark.pinned_to_spill {
                        match prev {
                            Some(val) => {
                                self.state
                                    .own_keys
                                    .entry(table)
                                    .or_default()
                                    .insert(key, val);
                            }
                            None => {
                                if let Some(keys) = self.state.own_keys.get_mut(&table) {
                                    keys.remove(&key);
                                    if keys.is_empty() {
                                        self.state.own_keys.remove(&table);
                                    }
                                }
                            }
                        }
                    }
                }
                UndoEntry::KeyRefAdded(entry) => {
                    let key_id = (entry.0, entry.1);
                    if self.state.key_refs.remove(&entry) {
                        self.state.key_refs_bytes = self
                            .state
                            .key_refs_bytes
                            .saturating_sub(Self::key_ref_entry_bytes(&entry.2));
                        if let Some(cnt) = self.state.key_ref_counts.get_mut(&key_id) {
                            *cnt = cnt.saturating_sub(1);
                        }
                    }
                }
                UndoEntry::Ddl(ddl_mark) => {
                    self.rollback_ddl_to(ddl_mark);
                }
            }
        }
        if mark.pinned_to_spill {
            self.state.overlay.clear_mem();
            self.state.own_keys.clear();
            if let Some(spilled) = self.state.overlay.spilled_mut() {
                spilled.truncate_to(mark.spilled_write_runs, mark.spilled_key_runs);
            }
            self.state.overlay.clear_spilled_if_empty();
        }
        self.clear_delete_preimages();
        self.state.undo_bytes = mark.undo_bytes;
        self.state.writes_bytes = mark.writes_bytes;
        self.state.total_write_bytes = mark.total_write_bytes;
        self.rollback_staged_blobs(mark.blobs);
        self.state.indexes.rollback_to(mark.index_undo_len);
        if self.state.savepoints.is_empty() {
            self.clear_undo();
        }
        if self.state.overlay.is_empty()
            && self.state.key_refs.is_empty()
            && self.state.indexes.approx_bytes() == 0
            && !self.has_staged_ddl()
        {
            self.state.write_mem_guard.clear();
            self.state.spill_consumer = None;
        } else {
            let post_heap = self.current_tracked_write_heap() as u64;
            let cur = self.state.write_mem_guard.bytes();
            if post_heap < cur {
                self.state.write_mem_guard.shrink(cur - post_heap);
            }
        }
    }

    fn clear_undo(&mut self) {
        self.state.undo.clear();
        self.state.undo_bytes = 0;
        self.state.indexes.clear_undo();
        if self.state.undo.capacity() > 4096 {
            self.state.undo.shrink_to(4096);
        }
    }

    /// Compacts the topmost savepoint's undo tail (`self.state.undo[top.undo_len..]`), keeping only the
    /// earliest pre-image per `(table, id)` and `(table, key)` so repeated overwrites under a
    /// long-lived savepoint stay bounded in memory.
    pub(crate) fn compact_top_undo(&mut self) {
        let Some(&top) = self.state.savepoints.last() else {
            return;
        };
        let tail = self.state.undo.split_off(top.undo_len);
        let mut seen_writes: rizzdb_core::FxSet<(TableId, RowId)> = rizzdb_core::FxSet::new();
        let mut seen_keys: rizzdb_core::FxSet<(TableId, Key)> = rizzdb_core::FxSet::new();
        let mut tail_bytes = 0usize;
        for entry in tail {
            match entry {
                UndoEntry::Write { table, id, prev } => {
                    if seen_writes.insert((table, id)) {
                        if prev.is_none() && !self.state.overlay.mem_contains(table, id) {
                            continue;
                        }
                        if let Some(op) = &prev {
                            tail_bytes =
                                tail_bytes.saturating_add(write::estimate_write_op_bytes(op));
                        }
                        self.state.undo.push(UndoEntry::Write { table, id, prev });
                    }
                }
                UndoEntry::OwnKey { table, key, prev } => {
                    if seen_keys.insert((table, key.clone())) {
                        if prev.is_none()
                            && !self
                                .state
                                .own_keys
                                .get(&table)
                                .is_some_and(|keys| keys.contains_key(&key))
                        {
                            continue;
                        }
                        self.state.undo.push(UndoEntry::OwnKey { table, key, prev });
                    }
                }
                UndoEntry::KeyRefAdded(key_ref) => {
                    tail_bytes = tail_bytes.saturating_add(Self::key_ref_entry_bytes(&key_ref.2));
                    self.state.undo.push(UndoEntry::KeyRefAdded(key_ref));
                }
                UndoEntry::Ddl(ddl_mark) => {
                    self.state.undo.push(UndoEntry::Ddl(ddl_mark));
                }
            }
        }
        self.state.undo_bytes = top.undo_bytes.saturating_add(tail_bytes);
        self.state.indexes.compact_undo_from(top.index_undo_len);
    }
}
