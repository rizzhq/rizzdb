//! Bitmap index lifecycle, maintenance and pruning (Phase 5 spec, "Index state", ADR 0008).
//!
//! Maintenance is the only code that sets bits; pruning only removes bits. Locks: the index map
//! is a leaf; the store lock and an index lock are never held together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;

use nexdb_core::{IndexDef, IndexId, PartitionId, SnapshotInterval, Timestamp, Value};
use nexdb_log::{MutationOp, Record};
use roaring::RoaringTreemap;

use crate::EngineInner;
use crate::projection::Lifecycle;
use crate::store::VersionStore;
use crate::stream::Subscription;
use crate::sync::{Arc, Ordering, RwLock, read, write};

/// Value → `RowId.sequence` of every row that may hold it (a superset).
pub(crate) type Bitmaps = BTreeMap<Value, RoaringTreemap>;

pub(crate) struct IndexState {
    pub def: IndexDef,
    pub lifecycle: Lifecycle,
    /// Bumped by every reset; builds and prunes check it before installing.
    epoch: u64,
    /// Copy-on-write: queries clone the `Arc` under the read lock.
    pub bitmaps: std::sync::Arc<Bitmaps>,
    built_at: Timestamp,
    pub complete_through: Timestamp,
    pruned: Timestamp,
    subscription: Option<std::sync::Arc<Subscription>>,
}

/// Run-wide counters for tests and measurements.
#[derive(Debug, Default)]
pub struct IndexStats {
    /// Bitmap builds (initial, after a reset).
    pub builds: AtomicUsize,
    /// Resets of a built index (disconnects and rebuild requests).
    pub resets: AtomicUsize,
    /// Resets caused by a disconnected subscription.
    pub disconnects: AtomicUsize,
    /// Rebuild requests.
    pub rebuilds: AtomicUsize,
    /// Builds discarded because a reset happened meanwhile.
    pub discarded_builds: AtomicUsize,
    /// Lookups and facet counts answered through the index.
    pub index_scans: AtomicUsize,
    /// Candidates rechecked.
    pub candidates: AtomicUsize,
    /// Candidates that failed the recheck.
    pub false_positives: AtomicUsize,
    /// Bits removed by pruning.
    pub bits_pruned: AtomicUsize,
    /// Bits kept by pruning only because a retained older version still has the value.
    pub bits_kept_for_older: AtomicUsize,
    /// Prune rounds in which at least one bit was kept only for an older version.
    pub prune_rounds_kept_for_older: AtomicUsize,
    /// Pumps that had to copy the bitmaps because a query held them (copy-on-write).
    pub bitmap_clones: AtomicUsize,
    /// Prune rounds skipped because the index moved past the computed keep-sets.
    pub prunes_skipped: AtomicUsize,
}

/// Prune step 1: per row, the values among its retained versions at `horizon` and its latest
/// value, computed under the store read lock at `applied = applied_through`.
pub(crate) struct KeepSets {
    epoch: u64,
    horizon: Timestamp,
    applied: Timestamp,
    rows: BTreeMap<u64, (BTreeSet<Value>, Option<Value>)>,
}

impl KeepSets {
    pub fn compute(store: &VersionStore, def: &IndexDef, horizon: Timestamp, epoch: u64) -> Self {
        let column = def.column.index();
        let value = |r: &&nexdb_core::Row| r.values()[column].clone();
        let rows = store
            .retained_at(def.table, horizon)
            .map(|(id, versions)| {
                let latest = versions.last().and_then(|r| r.as_ref()).map(value);
                let values = versions.iter().flatten().map(value).collect();
                (id.sequence, (values, latest))
            })
            .collect();
        Self {
            epoch,
            horizon,
            applied: store.applied_through,
            rows,
        }
    }
}

impl IndexState {
    pub fn new(def: IndexDef) -> Self {
        Self {
            def,
            lifecycle: Lifecycle::Registered,
            epoch: 0,
            bitmaps: std::sync::Arc::default(),
            built_at: Timestamp::ZERO,
            complete_through: Timestamp::ZERO,
            pruned: Timestamp::ZERO,
            subscription: None,
        }
    }

