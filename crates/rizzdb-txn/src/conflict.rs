//! The recent-change table (ADR-0017, single horizon): the last commit timestamp per row and
//! per primary key, written and read inside the commit section only, so commit validation does
//! not depend on any authority.

use std::collections::{HashMap, VecDeque};

use rizzdb_core::{IndexId, Key, RowId, TableId, Timestamp};

/// Items a commit prunes at least per call (ADR-0019); a commit that records more prunes up to
/// twice what it records ([`ConflictTable::prune_budget`]).
pub(crate) const PRUNE_BATCH: usize = 1_024;

/// Which keys of a table a recorded key belongs to: the primary key, a unique ordered index's
/// tuple prefixes (ADR-0029 decision 4), or their symmetric key-existence conflict spaces
/// (`PrimaryFreed`/`PrimaryRef`, `IndexFreed`/`IndexRef`; ADR-0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum KeySpace {
    /// Any write (insert/update/delete) on the encoded primary key.
    Primary,
    /// A commit that freed (deleted) a primary key.
    PrimaryFreed,
    /// A commit that asserted existence of (referenced) a primary key.
    PrimaryRef,
    /// A unique ordered index's tuple prefixes (taken or freed).
    Index(IndexId),
    /// A commit that freed (deleted or modified away from) a unique ordered index tuple.
    IndexFreed(IndexId),
    /// A commit that asserted existence of (referenced) a unique ordered index tuple.
    IndexRef(IndexId),
}

/// Which unique key space a cross-table existence dependency (`Txn::key_refs`) targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum KeyRefSpace {
    Primary,
    Index(IndexId),
}

/// One recorded change, kept in `by_ts` for pruning.
#[derive(Debug)]
enum Entry {
    Row(TableId, RowId),
    Key((TableId, KeySpace), Key),
    /// Table-level conflict horizon installed by a direct-run `bulk_load` (ADR-0051).
    BulkLoad(TableId),
}

/// Compact conflict summary recorded for one chunked transaction (`ADR-0081`).
#[derive(Debug)]
pub(crate) struct ChunkedCommitConflict {
    pub commit_ts: Timestamp,
    /// Per-table roaring bitmap of modified `RowId.sequence` values (`<= u32::MAX`).
    pub rows: HashMap<TableId, roaring::RoaringBitmap>,
    /// Tables with any modified `RowId.sequence > u32::MAX` (conservative row-conflict fallback).
    pub overflow_tables: std::collections::HashSet<TableId>,
    /// Tables where primary keys or unique-index tuples were touched (conservative key-conflict
    /// filter; false positives are safe under FCW).
    pub key_tables: std::collections::HashSet<TableId>,
    /// Approximate heap bytes for O(1) `ConflictTable::heap_bytes` accounting.
    pub approx_bytes: usize,
}

impl ChunkedCommitConflict {
    pub(crate) fn new(commit_ts: Timestamp) -> Self {
        Self {
            commit_ts,
            rows: HashMap::new(),
            overflow_tables: std::collections::HashSet::new(),
            key_tables: std::collections::HashSet::new(),
            approx_bytes: 0,
        }
    }

    pub(crate) fn note_row(&mut self, table: TableId, row: RowId) {
        if let Ok(seq) = u32::try_from(row.sequence) {
            self.rows.entry(table).or_default().insert(seq);
        } else {
            self.overflow_tables.insert(table);
        }
    }

    pub(crate) fn note_key_table(&mut self, table: TableId) {
        self.key_tables.insert(table);
    }

    pub(crate) fn finalize_bytes(&mut self) {
        let mut bytes = std::mem::size_of::<Self>()
            + self.rows.len() * 64
            + self.overflow_tables.len() * 16
            + self.key_tables.len() * 16;
        for bm in self.rows.values() {
            bytes = bytes.saturating_add(bm.serialized_size());
        }
        self.approx_bytes = bytes;
    }

