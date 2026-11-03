//! The reference authority (ADR 0013; Phase 8 spec, "Reference authority"): the P0 version
//! map (version chains, key map, `next_sequence`) behind one `RwLock` per table, with the P0
//! algorithms unchanged. The production authority until Phase 13, the reference afterwards.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use nexdb_core::{KeyRange, Row, RowChunk, RowId, SnapshotInterval, TableDef, Timestamp, Value};
use nexdb_log::{MutationOp, RowMutation};

use crate::authority::{Authority, assert_outside_commit_section};
use crate::locks::{LockClass, LockStats, WORK_BOUND};
use crate::store::GcStats;
use crate::sync::{AtomicU64, Ordering, RwLock};

#[derive(Clone, Debug)]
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
    /// Version chains, strictly ascending `commit_ts`.
    rows: BTreeMap<RowId, Vec<Version>>,
    /// Every row that ever held a key and is not reclaimed yet.
    keys: BTreeMap<Value, BTreeSet<RowId>>,
    /// Number of versions in `rows` (O(1) `version_count`).
    version_count: usize,
}

/// The visible version of a chain at `ts`, `None` if absent or a tombstone.
fn visible_in(chain: &[Version], ts: Timestamp) -> Option<&Row> {
    chain.iter().rev().find(|v| v.commit_ts <= ts)?.row.as_ref()
}

impl Versions {
    /// Asserts (debug builds) that a read at `ts` is at or below `applied_through` (Phase 3
    /// contract). A read below the lower bound is safe but may be wrong: its reader's pin was
    /// excluded, and the read guard discards the result (Phase 10 spec; `Txn` asserts the
    /// lower bound for live pins).
    fn check_covered(&self, table: &TableDef, ts: Timestamp) {
        if cfg!(debug_assertions) {
            let coverage = self.coverage();
            assert!(
                ts <= coverage.upper,
                "read of table {} at {ts} outside coverage {coverage:?}",
                table.id
            );
        }
    }

    /// The row of `key` visible at `ts` among the rows that held it, with the number of
    /// `RowId`s walked (the work items).
    fn owner(&self, ts: Timestamp, key: &Value) -> (Option<(RowId, &Row)>, usize) {
        let Some(ids) = self.keys.get(key) else {
            return (None, 0);
        };
        let mut walked = 0;
        for id in ids {
            walked += 1;
            if let Some(row) = visible_in(&self.rows[id], ts) {
                return (Some((*id, row)), walked);
            }
        }
        (None, walked)
    }

    fn coverage(&self) -> SnapshotInterval {
        SnapshotInterval {
            lower: self.lower,
            upper: self.applied_through,
        }
    }

    /// Whether the row has a version committed after `ts`.
    fn changed_after(&self, id: RowId, ts: Timestamp) -> bool {
        self.rows
            .get(&id)
            .is_some_and(|c| c.last().is_some_and(|v| v.commit_ts > ts))
    }
}

/// The P0 version map as an [`Authority`].
#[derive(Debug)]
pub(crate) struct RefAuthority {
    def: TableDef,
    /// The engine's lock statistics (ADR 0019).
    locks: std::sync::Arc<LockStats>,
    /// Next `RowId` sequence; `fetch_add` without the lock.
    next_sequence: AtomicU64,
    /// Keys walked per lock hold by `scan_key_range` (`EngineConfig::work_batch`).
    batch: usize,
    versions: RwLock<Versions>,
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
        Self {
            def,
            locks,
            next_sequence: AtomicU64::new(next_sequence),
            batch: WORK_BOUND,
            versions: RwLock::new(Versions {
                lower: created_at,
                applied_through: created_at,
                rows: BTreeMap::new(),
                keys: BTreeMap::new(),
                version_count: 0,
            }),
        }
    }

    /// Walks at most `batch` keys per lock hold in `scan_key_range` (tests lower it).
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// One chunk of [`Authority::scan_key_range`]: walks at most `max` keys of `range` after
    /// `after` (exclusive) under one read hold; returns the visible rows and, if keys may
    /// remain, the last key walked.
    pub(crate) fn key_range_chunk(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Value>,
        max: usize,
    ) -> (Vec<(RowId, Row)>, Option<Value>) {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let lower = match after {
            Some(key) => Bound::Excluded(key),
            None => range.lower.as_ref(),
        };
        let mut rows = Vec::new();
        let (mut walked, mut last) = (0, None);
        for (key, ids) in v.keys.range::<Value, _>((lower, range.upper.as_ref())) {
            if walked == max {
                break;
            }
            walked += 1;
            last = Some(key);
            if let Some((id, row)) = ids
                .iter()
                .find_map(|id| visible_in(&v.rows[id], ts).map(|row| (*id, row)))
            {
                rows.push((id, row.clone()));
            }
        }
        let resume = (walked == max).then(|| last.cloned()).flatten();
        v.work(walked);
        (rows, resume)
    }
}