    /// `[max(Tb, pruned), complete_through]`, or `None` while not built.
    pub fn coverage(&self) -> Option<SnapshotInterval> {
        (self.lifecycle != Lifecycle::Registered).then(|| SnapshotInterval {
            lower: self.built_at.max(self.pruned),
            upper: self.complete_through,
        })
    }

    /// The bitmaps if `ts` is covered, checked and cloned under the caller's one read lock (ADR
    /// 0008: atomic capture); otherwise the coverage for `NotCovered`.
    pub fn capture(
        &self,
        ts: Timestamp,
    ) -> Result<std::sync::Arc<Bitmaps>, Option<SnapshotInterval>> {
        let coverage = self.coverage();
        if !coverage.is_some_and(|c| c.contains(ts)) {
            return Err(coverage);
        }
        Ok(self.bitmaps.clone())
    }

    /// Installs a build made at `tb` for `epoch`. If a reset intervened (the epoch moved), the
    /// build is discarded and its subscription cancelled; the index stays `Registered` and the
    /// next maintenance step builds again. Returns whether it installed.
    fn install(
        &mut self,
        epoch: u64,
        tb: Timestamp,
        bitmaps: Bitmaps,
        sub: std::sync::Arc<Subscription>,
        stats: &IndexStats,
    ) -> bool {
        if self.epoch != epoch {
            sub.cancel();
            stats.discarded_builds.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.bitmaps = std::sync::Arc::new(bitmaps);
        self.built_at = tb;
        self.complete_through = tb;
        self.pruned = Timestamp::ZERO;
        self.subscription = Some(sub);
        self.lifecycle = Lifecycle::CatchingUp;
        stats.builds.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Prune step 2: filters the bitmaps by `keep` unless a reset or a newer record intervened
    /// (then the round is skipped). Returns whether it applied. The epoch check is defence in
    /// depth: after a reset and rebuild, `complete_through <= applied` alone already implies that
    /// every bit comes from versions the keep-sets saw (Phase 5 code review).
    fn apply_prune(&mut self, keep: &KeepSets, stats: &IndexStats) -> bool {
        if self.lifecycle == Lifecycle::Registered
            || self.epoch != keep.epoch
            || self.complete_through > keep.applied
        {
            stats.prunes_skipped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let (mut removed, mut kept_for_older) = (0, 0);
        let mut filtered = Bitmaps::new();
        for (value, bits) in self.bitmaps.iter() {
            let mut out = RoaringTreemap::new();
            for seq in bits {
                match keep.rows.get(&seq) {
                    Some((values, latest)) if values.contains(value) => {
                        out.insert(seq);
                        if latest.as_ref() != Some(value) {
                            kept_for_older += 1;
                        }
                    }
                    _ => removed += 1,
                }
            }
            if !out.is_empty() {
                filtered.insert(value.clone(), out);
            }
        }
        if removed > 0 {
            self.bitmaps = std::sync::Arc::new(filtered);
        }
        self.pruned = self.pruned.max(keep.horizon);
        stats.bits_pruned.fetch_add(removed, Ordering::Relaxed);
        stats
            .bits_kept_for_older
            .fetch_add(kept_for_older, Ordering::Relaxed);
        if kept_for_older > 0 {
            stats
                .prune_rounds_kept_for_older
                .fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Clears the bitmaps and cancels the subscription; maintenance rebuilds.
    fn reset(&mut self, stats: &IndexStats) {
        if let Some(sub) = self.subscription.take() {
            sub.cancel();
        }
        if self.lifecycle != Lifecycle::Registered {
            stats.resets.fetch_add(1, Ordering::Relaxed);
        }
        self.lifecycle = Lifecycle::Registered;
        self.bitmaps = std::sync::Arc::default();
        self.built_at = Timestamp::ZERO;
        self.complete_through = Timestamp::ZERO;
        self.pruned = Timestamp::ZERO;
        self.epoch += 1; // also for an unbuilt index: a build in flight must not install
    }

    /// Applies queued records; returns whether any were received. Disconnect → reset.
    fn pump(&mut self, max: usize, stats: &IndexStats) -> bool {
        let Some(sub) = self.subscription.clone() else {
            return false;
        };
        if sub.disconnected() {
            stats.disconnects.fetch_add(1, Ordering::Relaxed);
            self.reset(stats);
            return true;
        }
        let records = sub.take(max);
        let column = self.def.column.index();
        for record in &records {
            let ts = record.commit_ts();
            assert_eq!(
                ts,
                self.complete_through.next(),
                "commit stream gap for index {}",
                self.def.id
            );
            if let Record::Commit(c) = record.as_ref() {
                for m in c.mutations.iter().filter(|m| m.table == self.def.table) {
                    if let MutationOp::Put(row) = &m.op {
                        debug_assert_eq!(m.row_id.partition_id, PartitionId::ZERO);
                        if std::sync::Arc::strong_count(&self.bitmaps) > 1 {
                            stats.bitmap_clones.fetch_add(1, Ordering::Relaxed);
                        }
                        std::sync::Arc::make_mut(&mut self.bitmaps)
                            .entry(row.values()[column].clone())
                            .or_default()
                            .insert(m.row_id.sequence);
                    }
                }
            }
            self.complete_through = ts;
        }
        !records.is_empty()
    }
}

/// Coverage check and `Arc` clone under one read-lock acquisition (ADR 0008: atomic capture).
/// Queries and the loom model both go through this function.
pub(crate) fn capture(
    state: &RwLock<IndexState>,
    ts: Timestamp,
) -> Result<std::sync::Arc<Bitmaps>, Option<SnapshotInterval>> {
    read(state).capture(ts)
}

/// The index map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Indexes = RwLock<BTreeMap<IndexId, Arc<RwLock<IndexState>>>>;

impl EngineInner {
    /// One maintenance step for one index; returns whether it made progress.
    pub(crate) fn maintain_index(&self, state: &RwLock<IndexState>) -> bool {
        let (lifecycle, def, epoch) = {
            let s = read(state);
            (s.lifecycle, s.def.clone(), s.epoch)
        };
        let progress = if lifecycle == Lifecycle::Registered {
            let Ok((tb, pin, sub)) = self.subscribe_at_current() else {
                return false;
            };
            let column = def.column.index();
            let mut bitmaps = Bitmaps::new();
            for (id, row) in read(&self.store).committed_at(def.table, tb) {
                debug_assert_eq!(id.partition_id, PartitionId::ZERO);
                bitmaps
                    .entry(row.values()[column].clone())
                    .or_default()
                    .insert(id.sequence);
            }
            drop(pin);
            if !write(state).install(epoch, tb, bitmaps, sub, &self.index_stats) {
                return true; // a rebuild request arrived during the build
            }
            true
        } else {
            write(state).pump(self.config.pump_batch, &self.index_stats)
        };
        let visible = Timestamp::new(self.visible_ts.load(Ordering::Acquire));
        let mut s = write(state);
        if s.lifecycle == Lifecycle::CatchingUp && s.complete_through >= visible {
            s.lifecycle = Lifecycle::Ready;
        }
        progress
    }

    /// Prunes every index at `horizon` in two steps (Phase 5 spec, "Prune"): keep-sets under the
    /// store lock, then the filter under the index lock if nothing newer was applied meanwhile.
    pub(crate) fn prune_indexes(&self, horizon: Timestamp) {
        for state in self.index_states() {
            let (def, epoch) = {
                let s = read(&state);
                if s.lifecycle == Lifecycle::Registered {
                    continue;
                }
                (s.def.clone(), s.epoch)
            };
            let keep = KeepSets::compute(&read(&self.store), &def, horizon, epoch);
            write(&state).apply_prune(&keep, &self.index_stats);
        }
    }

    /// Resets an index; maintenance rebuilds it.
    pub(crate) fn request_rebuild(&self, i: IndexId) {
        if let Some(state) = self.index_state(i) {
            write(&state).reset(&self.index_stats);
            self.index_stats.rebuilds.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn index_states(&self) -> Vec<Arc<RwLock<IndexState>>> {
        read(&self.indexes).values().cloned().collect()
    }

    pub(crate) fn index_state(&self, i: IndexId) -> Option<Arc<RwLock<IndexState>>> {
        read(&self.indexes).get(&i).cloned()
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Engine, EngineConfig, ReadTxn};
    use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId};
    use nexdb_log::SimVfs;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    const T: TableId = TableId::ZERO;
    const I: IndexId = IndexId::ZERO;

    fn engine() -> Engine {
        let config = EngineConfig {
            stream_capacity: 8,
            ..EngineConfig::default()
        };
        let e = Engine::create(std::sync::Arc::new(SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: ColumnId::ZERO,
        })
        .unwrap();
        e.create_index("i", T, ColumnId::new(1)).unwrap();
        e
    }

    /// Superset invariant at `ts`, checked directly against the row store; returns whether the
    /// index covered `ts`.
    fn check_superset(e: &Engine, ts: Timestamp) -> bool {
        let state = e.index_state(I).unwrap();
        let Ok(bitmaps) = read(&state).capture(ts) else {
            return false;
        };
        for (id, row) in read(&e.store).committed_at(T, ts) {
            let value = &row.values()[1];
            assert!(
                bitmaps.get(value).is_some_and(|b| b.contains(id.sequence)),
                "{id:?} = {value:?} missing at {ts}"
            );
        }
        true
    }

    #[test]
    fn a_build_that_sees_a_reset_is_discarded() {
        let def = IndexDef {
            id: I,
            name: "i".to_owned(),
            table: T,
            column: ColumnId::new(1),
        };
        let stats = IndexStats::default();
        let mut state = IndexState::new(def);
        let epoch = state.epoch;
        state.reset(&stats); // a rebuild request while the build ran
        let sub = std::sync::Arc::new(Subscription::new(4));
        assert!(!state.install(
            epoch,
            Timestamp::new(5),
            Bitmaps::new(),
            sub.clone(),
            &stats
        ));
        assert!(sub.disconnected(), "the build's subscription is cancelled");
        assert_eq!(state.lifecycle, Lifecycle::Registered);
        assert!(state.subscription.is_none());
        assert_eq!(stats.discarded_builds.load(Ordering::Relaxed), 1);
        assert_eq!(
            stats.resets.load(Ordering::Relaxed),
            0,
            "the index was never built"
        );
        let sub = std::sync::Arc::new(Subscription::new(4));
        assert!(state.install(state.epoch, Timestamp::new(6), Bitmaps::new(), sub, &stats));
        assert_eq!(state.coverage().unwrap().lower, Timestamp::new(6));
        assert_eq!(stats.builds.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn superset_invariant_holds_through_commits_pumps_and_prunes() {
        let (mut checked, mut pruned, mut kept_for_older) = (0, 0, 0);
        for seed in 0..200 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let e = engine();
            let mut pins: Vec<ReadTxn<'_>> = Vec::new();
            let mut next_id = 0_i64;
            for _ in 0..80 {
                match rng.random_range(0..10) {
                    0..=4 => {
                        let mut tx = e.begin();
                        let rows = tx.scan(T).unwrap();
                        let cat = Value::Int64(rng.random_range(0..3));
                        if rows.is_empty() || rng.random_bool(0.3) {
                            tx.insert(T, Row::new(vec![Value::Int64(next_id), cat]))
                                .unwrap();
                            next_id += 1;
                        } else {
                            let (rid, row) = &rows[rng.random_range(0..rows.len())];
                            if rng.random_bool(0.2) {
                                tx.delete(T, *rid).unwrap();
                            } else {
                                let key = row.values()[0].clone();
                                tx.update(T, *rid, Row::new(vec![key, cat])).unwrap();
                            }
                        }
                        tx.commit().unwrap();
                    }
                    5 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                    6 if !pins.is_empty() => {
                        pins.swap_remove(rng.random_range(0..pins.len()));
                    }
                    7 => {
                        e.gc();
                    }
                    8 if rng.random_bool(0.1) => e.rebuild_index(I),
                    _ => {
                        e.maintain();
                    }
                }
                for pin in &pins {
                    checked += usize::from(check_superset(&e, pin.snapshot().read_ts));
                }
                checked += usize::from(check_superset(&e, e.visible_ts()));
            }
            pruned += e.index_stats.bits_pruned.load(Ordering::Relaxed);
            kept_for_older += e.index_stats.bits_kept_for_older.load(Ordering::Relaxed);
        }
        eprintln!("covered checks {checked}, pruned {pruned}, kept for older {kept_for_older}");
        assert!(checked > 5_000, "covered checks: {checked}");
        assert!(pruned > 300, "bits pruned: {pruned}");
        assert!(
            kept_for_older > 600,
            "bits kept for an older version: {kept_for_older}"
        );
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use super::*;
    use crate::store::{CatalogEntry, apply_and_publish};
    use crate::sync::AtomicU64;
    use nexdb_core::{
        CatalogVersion, ColumnDef, ColumnId, DataType, PartitionId, Row, RowId, TableDef, TableId,
        TxnId,
    };
    use nexdb_log::{CommitRecord, RowMutation};

    const T: TableId = TableId::ZERO;

    fn commit(ts: u64, cat: &str) -> CommitRecord {
        CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(PartitionId::ZERO, 0),
                op: MutationOp::Put(Row::new(vec![Value::Int64(0), Value::text(cat)])),
            }],
        }
    }

    /// Store with row 0 = "a" at ts 2; an index built at 2 with its subscription.
    fn setup() -> (VersionStore, IndexState, std::sync::Arc<Subscription>) {
        let table = TableDef {
            id: T,
            name: "t".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: ColumnId::ZERO,
        };
        let mut store = VersionStore::default();
        store.add_table(
            CatalogEntry {
                commit_ts: Timestamp::new(1),
                version: CatalogVersion::new(1),
                def: table,
            },
            0,
        );
        store.apply_commit(&commit(2, "a"));
        let def = IndexDef {
            id: IndexId::ZERO,
            name: "i".to_owned(),
            table: T,
            column: ColumnId::new(1),
        };
        let sub = std::sync::Arc::new(Subscription::new(8));
        let mut state = IndexState::new(def);
        let mut bitmaps = Bitmaps::new();
        bitmaps.entry(Value::text("a")).or_default().insert(0);
        state.bitmaps = std::sync::Arc::new(bitmaps);
        state.built_at = Timestamp::new(2);
        state.complete_through = Timestamp::new(2);
        state.subscription = Some(sub.clone());
        state.lifecycle = Lifecycle::CatchingUp;
        (store, state, sub)
    }

    /// Prune ∥ (commit of a new value, pump): the bit the pump sets for the new value survives
    /// a prune whose keep-sets were computed before the commit.
    #[test]
    fn loom_prune_never_removes_a_bit_set_by_a_newer_pump() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let (store, state, sub) = setup();
            let store = Arc::new(RwLock::new(store));
            let state = Arc::new(RwLock::new(state));
            let stats = std::sync::Arc::new(IndexStats::default());
            let visible = Arc::new(AtomicU64::new(2));
            let (st, vis) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = commit(3, "b");
                apply_and_publish(
                    &st,
                    &vis,
                    Timestamp::new(3),
                    |s| s.apply_commit(&record),
                    || {
                        sub.push(std::sync::Arc::new(Record::Commit(record.clone())));
                    },
                );
            });
            let (ix, stats2) = (state.clone(), stats.clone());
            let pumper = loom::thread::spawn(move || {
                write(&ix).pump(8, &stats2);
            });
            let (def, epoch) = {
                let s = read(&state);
                (s.def.clone(), s.epoch)
            };
            let keep = KeepSets::compute(&read(&store), &def, Timestamp::new(2), epoch);
            write(&state).apply_prune(&keep, &stats);
            writer.join().unwrap();
            pumper.join().unwrap();
            let mut s = write(&state);
            s.pump(8, &stats);
            assert_eq!(s.complete_through, Timestamp::new(3));
            assert!(
                s.bitmaps
                    .get(&Value::text("b"))
                    .is_some_and(|b| b.contains(0)),
                "the bit for the newer value was pruned"
            );
        });
    }

    /// Capture ∥ reset: a covered capture never returns bitmaps without the visible row's bit.
    #[test]
    fn loom_capture_is_atomic_with_coverage() {
        loom::model(|| {
            let (_, state, _) = setup();
            let state = Arc::new(RwLock::new(state));
            let stats = std::sync::Arc::new(IndexStats::default());
            let ix = state.clone();
            let resetter = loom::thread::spawn(move || write(&ix).reset(&stats));
            if let Ok(bitmaps) = capture(&state, Timestamp::new(2)) {
                assert!(
                    bitmaps
                        .get(&Value::text("a"))
                        .is_some_and(|b| b.contains(0))
                );
            }
            resetter.join().unwrap();
        });
    }
}
