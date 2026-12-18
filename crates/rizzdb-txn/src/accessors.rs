//! Engine accessors: transaction entry, horizons and pins, commit-stream subscription,
//! index accessors, the id lease, representation bytes and the engine as a checkpoint source.

use rizzdb_core::{Error, IndexId, Result, TableId, Timestamp, TxnId};
#[cfg(feature = "testing")]
use rizzdb_log::CheckpointSource;

#[cfg(feature = "testing")]
use crate::CheckpointHook;
#[cfg(feature = "testing")]
use crate::authority::lock_manifest;
use crate::txn::{EngineRef, OwnedTxn};
use crate::{
    EngineInner, Horizons, IndexStats, Lifecycle, MaintenancePurpose, PinAges, PinKind, ReadTxn,
    SnapshotPin, SnapshotRegistry, Subscription, Txn,
};
use rizzdb_sync::sync::Ordering;

impl EngineInner {
    /// **Test only:** allocates (and discards) the ids left in the durable id lease, so the
    /// next allocation extends it (a lease extension inside a flush or compaction). Returns
    /// how many it used. The ids name no file (gaps are allowed).
    ///
    /// # Errors
    ///
    /// An allocation's error.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn use_up_file_id_lease(&self) -> Result<u64> {
        let (mut m, _rank) = lock_manifest(&self.checkpoint.manifest);
        let n = m.lease_remaining();
        for _ in 0..n {
            m.allocate()?;
        }
        Ok(n)
    }

    /// **Test only:** advances `table`'s next allocated `RowId.sequence` to at least `min_next`,
    /// enabling tests to exercise 64-bit `RowId` sequences (`> u32::MAX`) without inserting
    /// four billion rows.
    ///
    /// # Errors
    ///
    /// `Error::UnknownTable` if `table` does not exist.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn test_advance_table_sequence(&self, table: TableId, min_next: u64) -> Result<()> {
        let tbl = self.table(table).ok_or(Error::UnknownTable { table })?;
        tbl.sink.advance_sequence(min_next);
        Ok(())
    }

    /// Subscribes to the commit stream at the current snapshot: returns `Tb = visible_ts`, a pin
    /// at `Tb`, and a subscription whose first record is `Tb + 1`. Taken under the commit lock,
    /// so no record is published between choosing `Tb` and registering (ADR-0003); with
    /// maintenance priority, so a handover cannot starve before its build starts.
    pub fn subscribe_at_current(
        &self,
    ) -> Result<(Timestamp, SnapshotPin, std::sync::Arc<Subscription>)> {
        let Some(mut section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        let sub = std::sync::Arc::new(Subscription::with_locks(
            self.config.stream_capacity,
            self.locks.clone(),
        ));
        section.subscriptions.push(sub.clone());
        Ok((pin.ts(), pin, sub))
    }

    /// An index's current coverage (`None` while not built).
    pub fn index_coverage(&self, i: IndexId) -> Option<rizzdb_core::SnapshotInterval> {
        let visible = self.visible_ts();
        if let Some(live) = self.bitmap_segments.get(i) {
            let snap = live.load_snapshot()?;
            return Some(rizzdb_core::SnapshotInterval {
                lower: snap.lower,
                upper: visible.max(snap.upper),
            });
        }
        self.index_state(i)?.coverage(&self.locks, visible)
    }

    /// **Test only:** the last commit a representation's writer applied (its catch-up
    /// position, not a read bound). `None` for an unknown representation.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn rep_applied(&self, rep: crate::RepId) -> Option<Timestamp> {
        let crate::RepId::Index(i) = rep;
        if let Some(live) = self.bitmap_segments.get(i) {
            let (_, upper, ..) = live.status();
            return Some(upper);
        }
        Some(self.index_state(i)?.rep.applied())
    }

    /// An index's lifecycle state (synchronous).
    pub fn index_lifecycle(&self, i: IndexId) -> Option<Lifecycle> {
        if let Some(live) = self.bitmap_segments.get(i) {
            let (_, _, _, _, _, _, building, dropped) = live.status();
            return Some(if dropped {
                Lifecycle::Failed
            } else if building {
                Lifecycle::Building
            } else {
                Lifecycle::Attached
            });
        }
        Some(self.index_state(i)?.rep.lifecycle())
    }

    /// The number of rows in an index's dirty set D at its first position (`None` while not
    /// attached; measurement).
    pub fn index_dirty_len(&self, i: IndexId) -> Option<u64> {
        if let Some(live) = self.bitmap_segments.get(i) {
            let snap = live.load_snapshot()?;
            return Some(snap.dirty_after(0, snap.lower).len());
        }
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        Some(root.position(0).dirty.len())
    }

    /// **Measurement only:** the length of D at each position of bitmap index `i` (`None`
    /// while not attached).
    #[doc(hidden)]
    pub fn index_dirty_lens_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        if let Some(live) = self.bitmap_segments.get(i) {
            let snap = live.load_snapshot()?;
            return Some(
                (0..snap.positions.len())
                    .map(|p| snap.dirty_after(p, snap.lower).len())
                    .collect(),
            );
        }
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        Some(
            (0..root.positions.len())
                .map(|p| root.position(p).dirty.len())
                .collect(),
        )
    }

    /// **Test support:** the rows of D at position `p` of bitmap index `i`, ascending
    /// (`None` while not attached or for a position it lacks).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn index_dirty_rows(&self, i: IndexId, p: usize) -> Option<Vec<u64>> {
        if let Some(live) = self.bitmap_segments.get(i) {
            let snap = live.load_snapshot()?;
            return (p < snap.positions.len())
                .then(|| snap.dirty_after(p, snap.lower).iter().collect());
        }
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        (p < root.positions.len()).then(|| root.position(p).dirty.iter().collect())
    }

    /// **Measurement only:** rows that entered an index's dirty set D since it was registered,
    /// rebuilds and handover catch-up included (`None`: no such index).
    #[doc(hidden)]
    pub fn index_dirty_inserts(&self, i: IndexId) -> Option<u64> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return Some(
                live.dirty_inserts
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .sum(),
            );
        }
        Some(crate::index::IndexShared::sum(
            &self.index_state(i)?.dirty_inserts,
        ))
    }

    /// **Measurement only:** [`Self::index_dirty_inserts`] per position.
    #[doc(hidden)]
    pub fn index_dirty_inserts_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return Some(
                live.dirty_inserts
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .collect(),
            );
        }
        Some(
            self.index_state(i)?
                .dirty_inserts
                .iter()
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .collect(),
        )
    }

    /// **Measurement only:** per position, prune installs into the index's root and the rows
    /// they took out of D, since the index was registered (`None`: no such index).
    #[doc(hidden)]
    pub fn index_prunes_by_position(&self, i: IndexId) -> Option<Vec<[u64; 2]>> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return Some(vec![[0, 0]; live.positions.len()]);
        }
        let s = self.index_state(i)?;
        let load = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
        Some(
            s.prune_installs
                .iter()
                .zip(&s.rows_cleaned)
                .map(|(a, b)| [load(a), load(b)])
                .collect(),
        )
    }

    /// **Measurement only:** [`Self::index_unchanged_skips`] per position.
    #[doc(hidden)]
    pub fn index_unchanged_skips_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return Some(
                live.unchanged_skips
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .collect(),
            );
        }
        Some(
            self.index_state(i)?
                .unchanged_skips
                .iter()
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .collect(),
        )
    }

    /// **Measurement only:** mutations the writer of index `i` skipped because they keep the
    /// row's indexed value (ADR-0031), since it was registered, rebuilds included (`None`: no
    /// such index).
    #[doc(hidden)]
    pub fn index_unchanged_skips(&self, i: IndexId) -> Option<u64> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return Some(
                live.unchanged_skips
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .sum(),
            );
        }
        Some(crate::index::IndexShared::sum(
            &self.index_state(i)?.unchanged_skips,
        ))
    }

    /// Run-wide index counters.
    pub fn index_stats(&self) -> &IndexStats {
        &self.reps.index_stats
    }

    /// Begins a read-write transaction at the current snapshot (ADR-0017).
    pub fn begin(&self) -> Txn<'_> {
        let (pin, txn_id) = self.read_write_pin();
        Txn::new(EngineRef::Borrowed(self), pin, txn_id)
    }

    /// Begins a read-only transaction at the current snapshot (ADR-0017): it holds only the
    /// version horizon, rejects writes and never takes the commit mutex.
    pub fn begin_read_only(&self) -> Txn<'_> {
        Txn::new(EngineRef::Borrowed(self), self.read_only_pin(), TxnId::ZERO)
    }

    /// A read-only transaction at a historical timestamp, pinned while it lives. `ts` must be
    /// at or above the version horizon.
    pub fn read_at(&self, ts: Timestamp) -> Result<ReadTxn<'_>> {
        let pin = SnapshotRegistry::pin_at(
            &self.snapshots.registry,
            ts,
            &self.commit.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        )?;
        Ok(Txn::new(EngineRef::Borrowed(self), pin, TxnId::ZERO))
    }

    /// A read-write transaction's pin at the current snapshot and its id.
    fn read_write_pin(&self) -> (SnapshotPin, TxnId) {
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::ReadWrite,
            &*self.config.clock,
        );
        let txn_id = TxnId::new(self.snapshots.next_txn_id.fetch_add(1, Ordering::Relaxed));
        (pin, txn_id)
    }

    /// A read-only transaction's pin at the current snapshot.
    fn read_only_pin(&self) -> SnapshotPin {
        SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        )
    }

    /// Both GC horizons, computed now (ADR-0017).
    pub fn horizons(&self) -> Horizons {
        self.snapshots.registry.horizons(
            &self.commit.visible_ts,
            self.clock().now(),
            self.config.pin_policy.read_write_limit,
        )
    }

    /// The version horizon (the oldest pin of any kind, or `visible_ts`).
    pub fn horizon(&self) -> Timestamp {
        self.horizons().version
    }

    /// The oldest pin age and the pin count per kind and maintenance purpose (ADR-0017).
    pub fn pin_ages(&self) -> PinAges {
        self.snapshots.registry.ages(self.clock().now())
    }

    /// The coverage of a table: `[lower, visible_ts]` (ADR-0024 decision 3: a table no commit
    /// in `(applied_through, visible_ts]` touched has no version there).
    pub fn coverage(&self, table: TableId) -> Option<rizzdb_core::SnapshotInterval> {
        // `visible_ts` first: the lower bound only rises, and never above it.
        // `None` while the table's lower bound is above it: a table created by a DDL whose
        // snapshot is in the cell but whose `visible_ts` is not published yet.
        let upper = self.visible_ts();
        let lower = self.table(table)?.reader.lower();
        (lower <= upper).then_some(rizzdb_core::SnapshotInterval { lower, upper })
    }

    /// Number of live commit-stream subscriptions (tests: cancelled ones are dropped on the next
    /// publish).
    pub fn subscription_count(&self) -> usize {
        self.sequence_section().map_or(0, |s| s.subscriptions.len())
    }

    /// Number of pinned snapshots.
    #[cfg(feature = "testing")]
    pub fn pin_count(&self) -> usize {
        self.snapshots.registry.pin_count()
    }

    /// Heap of every attached index and sidecar representation: per bitmap index its published
    /// root and the writer's tables as of its last publication, plus resident `FtsStore` and
    /// `JsonBitmapStore` memory. Estimates from slot sizes and lengths. Loads each published
    /// root (a root-cell hold of an `Arc` clone each) and reads it with no lock: O(indexes +
    /// index values and chunks), no row work. Not counted: a bitmap index that is not attached
    /// (its build) and old roots readers still hold.
    pub fn representation_bytes(&self) -> RepresentationBytes {
        let mut out = RepresentationBytes {
            indexes: usize::try_from(self.bitmap_segments.memory_bytes()).unwrap_or(usize::MAX),
            fts: usize::try_from(self.fts.memory_bytes()).unwrap_or(usize::MAX),
            json_bitmap: usize::try_from(self.json_bitmaps.memory_bytes()).unwrap_or(usize::MAX),
        };
        for i in self.index_states() {
            if let rizzdb_index::rep::Root::Live(r) = &*i.rep.root.load(&self.locks) {
                let tables = i.tables_bytes.load(std::sync::atomic::Ordering::Relaxed);
                out.indexes += r.heap_bytes() + usize::try_from(tables).unwrap_or(usize::MAX);
            }
        }
        self.lsm_env.counters.set_index_bytes(out.total() as u64);
        out
    }
}

