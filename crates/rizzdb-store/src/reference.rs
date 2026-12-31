//! The reference authority (ADR-0013): the in-memory version map (version chains, key map,
//! `next_sequence`) behind one `RwLock` per table, serving as the reference oracle for table
//! storage.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;

use rizzdb_core::{
    ColumnId, Error, IndexColumn, IndexDef, IndexId, Key, KeyRange, Result, Row, RowId, TableDef,
    Timestamp, Value,
};
use rizzdb_log::{MutationOp, RowMutation};

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, FullStateDurability, IndexDelta,
    Prev, RetainedBatch, RetainedValues, TableComponent, assert_outside_commit_section,
    retained_cost, write_full_state,
};
use crate::chunked::{self, ChunkSource, KeysChunk, RowsChunk};
use crate::stats::{GcStats, PruneStep};
use crate::table::latest_rows;
use crate::table::{
    ApplySink, ChunkedRead, DurableComponent, Fetched, Gc, Projection, ReadCache, RowIdRange,
    ScanDir, ScanRequest, TableProbe, TableReader,
};
use rizzdb_sync::locks::{LockClass, LockStats, WORK_BOUND};
use rizzdb_sync::sync::{AtomicU64, Ordering, RwLock};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    commit_ts: Timestamp,
    /// `None` is a tombstone.
    row: Option<Row>,
}

#[derive(Debug)]
struct Versions {
    /// Coverage lower bound: the highest horizon pruned (or creation, or `visible_ts` after
    /// recovery).
    lower: Timestamp,
    /// Coverage upper bound: the last applied commit.
    applied_through: Timestamp,
    /// Version chains, strictly ascending `commit_ts` (a `VecDeque`, so GC drops a prefix
    /// without moving the kept versions).
    rows: BTreeMap<RowId, VecDeque<Version>>,
    /// Number of versions in `rows` (O(1) `version_count`).
    version_count: usize,
    /// Updates and deletes in commit order (the change list): the rows that can
    /// have a reclaimable version. Inserts create single-version chains, so a bulk load adds
    /// nothing. Empty after recovery.
    changes: VecDeque<Change>,
    /// `cum` of the last entry popped (prefix sums continue across pops).
    popped_cum: u64,
    /// Encoded bytes of the latest version of every live row.
    live_bytes: u64,
    /// The table's ordered indexes, including the primary-key index when keyed (ADR-0029,
    /// ADR-0090).
    indexes: BTreeMap<IndexId, RefIndex>,
}

/// One ordered index of the reference table: every entry key any version ever held (never
/// removed while the index lives: a read keeps an entry only if its row is visible and its
/// tuple still encodes to the entry's prefix, so stale entries are harmless).
#[derive(Debug)]
struct RefIndex {
    /// The table's definition when the index was added (slots and defaults of its columns).
    def: TableDef,
    keys: Vec<rizzdb_core::IndexKey>,
    predicate: Option<rizzdb_core::IndexExpr>,
    referenced_columns: Vec<ColumnId>,
    cols: Vec<IndexColumn>,
    entries: BTreeSet<Key>,
    /// Its `T0`: commits above it carry its deltas.
    created: Timestamp,
    /// Whether existing table versions have been backfilled into `entries`.
    backfilled: bool,
}

impl RefIndex {
    /// The tuple prefix row `row` holds, or `Ok(None)` when excluded by a partial predicate
    /// (caller must have resolved any out-of-row blobs on `self.referenced_columns`, or use
    /// [`Self::prefix_of_resolved`]).
    fn prefix_of(&self, row: &Row) -> Result<Option<Key>> {
        let values = row.values();
        let tuple = if values.len() == self.def.columns.len() {
            rizzdb_funcs::index_eval::eval_index_tuple(&self.keys, self.predicate.as_ref(), values)?
        } else {
            let conformed: Vec<Value> = (0..self.def.columns.len())
                .map(|i| row.slot(&self.def, ColumnId::new(i as u16)).clone())
                .collect();
            rizzdb_funcs::index_eval::eval_index_tuple(
                &self.keys,
                self.predicate.as_ref(),
                &conformed,
            )?
        };
        let Some(tuple) = tuple else {
            return Ok(None);
        };
        Key::encode_index_prefix(&self.cols, &tuple).map(Some)
    }

    /// Resolves any out-of-row blob slots in `self.referenced_columns` via `blobs` and encodes
    /// the tuple prefix row `row` holds, or `Ok(None)` when excluded by a partial predicate.
    fn prefix_of_resolved(
        &self,
        row: &Row,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<Option<Key>> {
        if let Some(b) = blobs {
            let mut budget = rizzdb_core::ReadBudget::default();
            let resolved = crate::blobs::resolve_row_slots_budgeted(
                row,
                &self.referenced_columns,
                b,
                &mut budget,
            )?;
            self.prefix_of(resolved.as_ref())
        } else {
            self.prefix_of(row)
        }
    }

    /// The entry row `row` holds as row `id`, or `Ok(None)` when excluded by a partial predicate.
    fn entry_of(&self, row: &Row, id: RowId) -> Result<Option<Key>> {
        let Some(prefix) = self.prefix_of(row)? else {
            return Ok(None);
        };
        let mut key = prefix.as_bytes().to_vec();
        key.extend_from_slice(&id.sequence.to_be_bytes());
        Ok(Some(Key::from_bytes(&key)))
    }
}

/// One update or delete of `row` at `commit_ts`; `cum` = the encoded sizes of every version
/// superseded so far (this one's predecessor included).
#[derive(Clone, Copy, Debug)]
struct Change {
    commit_ts: Timestamp,
    row: RowId,
    cum: u64,
}

/// Encoded size of a version (`row_len`; a tombstone is 0).
fn size(row: Option<&Row>) -> u64 {
    row.map_or(0, |r| rizzdb_log::codec::row_len(r) as u64)
}

/// The version of a chain visible at `ts` (a tombstone included), by binary search: chains
/// are strictly ascending in `commit_ts`, so a lookup costs O(log n), not the chain's length.
fn version_at(chain: &VecDeque<Version>, ts: Timestamp) -> Option<&Version> {
    chain
        .partition_point(|v| v.commit_ts <= ts)
        .checked_sub(1)
        .and_then(|i| chain.get(i))
}

/// The visible row of a chain at `ts`, `None` if absent or a tombstone.
fn visible_in(chain: &VecDeque<Version>, ts: Timestamp) -> Option<&Row> {
    version_at(chain, ts)?.row.as_ref()
}

/// A version's value in `column` (`default` for a row stored before the column's `ADD`),
/// `None` for a tombstone.
fn column_value<'a>(version: &'a Version, column: usize, default: &'a Value) -> Option<&'a Value> {
    version.row.as_ref().map(|r| r.get_or(column, default))
}

impl Versions {
    /// `cum` after the last change committed at or before `ts` (binary search).
    fn cum_at(&self, ts: Timestamp) -> u64 {
        let n = self.changes.partition_point(|c| c.commit_ts <= ts);
        n.checked_sub(1)
            .map_or(self.popped_cum, |i| self.changes[i].cum)
    }

