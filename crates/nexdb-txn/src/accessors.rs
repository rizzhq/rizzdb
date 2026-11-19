//! Engine accessors (Phase 19 split of `lib.rs`): transaction entry, horizons and pins,
//! commit-stream subscription, projection and index accessors, the id lease, representation
//! bytes and the engine as a checkpoint source.

use nexdb_core::{Error, IndexId, ProjectionId, Result, TableId, Timestamp, TxnId};
use nexdb_log::CheckpointSource;

use crate::authority::lock_manifest;
use crate::sync::Ordering;
use crate::{
    CheckpointHook, EngineInner, Horizons, IndexStats, Lifecycle, MaintenancePurpose, PinAges,
    PinKind, ProjectionStats, ReadTxn, SnapshotPin, SnapshotRegistry, Subscription, Txn, root,
};

impl EngineInner {
    /// **Test only:** allocates (and discards) the ids left in the durable id lease, so the
    /// next allocation extends it (a lease extension inside a flush or compaction; Phase 13b
    /// item 7). Returns how many it used. The ids name no file (gaps are allowed).
    ///
    /// # Errors
    ///
    /// An allocation's error.
    #[doc(hidden)]
    pub fn use_up_file_id_lease(&self) -> Result<u64> {
        let (mut m, _rank) = lock_manifest(&self.manifest);
        let n = m.lease_remaining();
        for _ in 0..n {
            m.allocate()?;
        }
        Ok(n)
    }

    /// Subscribes to the commit stream at the current snapshot: returns `Tb = visible_ts`, a pin
    /// at `Tb`, and a subscription whose first record is `Tb + 1`. Taken under the commit lock,
    /// so no record is published between choosing `Tb` and registering (ADR 0003); with
    /// maintenance priority, so a handover cannot starve before its build starts.
    pub fn subscribe_at_current(
        &self,
    ) -> Result<(Timestamp, SnapshotPin, std::sync::Arc<Subscription>)> {
        let Some(mut section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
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

    /// A projection's current coverage `[lower, visible_ts]` (`None` while not attached).
    pub fn projection_coverage(&self, p: ProjectionId) -> Option<nexdb_core::SnapshotInterval> {
        self.projection_interval(p)?
    }

    /// Number of entries (versions) in a projection's delta log (Phase 7 measurements; 0
    /// while not attached).
    pub fn projection_delta_len(&self, p: ProjectionId) -> Option<usize> {
        let shared = self.projection_state(p)?;
        Some(
            shared
                .rep
                .attached_root(&self.locks)
                .map_or(0, |root| root.delta.version_count()),
        )
    }

    /// A projection's lifecycle state.
    pub fn projection_lifecycle(&self, p: ProjectionId) -> Option<Lifecycle> {
        Some(self.projection_state(p)?.rep.lifecycle())
    }

    /// Run-wide projection counters.
    pub fn projection_stats(&self) -> &ProjectionStats {
        &self.projection_stats
    }

    /// An index's current coverage (`None` while not built).
    pub fn index_coverage(&self, i: IndexId) -> Option<nexdb_core::SnapshotInterval> {
        let visible = self.visible_ts();
        self.index_state(i)?.coverage(&self.locks, visible)
    }

    /// **Test only:** the last commit a representation's writer applied (its catch-up
    /// position; Phase 21: not a read bound). `None` for an unknown representation.
    #[doc(hidden)]
    pub fn rep_applied(&self, rep: crate::RepId) -> Option<Timestamp> {
        match rep {
            crate::RepId::Projection(p) => Some(self.projection_state(p)?.rep.applied()),
            crate::RepId::Index(i) => Some(self.index_state(i)?.rep.applied()),
        }
    }

    /// An index's lifecycle state (Phase 11: synchronous).
    pub fn index_lifecycle(&self, i: IndexId) -> Option<Lifecycle> {
        Some(self.index_state(i)?.rep.lifecycle())
    }

    /// The number of rows in an index's dirty set D at its first position (`None` while not
    /// attached; measurement).
    pub fn index_dirty_len(&self, i: IndexId) -> Option<u64> {
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        Some(root.position(0).dirty.len())
    }

    /// **Measurement only** (Phase 24b item 10): the length of D at each position of bitmap
    /// index `i` (`None` while not attached).
    #[doc(hidden)]
    pub fn index_dirty_lens_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        Some(
            (0..root.positions.len())
                .map(|p| root.position(p).dirty.len())
                .collect(),
        )
    }

    /// **Test support** (Phase 24b item 9, the cross-check): the rows of D at position `p` of
    /// bitmap index `i`, ascending (`None` while not attached or for a position it lacks).
    #[doc(hidden)]
    pub fn index_dirty_rows(&self, i: IndexId, p: usize) -> Option<Vec<u64>> {
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        (p < root.positions.len()).then(|| root.position(p).dirty.iter().collect())
    }

    /// **Measurement only:** rows that entered an index's dirty set D since it was registered,
    /// rebuilds and handover catch-up included (`None`: no such index; Phase 22 item 0, exit 6).
    #[doc(hidden)]
    pub fn index_dirty_inserts(&self, i: IndexId) -> Option<u64> {
        Some(crate::index::IndexShared::sum(
            &self.index_state(i)?.dirty_inserts,
        ))
    }

    /// **Measurement only:** [`Self::index_dirty_inserts`] per position (Phase 24b).
    #[doc(hidden)]
    pub fn index_dirty_inserts_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        Some(
            self.index_state(i)?
                .dirty_inserts
                .iter()
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .collect(),
        )
    }