    fn contains_row(&self, table: TableId, row: RowId) -> bool {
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
    rows: HashMap<(TableId, RowId), Timestamp>,
    /// Last `commit_ts` per encoded primary key (and per unique-index tuple), per table and
    /// key space (looked up by reference; a recorded key shares the commit's allocation,
    /// ADR-0025).
    keys: HashMap<(TableId, KeySpace), HashMap<Key, Timestamp>>,
    /// Live entries across all inner `keys` maps (`O(1)` heap accounting).
    key_entries: usize,
    /// Shared `Arc<[u8]>` heap payload bytes of non-inline keys across `keys`.
    key_payload_bytes: usize,
    /// Last direct-run `bulk_load` timestamp per table (ADR-0051): any transaction with
    /// `read_ts < load_ts` writing to that table aborts with `WriteConflict`.
    bulk_loaded: HashMap<TableId, Timestamp>,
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
    fn insert_key(&mut self, space: (TableId, KeySpace), key: Key, commit_ts: Timestamp) {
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
        let row_slot = std::mem::size_of::<((TableId, RowId), Timestamp)>() + 8;
        let key_slot = std::mem::size_of::<(Key, Timestamp)>() + 8;
        let bulk_slot = std::mem::size_of::<(TableId, Timestamp)>() + 8;
        let bucket_slot = std::mem::size_of::<(Timestamp, Vec<Entry>)>();
        self.rows.len() * row_slot
            + self.keys.len() * 64
            + self.key_entries * key_slot
            + self.key_payload_bytes
            + self.bulk_loaded.len() * bulk_slot
            + self.chunked_bytes
            + self.by_ts.len() * bucket_slot
            + self.owed * std::mem::size_of::<Entry>()
    }

    /// Records one commit: for each write, the row and the primary key it held if the table has
    /// one (for a put the new row's key, for a delete the key of the row deleted), and every
    /// unique-index tuple a write took or freed. Commits are recorded in order.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn record(
        &mut self,
        commit_ts: Timestamp,
        writes: impl IntoIterator<Item = (TableId, RowId, Option<Key>)>,
        tuples: impl IntoIterator<Item = (TableId, IndexId, Key)>,
    ) {
        self.record_with_refs(commit_ts, writes, [], tuples, [], []);
    }