    /// P0's per-row rule at `horizon` (ADR-0006): keeps the version visible at the horizon
    /// unless it is a tombstone, and everything newer; a chain that becomes empty is removed
    /// with its key-set entry. Idempotent. Removes at most `max` versions (the oldest first,
    /// so reads at or above `horizon` are unaffected by a partial step) and returns how many
    /// it removed and whether reclaimable versions remain (review finding 1: the hold is
    /// bounded by versions removed, not by the chain's length).
    fn prune_row(
        &mut self,
        def: &TableDef,
        row_id: RowId,
        horizon: Timestamp,
        max: usize,
        stats: &mut GcStats,
    ) -> (usize, bool) {
        let Some(chain) = self.rows.get_mut(&row_id) else {
            return (0, false); // reclaimed by an earlier entry of the same row
        };
        // The version visible at the horizon: binary search (chains are strictly ascending).
        let visible = chain
            .partition_point(|v| v.commit_ts <= horizon)
            .checked_sub(1);
        let mut reclaimable = visible.unwrap_or(0);
        if let Some(i) = visible
            && chain[i].row.is_none()
        {
            reclaimable = i + 1; // a tombstone visible at the horizon hides nothing
        }
        if reclaimable == 0 {
            return (0, false);
        }
        let n = reclaimable.min(max.max(1));
        // A tombstone can only be a chain's last version (a `RowId` is never reused after a
        // delete), so the first version is a row unless the chain is a lone tombstone: O(1).
        let key = chain
            .front()
            .and_then(|v| v.row.as_ref())
            .and_then(|r| def.key_of(r));
        stats.versions_removed += n;
        // A `VecDeque`: removing the prefix does not move the kept tail (review of items
        // 6b–10, finding 5).
        chain.drain(..n);
        self.version_count -= n;
        // A chain left with only its tombstone (a partial step) no longer holds the key for
        // any snapshot at or above the horizon, and the key could not be read from it later.
        let holds_key = chain.front().is_some_and(|v| v.row.is_some());
        if chain.is_empty() {
            self.rows.remove(&row_id);
            stats.rows_removed += 1;
        }
        if !holds_key
            && let Some(pk_id) = def.primary_key_index
            && let Some(key) = key
            && let Some(idx) = self.indexes.get_mut(&pk_id)
        {
            let mut entry = key.as_bytes().to_vec();
            entry.extend_from_slice(&row_id.sequence.to_be_bytes());
            idx.entries.remove(&Key::from_bytes(&entry));
        }
        (n, n < reclaimable)
    }

    /// Debug cross-check: the deltas of `a` for the attached indexes created before
    /// `commit_ts` are exactly those of the superseded live version and the after-image:
    /// `old` the live version's entry (`None` for an insert), `new` the after-image's (`None`
    /// for a delete), and no delta where the two are equal. Live commits and replay both apply
    /// here, so a replay that builds other deltas than the commit fails.
    fn check_index_deltas(
        &self,
        def: &TableDef,
        commit_ts: Timestamp,
        a: &Applied<'_>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) {
        let id = a.mutation.row_id;
        let live = self
            .rows
            .get(&id)
            .and_then(VecDeque::back)
            .and_then(|v| v.row.as_ref());
        let in_section = rizzdb_sync::locks::in_commit_section();
        let has_index_blob = |r: Option<&Row>, cols: &[ColumnId]| {
            r.is_some_and(|row| cols.iter().any(|c| row.blob_at(c.index()).is_some()))
        };
        let mut skipped: Vec<IndexId> = Vec::new();
        let expected: Vec<IndexDelta> = self
            .indexes
            .iter()
            .filter(|(_, idx)| idx.created < commit_ts)
            .filter_map(|(&index, idx)| {
                if in_section
                    && blobs.is_some()
                    && (has_index_blob(live, &idx.referenced_columns)
                        || has_index_blob(a.row, &idx.referenced_columns))
                {
                    skipped.push(index);
                    return None;
                }
                let old = live.and_then(|r| match blobs {
                    Some(b) => {
                        let mut budget = rizzdb_core::ReadBudget::default();
                        let resolved = crate::blobs::resolve_row_slots_budgeted(
                            r,
                            &idx.referenced_columns,
                            b,
                            &mut budget,
                        )
                        .expect("blob readable during ref index check");
                        idx.entry_of(resolved.as_ref(), id)
                            .expect("ref index eval succeeds")
                    }
                    None => idx.entry_of(r, id).expect("ref index eval succeeds"),
                });
                let new = a.row.and_then(|r| match blobs {
                    Some(b) => {
                        let mut budget = rizzdb_core::ReadBudget::default();
                        let resolved = crate::blobs::resolve_row_slots_budgeted(
                            r,
                            &idx.referenced_columns,
                            b,
                            &mut budget,
                        )
                        .expect("blob readable during ref index check");
                        idx.entry_of(resolved.as_ref(), id)
                            .expect("ref index eval succeeds")
                    }
                    None => idx.entry_of(r, id).expect("ref index eval succeeds"),
                });
                (old != new).then_some(IndexDelta { index, old, new })
            })
            .collect();
        let mut got: Vec<IndexDelta> = a
            .index
            .iter()
            .filter(|d| self.indexes.contains_key(&d.index) && !skipped.contains(&d.index))
            .cloned()
            .collect();
        // Compared as sets (both are in index-id order today).
        got.sort_by_key(|d| d.index);
        let mut expected = expected;
        expected.sort_by_key(|d| d.index);
        assert_eq!(
            got, expected,
            "engine bug: table {} {:?} at {commit_ts}: index deltas differ from the chain",
            def.id, id
        );
    }

    /// The row-level record rules the durable layer no longer checks at runtime (ADR-0017
    /// amendment 8; debug builds): a delete or update finds a live row, an update keeps the
    /// key, an inserted key has no live owner, and a patch finds a live row.
    fn check_record_rules(&self, def: &TableDef, a: &Applied<'_>) {
        let (m, prev) = (a.mutation, a.prev);
        let live = self
            .rows
            .get(&m.row_id)
            .and_then(VecDeque::back)
            .and_then(|v| v.row.as_ref());
        // The engine's bookkeeping of the superseded version (`Applied::prev`).
        let expected = live.map(|old| (size(Some(old)), def.key_of(old)));
        assert_eq!(
            prev.map(|p| (u64::from(p.len), p.key.cloned())),
            expected,
            "engine bug: table {} {:?}: Applied::prev differs from the chain",
            def.id,
            m.row_id
        );
        if matches!(m.op, MutationOp::Patch { .. }) {
            assert!(
                live.is_some(),
                "engine bug: table {} patch of {:?}, which is not live",
                def.id,
                m.row_id
            );
        }
        match (a.row, live) {
            (None, live) => assert!(
                live.is_some(),
                "engine bug: table {} delete of {:?}, which is not live",
                def.id,
                m.row_id
            ),
            (Some(row), Some(old)) => assert!(
                def.key_of(row) == def.key_of(old),
                "engine bug: table {} update of {:?} changes its key",
                def.id,
                m.row_id
            ),
            (Some(row), None) => {
                assert!(
                    !self.rows.contains_key(&m.row_id),
                    "engine bug: table {} insert of {:?}, which existed",
                    def.id,
                    m.row_id
                );
                if let (Some(pk_id), Some(key)) = (def.primary_key_index, def.key_of(row)) {
                    let owner = self.indexes.get(&pk_id).and_then(|idx| {
                        let p = key.as_bytes();
                        for entry in idx.entries.range(key.clone()..) {
                            let bytes = entry.as_bytes();
                            if !bytes.starts_with(p) {
                                break;
                            }
                            if bytes.len() == p.len() + 8 {
                                let suffix: [u8; 8] = bytes[p.len()..].try_into().expect("8-byte");
                                let id = RowId::new(u64::from_be_bytes(suffix));
                                if self
                                    .rows
                                    .get(&id)
                                    .and_then(VecDeque::back)
                                    .is_some_and(|v| v.row.is_some())
                                {
                                    return Some(id);
                                }
                            }
                        }
                        None
                    });
                    assert!(
                        owner.is_none(),
                        "engine bug: table {} insert of {:?} with key {key:?}, held by {owner:?}",
                        def.id,
                        m.row_id
                    );
                }
            }
        }
    }

