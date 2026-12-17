//! The commit section's write path: `impl ApplySink`.

use rizzdb_core::{Error, Result, TableDef, Timestamp};
use rizzdb_log::manifest::IndexTreeState;
use rizzdb_lsm::{KeyLogWriter, Levels, Tree};

use crate::authority::Applied;
use crate::table::ApplySink;
use rizzdb_sync::locks::LockClass;
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, MemWriter, SchemaSnapshot, std_lock};

impl ApplySink for LsmAuthority {
    fn sequence_allocated(&self) -> bool {
        self.next_sequence.load(Ordering::Relaxed) != 0
    }

    /// Marks the index's entries complete (created so, or recovered `Ready`): its
    /// state becomes `Backfilled` (persisted by the next install or checkpoint).
    fn index_backfilled(&self, index: rizzdb_core::IndexId) {
        if let Some(st) = std_lock(&self.index_states).get_mut(&index) {
            *st = IndexTreeState::Backfilled;
        }
    }

    /// Detaches the index's tree from the table: no key log in the active memtable
    /// from now on (frozen ones keep theirs until flushed; their entries leave with the
    /// tree), no tree in the next `Version`, and none in the next manifest edit, which lists
    /// only attached indexes. Its runs retire once no root holds them.
    fn index_dropped(&self, index: rizzdb_core::IndexId, ts: Timestamp) {
        let _ = ts;
        let tree = Tree::Index(index);
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        if std_lock(&self.index_states).remove(&index).is_none() {
            return;
        }
        w.logs.retain(|(t, _)| *t != tree);
        let mem = Self::mem_root(&w);
        let added = mem.bytes;
        let added_keys = mem.key_bytes;
        let mut new_meta = 0usize;
        let old = self
            .publisher
            .publish_mem_and_version(&self.locks, mem, |v| {
                let next = v.clone().retain_trees(|t| t != tree);
                new_meta = next.metadata_bytes();
                next
            });
        drop(w);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        self.env
            .counters
            .key_log_delta(added_keys, old.mem.key_bytes);
        self.env
            .counters
            .metadata_delta(new_meta, old.version.metadata_bytes());
        drop(old);
        std_lock(&self.corrupt).remove(&tree);
        std_lock(&self.compaction).remove(&tree);
        std_lock(&self.complete).remove(&index);
    }

    fn index_is_backfilled(&self, index: rizzdb_core::IndexId) -> bool {
        std_lock(&self.index_states).get(&index) == Some(&IndexTreeState::Backfilled)
    }

    /// Separate from the tree's `Backfilled` state, set in the commit section with snapshot floor
    /// `since` (`F` during online unique build, or `Timestamp::ZERO` when already exact at `T0`).
    fn set_index_complete_at(&self, index: rizzdb_core::IndexId, since: Timestamp) {
        // Never for an index the table no longer holds.
        let states = std_lock(&self.index_states);
        if states.contains_key(&index) {
            std_lock(&self.complete).insert(index, since);
        }
    }

    fn index_complete_since(&self, index: rizzdb_core::IndexId) -> Option<Timestamp> {
        std_lock(&self.complete).get(&index).copied()
    }

    /// ADR-0029 decision 1: the index's tree joins the table. A tree the version
    /// has already (opened from the manifest entry) is kept, with its state; else an empty
    /// one is added (`Building`) with a key log in the active memtable, published in one
    /// root. Later commits write its entries (`apply`); the next install or checkpoint lists
    /// it in the entry.
    fn supports_ordered_indexes(&self) -> bool {
        true
    }