    /// Records one commit together with its freed primary keys, freed unique-index tuples, and
    /// cross-table key-existence references (`ADR-0017`). Commits are recorded in order.
    pub fn record_with_refs(
        &mut self,
        commit_ts: Timestamp,
        writes: impl IntoIterator<Item = (TableId, RowId, Option<Key>)>,
        freed_pks: impl IntoIterator<Item = (TableId, Key)>,
        taken_tuples: impl IntoIterator<Item = (TableId, IndexId, Key)>,
        freed_tuples: impl IntoIterator<Item = (TableId, IndexId, Key)>,
        key_refs: impl IntoIterator<Item = (TableId, KeyRefSpace, Key)>,
    ) {
        debug_assert!(
            self.by_ts.back().is_none_or(|(ts, _)| *ts < commit_ts),
            "commits are recorded in order"
        );
        let mut entries = Vec::new();
        for (table, row, key) in writes {
            self.rows.insert((table, row), commit_ts);
            entries.push(Entry::Row(table, row));
            if let Some(key) = key {
                let space = (table, KeySpace::Primary);
                self.insert_key(space, key.clone(), commit_ts);
                entries.push(Entry::Key(space, key));
            }
        }
        for (table, key) in freed_pks {
            let space = (table, KeySpace::PrimaryFreed);
            self.insert_key(space, key.clone(), commit_ts);
            entries.push(Entry::Key(space, key));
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
        for (table, ref_space, key) in key_refs {
            let space = match ref_space {
                KeyRefSpace::Primary => (table, KeySpace::PrimaryRef),
                KeyRefSpace::Index(index) => (table, KeySpace::IndexRef(index)),
            };
            self.insert_key(space, key.clone(), commit_ts);
            entries.push(Entry::Key(space, key));
        }
        if !entries.is_empty() {
            self.owed += entries.len();
            self.by_ts.push_back((commit_ts, entries));
        }
    }

    /// Records a direct-run `bulk_load` on `table` at `load_ts` (ADR-0051) so any concurrent
    /// transaction with `read_ts < load_ts` that writes to `table` conflicts under FCW.
    pub fn record_bulk_load(&mut self, table: TableId, load_ts: Timestamp) {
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
                return Some((t, rizzdb_core::ConflictTarget::Row(RowId::new(0))));
            }
        }
        // Row-level conflicts against small commits after `read_ts`.
        // Newly inserted `RowId`s are unique and never appear in `self.rows`, so
        // `summary.contains_row` matches only rewritten (updated/deleted) rows.
        for (&(t, row), &ts) in &self.rows {
            if ts > read_ts && summary.contains_row(t, row) {
                return Some((t, rizzdb_core::ConflictTarget::Row(row)));
            }
        }
        // Key-level conflicts against small commits after `read_ts` on tables where the chunked
        // transaction touched primary or unique-index keys.
        for (&(t, space), map) in &self.keys {
            if !summary.key_tables.contains(&t) {
                continue;
            }
            let _ = space;
            for (k, &ts) in map {
                if ts > read_ts {
                    return Some((t, rizzdb_core::ConflictTarget::Key(k.clone())));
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
                    return Some((t, rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
                if let Some(ebm) = earlier.rows.get(&t)
                    && !bm.is_disjoint(ebm)
                {
                    let seq = bm.iter().find(|s| ebm.contains(*s)).unwrap_or(0);
                    return Some((
                        t,
                        rizzdb_core::ConflictTarget::Row(RowId::new(u64::from(seq))),
                    ));
                }
            }
            for &t in &summary.overflow_tables {
                if earlier.overflow_tables.contains(&t) || earlier.rows.contains_key(&t) {
                    return Some((t, rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
            }
            for &t in &summary.key_tables {
                if earlier.key_tables.contains(&t) {
                    return Some((t, rizzdb_core::ConflictTarget::Row(RowId::new(0))));
                }
            }
        }
        None
    }

    fn chunked_row_changed_after(&self, table: TableId, row: RowId, read_ts: Timestamp) -> bool {
        self.chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
            .any(|c| c.contains_row(table, row))
    }

    fn chunked_key_changed_after(&self, table: TableId, read_ts: Timestamp) -> bool {
        self.chunked
            .iter()
            .rev()
            .take_while(|c| c.commit_ts > read_ts)
            .any(|c| c.key_tables.contains(&table))
    }

    /// Whether `table` had a direct-run `bulk_load` after `read_ts`.
    pub fn table_bulk_loaded_after(&self, table: TableId, read_ts: Timestamp) -> bool {
        self.bulk_loaded.get(&table).is_some_and(|ts| *ts > read_ts)
    }

    /// The entries [`ConflictTable::record_with_refs`] pushes for a commit of `writes` writes,
    /// `tuples` unique-index tuple entries, and `extra_key_entries` freed/ref key entries.
    pub fn entries_of(writes: usize, tuples: usize, extra_key_entries: usize) -> usize {
        writes
            .saturating_mul(2)
            .saturating_add(tuples)
            .saturating_add(extra_key_entries)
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
    pub fn row_changed_after(&self, table: TableId, row: RowId, read_ts: Timestamp) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.rows.get(&(table, row)).is_some_and(|ts| *ts > read_ts)
            || self.chunked_row_changed_after(table, row, read_ts)
    }

    /// Whether any row holding `key` changed after `read_ts` (an insert of it conflicts).
    pub fn key_changed_after(&self, table: TableId, key: &Key, read_ts: Timestamp) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.space_changed_after((table, KeySpace::Primary), key, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
    }

    /// Whether primary key `key` was freed (deleted) or `table` bulk-loaded after `read_ts`.
    pub fn pk_freed_after(&self, table: TableId, key: &Key, read_ts: Timestamp) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.space_changed_after((table, KeySpace::PrimaryFreed), key, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
    }

    /// Whether any commit asserted existence of primary key `key` after `read_ts`.
    pub fn pk_referenced_after(&self, table: TableId, key: &Key, read_ts: Timestamp) -> bool {
        self.space_changed_after((table, KeySpace::PrimaryRef), key, read_ts)
    }

    /// Whether any row holding tuple `key` (an encoded prefix) of unique index `index` took or
    /// freed it after `read_ts` (a write taking it conflicts).
    pub fn index_changed_after(
        &self,
        table: TableId,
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
        table: TableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.table_bulk_loaded_after(table, read_ts)
            || self.space_changed_after((table, KeySpace::IndexFreed(index)), key, read_ts)
            || self.chunked_key_changed_after(table, read_ts)
    }

    /// Whether any commit asserted existence of unique-index tuple `key` after `read_ts`.
    pub fn index_referenced_after(
        &self,
        table: TableId,
        index: IndexId,
        key: &Key,
        read_ts: Timestamp,
    ) -> bool {
        self.space_changed_after((table, KeySpace::IndexRef(index)), key, read_ts)
    }

    fn space_changed_after(
        &self,
        space: (TableId, KeySpace),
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
        (self.rows.len(), self.keys.values().map(HashMap::len).sum())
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

    const T: TableId = TableId::ZERO;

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
        c.record(ts(3), [(T, r(0), Some(k.clone()))], []);
        assert!(c.row_changed_after(T, r(0), ts(2)));
        assert!(!c.row_changed_after(T, r(0), ts(3)));
        assert!(c.key_changed_after(T, &k, ts(2)));
        assert!(!c.key_changed_after(T, &k, ts(3)));
        assert!(!c.key_changed_after(TableId::new(1), &k, ts(0)));
        assert!(!c.row_changed_after(T, r(1), ts(0)));
    }

    /// Unique-index tuples are their own key space (not the primary key's, not another
    /// index's) and prune like keys.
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
        assert!(!c.index_changed_after(TableId::new(1), i, &k, ts(0)));
        assert!(!c.key_changed_after(T, &k, ts(0)), "not a primary key");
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
        c.record(ts(2), [(T, r(0), Some(k.clone()))], []);
        c.record(ts(4), [(T, r(0), Some(k.clone()))], []);
        assert_eq!(c.prune(ts(3), PRUNE_BATCH), 2);
        assert!(c.row_changed_after(T, r(0), ts(3)), "the write at 4 stays");
        assert!(c.key_changed_after(T, &k, ts(3)));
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
            (0..5).map(|i| (T, r(i), Some(keys[i as usize].clone()))),
            [],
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
        let recorded = ConflictTable::entries_of(2_000, 0, 0);
        for i in 0..10u64 {
            c.prune(ts(i), ConflictTable::prune_budget(PRUNE_BATCH, recorded));
            c.record(
                ts(i + 1),
                (0..per_commit).map(|j| {
                    let n = i * per_commit + j;
                    (T, r(n), Some(key(n.cast_signed())))
                }),
                [],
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

    /// `entries_of` counts what `record` pushes (a row and a key per write, one entry per
    /// taken or freed tuple), so the budget follows every entry a commit adds.
    #[test]
    fn entries_of_counts_what_record_pushes() {
        let mut c = ConflictTable::default();
        let i = IndexId::new(1);
        c.record(
            ts(2),
            (0..3).map(|n| (T, r(n), Some(key(n.cast_signed())))),
            (0..5).map(|n| (T, i, key(n))),
        );
        assert_eq!(c.owed, ConflictTable::entries_of(3, 5, 0));
        assert_eq!(ConflictTable::entries_of(3, 5, 0), 11);
        assert_eq!(ConflictTable::prune_budget(4, 11), 22);
        assert_eq!(ConflictTable::prune_budget(PRUNE_BATCH, 11), PRUNE_BATCH);
    }

    #[test]
    fn direct_bulk_load_horizon_and_prune() {
        let _section = rizzdb_sync::locks::enter_commit_section();
        let mut c = ConflictTable::default();
        let other = TableId::new(2);
        let idx = IndexId::new(1);
        c.record_bulk_load(T, ts(5));
        assert!(c.table_bulk_loaded_after(T, ts(4)));
        assert!(!c.table_bulk_loaded_after(T, ts(5)));
        assert!(!c.table_bulk_loaded_after(other, ts(0)));
        assert!(c.row_changed_after(T, r(0), ts(4)));
        assert!(c.key_changed_after(T, &key(1), ts(4)));
        assert!(c.index_changed_after(T, idx, &key(1), ts(4)));
        assert!(!c.row_changed_after(T, r(0), ts(5)));
        assert!(!c.key_changed_after(T, &key(1), ts(5)));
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
        let parent = TableId::new(1);
        let child = TableId::new(2);
        let idx = IndexId::new(7);

        c.record_with_refs(
            ts(3),
            [(child, r(0), Some(key(100)))],
            [],
            [],
            [],
            [
                (parent, KeyRefSpace::Primary, key(1)),
                (parent, KeyRefSpace::Index(idx), key(10)),
            ],
        );
        assert_eq!(c.owed, ConflictTable::entries_of(1, 0, 2));
        assert!(c.pk_referenced_after(parent, &key(1), ts(2)));
        assert!(!c.pk_referenced_after(parent, &key(1), ts(3)));
        assert!(!c.pk_referenced_after(parent, &key(2), ts(0)));
        assert!(c.index_referenced_after(parent, idx, &key(10), ts(2)));
        assert!(!c.index_referenced_after(parent, idx, &key(10), ts(3)));

        c.record_with_refs(
            ts(5),
            [(parent, r(1), Some(key(2)))],
            [(parent, key(2))],
            [],
            [(parent, idx, key(20))],
            [],
        );
        assert!(c.pk_freed_after(parent, &key(2), ts(4)));
        assert!(!c.pk_freed_after(parent, &key(2), ts(5)));
        assert!(!c.pk_freed_after(parent, &key(1), ts(0)));
        assert!(c.index_freed_after(parent, idx, &key(20), ts(4)));
        assert!(!c.index_freed_after(parent, idx, &key(20), ts(5)));

        // Non-delete update on PK(3) does NOT mark PrimaryFreed.
        c.record_with_refs(ts(6), [(parent, r(2), Some(key(3)))], [], [], [], []);
        assert!(c.key_changed_after(parent, &key(3), ts(5)));
        assert!(!c.pk_freed_after(parent, &key(3), ts(0)));

        while c.prune(ts(6), 100) > 0 {}
        assert_eq!(c.len(), (0, 0));
        assert_eq!(c.owed, 0);
        assert_eq!(c.key_entries, 0);
        assert_eq!(c.key_payload_bytes, 0);
    }
}
