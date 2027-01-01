//! The recent-change table (ADR-0017, single horizon): the last commit timestamp per row and
//! per primary key, written and read inside the commit section only, so commit validation does
//! not depend on any authority.

use rizzdb_core::FxMap;
use std::collections::VecDeque;

use rizzdb_core::{IndexId, Key, RowId, TableId, Timestamp};

use crate::catalog::CommittedTableId;

/// Items a commit prunes at least per call (ADR-0019); a commit that records more prunes up to
/// twice what it records ([`ConflictTable::prune_budget`]).
pub(crate) const PRUNE_BATCH: usize = 1_024;

/// Which unique ordered index space a recorded key belongs to (including a table's primary-key
/// ordered index, ADR-0090), or its symmetric key-existence conflict spaces
/// (`IndexFreed`/`IndexRef`; ADR-0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum KeySpace {
    /// A unique ordered index's tuple prefixes (taken or freed).
    Index(IndexId),
    /// A commit that freed (deleted or modified away from) a unique ordered index tuple.
    IndexFreed(IndexId),
    /// A commit that asserted existence of (referenced) a unique ordered index tuple.
    IndexRef(IndexId),
}

/// One recorded change, kept in `by_ts` for pruning.
#[derive(Debug)]
enum Entry {
    Row(CommittedTableId, RowId),
    Key((CommittedTableId, KeySpace), Key),
    /// Table-level conflict horizon installed by a direct-run `bulk_load` (docs/internals/storage-and-wal.md).
    BulkLoad(CommittedTableId),
}

/// Maximum exact FK `key_refs` retained per `(CommittedTableId, IndexId)` in one
/// `ChunkedCommitConflict` before promoting that parent index to conservative index-level
/// tracking (`ref_indexes`).
const MAX_CHUNKED_KEY_REFS_PER_INDEX: usize = 4_096;

/// Compact conflict summary recorded for one chunked transaction (`ADR-0081`).
#[derive(Debug)]
pub(crate) struct ChunkedCommitConflict {
    pub commit_ts: Timestamp,
    /// Per-table roaring bitmap of modified `RowId.sequence` values (`<= u32::MAX`).
    pub rows: FxMap<CommittedTableId, roaring::RoaringBitmap>,
    /// Tables with any modified `RowId.sequence > u32::MAX` (conservative row-conflict fallback).
    pub overflow_tables: rizzdb_core::FxSet<CommittedTableId>,
    /// Tables where primary keys or unique-index tuples were touched (conservative key-conflict
    /// filter; false positives are safe under FCW).
    pub key_tables: rizzdb_core::FxSet<CommittedTableId>,
    /// Exact referenced parent keys per `(parent_table, parent_index)` asserted by foreign-key
    /// child writes in this chunked commit (`ADR-0017`, `ADR-0090`), up to
    /// [`MAX_CHUNKED_KEY_REFS_PER_INDEX`] per index.
    pub key_refs: FxMap<(CommittedTableId, IndexId), rizzdb_core::FxSet<Key>>,
    /// Parent `(table, index)` pairs whose `key_refs` exceeded [`MAX_CHUNKED_KEY_REFS_PER_INDEX`]
    /// (conservative index-level FK conflict fallback; false positives are safe under FCW).
    pub ref_indexes: rizzdb_core::FxSet<(CommittedTableId, IndexId)>,
    /// Approximate heap bytes for O(1) `ConflictTable::heap_bytes` accounting.
    pub approx_bytes: usize,
}

impl ChunkedCommitConflict {
    pub(crate) fn new(commit_ts: Timestamp) -> Self {
        Self {
            commit_ts,
            rows: FxMap::new(),
            overflow_tables: rizzdb_core::FxSet::new(),
            key_tables: rizzdb_core::FxSet::new(),
            key_refs: FxMap::new(),
            ref_indexes: rizzdb_core::FxSet::new(),
            approx_bytes: 0,
        }
    }

    pub(crate) fn note_row(&mut self, table: CommittedTableId, row: RowId) {
        if let Ok(seq) = u32::try_from(row.sequence) {
            self.rows.entry(table).or_default().insert(seq);
        } else {
            self.overflow_tables.insert(table);
        }
    }

    pub(crate) fn note_key_table(&mut self, table: CommittedTableId) {
        self.key_tables.insert(table);
    }

    pub(crate) fn note_key_ref(&mut self, table: CommittedTableId, index: IndexId, key: Key) {
        let pair = (table, index);
        if self.ref_indexes.contains(&pair) {
            return;
        }
        let set = self.key_refs.entry(pair).or_default();
        set.insert(key);
        if set.len() > MAX_CHUNKED_KEY_REFS_PER_INDEX {
            self.key_refs.remove(&pair);
            self.ref_indexes.insert(pair);
        }
    }