    fn index_added(
        &self,
        def: &rizzdb_core::IndexDef,
        table: &TableDef,
        ts: Timestamp,
    ) -> Result<()> {
        let _ = (table, ts);
        if !def.is_ordered() {
            return Err(Error::Unsupported {
                message: format!("index {:?} is not an ordered index", def.name),
            });
        }
        let tree = Tree::Index(def.id);
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        std_lock(&self.index_states)
            .entry(def.id)
            .or_insert(IndexTreeState::Building);
        if w.logs.iter().all(|(t, _)| *t != tree) {
            w.logs.push((
                tree,
                KeyLogWriter::new(self.chunk_entries, self.chunk_entries),
            ));
            w.logs[1..].sort_by_key(|(t, _)| *t);
        }
        let mem = Self::mem_root(&w);
        let added = mem.bytes;
        let added_keys = mem.key_bytes;
        let id = self.def.id;
        let mut new_meta = 0usize;
        let old = self
            .publisher
            .publish_mem_and_version(&self.locks, mem, |v| {
                let next = if v.get(tree).is_some() {
                    v.clone()
                } else {
                    v.with_tree(Levels::empty(tree, id))
                };
                new_meta = next.metadata_bytes();
                next
            });
        drop(w);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        self.env
            .counters
            .key_log_delta(added_keys, old.mem.key_bytes);
        self.env
            .counters
            .metadata_delta(new_meta, old.version.metadata_bytes());
        drop(old);
        Ok(())
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(feature = "testing")]
    fn advance_sequence(&self, min_next: u64) {
        self.next_sequence.fetch_max(min_next, Ordering::Relaxed);
    }

    fn supports_updates(&self) -> bool {
        true
    }

    /// The corrupt-tree fast fail (review 13b-11): once a tree of this table met corrupt data,
    /// commits that write the table fail with that `StorageCorrupted` (its memtables could
    /// never be flushed into the tree). The write stall itself is the engine's
    /// (`crate::storage`), beside this check in `Txn::prepare`.
    fn admit_write(&self) -> Result<()> {
        match self.corruption() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
        self.apply_chunk(commit_ts, mutations, true);
    }

    fn applied_through(&self) -> Timestamp {
        Timestamp::new(self.applied.load(Ordering::Acquire))
    }

    /// Updates the table's definition from `ts` on (inside the commit section; replay). A
    /// shape change of the memtable's columns (`ADD`) freezes a non-empty active memtable with
    /// the old schema and starts a new generation with the new types.
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        let next = std::sync::Arc::new(SchemaSnapshot::new(def, ts));
        let mut guard = self.locks.lock(&self.writer, LockClass::Authority);
        self.write_gen.fetch_add(1, Ordering::SeqCst);
        self.row_cache.clear();
        let w: &mut MemWriter = &mut guard;
        let old = self.schema();
        let new_types = old.mem_schema.types() != next.mem_schema.types();
        if new_types && !w.is_empty() {
            // At the DDL's own timestamp (P7): the table's last commit may lie below it.
            self.freeze_locked(w, ts);
        }
        // The atomic first: `storage_view` reads it without the mutex (code review of item 4,
        // finding 4).
        self.schema_changed_at.store(ts.get(), Ordering::Release);
        *std_lock(&self.schema) = next;
        if new_types {
            *w = self.fresh_writer(&w.trees());
            self.publish_mem(Self::mem_root(w), None);
        }
        self.write_gen.fetch_add(1, Ordering::SeqCst);
    }
}