/// The heap of the attached indexes and sidecar representations ([`EngineInner::representation_bytes`], estimates).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepresentationBytes {
    /// The bitmap indexes' published roots (bitmaps, D) and their writers' tables (latest values,
    /// interned values, D maps).
    pub indexes: usize,
    /// Live `Fulltext` index memory (`FtsStore`, including MVCC recent-commit overlays).
    pub fts: usize,
    /// Live `JsonBitmap` index memory (`JsonBitmapStore`, including MVCC recent-commit overlays).
    pub json_bitmap: usize,
}

impl RepresentationBytes {
    /// The sum of every part.
    pub fn total(&self) -> usize {
        self.indexes
            .saturating_add(self.fts)
            .saturating_add(self.json_bitmap)
    }
}

/// A checkpoint's rows: each table's authority read at the checkpoint pin, one chunk of at most
/// `work_batch` row chains per authority hold (ADR-0019).
#[cfg(feature = "testing")]
pub(crate) struct EngineSource<'a> {
    pub engine: &'a EngineInner,
    pub ts: Timestamp,
    pub hook: Option<CheckpointHook>,
}

#[cfg(feature = "testing")]
impl CheckpointSource for EngineSource<'_> {
    fn next_chunk(
        &mut self,
        table: TableId,
        after: Option<rizzdb_core::RowId>,
    ) -> Result<rizzdb_core::RowChunk> {
        if let Some(hook) = &self.hook {
            hook(self.engine);
        }
        let t = self
            .engine
            .table(table)
            .ok_or(Error::UnknownTable { table })?;
        self.engine.debug_assert_readable(self.ts);
        crate::table::scan_chunk(&*t.reader, self.ts, after, self.engine.work_batch())
    }
}