    pub(crate) fn references_index_key(
        &self,
        table: CommittedTableId,
        index: IndexId,
        key: &Key,
    ) -> bool {
        let pair = (table, index);
        self.ref_indexes.contains(&pair)
            || self
                .key_refs
                .get(&pair)
                .is_some_and(|keys| keys.contains(key))
    }

    pub(crate) fn references_table(&self, table: CommittedTableId) -> bool {
        self.ref_indexes.iter().any(|(t, _)| *t == table)
            || self.key_refs.keys().any(|(t, _)| *t == table)
    }

    pub(crate) fn finalize_bytes(&mut self) {
        let mut bytes = std::mem::size_of::<Self>()
            + self.rows.len() * 64
            + self.overflow_tables.len() * 16
            + self.key_tables.len() * 16
            + self.ref_indexes.len() * 24
            + self.key_refs.len() * 64;
        for bm in self.rows.values() {
            bytes = bytes.saturating_add(bm.serialized_size());
        }
        for set in self.key_refs.values() {
            bytes = bytes.saturating_add(set.len() * (std::mem::size_of::<Key>() + 8));
            for k in set {
                bytes = bytes.saturating_add(shared_key_heap(k));
            }
        }
        self.approx_bytes = bytes;
    }

    fn contains_row(&self, table: CommittedTableId, row: RowId) -> bool {
        if self.overflow_tables.contains(&table) {
            return true;
        }
        let Some(bm) = self.rows.get(&table) else {
            return false;
        };
        u32::try_from(row.sequence)
            .ok()
            .is_some_and(|s| bm.contains(s))
    }
}

/// Last commit timestamp per row and per key since the conflict horizon. Owned by the commit
/// section (inside the commit mutex), so it has no lock of its own.
#[derive(Debug, Default)]
pub(crate) struct ConflictTable {
    /// Last `commit_ts` per row.
    rows: FxMap<(CommittedTableId, RowId), Timestamp>,
    /// Last `commit_ts` per encoded primary key (and per unique-index tuple), per table and
    /// key space (looked up by reference; a recorded key shares the commit's allocation,
    /// docs/internals/storage-and-wal.md).
    keys: FxMap<(CommittedTableId, KeySpace), FxMap<Key, Timestamp>>,
    /// Live entries across all inner `keys` maps (`O(1)` heap accounting).
    key_entries: usize,
    /// Shared `Arc<[u8]>` heap payload bytes of non-inline keys across `keys`.
    key_payload_bytes: usize,
    /// Last direct-run `bulk_load` timestamp per table (docs/internals/storage-and-wal.md): any transaction with
    /// `read_ts < load_ts` writing to that table aborts with `WriteConflict`.
    bulk_loaded: FxMap<CommittedTableId, Timestamp>,
    /// Highest `commit_ts` at which any commit asserted an FK `key_ref` against a table
    /// (`O(1)` check for `DROP TABLE` / `TRUNCATE` / table rewrite vs concurrent child insert;
    /// `ADR-0017`).
    last_index_ref_ts: FxMap<CommittedTableId, Timestamp>,
    /// Compact conflict summaries of chunked commits, in commit order (`ADR-0081`).
    chunked: VecDeque<ChunkedCommitConflict>,
    /// Approximate heap bytes across `chunked`.
    chunked_bytes: usize,
    /// Recorded entries in commit order, for pruning.
    by_ts: VecDeque<(Timestamp, Vec<Entry>)>,
    /// Entries recorded and not yet pruned: `record` adds what it pushed, `prune` subtracts
    /// what it removed.
    owed: usize,
    /// **Test only:** prunes that stopped at their budget with prunable entries left.
    #[cfg(feature = "testing")]
    stopped: u64,
}

#[inline]
fn shared_key_heap(key: &Key) -> usize {
    let n = key.as_bytes().len();
    if n > Key::INLINE { 16 + n } else { 0 }
}

impl ConflictTable {
    fn insert_key(&mut self, space: (CommittedTableId, KeySpace), key: Key, commit_ts: Timestamp) {
        let extra = shared_key_heap(&key);
        if self
            .keys
            .entry(space)
            .or_default()
            .insert(key, commit_ts)
            .is_none()
        {
            self.key_entries += 1;
            self.key_payload_bytes += extra;
        }
    }