impl Authority for RefAuthority {
    fn coverage(&self) -> SnapshotInterval {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .coverage()
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn supports_updates(&self) -> bool {
        true
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        debug_assert!(commit_ts > v.applied_through, "commits apply in order");
        v.applied_through = commit_ts;
        for m in mutations {
            debug_assert_eq!(m.table, self.def.id, "mutation of another table");
            let row = match &m.op {
                MutationOp::Put(row) => {
                    let key = self.def.key_of(row).clone();
                    v.keys.entry(key).or_default().insert(m.row_id);
                    Some(row.clone())
                }
                MutationOp::Delete => None,
            };
            v.rows
                .entry(m.row_id)
                .or_default()
                .push(Version { commit_ts, row });
            v.version_count += 1;
        }
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        v.work(1);
        visible_in(v.rows.get(&id)?, ts).cloned()
    }

    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let (owner, walked) = v.owner(ts, key);
        let owner = owner.map(|(id, row)| (id, row.clone()));
        v.work(walked);
        owner
    }

    fn key_owner(&self, ts: Timestamp, key: &Value) -> Option<RowId> {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let (owner, walked) = v.owner(ts, key);
        let owner = owner.map(|(id, _)| id);
        v.work(walked);
        owner
    }

    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> RowChunk {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut rows = Vec::new();
        let (mut walked, mut last) = (0, None);
        for (id, chain) in v.rows.range((lower, Bound::Unbounded)) {
            if walked == max {
                break;
            }
            walked += 1;
            last = Some(*id);
            if let Some(version) = chain.iter().rev().find(|v| v.commit_ts <= ts)
                && let Some(row) = &version.row
            {
                rows.push((*id, version.commit_ts, row.clone()));
            }
        }
        v.work(walked);
        RowChunk {
            rows,
            resume_after: if walked == max { last } else { None },
        }
    }

    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)> {
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let (chunk, resume) = self.key_range_chunk(ts, range, after.as_ref(), self.batch);
            rows.extend(chunk);
            match resume {
                Some(key) => after = Some(key),
                None => return rows,
            }
        }
    }

    fn prune(&self, horizon: Timestamp) -> GcStats {
        let mut guard = self.locks.write(&self.versions, LockClass::Authority);
        let rows_seen = guard.rows.len();
        let v = &mut **guard;
        v.lower = v.lower.max(horizon);
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        let mut emptied = Vec::new();
        for (row_id, chain) in &mut v.rows {
            // The version visible at the horizon, and everything newer, is retained.
            let visible = chain.iter().rposition(|v| v.commit_ts <= horizon);
            let mut first_kept = visible.unwrap_or(0);
            if let Some(i) = visible
                && chain[i].row.is_none()
            {
                first_kept = i + 1; // a tombstone visible at the horizon hides nothing
            }
            if first_kept > 0 {
                let key = chain
                    .iter()
                    .find_map(|v| v.row.as_ref())
                    .map(|r| self.def.key_of(r).clone());
                stats.versions_removed += first_kept;
                chain.drain(..first_kept);
                v.version_count -= first_kept;
                if chain.is_empty() {
                    emptied.push((*row_id, key));
                }
            }
        }
        for (row_id, key) in emptied {
            v.rows.remove(&row_id);
            stats.rows_removed += 1;
            if let Some(key) = key
                && let Some(set) = v.keys.get_mut(&key)
            {
                set.remove(&row_id);
                if set.is_empty() {
                    v.keys.remove(&key);
                }
            }
        }
        guard.work(rows_seen); // GC rows (ADR 0019)
        stats
    }

    fn retained_at(
        &self,
        horizon: Timestamp,
    ) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>) {
        assert_outside_commit_section();
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let rows: Vec<_> = v
            .rows
            .iter()
            .filter_map(|(id, chain)| {
                let start = chain
                    .iter()
                    .rposition(|v| v.commit_ts <= horizon)
                    .unwrap_or(0);
                let versions: Vec<(Timestamp, Option<Row>)> = chain[start..]
                    .iter()
                    .map(|v| (v.commit_ts, v.row.clone()))
                    .collect();
                (!versions.is_empty()).then_some((*id, versions))
            })
            .collect();
        let n = v.rows.len();
        v.work(n); // keep-set rows (ADR 0019)
        (v.applied_through, rows)
    }

    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        let key = self.def.key_of(&row).clone();
        v.keys.entry(key).or_default().insert(id);
        let previous = v.rows.insert(
            id,
            vec![Version {
                commit_ts,
                row: Some(row),
            }],
        );
        debug_assert!(previous.is_none(), "{id:?} restored twice");
        v.version_count += 1;
    }

    fn finish_recovery(&self, visible_ts: Timestamp) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        v.lower = visible_ts;
        v.applied_through = visible_ts;
    }

    fn version_count(&self) -> usize {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .version_count
    }

    fn key_count(&self) -> usize {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .keys
            .len()
    }

    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        Some(
            self.locks
                .read(&self.versions, LockClass::Authority)
                .changed_after(id, ts),
        )
    }

    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        Some(
            v.keys
                .get(key)
                .into_iter()
                .flatten()
                .any(|id| v.changed_after(*id, ts)),
        )
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::authority::scan_in_chunks;
    use nexdb_core::{ColumnDef, ColumnId, DataType, PartitionId, TableId};
    use proptest::prelude::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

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
            primary_key: ColumnId::ZERO,
        }
    }

    /// Applies random commits (inserts, updates, deletes of keys `0..12`) to an authority,
    /// tracking the live rows like the engine would.
    pub(super) struct History {
        pub rng: ChaCha8Rng,
        live: BTreeMap<i64, RowId>,
        next_seq: u64,
    }

    impl History {
        pub fn new(seed: u64) -> Self {
            Self {
                rng: ChaCha8Rng::seed_from_u64(seed),
                live: BTreeMap::new(),
                next_seq: 0,
            }
        }

        /// One commit at `applied_through + 1` with 1–3 mutations.
        pub fn commit(&mut self, a: &RefAuthority) {
            let ts = a.coverage().upper.next();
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
                        let id = RowId::new(PartitionId::ZERO, self.next_seq);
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
            a.apply(ts, &mutations.iter().collect::<Vec<_>>());
        }
    }

    pub(super) fn authority(batch: usize) -> RefAuthority {
        RefAuthority::new(kv_def(), Timestamp::new(1), 0, std::sync::Arc::default())
            .with_batch(batch)
    }

    fn all_keys() -> KeyRange {
        KeyRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        }
    }

    /// The number of versions, counted by walking every chain.
    fn versions_walked(a: &RefAuthority) -> usize {
        crate::sync::read(&a.versions)
            .rows
            .values()
            .map(Vec::len)
            .sum()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Chunked scans (`scan_chunk` loops, `scan_key_range` chunks) at a pinned `T` equal
        /// the unchunked result while commits and GC at horizons `<= T` interleave between
        /// chunks (Phase 10 spec test plan; exit criteria 7, 9).
        #[test]
        fn chunked_scans_are_snapshots(seed in any::<u64>(), batch in 1usize..=4) {
            let mut h = History::new(seed);
            let a = authority(batch);
            for _ in 0..30 {
                h.commit(&a);
            }
            let t = a.coverage().upper;
            let lower = h.rng.random_range(a.coverage().lower.get()..=t.get());
            a.prune(Timestamp::new(lower));
            let range = KeyRange {
                lower: Bound::Included(Value::Int64(h.rng.random_range(0..6))),
                upper: Bound::Excluded(Value::Int64(h.rng.random_range(6..13))),
            };
            let expected = scan_in_chunks(&a, t, usize::MAX);
            let expected_range = a.key_range_chunk(t, &range, None, usize::MAX).0;
            prop_assert_eq!(expected_range.clone(), a.scan_key_range(t, &range));

            let interleave = |h: &mut History| {
                for _ in 0..h.rng.random_range(0..3) {
                    h.commit(&a);
                }
                let c = a.coverage();
                let horizon = h.rng.random_range(c.lower.get()..=t.get());
                a.prune(Timestamp::new(horizon));
            };
            let (mut rows, mut after) = (Vec::new(), None);
            loop {
                let chunk = a.scan_chunk(t, after, batch);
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
                let (chunk, resume) = a.key_range_chunk(t, &range, after.as_ref(), batch);
                rows.extend(chunk);
                interleave(&mut h);
                match resume {
                    Some(key) => after = Some(key),
                    None => break,
                }
            }
            prop_assert_eq!(rows, expected_range);
            prop_assert_eq!(a.version_count(), versions_walked(&a));
            let live = a.key_range_chunk(a.coverage().upper, &all_keys(), None, usize::MAX).0;
            let mut latest: Vec<(RowId, Row)> =
                a.latest().into_iter().map(|(id, _, row)| (id, row)).collect();
            latest.sort_by(|x, y| x.1.values()[0].cmp(&y.1.values()[0]));
            prop_assert_eq!(live, latest, "latest() and the key index agree");
        }

        /// `key_owner` answers like `get_by_key(..).map(id)` at every covered snapshot.
        #[test]
        fn key_owner_matches_get_by_key(seed in any::<u64>()) {
            let mut h = History::new(seed);
            let a = authority(3);
            for _ in 0..40 {
                h.commit(&a);
                if h.rng.random_bool(0.2) {
                    let c = a.coverage();
                    a.prune(Timestamp::new(h.rng.random_range(c.lower.get()..=c.upper.get())));
                }
            }
            let c = a.coverage();
            for ts in c.lower.get()..=c.upper.get() {
                let ts = Timestamp::new(ts);
                for k in 0..12 {
                    let key = Value::Int64(k);
                    prop_assert_eq!(
                        a.key_owner(ts, &key),
                        a.get_by_key(ts, &key).map(|(id, _)| id)
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "outside coverage")]
    fn reads_outside_coverage_panic_in_debug_builds() {
        let def = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: ColumnId::ZERO,
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 0, std::sync::Arc::default());
        a.prune(Timestamp::new(5));
        a.apply(Timestamp::new(9), &[]);
        // Below the lower bound: safe (the read guard discards it); above the upper: a bug.
        assert_eq!(
            a.get(Timestamp::new(3), RowId::new(PartitionId::ZERO, 0)),
            None
        );
        let _ = a.get(Timestamp::new(10), RowId::new(PartitionId::ZERO, 0));
    }
}