impl LsmAuthority {
    /// Applies one batch of mutations for `commit_ts`. When `is_final` is `false` (an
    /// intermediate batch of a chunked commit, `ADR-0081`), any memtable freeze is marked
    /// `spill_only` so flushing it writes L0 runs without advancing the durable manifest
    /// `replay_from`, and `self.applied` is not advanced until the final batch.
    pub(crate) fn apply_chunk(
        &self,
        commit_ts: Timestamp,
        mutations: &[Applied<'_>],
        is_final: bool,
    ) {
        if mutations.is_empty() && is_final {
            let mut w = self.locks.lock(&self.writer, LockClass::Authority);
            self.write_gen.fetch_add(1, Ordering::SeqCst);
            if !w.is_empty() && self.load().uninstalled > 0 {
                self.freeze_locked_with(&mut w, commit_ts, false);
            }
            self.applied.store(commit_ts.get(), Ordering::Release);
            self.write_gen.fetch_add(1, Ordering::SeqCst);
            return;
        }
        debug_assert!(
            !mutations.is_empty(),
            "an apply carries the table's mutations"
        );
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        // Mark write in progress (odd gen) with SeqCst before checking whether the row cache
        // has any live or in-flight entries (Dekker handshake with `RowCache::insert_if_clean`).
        self.write_gen.fetch_add(1, Ordering::SeqCst);
        let cache_active = self.row_cache.has_entries_for_writer();
        debug_assert!(
            commit_ts.get() >= self.applied.load(Ordering::Relaxed),
            "commits apply in order"
        );
        let mut retained = None;
        for a in mutations {
            let m = a.mutation;
            debug_assert_eq!(m.table, self.def.id, "mutation of another table");
            let seq = m.row_id.sequence;
            let next_seq = seq.saturating_add(1);
            self.next_sequence.fetch_max(next_seq, Ordering::Relaxed);
            self.committed_next.fetch_max(next_seq, Ordering::Relaxed);
            let prev = a.prev.map_or(0, |p| u64::from(p.len));
            // The after-image (a put's row or a patch's resolved image); an update or
            // a patch writes no key-tree entry (its key is unchanged).
            debug_assert!(
                a.row.is_some() || matches!(m.op, rizzdb_log::MutationOp::Delete),
                "engine bug: {:?} without its after-image",
                m.row_id
            );
            match a.row {
                Some(row) => {
                    w.rows.append(m.row_id, commit_ts, Some(row.values()));
                    if let Some(key_enc) = self.def.key_of(row) {
                        if a.prev.is_none() {
                            if cache_active {
                                self.row_cache.update_if_present(
                                    key_enc.as_bytes(),
                                    commit_ts,
                                    Some((m.row_id, row.clone())),
                                );
                            }
                            let key: std::sync::Arc<[u8]> = key_enc.as_bytes().into();
                            w.keys().append(key, commit_ts, Some(seq));
                        } else if cache_active {
                            self.row_cache.update_if_present(
                                key_enc.as_bytes(),
                                commit_ts,
                                Some((m.row_id, row.clone())),
                            );
                        }
                    }
                    let new = rizzdb_log::codec::row_len(row) as u64;
                    self.live_bytes.fetch_add(new, Ordering::Relaxed);
                }
                None => {
                    w.rows.append(m.row_id, commit_ts, None);
                    debug_assert!(a.prev.is_some(), "a delete supersedes a live row");
                    if let Some(p) = a.prev
                        && let Some(key) = p.key
                    {
                        if cache_active {
                            self.row_cache
                                .update_if_present(key.as_bytes(), commit_ts, None);
                        }
                        w.keys().append(key.as_bytes().into(), commit_ts, None);
                    }
                }
            }
            // ADR-0029 decision 5: the index entries, a tombstone of the old one and
            // a put of the new; a delta of an index the table does not hold is skipped.
            for d in a.index {
                let tree = Tree::Index(d.index);
                if let Some((_, log)) = w.logs.iter_mut().find(|(t, _)| *t == tree) {
                    if let Some(old) = &d.old {
                        log.append(old.as_bytes().into(), commit_ts, None);
                    }
                    if let Some(new) = &d.new {
                        log.append(new.as_bytes().into(), commit_ts, Some(seq));
                    }
                }
            }
            if a.prev.is_some() {
                self.live_bytes.fetch_sub(prev, Ordering::Relaxed);
                retained
                    .get_or_insert_with(|| self.locks.lock(&self.retained, LockClass::Authority))
                    .push(commit_ts, prev);
            }
        }
        drop(retained);
        w.first_ts.get_or_insert(commit_ts);
        if w.first_wal.is_none() {
            // Once per memtable: the WAL-retention rule's position (this commit's record is
            // appended already).
            w.first_wal = Some(self.env.wal_position());
        }
        let mem = Self::mem_root(&w);
        if mem.bytes >= self.config.memtable_bytes() {
            // One large transaction lands in one memtable; intermediate chunked freezes are
            // spill-only so manifest `replay_from` advances only on the final chunk (`ADR-0081`).
            self.freeze_locked_with(&mut w, commit_ts, !is_final);
        } else {
            self.publish_mem(mem, None);
        }
        if is_final {
            self.applied.store(commit_ts.get(), Ordering::Release);
        }
        // Mark write complete (even gen) before releasing the writer lock.
        self.write_gen.fetch_add(1, Ordering::SeqCst);
        drop(w);
    }
}