    fn index_owner(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefix: &Key,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<(Option<(RowId, &Row)>, usize)> {
        let idx = self
            .indexes
            .get(&index)
            .ok_or(Error::UnknownIndex { index })?;
        let p = prefix.as_bytes();
        let mut walked = 0;
        for entry in idx.entries.range(prefix.clone()..) {
            let bytes = entry.as_bytes();
            if !bytes.starts_with(p) {
                break;
            }
            walked += 1;
            if bytes.len() != p.len() + 8 {
                continue;
            }
            let suffix: [u8; 8] = bytes[bytes.len() - 8..]
                .try_into()
                .expect("an entry suffix");
            let id = RowId::new(u64::from_be_bytes(suffix));
            if let Some(row) = self.rows.get(&id).and_then(|chain| visible_in(chain, ts))
                && idx.prefix_of_resolved(row, blobs)?.as_ref() == Some(prefix)
            {
                return Ok((Some((id, row)), walked));
            }
        }
        Ok((None, walked))
    }

    /// Whether the row has a version committed after `ts`.
    fn changed_after(&self, id: RowId, ts: Timestamp) -> bool {
        self.rows
            .get(&id)
            .is_some_and(|c| c.back().is_some_and(|v| v.commit_ts > ts))
    }

    /// Whether the row took or freed its primary key after `ts` (insert or delete committed after
    /// `ts`).
    fn key_taken_or_freed_after(&self, id: RowId, ts: Timestamp) -> bool {
        self.rows.get(&id).is_some_and(|c| {
            c.front().is_some_and(|v| v.commit_ts > ts)
                || c.back()
                    .is_some_and(|v| v.row.is_none() && v.commit_ts > ts)
        })
    }
}

struct OptBlobReader(Option<std::sync::Arc<dyn rizzdb_core::BlobReader>>);

impl std::fmt::Debug for OptBlobReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "Some(..)" } else { "None" })
    }
}

/// The reference version map as a table storage (test-only; ADR-0024, ADR-0091).
#[derive(Debug)]
pub struct RefAuthority {
    def: TableDef,
    /// The engine's lock statistics (ADR-0019).
    locks: std::sync::Arc<LockStats>,
    /// Next `RowId` sequence; `fetch_add` without the lock.
    next_sequence: AtomicU64,
    /// Items per lock hold of the chunked reads (keys of a key range, ids of a `multi_get`;
    /// `TestHooks::work_batch`).
    batch: usize,
    /// Shared out-of-row blob reader for projected/filtered scans (`ADR-0089`).
    blob_reader: OptBlobReader,
    /// Debug-asserts the row-level record rules in `apply` (off only in the shadow validator
    /// test, which commits a record breaking them on purpose; always on without `testing`).
    #[cfg(feature = "testing")]
    apply_checks: bool,
    /// `created_at` (the table file's header).
    created_at: Timestamp,
    /// The installed component and dirty tracking.
    durable: FullStateDurability,
    versions: RwLock<Versions>,
    /// `apply` and `schema_changed` calls (`TableProbe::sink_calls`, with `testing`).
    #[cfg(feature = "testing")]
    applies: std::sync::atomic::AtomicU64,
    #[cfg(feature = "testing")]
    schema_changes: std::sync::atomic::AtomicU64,
}

impl RefAuthority {
    /// An empty authority for `def`, created at `created_at`; coverage `[created_at,
    /// created_at]`.
    ///
    /// Holds of its lock are recorded in `locks` as [`LockClass::Authority`].
    pub fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        let mut indexes = BTreeMap::new();
        if let Some(pk_id) = def.primary_key_index {
            let cols: Vec<IndexColumn> = def
                .primary_key
                .iter()
                .map(|c| IndexColumn {
                    data_type: def.columns[c.index()].data_type,
                    nullable: false,
                    desc: false,
                })
                .collect();
            indexes.insert(
                pk_id,
                RefIndex {
                    def: def.clone(),
                    keys: def
                        .primary_key
                        .iter()
                        .copied()
                        .map(rizzdb_core::IndexKey::Column)
                        .collect(),
                    predicate: None,
                    referenced_columns: def.primary_key.clone(),
                    cols,
                    entries: BTreeSet::new(),
                    created: created_at,
                    backfilled: true,
                },
            );
        }
        Self {
            def,
            locks,
            next_sequence: AtomicU64::new(next_sequence),
            batch: WORK_BOUND,
            blob_reader: OptBlobReader(None),
            #[cfg(feature = "testing")]
            apply_checks: true,
            created_at,
            durable: FullStateDurability::default(),
            versions: RwLock::new(Versions {
                lower: created_at,
                applied_through: created_at,
                rows: BTreeMap::new(),
                version_count: 0,
                changes: VecDeque::new(),
                popped_cum: 0,
                live_bytes: 0,
                indexes,
            }),
            #[cfg(feature = "testing")]
            applies: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "testing")]
            schema_changes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Attaches the engine's out-of-row blob reader (`ADR-0089`).
    pub fn with_blob_reader(mut self, reader: std::sync::Arc<dyn rizzdb_core::BlobReader>) -> Self {
        self.blob_reader = OptBlobReader(Some(reader));
        self
    }

    /// Walks at most `batch` keys per lock hold in `index_range` (tests lower it).
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// The authority's last installed component (`None`: no manifest entry yet).
    pub fn with_component(mut self, component: Option<TableComponent>) -> Self {
        self.durable = FullStateDurability::new(component);
        self
    }

    /// Recovery: the authority of a component at `replay_from`, before its rows are loaded
    /// ([`RefAuthority::load_row`]); coverage `[replay_from, replay_from]`.
    pub fn opened_at(self, replay_from: Timestamp) -> Self {
        {
            let mut v = self.locks.write(&self.versions, LockClass::Authority);
            v.lower = replay_from;
            v.applied_through = replay_from;
        }
        self
    }

    /// Recovery: loads one row of the component's file (its latest version, committed at
    /// `commit_ts`). Returns `false`, changing nothing, if the `RowId` is present or a live row
    /// holds its primary key (the file is corrupt).
    pub fn load_row(&self, id: RowId, commit_ts: Timestamp, row: Row) -> bool {
        let mut guard = self.locks.write(&self.versions, LockClass::Authority);
        let v = &mut **guard;
        let key = self.def.key_of(&row);
        if v.rows.contains_key(&id) {
            return false;
        }
        if let (Some(pk_id), Some(k)) = (self.def.primary_key_index, key.as_ref())
            && v.index_owner(v.applied_through, pk_id, k, self.blob_reader.0.as_deref())
                .ok()
                .is_some_and(|(o, _)| o.is_some())
        {
            return false;
        }
        if let (Some(pk_id), Some(k)) = (self.def.primary_key_index, key)
            && let Some(idx) = v.indexes.get_mut(&pk_id)
        {
            let mut entry = k.as_bytes().to_vec();
            entry.extend_from_slice(&id.sequence.to_be_bytes());
            idx.entries.insert(Key::from_bytes(&entry));
        }
        v.version_count += 1;
        v.live_bytes += size(Some(&row));
        v.rows.insert(
            id,
            VecDeque::from([Version {
                commit_ts,
                row: Some(row),
            }]),
        );
        true
    }

    /// Turns the debug checks of the row-level record rules in `apply` on or off.
    pub fn with_apply_checks(mut self, on: bool) -> Self {
        self.apply_checks = on;
        self
    }
}

impl RefAuthority {
    /// **Tests:** the table's definition.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn def(&self) -> &TableDef {
        &self.def
    }

    /// **Tests:** [`ApplySink::apply`] with each mutation's `prev` and PK index deltas read from
    /// the chains (what `Txn::prepare` computes from the transaction's reads).
    pub fn apply_rows(&self, commit_ts: Timestamp, mutations: &[&RowMutation]) {
        let (prevs, deltas) = {
            let v = self.locks.read(&self.versions, LockClass::Authority);
            let mut prevs = Vec::with_capacity(mutations.len());
            let mut deltas = Vec::with_capacity(mutations.len());
            for m in mutations {
                let old_row = v
                    .rows
                    .get(&m.row_id)
                    .and_then(VecDeque::back)
                    .and_then(|ver| ver.row.as_ref());
                let prev = old_row.map(|old| {
                    let len = u32::try_from(size(Some(old))).expect("row length fits u32");
                    (len, self.def.key_of(old))
                });
                let new_row = crate::authority::put_row(m);
                let mut row_deltas = Vec::new();
                for (&index, idx) in &v.indexes {
                    if idx.created < commit_ts {
                        let old = old_row.and_then(|r| idx.entry_of(r, m.row_id).ok().flatten());
                        let new = new_row.and_then(|r| idx.entry_of(r, m.row_id).ok().flatten());
                        if old != new {
                            row_deltas.push(IndexDelta { index, old, new });
                        }
                    }
                }
                prevs.push(prev);
                deltas.push(row_deltas);
            }
            (prevs, deltas)
        };
        let applied: Vec<Applied<'_>> = mutations
            .iter()
            .zip(&prevs)
            .zip(&deltas)
            .map(|((m, p), d)| Applied {
                mutation: m,
                row: crate::authority::put_row(m),
                prev: p.as_ref().map(|(len, key)| Prev {
                    len: *len,
                    key: key.as_ref(),
                }),
                index: d.as_slice(),
            })
            .collect();
        self.apply(commit_ts, &applied);
    }
}