    /// O(1) resident heap estimate of the recent-change table (`ADR-0014`, `ADR-0017`).
    pub fn heap_bytes(&self) -> usize {
        let row_slot = std::mem::size_of::<((CommittedTableId, RowId), Timestamp)>() + 8;
        let key_slot = std::mem::size_of::<(Key, Timestamp)>() + 8;
        let table_slot = std::mem::size_of::<(CommittedTableId, Timestamp)>() + 8;
        let bucket_slot = std::mem::size_of::<(Timestamp, Vec<Entry>)>();
        self.rows.len() * row_slot
            + self.keys.len() * 64
            + self.key_entries * key_slot
            + self.key_payload_bytes
            + self.bulk_loaded.len() * table_slot
            + self.last_index_ref_ts.len() * table_slot
            + self.chunked_bytes
            + self.by_ts.len() * bucket_slot
            + self.owed * std::mem::size_of::<Entry>()
    }

    /// Records one commit: each written row and every unique-index tuple (including a table's
    /// primary-key index) a write took or freed. Commits are recorded in order.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn record(
        &mut self,
        commit_ts: Timestamp,
        writes: impl IntoIterator<Item = (CommittedTableId, RowId)>,
        tuples: impl IntoIterator<Item = (CommittedTableId, IndexId, Key)>,
    ) {
        self.record_with_refs(commit_ts, writes, tuples, [], []);
    }

    /// Records one commit together with its taken/freed unique-index tuples (including primary
    /// keys) and cross-table key-existence references (`ADR-0017`, `ADR-0090`). Commits are
    /// recorded in order.
    pub fn record_with_refs(
        &mut self,
        commit_ts: Timestamp,
        writes: impl IntoIterator<Item = (CommittedTableId, RowId)>,
        taken_tuples: impl IntoIterator<Item = (CommittedTableId, IndexId, Key)>,
        freed_tuples: impl IntoIterator<Item = (CommittedTableId, IndexId, Key)>,
        key_refs: impl IntoIterator<Item = (CommittedTableId, IndexId, Key)>,
    ) {
        debug_assert!(
            self.by_ts.back().is_none_or(|(ts, _)| *ts < commit_ts),
            "commits are recorded in order"
        );
        let mut entries = Vec::new();
        for (table, row) in writes {
            self.rows.insert((table, row), commit_ts);
            entries.push(Entry::Row(table, row));
        }
        for (table, index, key) in taken_tuples {
            let space = (table, KeySpace::Index(index));
            self.insert_key(space, key.clone(), commit_ts);
            entries.push(Entry::Key(space, key));
        }
        for (table, index, key) in freed_tuples {
            let space = (table, KeySpace::Index(index));
            self.insert_key(space, key.clone(), commit_ts);
            entries.push(Entry::Key(space, key.clone()));
            let freed_space = (table, KeySpace::IndexFreed(index));
            self.insert_key(freed_space, key.clone(), commit_ts);
            entries.push(Entry::Key(freed_space, key));
        }
        for (table, index, key) in key_refs {
            let space = (table, KeySpace::IndexRef(index));
            self.insert_key(space, key.clone(), commit_ts);
            self.last_index_ref_ts.insert(table, commit_ts);
            entries.push(Entry::Key(space, key));
        }
        if !entries.is_empty() {
            self.owed += entries.len();
            self.by_ts.push_back((commit_ts, entries));
        }
    }

    /// Records a direct-run `bulk_load` on `table` at `load_ts` (docs/internals/storage-and-wal.md) so any concurrent
    /// transaction with `read_ts < load_ts` that writes to `table` conflicts under FCW.
    pub fn record_bulk_load(&mut self, table: CommittedTableId, load_ts: Timestamp) {
        debug_assert!(
            self.by_ts.back().is_none_or(|(ts, _)| *ts < load_ts),
            "commits and bulk loads are recorded in order"
        );
        self.bulk_loaded.insert(table, load_ts);
        self.owed += 1;
        self.by_ts
            .push_back((load_ts, vec![Entry::BulkLoad(table)]));
    }

    /// Records a compact conflict summary for one chunked commit (`ADR-0081`), O(1) under the
    /// commit lock.
    pub fn record_chunked(&mut self, mut summary: ChunkedCommitConflict) {
        debug_assert!(
            self.chunked
                .back()
                .is_none_or(|c| c.commit_ts < summary.commit_ts),
            "chunked commits are recorded in order"
        );
        if summary.approx_bytes == 0 {
            summary.finalize_bytes();
        }
        self.chunked_bytes = self.chunked_bytes.saturating_add(summary.approx_bytes);
        self.chunked.push_back(summary);
    }

    /// Validates a chunked transaction's compact conflict summary against all commits after
    /// `read_ts` in `O(concurrent commits)` time (`ADR-0081`).
    pub fn find_chunked_conflict(
        &self,
        summary: &ChunkedCommitConflict,
        read_ts: Timestamp,
    ) -> Option<(TableId, rizzdb_core::ConflictTarget)> {
        for &t in summary
            .rows
            .keys()
            .chain(&summary.overflow_tables)
            .chain(&summary.key_tables)
        {
            if self.table_bulk_loaded_after(t, read_ts) {
                return Some((t.raw(), rizzdb_core::ConflictTarget::Row(RowId::new(0))));
            }
        }
        // Row- and key-level conflicts against small commits after `read_ts`, scanning only the
        // `by_ts` suffix (`O(concurrent commits)` instead of `O(retained history)`).
        // Newly inserted `RowId`s are unique and never appear in `by_ts`, so `summary.contains_row`
        // matches only rewritten (updated/deleted) rows.
        for (_, entries) in self.by_ts.iter().rev().take_while(|(ts, _)| *ts > read_ts) {
            for entry in entries {
                match entry {
                    Entry::Row(t, row) => {
                        if summary.contains_row(*t, *row) {
                            return Some((t.raw(), rizzdb_core::ConflictTarget::Row(*row)));
                        }
                    }
                    Entry::Key((t, space), k) => {
                        if summary.key_tables.contains(t) {
                            return Some((t.raw(), rizzdb_core::ConflictTarget::Key(k.clone())));
                        }
                        if let KeySpace::IndexFreed(idx) = space
                            && (summary.ref_indexes.contains(&(*t, *idx))
                                || summary
                                    .key_refs
                                    .get(&(*t, *idx))
                                    .is_some_and(|ks| ks.contains(k)))
                        {
                            return Some((t.raw(), rizzdb_core::ConflictTarget::Key(k.clone())));
                        }
                    }
                    Entry::BulkLoad(_) => {}
                }
            }
        }
        // Conflicts against earlier chunked commits after `read_ts`.
        for earlier in self
            .chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
        {
            for (&t, bm) in &summary.rows {
                if earlier.overflow_tables.contains(&t) {
                    return Some((t.raw(), rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
                if let Some(ebm) = earlier.rows.get(&t)
                    && !bm.is_disjoint(ebm)
                {
                    let seq = bm.iter().find(|s| ebm.contains(*s)).unwrap_or(0);
                    return Some((
                        t.raw(),
                        rizzdb_core::ConflictTarget::Row(RowId::new(u64::from(seq))),
                    ));
                }
            }
            for &t in &summary.overflow_tables {
                if earlier.overflow_tables.contains(&t) || earlier.rows.contains_key(&t) {
                    return Some((t.raw(), rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
            }
            for &t in &summary.key_tables {
                if earlier.key_tables.contains(&t) || earlier.references_table(t) {
                    return Some((t.raw(), rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
            }
            for &(t, _) in summary.ref_indexes.iter().chain(summary.key_refs.keys()) {
                if earlier.key_tables.contains(&t) {
                    return Some((t.raw(), rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
            }
        }
        None
    }

    fn chunked_row_changed_after(
        &self,
        table: CommittedTableId,
        row: RowId,
        read_ts: Timestamp,
    ) -> bool {
        self.chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
            .any(|c| c.contains_row(table, row))
    }

    fn chunked_key_changed_after(&self, table: CommittedTableId, read_ts: Timestamp) -> bool {
        self.chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
            .any(|c| c.key_tables.contains(&table))
    }

    fn chunked_index_referenced_after(
        &self,
        table: CommittedTableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
            .any(|c| c.references_index_key(table, index, key))
    }

    /// Whether `table` had a direct-run `bulk_load` after `read_ts`.
    pub fn table_bulk_loaded_after(&self, table: CommittedTableId, read_ts: Timestamp) -> bool {
        self.bulk_loaded.get(&table).is_some_and(|ts| *ts > read_ts)
    }

    /// Whether any commit asserted an FK `key_ref` (ordinary, overflow, or chunked) against
    /// `table` after `read_ts` (`O(1)` for non-chunked commits; used by `DROP TABLE`, `TRUNCATE`,
    /// and table rewrites; `ADR-0017`).
    pub fn any_index_referenced_after(&self, table: CommittedTableId, read_ts: Timestamp) -> bool {
        self.last_index_ref_ts
            .get(&table)
            .is_some_and(|ts| *ts > read_ts)
            || self
                .chunked
                .iter()
                .rev()
                .take_while(|c| c.commit_ts > read_ts)
                .any(|c| c.references_table(table))
    }

    /// The entries [`ConflictTable::record_with_refs`] pushes for a commit of `writes` writes,
    /// `taken` taken unique tuples, `freed` freed unique tuples, and `key_refs` key references.
    pub fn entries_of(writes: usize, taken: usize, freed: usize, key_refs: usize) -> usize {
        writes
            .saturating_add(taken)
            .saturating_add(freed.saturating_mul(2))
            .saturating_add(key_refs)
    }

    /// The prune budget of a commit that records `recorded` entries
    /// ([`ConflictTable::entries_of`]): `max(batch, 2 × recorded)`. Twice what a commit
    /// records keeps the table bounded behind the horizon at any commit size (bulk loads and
    /// unique-index tuples included) and drains a backlog over the following commits, while a
    /// commit's prune stays proportional to its own size.
    pub fn prune_budget(batch: usize, recorded: usize) -> usize {
        batch.max(recorded.saturating_mul(2))
    }

    /// Whether row `row` changed after `read_ts` (an update or delete of it conflicts). A
    /// missing entry means no change after the horizon, and every transaction that can still
    /// commit has `read_ts` at or above it.
    pub fn row_changed_after(
        &self,
        table: CommittedTableId,
        row: RowId,
        read_ts: Timestamp,
    ) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.rows.get(&(table, row)).is_some_and(|ts| *ts > read_ts)
            || self.chunked_row_changed_after(table, row, read_ts)
    }

    /// Whether any row holding tuple `key` (an encoded prefix) of unique index `index` took or
    /// freed it after `read_ts` (a write taking it conflicts).
    pub fn index_changed_after(
        &self,
        table: CommittedTableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.space_changed_after((table, KeySpace::Index(index)), key, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
    }

    /// Whether unique-index tuple `key` was freed (deleted or updated away from) or `table`
    /// bulk-loaded after `read_ts`.
    pub fn index_freed_after(
        &self,
        table: CommittedTableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.space_changed_after((table, KeySpace::IndexFreed(index)), key, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
    }

    /// Whether *any* tuple of unique index `(table, index)` was freed (or `table` bulk-loaded or
    /// chunked-key-modified) after `read_ts` — conservative check for overflowed `key_refs`.
    pub fn any_index_freed_after(
        &self,
        table: CommittedTableId,
        index: IndexId,
        read_ts: Timestamp,
    ) -> bool {
        if self.table_bulk_loaded_after(table, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
        {
            return true;
        }
        self.by_ts
            .iter()
            .rev()
            .take_while(|(ts, _)| *ts > read_ts)
            .any(|(_, entries)| {
                entries.iter().any(|e| {
                    matches!(
                        e,
                        Entry::Key((t, KeySpace::IndexFreed(idx)), _)
                            if *t == table && *idx == index
                    )
                })
            })
    }

    /// Whether any commit asserted existence of unique-index tuple `key` after `read_ts`.
    pub fn index_referenced_after(
        &self,
        table: CommittedTableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.space_changed_after((table, KeySpace::IndexRef(index)), key, read_ts)
            || self.chunked_index_referenced_after(table, index, key, read_ts)
    }

    fn space_changed_after(
        &self,
        space: (CommittedTableId, KeySpace),
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.keys
            .get(&space)
            .and_then(|keys| keys.get(key))
            .is_some_and(|ts| *ts > read_ts)
    }

    /// Removes at most `max` entries recorded at or below `horizon`, oldest first; a row or key
    /// entry is removed only if it still holds that timestamp (a newer write stays). Returns the
    /// number of entries popped.
    ///
    /// Only the commit section prunes (ADR-0017 amendment 6; asserted in debug builds).
    pub fn prune(&mut self, horizon: Timestamp, max: usize) -> usize {
        debug_assert!(
            rizzdb_sync::locks::in_commit_section(),
            "the recent-change table is pruned only inside the commit section"
        );
        while let Some(front) = self.chunked.front() {
            if front.commit_ts > horizon {
                break;
            }
            if let Some(removed) = self.chunked.pop_front() {
                self.chunked_bytes = self.chunked_bytes.saturating_sub(removed.approx_bytes);
            }
        }
        let mut popped = 0;
        while popped < max {
            let Some((ts, entries)) = self.by_ts.front_mut() else {
                break;
            };
            let ts = *ts;
            if ts > horizon {
                break;
            }
            while popped < max {
                let Some(entry) = entries.pop() else {
                    break;
                };
                popped += 1;
                match entry {
                    Entry::Row(t, r) => {
                        if self.rows.get(&(t, r)) == Some(&ts) {
                            self.rows.remove(&(t, r));
                        }
                    }
                    Entry::Key(space, k) => {
                        if let Some(keys) = self.keys.get_mut(&space)
                            && keys.get(&k) == Some(&ts)
                        {
                            let extra = shared_key_heap(&k);
                            if keys.remove(&k).is_some() {
                                self.key_entries -= 1;
                                self.key_payload_bytes -= extra;
                            }
                            if keys.is_empty() {
                                self.keys.remove(&space);
                            }
                        }
                        if matches!(space.1, KeySpace::IndexRef(_))
                            && self.last_index_ref_ts.get(&space.0) == Some(&ts)
                        {
                            self.last_index_ref_ts.remove(&space.0);
                        }
                    }
                    Entry::BulkLoad(t) => {
                        if self.bulk_loaded.get(&t) == Some(&ts) {
                            self.bulk_loaded.remove(&t);
                        }
                    }
                }
            }
            if entries.is_empty() {
                self.by_ts.pop_front();
            }
        }
        self.owed -= popped;
        if popped > 0 {
            if self.rows.is_empty() && self.rows.capacity() > PRUNE_BATCH {
                self.rows.shrink_to(PRUNE_BATCH);
            }
            if self.by_ts.is_empty() && self.by_ts.capacity() > 64 {
                self.by_ts.shrink_to(64);
            }
        }
        #[cfg(feature = "testing")]
        if popped >= max && self.by_ts.front().is_some_and(|(ts, _)| *ts <= horizon) {
            self.stopped += 1;
        }
        popped
    }

    /// Number of rows and keys recorded (tests).
    #[cfg(feature = "testing")]
    pub fn len(&self) -> (usize, usize) {
        (self.rows.len(), self.keys.values().map(FxMap::len).sum())
    }

    /// Prunes that stopped at their budget with prunable entries left (tests).
    #[cfg(feature = "testing")]
    pub fn stopped_prunes(&self) -> u64 {
        self.stopped
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::{DataType, Value};

    const T: CommittedTableId = CommittedTableId::ZERO;
    const PK: IndexId = IndexId::ZERO;

    fn ct(n: u32) -> CommittedTableId {
        CommittedTableId::assert_committed(TableId::new(n))
    }

    fn key(n: i64) -> Key {
        Key::encode_typed(&[DataType::Int64], &[Value::Int64(n)]).expect("an Int64 key")
    }

    fn r(i: u64) -> RowId {
        RowId::new(i)
    }

    fn ts(t: u64) -> Timestamp {
        Timestamp::new(t)
    }

    #[test]
    fn rows_and_keys_conflict_only_after_read_ts() {
        let mut c = ConflictTable::default();
        let k = key(7);
        c.record(ts(3), [(T, r(0))], [(T, PK, k.clone())]);
        assert!(c.row_changed_after(T, r(0), ts(2)));
        assert!(!c.row_changed_after(T, r(0), ts(3)));
        assert!(c.index_changed_after(T, PK, &k, ts(2)));
        assert!(!c.index_changed_after(T, PK, &k, ts(3)));
        assert!(!c.index_changed_after(ct(1), PK, &k, ts(0)));
        assert!(!c.row_changed_after(T, r(1), ts(0)));
    }

    /// Unique-index tuples are their own key space (distinct from the primary-key index and from
    /// other indexes) and prune like keys.
    #[test]
    fn index_tuples_are_a_key_space_of_their_own() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let (i, j) = (IndexId::new(1), IndexId::new(2));
        let k = key(7);
        c.record(ts(3), [], [(T, i, k.clone())]);
        assert!(c.index_changed_after(T, i, &k, ts(2)));
        assert!(!c.index_changed_after(T, i, &k, ts(3)));
        assert!(!c.index_changed_after(T, j, &k, ts(0)));
        assert!(!c.index_changed_after(ct(1), i, &k, ts(0)));
        assert!(!c.index_changed_after(T, PK, &k, ts(0)), "not the PK index");
        assert_eq!(c.len(), (0, 1));
        assert_eq!(c.prune(ts(3), PRUNE_BATCH), 1);
        assert_eq!(c.len(), (0, 0));
    }

    /// Pruning removes an entry only if no newer write replaced it.
    #[test]
    fn prune_keeps_newer_writes() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let k = key(1);
        c.record(ts(2), [(T, r(0))], [(T, PK, k.clone())]);
        c.record(ts(4), [(T, r(0))], [(T, PK, k.clone())]);
        assert_eq!(c.prune(ts(3), PRUNE_BATCH), 2);
        assert!(c.row_changed_after(T, r(0), ts(3)), "the write at 4 stays");
        assert!(c.index_changed_after(T, PK, &k, ts(3)));
        assert_eq!(c.prune(ts(4), PRUNE_BATCH), 2);
        assert_eq!(c.len(), (0, 0));
    }

    /// At most `max` entries per call, resuming inside a commit's entries.
    #[test]
    fn prune_is_bounded() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let keys: Vec<Key> = (0..5).map(key).collect();
        c.record(
            ts(2),
            (0..5).map(|i| (T, r(i))),
            (0..5).map(|i| (T, PK, keys[i as usize].clone())),
        );
        assert_eq!(c.prune(ts(2), 3), 3);
        assert_eq!(c.prune(ts(2), 3), 3);
        assert_eq!(c.prune(ts(2), 100), 4);
        assert_eq!(c.len(), (0, 0));
        assert_eq!(c.prune(ts(9), 100), 0);
    }

    /// A bulk load (commits far above `PRUNE_BATCH / 2` writes) with the horizon trailing one
    /// commit behind keeps the table at about two commits' entries; a backlog left behind
    /// drains a batch per call.
    #[test]
    fn bulk_load_stays_bounded() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let per_commit: u64 = 2_000;
        let recorded = ConflictTable::entries_of(2_000, 2_000, 0, 0);
        for i in 0..10u64 {
            c.prune(ts(i), ConflictTable::prune_budget(PRUNE_BATCH, recorded));
            c.record(
                ts(i + 1),
                (0..per_commit).map(|j| (T, r(i * per_commit + j))),
                (0..per_commit).map(|j| {
                    let n = i * per_commit + j;
                    (T, PK, key(n.cast_signed()))
                }),
            );
            let (rows, keys) = c.len();
            assert!(rows <= 4_000 && keys <= 4_000, "{rows} {keys}");
        }
        assert_eq!(
            c.prune(ts(10), ConflictTable::prune_budget(PRUNE_BATCH, 0)),
            PRUNE_BATCH
        );
        while c.prune(ts(10), PRUNE_BATCH) > 0 {}
        assert_eq!(c.len(), (0, 0));
        assert_eq!(c.owed, 0);
    }

    /// `entries_of` counts what `record` pushes, so the budget follows every entry a commit adds.
    #[test]
    fn entries_of_counts_what_record_pushes() {
        let mut c = ConflictTable::default();
        let i = IndexId::new(1);
        c.record(
            ts(2),
            (0..3).map(|n| (T, r(n))),
            (0i64..3)
                .map(|n| (T, PK, key(n)))
                .chain((0i64..5).map(|n| (T, i, key(n)))),
        );
        assert_eq!(c.owed, ConflictTable::entries_of(3, 8, 0, 0));
        assert_eq!(ConflictTable::entries_of(3, 8, 0, 0), 11);
        assert_eq!(ConflictTable::prune_budget(4, 11), 22);
        assert_eq!(ConflictTable::prune_budget(PRUNE_BATCH, 11), PRUNE_BATCH);
    }

    #[test]
    fn direct_bulk_load_horizon_and_prune() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let other = ct(2);
        let idx = IndexId::new(1);
        c.record_bulk_load(T, ts(5));
        assert!(c.table_bulk_loaded_after(T, ts(4)));
        assert!(!c.table_bulk_loaded_after(T, ts(5)));
        assert!(!c.table_bulk_loaded_after(other, ts(0)));
        assert!(c.row_changed_after(T, r(0), ts(4)));
        assert!(c.index_changed_after(T, PK, &key(1), ts(4)));
        assert!(c.index_changed_after(T, idx, &key(1), ts(4)));
        assert!(!c.row_changed_after(T, r(0), ts(5)));
        assert!(!c.index_changed_after(T, PK, &key(1), ts(5)));
        assert!(!c.index_changed_after(T, idx, &key(1), ts(5)));

        // Pruning up to ts(4) keeps the ts(5) bulk-load horizon.
        assert_eq!(c.prune(ts(4), 10), 0);
        assert!(c.table_bulk_loaded_after(T, ts(4)));

        // Pruning up to ts(5) removes it cleanly.
        assert_eq!(c.prune(ts(5), 10), 1);
        assert!(!c.table_bulk_loaded_after(T, ts(0)));
    }

    #[test]
    fn symmetric_key_refs_and_freed_spaces_conflict_and_prune() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let parent = ct(1);
        let child = ct(2);
        let idx = IndexId::new(7);

        c.record_with_refs(
            ts(3),
            [(child, r(0))],
            [(child, PK, key(100))],
            [],
            [(parent, PK, key(1)), (parent, idx, key(10))],
        );
        assert_eq!(c.owed, ConflictTable::entries_of(1, 1, 0, 2));
        assert!(c.index_referenced_after(parent, PK, &key(1), ts(2)));
        assert!(!c.index_referenced_after(parent, PK, &key(1), ts(3)));
        assert!(!c.index_referenced_after(parent, PK, &key(2), ts(0)));
        assert!(c.index_referenced_after(parent, idx, &key(10), ts(2)));
        assert!(!c.index_referenced_after(parent, idx, &key(10), ts(3)));
        assert!(c.any_index_referenced_after(parent, ts(2)));
        assert!(!c.any_index_referenced_after(parent, ts(3)));
        assert!(!c.any_index_referenced_after(child, ts(0)));

        c.record_with_refs(
            ts(5),
            [(parent, r(1))],
            [],
            [(parent, PK, key(2)), (parent, idx, key(20))],
            [],
        );
        assert!(c.index_freed_after(parent, PK, &key(2), ts(4)));
        assert!(!c.index_freed_after(parent, PK, &key(2), ts(5)));
        assert!(!c.index_freed_after(parent, PK, &key(1), ts(0)));
        assert!(c.index_freed_after(parent, idx, &key(20), ts(4)));
        assert!(!c.index_freed_after(parent, idx, &key(20), ts(5)));

        // Taking PK(3) does NOT mark IndexFreed.
        c.record_with_refs(ts(6), [(parent, r(2))], [(parent, PK, key(3))], [], []);
        assert!(c.index_changed_after(parent, PK, &key(3), ts(5)));
        assert!(!c.index_freed_after(parent, PK, &key(3), ts(0)));

        while c.prune(ts(6), 100) > 0 {}
        assert_eq!(c.len(), (0, 0));
        assert_eq!(c.owed, 0);
        assert_eq!(c.key_entries, 0);
        assert_eq!(c.key_payload_bytes, 0);
        assert!(c.last_index_ref_ts.is_empty());
        assert!(!c.any_index_referenced_after(parent, ts(0)));
    }

    #[test]
    fn chunked_key_refs_exact_overflow_and_symmetric_conflicts() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let parent = ct(1);
        let other_parent = ct(2);
        let child = ct(3);
        let uniq_idx = IndexId::new(5);

        // 1. Exact chunked key_refs detected by `index_referenced_after` only for the referenced key.
        let mut ch_child = ChunkedCommitConflict::new(ts(3));
        ch_child.note_row(child, r(1));
        ch_child.note_key_table(child);
        ch_child.note_key_ref(parent, PK, key(10));
        ch_child.note_key_ref(parent, uniq_idx, key(20));
        c.record_chunked(ch_child);

        assert!(c.index_referenced_after(parent, PK, &key(10), ts(2)));
        assert!(!c.index_referenced_after(parent, PK, &key(10), ts(3)));
        assert!(!c.index_referenced_after(parent, PK, &key(11), ts(2)));
        assert!(c.index_referenced_after(parent, uniq_idx, &key(20), ts(2)));
        assert!(!c.index_referenced_after(other_parent, PK, &key(10), ts(2)));
        assert!(c.any_index_referenced_after(parent, ts(2)));
        assert!(!c.any_index_referenced_after(parent, ts(3)));

        // 2. Chunked parent delete vs earlier chunked child reference conflicts via `find_chunked_conflict`.
        let mut ch_parent = ChunkedCommitConflict::new(Timestamp::ZERO);
        ch_parent.note_row(parent, r(0));
        ch_parent.note_key_table(parent);
        assert!(c.find_chunked_conflict(&ch_parent, ts(2)).is_some());
        assert!(c.find_chunked_conflict(&ch_parent, ts(3)).is_none());

        // 3. Overflowing > MAX_CHUNKED_KEY_REFS_PER_INDEX promotes to index-level `ref_indexes`.
        let mut ch_many = ChunkedCommitConflict::new(ts(5));
        for i in 0..=(MAX_CHUNKED_KEY_REFS_PER_INDEX as i64) {
            ch_many.note_key_ref(other_parent, PK, key(i));
        }
        assert!(ch_many.key_refs.is_empty());
        assert!(ch_many.ref_indexes.contains(&(other_parent, PK)));
        c.record_chunked(ch_many);
        assert!(c.index_referenced_after(other_parent, PK, &key(999_999), ts(4)));
        assert!(!c.index_referenced_after(other_parent, uniq_idx, &key(999_999), ts(4)));
        assert!(c.any_index_referenced_after(other_parent, ts(4)));

        // 4. Chunked child vs earlier chunked parent delete conflicts symmetrically.
        let mut ch_parent_committed = ChunkedCommitConflict::new(ts(6));
        ch_parent_committed.note_row(parent, r(9));
        ch_parent_committed.note_key_table(parent);
        c.record_chunked(ch_parent_committed);

        let mut ch_child2 = ChunkedCommitConflict::new(Timestamp::ZERO);
        ch_child2.note_row(child, r(2));
        ch_child2.note_key_ref(parent, PK, key(42));
        assert!(c.find_chunked_conflict(&ch_child2, ts(5)).is_some());
        assert!(c.find_chunked_conflict(&ch_child2, ts(6)).is_none());

        // Pruning past ts(6) clears all chunked summaries and accounts chunked_bytes back to 0.
        c.prune(ts(6), PRUNE_BATCH);
        assert!(c.chunked.is_empty());
        assert_eq!(c.chunked_bytes, 0);
        assert!(!c.any_index_referenced_after(parent, ts(0)));
        assert!(!c.any_index_referenced_after(other_parent, ts(0)));
    }
}