/// A handle for transactions that does not borrow the engine (ADR-0039 decision 2):
/// `Clone + Send + Sync + 'static`, from [`crate::Engine::session`]. Its transactions are
/// [`OwnedTxn`]s. DDL and maintenance stay on `Engine`.
///
/// A session keeps the engine's shared state alive, not the engine open: once the `Engine`
/// handle drops (the close), `begin*` and every commit return `Error::Closed`, while the reads
/// of a live transaction keep working until it drops. The directory lock is released when the
/// last session and transaction drop (ADR-0039 decision 4). Its transactions' pins follow ADR
/// 0017's age limits unchanged (invariant 6: a pin keeps its snapshot readable).
#[derive(Clone)]
pub struct Session {
    inner: std::sync::Arc<EngineInner>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// A session of the engine whose shared state is `inner`.
    pub(crate) fn new(inner: std::sync::Arc<EngineInner>) -> Self {
        Self { inner }
    }

    /// Begins a read-write transaction at the current snapshot (ADR-0017), as
    /// `Engine::begin`.
    ///
    /// # Errors
    ///
    /// `Closed` after the engine's close.
    pub fn begin(&self) -> Result<OwnedTxn> {
        self.inner.close.check()?;
        let (pin, txn_id) = self.inner.read_write_pin();
        Ok(Txn::new(EngineRef::Shared(self.inner.clone()), pin, txn_id))
    }