#[cfg(all(test, not(loom)))]
impl RefAuthority {
    /// P0's full-walk prune at `horizon` (every chain, one hold): the test oracle of the
    /// incremental prune. Leaves the change list alone.
    pub(crate) fn prune_full(&self, horizon: Timestamp) -> GcStats {
        let mut guard = self.locks.write(&self.versions, LockClass::Authority);
        let v = &mut **guard;
        v.lower = v.lower.max(horizon);
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        let ids: Vec<RowId> = v.rows.keys().copied().collect();
        for id in ids {
            v.prune_row(&self.def, id, horizon, usize::MAX, &mut stats);
        }
        stats
    }

    /// The version chains and primary-key index entries (test comparisons).
    #[allow(clippy::type_complexity)]
    fn maps(&self) -> (BTreeMap<RowId, VecDeque<Version>>, BTreeSet<Key>) {
        let v = rizzdb_sync::sync::read(&self.versions);
        let pk_entries = self
            .def
            .primary_key_index
            .and_then(|pk| v.indexes.get(&pk))
            .map(|idx| idx.entries.clone())
            .unwrap_or_default();
        (v.rows.clone(), pk_entries)
    }
}

impl TableReader for RefAuthority {
    fn lower(&self) -> Timestamp {
        self.locks.read(&self.versions, LockClass::Authority).lower
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.work(1);
        Ok(v.rows
            .get(&id)
            .and_then(|chain| visible_in(chain, ts).cloned()))
    }

    fn index_get(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefix: &Key,
        _slots: Option<&[usize]>,
    ) -> Result<Option<(RowId, Row)>> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let (owner, walked) = v.index_owner(ts, index, prefix, self.blob_reader.0.as_deref())?;
        let owner = owner.map(|(id, row)| (id, row.clone()));
        v.work(walked);
        Ok(owner)
    }

    /// Resolves the owner of each prefix in `prefixes` in ordered index `index` visible at `ts`.
    fn index_probes(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefixes: &[Key],
        out: &mut [Option<RowId>],
    ) -> Result<()> {
        assert_outside_commit_section();
        debug_assert_eq!(out.len(), prefixes.len());
        if prefixes.is_empty() {
            let v = self.locks.read(&self.versions, LockClass::Authority);
            if !v.indexes.contains_key(&index) {
                return Err(Error::UnknownIndex { index });
            }
            return Ok(());
        }
        let chunk_len = self.batch.max(1);
        for (out_chunk, prefix_chunk) in out.chunks_mut(chunk_len).zip(prefixes.chunks(chunk_len)) {
            let mut v = self.locks.read(&self.versions, LockClass::Authority);
            let mut total_walked = 0usize;
            for (slot, prefix) in out_chunk.iter_mut().zip(prefix_chunk) {
                let (owner, walked) =
                    v.index_owner(ts, index, prefix, self.blob_reader.0.as_deref())?;
                *slot = owner.map(|(id, _)| id);
                total_walked = total_walked.saturating_add(walked);
            }
            v.work(total_walked);
        }
        Ok(())
    }

    /// The entries of the range resuming past `resume` in `dir` order, at most `max` walked; an
    /// entry is kept if its row is visible at `ts` and still holds its tuple.
    fn index_entries(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        resume: Option<&Key>,
        dir: ScanDir,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let idx = v.indexes.get(&index).ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(chunk);
        }
        let blobs = self.blob_reader.0.as_deref();
        let mut walked = 0;
        let limit = max.max(1);
        let mut visit = |entry: &Key| -> Result<bool> {
            if walked == limit {
                chunk.more = true;
                return Ok(false);
            }
            walked += 1;
            chunk.last = Some(entry.clone());
            if !range.contains(entry) {
                return Ok(true);
            }
            let bytes = entry.as_bytes();
            let suffix: [u8; 8] = bytes[bytes.len() - 8..]
                .try_into()
                .expect("an entry suffix");
            let id = RowId::new(u64::from_be_bytes(suffix));
            let holds = match v.rows.get(&id).and_then(|chain| visible_in(chain, ts)) {
                Some(row) => idx
                    .prefix_of_resolved(row, blobs)?
                    .is_some_and(|p| p.as_bytes() == entry.index_prefix()),
                None => false,
            };
            if holds {
                chunk.entries.push((entry.clone(), id));
            }
            Ok(true)
        };
        match dir {
            ScanDir::Forward => {
                let lower = match resume {
                    Some(a) => std::ops::Bound::Excluded(a),
                    None => range.lower.as_ref(),
                };
                for entry in idx.entries.range::<Key, _>((lower, range.upper.as_ref())) {
                    if !visit(entry)? {
                        break;
                    }
                }
            }
            ScanDir::Reverse => {
                let upper = match resume {
                    Some(a) => std::ops::Bound::Excluded(a),
                    None => range.upper.as_ref(),
                };
                for entry in idx
                    .entries
                    .range::<Key, _>((range.lower.as_ref(), upper))
                    .rev()
                {
                    if !visit(entry)? {
                        break;
                    }
                }
            }
        }
        v.work(walked);
        Ok(chunk)
    }

    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
        _cache: ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched> {
        chunked::multi_get(self, ts, ids, projection, res)
    }

    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        req: ScanRequest<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        chunked::scan_request(self, ts, req)
    }

    fn index_range<'a>(
        &'a self,
        ts: Timestamp,
        index: IndexId,
        range: &'a KeyRange,
        projection: Projection<'a>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        let cursor = chunked::index_range(self, ts, index, range, projection, res)?;
        if !self
            .locks
            .read(&self.versions, LockClass::Authority)
            .indexes
            .contains_key(&index)
        {
            return Err(Error::UnknownIndex { index });
        }
        Ok(cursor)
    }
}

/// The hold primitives of the reference table: one read hold each.
impl ChunkSource for RefAuthority {
    fn row_chunk(&self, ts: Timestamp, range: RowIdRange, max: usize) -> Result<RowsChunk> {
        assert_outside_commit_section();
        chunked::check_chunk_max(max)?;
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let lower = range.after.map_or(Bound::Unbounded, Bound::Excluded);
        let upper = range.until.map_or(Bound::Unbounded, Bound::Included);
        let mut chunk = RowsChunk::default();
        let mut walked = 0;
        let mut chains = v.rows.range((lower, upper));
        for (id, chain) in chains.by_ref() {
            walked += 1;
            chunk.last = Some(*id);
            if let Some(version) = version_at(chain, ts)
                && let Some(row) = &version.row
            {
                chunk.rows.push((*id, version.commit_ts, row.clone()));
            }
            if walked == max {
                break;
            }
        }
        chunk.more = walked == max && chains.next().is_some();
        v.work(walked);
        Ok(chunk)
    }