    /// **Measurement only** (Phase 24b, review of items 9–10, M2): per position, prune
    /// installs into the index's root and the rows they took out of D, since the index was
    /// registered (`None`: no such index).
    #[doc(hidden)]
    pub fn index_prunes_by_position(&self, i: IndexId) -> Option<Vec<[u64; 2]>> {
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

    /// **Measurement only:** [`Self::index_unchanged_skips`] per position (Phase 24b).
    #[doc(hidden)]
    pub fn index_unchanged_skips_by_position(&self, i: IndexId) -> Option<Vec<u64>> {
        Some(
            self.index_state(i)?
                .unchanged_skips
                .iter()
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .collect(),
        )
    }

    /// **Measurement only:** mutations the writer of index `i` skipped because they keep the
    /// row's indexed value (ADR 0031), since it was registered, rebuilds included (`None`: no
    /// such index; Phase 24 exit 1).
    #[doc(hidden)]
    pub fn index_unchanged_skips(&self, i: IndexId) -> Option<u64> {
        Some(crate::index::IndexShared::sum(
            &self.index_state(i)?.unchanged_skips,
        ))
    }

    /// Run-wide index counters.
    pub fn index_stats(&self) -> &IndexStats {
        &self.index_stats
    }

    /// Begins a read-write transaction at the current snapshot (ADR 0017).
    pub fn begin(&self) -> Txn<'_> {
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::ReadWrite,
            &*self.config.clock,
        );
        let txn_id = TxnId::new(self.next_txn_id.fetch_add(1, Ordering::Relaxed));
        Txn::new(self, pin, txn_id)
    }

    /// Begins a read-only transaction at the current snapshot (ADR 0017): it holds only the
    /// version horizon, rejects writes and never takes the commit mutex.
    pub fn begin_read_only(&self) -> Txn<'_> {
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        );
        Txn::new(self, pin, TxnId::ZERO)
    }

    /// A read-only transaction at a historical timestamp, pinned while it lives. `ts` must be
    /// at or above the version horizon.
    pub fn read_at(&self, ts: Timestamp) -> Result<ReadTxn<'_>> {
        let pin = SnapshotRegistry::pin_at(
            &self.registry,
            ts,
            &self.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        )?;
        Ok(Txn::new(self, pin, TxnId::ZERO))
    }

    /// Both GC horizons, computed now (ADR 0017).
    pub fn horizons(&self) -> Horizons {
        self.registry.horizons(
            &self.visible_ts,
            self.clock().now(),
            self.config.pin_policy.read_write_limit,
        )
    }

    /// The version horizon (the oldest pin of any kind, or `visible_ts`).
    pub fn horizon(&self) -> Timestamp {
        self.horizons().version
    }

    /// The oldest pin age and the pin count per kind and maintenance purpose (ADR 0017).
    pub fn pin_ages(&self) -> PinAges {
        self.registry.ages(self.clock().now())
    }

    /// The coverage of a table: `[lower, visible_ts]` (ADR 0024 decision 3: a table no commit
    /// in `(applied_through, visible_ts]` touched has no version there).
    pub fn coverage(&self, table: TableId) -> Option<nexdb_core::SnapshotInterval> {
        // `visible_ts` first: the lower bound only rises, and never above it.
        // `None` while the table's lower bound is above it: a table created by a DDL whose
        // snapshot is in the cell but whose `visible_ts` is not published yet.
        let upper = self.visible_ts();
        let lower = self.table(table)?.reader.lower();
        (lower <= upper).then_some(nexdb_core::SnapshotInterval { lower, upper })
    }

    /// Number of live commit-stream subscriptions (tests: cancelled ones are dropped on the next
    /// publish).
    pub fn subscription_count(&self) -> usize {
        self.sequence_section().map_or(0, |s| s.subscriptions.len())
    }

    /// Number of pinned snapshots.
    pub fn pin_count(&self) -> usize {
        self.registry.pin_count()
    }

    /// Heap of every attached projection and index (Phase 14 spec, "Out": representations are
    /// resident, reported here and not part of `LsmConfig::memory_budget`): per projection its
    /// published segment and delta log ([`nexdb_column::Segment::heap_bytes`],
    /// [`nexdb_column::DeltaRoot::heap_bytes`]), per index its published root and the writer's
    /// tables as of its last publication. Estimates from slot sizes and lengths. Loads each
    /// published root (a root-cell hold of an `Arc` clone each) and reads it with no lock:
    /// O(representations + segment blocks + index values and chunks), no row work. Not
    /// counted: a representation that is not attached (its build), a swap's follower
    /// generation, and old generations readers still hold.
    pub fn representation_bytes(&self) -> RepresentationBytes {
        let mut out = RepresentationBytes::default();
        for p in self.projection_states() {
            if let root::Root::Live(r) = &*p.rep.root.load(&self.locks) {
                out.segments += r.delta.segment.heap_bytes();
                out.deltas += r.delta.heap_bytes();
            }
        }
        for i in self.index_states() {
            if let root::Root::Live(r) = &*i.rep.root.load(&self.locks) {
                let tables = i.tables_bytes.load(std::sync::atomic::Ordering::Relaxed);
                out.indexes += r.heap_bytes() + usize::try_from(tables).unwrap_or(usize::MAX);
            }
        }
        out
    }
}

/// The heap of the attached projections and indexes ([`EngineInner::representation_bytes`],
/// estimates; Phase 14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepresentationBytes {
    /// The projections' published segments.
    pub segments: usize,
    /// The projections' published delta logs (chunks, arenas, runs, row sets).
    pub deltas: usize,
    /// The indexes' published roots (bitmaps, D) and their writers' tables (latest values,
    /// interned values, D maps).
    pub indexes: usize,
}

impl RepresentationBytes {
    /// The sum of every part.
    pub fn total(&self) -> usize {
        self.segments + self.deltas + self.indexes
    }
}

/// A checkpoint's rows: each table's authority read at the checkpoint pin, one chunk of at most
/// `work_batch` row chains per authority hold (ADR 0019).
pub(crate) struct EngineSource<'a> {
    pub engine: &'a EngineInner,
    pub ts: Timestamp,
    pub hook: Option<CheckpointHook>,
}

impl CheckpointSource for EngineSource<'_> {
    fn next_chunk(
        &mut self,
        table: TableId,
        after: Option<nexdb_core::RowId>,
    ) -> Result<nexdb_core::RowChunk> {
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