    /// Begins a read-only transaction at the current snapshot (ADR-0017), as
    /// `Engine::begin_read_only`.
    ///
    /// # Errors
    ///
    /// `Closed` after the engine's close.
    pub fn begin_read_only(&self) -> Result<OwnedTxn> {
        self.inner.close.check()?;
        let pin = self.inner.read_only_pin();
        Ok(Txn::new(
            EngineRef::Shared(self.inner.clone()),
            pin,
            TxnId::ZERO,
        ))
    }

    /// Begins a read-only transaction at historical timestamp `ts`, pinned while it lives
    /// (ADR-0017), as `Engine::read_at`. `ts` must be at or above the version horizon and at or
    /// below `visible_ts`.
    ///
    /// # Errors
    ///
    /// `Closed` after the engine's close; `SnapshotTooOld` if `ts` is outside the readable
    /// range.
    pub fn read_at(&self, ts: Timestamp) -> Result<OwnedTxn> {
        self.inner.close.check()?;
        let pin = SnapshotRegistry::pin_at(
            &self.inner.snapshots.registry,
            ts,
            &self.inner.commit.visible_ts,
            PinKind::ReadOnly,
            &*self.inner.config.clock,
        )?;
        Ok(Txn::new(
            EngineRef::Shared(self.inner.clone()),
            pin,
            TxnId::ZERO,
        ))
    }

    /// Makes every commit assigned so far durable (ADR-0023 decision 4) and returns
    /// `durable_ts` after the sync, as `Engine::sync`.
    ///
    /// # Errors
    ///
    /// `Closed` after the engine's close; `Poisoned` if the engine was poisoned before;
    /// `CommitOutcomeUnknown` if the sync failed.
    pub fn sync(&self) -> Result<Timestamp> {
        self.inner.close.check()?;
        self.inner.sync()
    }

    /// The highest commit timestamp visible to new snapshots.
    pub fn visible_ts(&self) -> Timestamp {
        self.inner.visible_ts()
    }

    /// A point-in-time snapshot of engine-wide metrics (timestamps, WAL, GC/retention, LSM,
    /// block cache, and secondary indexes).
    pub fn metrics(&self) -> crate::EngineMetrics {
        self.inner.metrics()
    }

    /// Whether the engine was closed (its `Engine` handle dropped).
    pub fn is_closed(&self) -> bool {
        self.inner.close.is_closed()
    }

    /// **Test only:** the engine's shared state (its watermarks and test hooks), also after
    /// the close.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn inner(&self) -> &EngineInner {
        &self.inner
    }
}

// ADR-0039: a session and its transactions leave the engine's borrow.
const _: () = {
    const fn owned<T: Send + Sync + Clone + 'static>() {}
    const fn sendable<T: Send + 'static>() {}
    owned::<Session>();
    sendable::<OwnedTxn>();
};