    fn index_chunk(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<KeysChunk> {
        assert_outside_commit_section();
        chunked::check_chunk_max(max)?;
        let mut chunk = KeysChunk::default();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let idx = v.indexes.get(&index).ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(chunk);
        }
        let lower = match after {
            Some(key) => Bound::Excluded(key),
            None => range.lower.as_ref(),
        };
        let byte_cap = chunked::chunk_byte_cap(res);
        let (mut walked, mut held_bytes, mut truncated, mut last) = (0, 0usize, false, None);
        for entry in idx.entries.range::<Key, _>((lower, range.upper.as_ref())) {
            if walked == max {
                break;
            }
            if !range.contains(entry) {
                walked += 1;
                last = Some(entry);
                continue;
            }
            let bytes = entry.as_bytes();
            let suffix: [u8; 8] = bytes[bytes.len() - 8..]
                .try_into()
                .expect("an entry suffix");
            let id = RowId::new(u64::from_be_bytes(suffix));
            if let Some(version) = v.rows.get(&id).and_then(|chain| version_at(chain, ts))
                && let Some(row) = &version.row
                && idx
                    .prefix_of_resolved(row, self.blob_reader.0.as_deref())?
                    .is_some_and(|p| p.as_bytes() == entry.index_prefix())
            {
                let row_bytes = chunked::row_projected_bytes(row, slots);
                if !chunk.rows.is_empty() && held_bytes.saturating_add(row_bytes) > byte_cap {
                    truncated = true;
                    break;
                }
                held_bytes = held_bytes.saturating_add(row_bytes);
                chunk.rows.push((id, version.commit_ts, row.clone()));
            }
            walked += 1;
            last = Some(entry);
        }
        chunk.resume = (walked == max || truncated)
            .then(|| last.cloned())
            .flatten();
        v.work(walked);
        Ok(chunk)
    }

    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let rows = ids
            .iter()
            .filter_map(|id| {
                let version = version_at(v.rows.get(id)?, ts)?;
                Some((*id, version.commit_ts, version.row.clone()?))
            })
            .collect();
        v.work(ids.len());
        Ok(rows)
    }

    fn batch(&self) -> usize {
        self.batch
    }

    fn blob_reader(&self) -> Option<std::sync::Arc<dyn rizzdb_core::BlobReader>> {
        self.blob_reader.0.clone()
    }
}

impl ApplySink for RefAuthority {
    fn sequence_allocated(&self) -> bool {
        self.next_sequence.load(Ordering::Relaxed) != 0
    }

    /// The oracle builds the index from every stored version at once (an entry per
    /// version: stale ones are harmless, `RefIndex`).
    fn supports_ordered_indexes(&self) -> bool {
        true
    }

    fn index_added(&self, def: &IndexDef, table: &TableDef, ts: Timestamp) -> Result<()> {
        let rizzdb_core::IndexKind::Ordered {
            keys, predicate, ..
        } = &def.kind
        else {
            return Err(Error::Unsupported {
                message: format!("index {:?} is not an ordered index", def.name),
            });
        };
        let mut idx = RefIndex {
            def: table.clone(),
            keys: keys.clone(),
            predicate: predicate.clone(),
            referenced_columns: def.referenced_columns(),
            cols: def.ordered_index_columns(table),
            entries: BTreeSet::new(),
            created: ts,
            backfilled: false,
        };
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        let in_section = rizzdb_sync::locks::in_commit_section();
        let has_blob_col = self.blob_reader.0.is_some()
            && v.rows.values().any(|chain| {
                chain.iter().filter_map(|ver| ver.row.as_ref()).any(|row| {
                    idx.referenced_columns
                        .iter()
                        .any(|c| row.blob_at(c.index()).is_some())
                })
            });
        // Never perform `.blb` I/O inside the commit section (`ADR-0003`): defer backfill to
        // `backfill_index` (called by the build runner outside the commit section).
        if !(in_section && has_blob_col) {
            let mut budget = rizzdb_core::ReadBudget::default();
            for (id, chain) in &v.rows {
                for row in chain.iter().filter_map(|version| version.row.as_ref()) {
                    let entry = if let Some(b) = self.blob_reader.0.as_deref() {
                        let resolved = crate::blobs::resolve_row_slots_budgeted(
                            row,
                            &idx.referenced_columns,
                            b,
                            &mut budget,
                        )?;
                        idx.entry_of(resolved.as_ref(), *id)?
                    } else {
                        idx.entry_of(row, *id)?
                    };
                    if let Some(k) = entry {
                        idx.entries.insert(k);
                    }
                }
            }
            idx.backfilled = true;
        }
        v.indexes.insert(def.id, idx);
        Ok(())
    }

    fn index_backfilled(&self, index: IndexId) {
        if let Some(idx) = self
            .locks
            .write(&self.versions, LockClass::Authority)
            .indexes
            .get_mut(&index)
        {
            idx.backfilled = true;
        }
    }

    fn index_is_backfilled(&self, index: IndexId) -> bool {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .indexes
            .get(&index)
            .is_some_and(|i| i.backfilled)
    }

    fn backfill_index(&self, index: IndexId) -> Result<()> {
        let (def, keys, predicate, referenced_columns, cols, rows) = {
            let v = self.locks.read(&self.versions, LockClass::Authority);
            let Some(idx) = v.indexes.get(&index) else {
                return Ok(());
            };
            if idx.backfilled {
                return Ok(());
            }
            let mut snapshot = Vec::new();
            for (id, chain) in &v.rows {
                for row in chain.iter().filter_map(|ver| ver.row.as_ref()) {
                    snapshot.push((*id, row.clone()));
                }
            }
            (
                idx.def.clone(),
                idx.keys.clone(),
                idx.predicate.clone(),
                idx.referenced_columns.clone(),
                idx.cols.clone(),
                snapshot,
            )
        };
        let scratch = RefIndex {
            def,
            keys,
            predicate,
            referenced_columns,
            cols,
            entries: BTreeSet::new(),
            created: Timestamp::ZERO,
            backfilled: false,
        };
        let mut out_keys = Vec::with_capacity(rows.len());
        let mut budget = rizzdb_core::ReadBudget::default();
        for (id, row) in &rows {
            let entry = if let Some(b) = self.blob_reader.0.as_deref() {
                let resolved = crate::blobs::resolve_row_slots_budgeted(
                    row,
                    &scratch.referenced_columns,
                    b,
                    &mut budget,
                )?;
                scratch.entry_of(resolved.as_ref(), *id)?
            } else {
                scratch.entry_of(row, *id)?
            };
            if let Some(k) = entry {
                out_keys.push(k);
            }
        }
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        if let Some(idx) = v.indexes.get_mut(&index) {
            idx.entries.extend(out_keys);
            idx.backfilled = true;
        }
        Ok(())
    }

    fn index_dropped(&self, index: IndexId, ts: Timestamp) {
        let _ = ts;
        if self.def.primary_key_index == Some(index) {
            return;
        }
        self.locks
            .write(&self.versions, LockClass::Authority)
            .indexes
            .remove(&index);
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

    /// Rows of any slot count are stored as they are: only counted.
    fn schema_changed(&self, _def: &TableDef, _ts: Timestamp) {
        #[cfg(feature = "testing")]
        self.schema_changes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
        debug_assert!(
            !mutations.is_empty(),
            "an apply carries the table's mutations"
        );
        #[cfg(feature = "testing")]
        self.applies
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        debug_assert!(commit_ts >= v.applied_through, "commits apply in order");
        v.applied_through = commit_ts;
        self.durable.note_mutation(commit_ts);
        for applied in mutations {
            let m = applied.mutation;
            debug_assert_eq!(m.table, self.def.id, "mutation of another table");
            // Replay raises the counter above every replayed `RowId` (ADR-0018); at runtime
            // the sequence was allocated here, so this changes nothing.
            self.next_sequence
                .fetch_max(m.row_id.sequence + 1, Ordering::Relaxed);
            #[cfg(feature = "testing")]
            let checks = self.apply_checks;
            #[cfg(not(feature = "testing"))]
            let checks = true;
            if cfg!(debug_assertions) && checks {
                v.check_record_rules(&self.def, applied);
            }
            if cfg!(debug_assertions) {
                v.check_index_deltas(&self.def, commit_ts, applied, self.blob_reader.0.as_deref());
            }
            // The after-image (a put's row or a patch's image); a patch keeps its key.
            debug_assert!(
                applied.row.is_some() || matches!(m.op, MutationOp::Delete),
                "engine bug: {:?} without its after-image",
                m.row_id
            );
            let row = applied.row.cloned();
            // The new entries (a detached index's delta is skipped).
            for delta in applied.index {
                if let (Some(new), Some(idx)) = (&delta.new, v.indexes.get_mut(&delta.index)) {
                    idx.entries.insert(new.clone());
                }
            }
            let new = size(row.as_ref());
            let chain = v.rows.entry(m.row_id).or_default();
            // An update or delete supersedes the row's live version (a `RowId` is never
            // reused after a delete, so the previous version is a row).
            let previous = chain.back().map(|p| size(p.row.as_ref()));
            chain.push_back(Version { commit_ts, row });
            v.version_count += 1;
            v.live_bytes += new;
            if let Some(previous) = previous {
                v.live_bytes -= previous;
                let cum = v.changes.back().map_or(v.popped_cum, |c| c.cum) + previous;
                v.changes.push_back(Change {
                    commit_ts,
                    row: m.row_id,
                    cum,
                });
            }
        }
    }

    fn applied_through(&self) -> Timestamp {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .applied_through
    }
}

impl DurableComponent for RefAuthority {
    fn component(&self) -> Option<TableComponent> {
        self.durable.component()
    }

    fn needs_write(&self) -> bool {
        self.durable.needs_write()
    }

    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        self.durable.begin_checkpoint(ts, next_sequence)
    }

    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        write_full_state(
            self,
            &self.def,
            self.created_at,
            ticket,
            pin_ts,
            self.batch,
            files,
        )
    }

    fn installed(&self, entry: &TableComponent) {
        self.durable.installed(entry);
    }

    fn end_replay_at(&self, visible_ts: Timestamp, prune_horizon: Timestamp) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        debug_assert!(
            v.applied_through <= visible_ts,
            "replay ends at the last record"
        );
        debug_assert!(
            prune_horizon <= visible_ts,
            "prune_horizon must not exceed visible_ts"
        );
        v.lower = prune_horizon;
        v.applied_through = visible_ts;
    }
}

impl Gc for RefAuthority {
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
        let mut guard = self.locks.write(&self.versions, LockClass::Authority);
        let v = &mut **guard;
        v.lower = v.lower.max(horizon);
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        // Work: each entry visited costs the versions it removed, at least 1 (ADR-0019 items:
        // change-list entries and versions removed); at most `max` per step.
        let max = max.max(1);
        let mut work = 0;
        while work < max {
            let Some(change) = v.changes.front().copied() else {
                break;
            };
            if change.commit_ts > horizon {
                break; // carried over to a later horizon
            }
            let (removed, left) =
                v.prune_row(&self.def, change.row, horizon, max - work, &mut stats);
            work += removed.max(1);
            if left {
                break; // the entry stays: the next step continues this row
            }
            v.changes.pop_front();
            v.popped_cum = change.cum;
        }
        let more = v.changes.front().is_some_and(|c| c.commit_ts <= horizon);
        guard.work(work);
        PruneStep { stats, more }
    }

    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        v.cum_at(conflict).saturating_sub(v.cum_at(version))
    }

    fn live_bytes(&self) -> u64 {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .live_bytes
    }

    fn collect_live_blob_ids(&self, out: &mut rizzdb_core::FxSet<rizzdb_log::files::FileId>) {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        for chain in v.rows.values() {
            for ver in chain {
                if let Some(row) = &ver.row {
                    for fid in row.blob_file_ids() {
                        out.insert(rizzdb_log::files::FileId(fid));
                    }
                }
            }
        }
    }

    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let column = column.index();
        let mut batch = RetainedBatch {
            applied_through: v.applied_through,
            pruned_at: v.lower,
            ..RetainedBatch::default()
        };
        let mut work = 0;
        for id in rows {
            let chain = v.rows.get(id);
            // The version visible at the horizon (binary search), then every newer one.
            let start = chain.map_or(0, |chain| {
                chain
                    .partition_point(|x| x.commit_ts <= horizon)
                    .saturating_sub(1)
            });
            let len = chain.map_or(0, |chain| chain.len() - start);
            let Some(cost) = retained_cost(batch.examined, work, len, max) else {
                break;
            };
            work += cost;
            batch.examined += 1;
            let Some(chain) = chain else {
                continue; // reclaimed
            };
            if len > WORK_BOUND {
                batch.rows.push((*id, None));
                continue;
            }
            let value = |x| column_value(x, column, default);
            let mut values = BTreeSet::new();
            for x in chain.range(start..).filter_map(value) {
                if !values.contains(x) {
                    values.insert(x.clone());
                }
            }
            let retained = RetainedValues {
                values,
                latest: chain.back().and_then(value).cloned(),
                settled: len == 1 && chain[start].commit_ts <= horizon,
            };
            batch.rows.push((*id, Some(retained)));
        }
        v.work(work); // retained versions walked (ADR-0019)
        Ok(batch)
    }
}

impl TableProbe for RefAuthority {
    #[cfg(feature = "testing")]
    fn sink_calls(&self) -> Option<crate::table::SinkCalls> {
        Some(crate::table::SinkCalls {
            applies: self.applies.load(std::sync::atomic::Ordering::Relaxed),
            schema_changes: self
                .schema_changes
                .load(std::sync::atomic::Ordering::Relaxed),
        })
    }

    fn version_count(&self) -> usize {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .version_count
    }

    fn key_count(&self) -> usize {
        let Some(pk_id) = self.def.primary_key_index else {
            return 0;
        };
        self.locks
            .read(&self.versions, LockClass::Authority)
            .indexes
            .get(&pk_id)
            .map_or(0, |idx| idx.entries.len())
    }

    #[cfg(feature = "testing")]
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        latest_rows(self, self.applied_through())
    }

    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        Some(
            self.locks
                .read(&self.versions, LockClass::Authority)
                .changed_after(id, ts),
        )
    }

    fn key_changed_after(&self, key: &Key, ts: Timestamp) -> Option<bool> {
        let Some(pk_id) = self.def.primary_key_index else {
            return Some(false);
        };
        let v = self.locks.read(&self.versions, LockClass::Authority);
        let Some(idx) = v.indexes.get(&pk_id) else {
            return Some(false);
        };
        let p = key.as_bytes();
        for entry in idx.entries.range(key.clone()..) {
            let bytes = entry.as_bytes();
            if !bytes.starts_with(p) {
                break;
            }
            if bytes.len() == p.len() + 8 {
                let suffix: [u8; 8] = bytes[p.len()..].try_into().expect("8-byte suffix");
                let id = RowId::new(u64::from_be_bytes(suffix));
                if v.key_taken_or_freed_after(id, ts) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    use proptest::prelude::*;
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rizzdb_core::{ColumnDef, ColumnId, DataType, TableId};

    const PK_INDEX: IndexId = IndexId::ZERO;

    fn kv_def() -> TableDef {
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![col("k"), col("v")],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(PK_INDEX),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    /// Applies random commits (inserts, updates, deletes of keys `0..12`) to an authority,
    /// tracking the live rows like the engine would.
    pub(super) struct History {
        pub rng: ChaCha8Rng,
        live: BTreeMap<i64, RowId>,
        next_seq: u64,
        /// Live rows, and per update or delete its commit and the superseded row's size (the
        /// model of retained bytes).
        rows: BTreeMap<RowId, Row>,
        superseded: Vec<(Timestamp, u64)>,
    }

    impl History {
        pub fn new(seed: u64) -> Self {
            Self {
                rng: ChaCha8Rng::seed_from_u64(seed),
                live: BTreeMap::new(),
                next_seq: 0,
                rows: BTreeMap::new(),
                superseded: Vec::new(),
            }
        }

        /// One commit at `applied_through + 1` with 1–3 mutations.
        pub fn commit(&mut self, a: &RefAuthority) {
            self.commit_to(&[a]);
        }

        /// The same commit applied to several authorities with equal histories.
        pub fn commit_to(&mut self, authorities: &[&RefAuthority]) {
            let ts = crate::table::coverage_of(authorities[0]).upper.next();
            let mut mutations: BTreeMap<RowId, MutationOp> = BTreeMap::new();
            for _ in 0..self.rng.random_range(1..=3) {
                let k = self.rng.random_range(0..12i64);
                let v = self.rng.random_range(0..100i64);
                let put = MutationOp::Put(Row::new(vec![Value::Int64(k), Value::Int64(v)]));
                match self.live.get(&k).copied() {
                    Some(id) if mutations.contains_key(&id) => {}
                    Some(id) if self.rng.random_bool(0.3) => {
                        mutations.insert(id, MutationOp::Delete);
                        self.live.remove(&k);
                    }
                    Some(id) => {
                        mutations.insert(id, put);
                    }
                    None => {
                        let id = RowId::new(self.next_seq);
                        self.next_seq += 1;
                        mutations.insert(id, put);
                        self.live.insert(k, id);
                    }
                }
            }
            let mutations: Vec<RowMutation> = mutations
                .into_iter()
                .map(|(row_id, op)| RowMutation {
                    table: TableId::ZERO,
                    row_id,
                    op,
                })
                .collect();
            for m in &mutations {
                let previous = match &m.op {
                    MutationOp::Put(row) => self.rows.insert(m.row_id, row.clone()),
                    MutationOp::Patch { .. } => unreachable!("test records hold no patches"),
                    MutationOp::Delete => self.rows.remove(&m.row_id),
                };
                if let Some(previous) = previous {
                    let size = rizzdb_log::codec::row_len(&previous) as u64;
                    self.superseded.push((ts, size));
                }
            }
            for a in authorities {
                a.apply_rows(ts, &mutations.iter().collect::<Vec<_>>());
            }
        }

        /// The model of retained bytes: superseded sizes of updates and deletes committed in
        /// `(version, conflict]`.
        pub fn retained(&self, version: Timestamp, conflict: Timestamp) -> u64 {
            self.superseded
                .iter()
                .filter(|(ts, _)| version < *ts && *ts <= conflict)
                .map(|(_, size)| size)
                .sum()
        }

        /// Encoded bytes of the live rows (the model of `live_bytes`).
        pub fn live_bytes(&self, a: &RefAuthority) -> u64 {
            a.latest()
                .expect("the reference authority never fails a read")
                .iter()
                .map(|(_, _, row)| rizzdb_log::codec::row_len(row) as u64)
                .sum()
        }
    }

    pub(super) fn authority(batch: usize) -> RefAuthority {
        RefAuthority::new(kv_def(), Timestamp::new(1), 0, std::sync::Arc::default())
            .with_batch(batch)
    }

    /// One key chunk of the reference table, as whole rows.
    fn key_range_chunk(
        a: &RefAuthority,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
    ) -> (Vec<(RowId, Row)>, Option<Key>) {
        let index_range = range.to_index_range();
        let chunk = ChunkSource::index_chunk(a, ts, PK_INDEX, &index_range, after, max, None, None)
            .expect("the reference table never fails a read");
        let rows = chunk
            .rows
            .into_iter()
            .map(|(id, _, row)| (id, row))
            .collect();
        (rows, chunk.resume)
    }

    fn all_keys() -> KeyRange {
        KeyRange::all()
    }

    /// The number of versions, counted by walking every chain.
    fn versions_walked(a: &RefAuthority) -> usize {
        rizzdb_sync::sync::read(&a.versions)
            .rows
            .values()
            .map(VecDeque::len)
            .sum()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        /// Chunked scans (`scan_chunk` loops, `index_range` chunks) at a pinned `T` equal
        /// the unchunked result while commits and GC at horizons `<= T` interleave between
        /// chunks.
        #[test]
        fn chunked_scans_are_snapshots(seed in any::<u64>(), batch in 1usize..=4) {
            let mut h = History::new(seed);
            let a = authority(batch);
            for _ in 0..30 {
                h.commit(&a);
            }
            let t = crate::table::coverage_of(&a).upper;
            let lower = h.rng.random_range(crate::table::coverage_of(&a).lower.get()..=t.get());
            a.prune(Timestamp::new(lower), 2);
            let (lower, upper) = (
                [Value::Int64(h.rng.random_range(0..6))],
                [Value::Int64(h.rng.random_range(6..13))],
            );
            let range = KeyRange::from_values(
                &kv_def(),
                Bound::Included(&lower),
                Bound::Excluded(&upper),
            )
            .unwrap();
            let expected = crate::table::read_all(&a, t, usize::MAX).unwrap();
            let expected_range = key_range_chunk(&a, t, &range, None, usize::MAX).0;
            prop_assert_eq!(
                expected_range.clone(),
                crate::chunked::collect_index_range(&a, t, PK_INDEX, &range.to_index_range()).unwrap()
            );

            let interleave = |h: &mut History| {
                for _ in 0..h.rng.random_range(0..3) {
                    h.commit(&a);
                }
                let c = crate::table::coverage_of(&a);
                let horizon = h.rng.random_range(c.lower.get()..=t.get());
                a.prune(Timestamp::new(horizon), 2);
            };
            let (mut rows, mut after) = (Vec::new(), None);
            loop {
                let chunk = crate::table::scan_chunk(&a, t, after, batch).unwrap();
                prop_assert!(chunk.rows.len() <= batch);
                rows.extend(chunk.rows.into_iter().map(|(id, _, row)| (id, row)));
                interleave(&mut h);
                match chunk.resume_after {
                    Some(id) => after = Some(id),
                    None => break,
                }
            }
            prop_assert_eq!(rows, expected);
            let (mut rows, mut after) = (Vec::new(), None);
            loop {
                let (chunk, resume) = key_range_chunk(&a, t, &range, after.as_ref(), batch);
                rows.extend(chunk);
                interleave(&mut h);
                match resume {
                    Some(key) => after = Some(key),
                    None => break,
                }
            }
            prop_assert_eq!(rows, expected_range);
            prop_assert_eq!(a.version_count(), versions_walked(&a));
            let live = key_range_chunk(&a, crate::table::coverage_of(&a).upper, &all_keys(), None, usize::MAX).0;
            let mut latest: Vec<(RowId, Row)> =
                a.latest().unwrap().into_iter().map(|(id, _, row)| (id, row)).collect();
            latest.sort_by(|x, y| x.1.values()[0].cmp(&y.1.values()[0]));
            prop_assert_eq!(live, latest, "latest().unwrap() and the key index agree");
        }

        /// Incremental GC equals P0's full walk (kept as the oracle): equal version maps after
        /// a complete pass, and every read at or above the horizon equal after each partial
        /// step.
        #[test]
        fn incremental_gc_equals_the_full_walk(seed in any::<u64>(), batch in 1usize..=5) {
            let mut h = History::new(seed);
            let (a, oracle) = (authority(4), authority(4));
            for _ in 0..6 {
                for _ in 0..h.rng.random_range(0..15) {
                    h.commit_to(&[&a, &oracle]);
                }
                let c = crate::table::coverage_of(&a);
                let horizon = Timestamp::new(h.rng.random_range(c.lower.get()..=c.upper.get()));
                let full = oracle.prune_full(horizon);
                let (mut versions, mut rows) = (0, 0);
                loop {
                    let step = a.prune(horizon, batch);
                    versions += step.stats.versions_removed;
                    rows += step.stats.rows_removed;
                    for ts in horizon.get()..=c.upper.get() {
                        let ts = Timestamp::new(ts);
                        prop_assert_eq!(
                            crate::table::read_all(&a, ts, usize::MAX),
                            crate::table::read_all(&oracle, ts, usize::MAX),
                            "read at {} during a pass at {}", ts, horizon
                        );
                    }
                    if !step.more {
                        break;
                    }
                }
                prop_assert_eq!((versions, rows), (full.versions_removed, full.rows_removed));
                prop_assert_eq!(a.maps(), oracle.maps(), "complete pass at {}", horizon);
                prop_assert_eq!(crate::table::coverage_of(&a), crate::table::coverage_of(&oracle));
                prop_assert_eq!(a.version_count(), versions_walked(&a));
                prop_assert_eq!(a.live_bytes(), h.live_bytes(&a));
            }
        }

        /// Retained and live bytes equal the model on random histories with random horizons and
        /// partial and complete GC passes (ADR-0017 amendment 3).
        #[test]
        fn retained_and_live_bytes_match_the_model(seed in any::<u64>(), batch in 1usize..=5) {
            let mut h = History::new(seed);
            let a = authority(4);
            for _ in 0..10 {
                for _ in 0..h.rng.random_range(0..10) {
                    h.commit(&a);
                }
                let c = crate::table::coverage_of(&a);
                for _ in 0..5 {
                    let version = h.rng.random_range(c.lower.get()..=c.upper.get());
                    let conflict = h.rng.random_range(version..=c.upper.get());
                    let (version, conflict) = (Timestamp::new(version), Timestamp::new(conflict));
                    prop_assert_eq!(
                        a.retained_bytes(version, conflict),
                        h.retained(version, conflict),
                        "retained in ({}, {}]", version, conflict
                    );
                }
                prop_assert_eq!(a.live_bytes(), h.live_bytes(&a));
                let horizon = h.rng.random_range(c.lower.get()..=c.upper.get());
                for _ in 0..h.rng.random_range(0..4) {
                    if !a.prune(Timestamp::new(horizon), batch).more {
                        break;
                    }
                }
            }
        }

        /// `index_probe` answers like `index_get(..).unwrap().map(id)` at every covered snapshot.
        #[test]
        fn key_owner_matches_get_by_key(seed in any::<u64>()) {
            let mut h = History::new(seed);
            let a = authority(3);
            for _ in 0..40 {
                h.commit(&a);
                if h.rng.random_bool(0.2) {
                    let c = crate::table::coverage_of(&a);
                    a.prune(Timestamp::new(h.rng.random_range(c.lower.get()..=c.upper.get())), 2);
                }
            }
            let c = crate::table::coverage_of(&a);
            for ts in c.lower.get()..=c.upper.get() {
                let ts = Timestamp::new(ts);
                for k in 0..12 {
                    let key = Key::encode(&kv_def(), &[Value::Int64(k)]).unwrap();
                    prop_assert_eq!(
                        crate::table::TableReaderExt::index_probe(&a, ts, PK_INDEX, &key).unwrap(),
                        a.index_get(ts, PK_INDEX, &key, None)
                            .unwrap()
                            .map(|(id, _)| id)
                    );
                }
            }
        }
    }

    /// ADR-0024 decision 3: a read above `applied_through` (a snapshot no commit to this table
    /// reached since) sees the table's last commit; a read below the lower bound is safe (the
    /// read guard discards it). No per-table upper assert remains.
    #[test]
    fn reads_above_applied_through_see_the_last_commit() {
        let def = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(PK_INDEX),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 0, std::sync::Arc::default());
        let put = RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(0),
            op: MutationOp::Put(Row::new(vec![Value::Int64(7)])),
        };
        a.apply_rows(Timestamp::new(4), &[&put]);
        a.prune(Timestamp::new(5), 2);
        assert_eq!(a.applied_through(), Timestamp::new(4));
        assert_eq!(
            a.lower(),
            Timestamp::new(5),
            "the lower bound may pass applied_through"
        );
        let row = Some(Row::new(vec![Value::Int64(7)]));
        assert_eq!(a.get(Timestamp::new(9), put.row_id).unwrap(), row);
        assert_eq!(a.get(Timestamp::new(3), put.row_id).unwrap(), None);
    }

    /// `apply` cross-checks `Applied::prev` against the chain (debug builds): an
    /// update with the superseded version's length and key passes, a wrong length panics.
    #[test]
    #[cfg(debug_assertions)]
    fn apply_cross_checks_the_superseded_version() {
        let a = authority(WORK_BOUND);
        let id = RowId::new(0);
        let put = |v: i64| RowMutation {
            table: TableId::ZERO,
            row_id: id,
            op: MutationOp::Put(Row::new(vec![Value::Int64(0), Value::Int64(v)])),
        };
        let first = put(1);
        let key = a
            .def()
            .key_of(&Row::new(vec![Value::Int64(0), Value::Int64(1)]))
            .unwrap();
        let mut pk_entry = key.as_bytes().to_vec();
        pk_entry.extend_from_slice(&id.sequence.to_be_bytes());
        let pk_delta = [IndexDelta {
            index: PK_INDEX,
            old: None,
            new: Some(Key::from_bytes(&pk_entry)),
        }];
        a.apply(
            Timestamp::new(2),
            &[Applied::insert(&first).with_index(&pk_delta)],
        );
        let len = u32::try_from(size(Some(&Row::new(vec![
            Value::Int64(0),
            Value::Int64(1),
        ]))))
        .unwrap();
        let second = put(2);
        a.apply(
            Timestamp::new(3),
            &[Applied {
                mutation: &second,
                row: crate::authority::put_row(&second),
                prev: Some(Prev {
                    len,
                    key: Some(&key),
                }),
                index: &[],
            }],
        );
        let third = put(3);
        let wrong = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            a.apply(
                Timestamp::new(4),
                &[Applied {
                    mutation: &third,
                    row: crate::authority::put_row(&third),
                    prev: Some(Prev {
                        len: len + 1,
                        key: Some(&key),
                    }),
                    index: &[],
                }],
            );
        }));
        assert!(wrong.is_err(), "a wrong prev is an engine bug");
    }

    /// Review of items 6b–10, finding 5: `retained_values` collects the distinct values of the
    /// retained versions (no row clones), costs the versions walked, ends the prefix before a
    /// row that would exceed `max` (the first row is always examined), and leaves a chain
    /// longer than `WORK_BOUND` unwalked.
    #[test]
    fn retained_values_cost_the_versions_walked() {
        let a = authority(WORK_BOUND);
        let id = |seq| RowId::new(seq);
        let mut ts = 1;
        let mut put = |seq: u64, v: i64| {
            ts += 1;
            let m = RowMutation {
                table: TableId::ZERO,
                row_id: id(seq),
                op: MutationOp::Put(Row::new(vec![Value::Int64(seq as i64), Value::Int64(v)])),
            };
            a.apply_rows(Timestamp::new(ts), &[&m]);
        };
        put(0, 0); // ts 2
        put(1, 7); // ts 3
        put(2, 0); // ts 4: the horizon
        put(0, 1);
        put(0, 1);
        for v in 1..=WORK_BOUND as i64 {
            put(2, v);
        }
        let h = Timestamp::new(4);
        let column = ColumnId::new(1);
        let all = a
            .retained_values(
                h,
                column,
                &Value::Null,
                &[id(0), id(1), id(2), id(9)],
                usize::MAX,
            )
            .unwrap();
        assert_eq!(all.examined, 4);
        assert_eq!(
            all.rows,
            vec![
                (
                    id(0),
                    Some(RetainedValues {
                        values: BTreeSet::from([Value::Int64(0), Value::Int64(1)]),
                        latest: Some(Value::Int64(1)),
                        settled: false,
                    })
                ),
                (
                    id(1),
                    Some(RetainedValues {
                        values: BTreeSet::from([Value::Int64(7)]),
                        latest: Some(Value::Int64(7)),
                        settled: true,
                    })
                ),
                (id(2), None), // 1 025 retained versions: not walked
            ],
            "row 9 is not held"
        );
        // Row 0 costs 3 versions: with `max = 3` the prefix ends before row 1.
        assert_eq!(
            a.retained_values(h, column, &Value::Null, &[id(0), id(1)], 3)
                .unwrap()
                .examined,
            1
        );
        // The first row is examined even above `max`.
        assert_eq!(
            a.retained_values(h, column, &Value::Null, &[id(0), id(1)], 2)
                .unwrap()
                .examined,
            1
        );
        // An unwalked row costs 1.
        assert_eq!(
            a.retained_values(h, column, &Value::Null, &[id(2), id(1)], 2)
                .unwrap()
                .examined,
            2
        );
    }
}
