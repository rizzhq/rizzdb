//! Column projection lifecycle and maintenance (Phase 4 spec, "Lifecycle", "Compaction"), and
//! the projection read paths of [`Txn`] (Phase 11 item 4).
//!
//! `maintain()` is the only code that changes a projection's structure. Locks: the projection map
//! is a leaf; the store lock and a projection lock are never held together.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;

use nexdb_column::{DeltaStore, Overlay, Segment};
use nexdb_core::{
    Batch, ColumnId, DataType, Error, PartitionId, ProjectionDef, ProjectionId, Result, Row, RowId,
    SnapshotInterval, TableDef, Timestamp, Value, ValueRange,
};
use nexdb_log::{MutationOp, Record};

use crate::EngineInner;
use crate::locks::LockClass;
use crate::registry::SnapshotPin;
use crate::stream::Subscription;
use crate::sync::{Arc, Ordering, RwLock, read};
use crate::txn::{Txn, WriteOp};

/// Lifecycle of a projection (shared with Phase 5 indexes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// Waiting to be built (new, recovered, or reset after a disconnect).
    Registered,
    /// Built and consuming the stream, behind `visible_ts`.
    CatchingUp,
    /// Built and caught up (informational).
    Ready,
}

struct Pending {
    segment: Arc<Segment>,
    t0: Timestamp,
    /// Holds the version horizon at `t0` until installed or cancelled.
    pin: SnapshotPin,
    epoch: u64,
}

pub(crate) struct ProjectionState {
    pub def: ProjectionDef,
    pub types: Vec<DataType>,
    pub lifecycle: Lifecycle,
    pub segment: Option<Arc<Segment>>,
    pub delta: DeltaStore,
    pub complete_through: Timestamp,
    last_received: Timestamp,
    pruned: Timestamp,
    subscription: Option<std::sync::Arc<Subscription>>,
    epoch: u64,
    pending: Option<Pending>,
    compact_requested: bool,
    /// The current segment was built by a compaction.
    pub from_compaction: bool,
}

/// Run-wide counters for tests and measurements.
#[derive(Debug, Default)]
pub struct ProjectionStats {
    /// Segment builds (initial and after a disconnect).
    pub builds: AtomicUsize,
    /// Resets after a disconnected subscription.
    pub resets: AtomicUsize,
    /// Finished compactions.
    pub compactions: AtomicUsize,
    /// Pending compactions discarded by a reset.
    pub discarded_compactions: AtomicUsize,
    /// Column-path scans answered.
    pub column_scans: AtomicUsize,
    /// Column-path scans that merged a non-empty segment with delta rows.
    pub merged_scans: AtomicUsize,
    /// Column-path scans on a segment built by compaction, above its `T0`.
    pub post_compaction_scans: AtomicUsize,
    /// Scans that skipped at least one block by zone map.
    pub pruned_scans: AtomicUsize,
    /// Segment rows hidden by delta tombstones, summed over scans.
    pub hidden_by_tombstone: AtomicUsize,
    /// Rows written into segments by builds and compactions (Phase 7).
    pub rows_built: AtomicUsize,
    /// Time spent building segments, in nanoseconds (Phase 7).
    pub build_nanos: std::sync::atomic::AtomicU64,
}

impl ProjectionState {
    pub fn new(def: ProjectionDef, table: &TableDef) -> Self {
        let types: Vec<DataType> = def
            .columns
            .iter()
            .map(|c| table.columns[c.index()].data_type)
            .collect();
        let delta = DeltaStore::new(&types);
        Self {
            def,
            types,
            lifecycle: Lifecycle::Registered,
            segment: None,
            delta,
            complete_through: Timestamp::ZERO,
            last_received: Timestamp::ZERO,
            pruned: Timestamp::ZERO,
            subscription: None,
            epoch: 0,
            pending: None,
            compact_requested: false,
            from_compaction: false,
        }
    }

    /// `[max(T0, pruned), complete_through]`, or `None` while not built. May be empty.
    pub fn coverage(&self) -> Option<SnapshotInterval> {
        let segment = self.segment.as_ref()?;
        (self.lifecycle != Lifecycle::Registered).then(|| SnapshotInterval {
            lower: segment.t0().max(self.pruned),
            upper: self.complete_through,
        })
    }

    fn reset(&mut self, stats: &ProjectionStats) {
        if self.pending.take().is_some() {
            stats.discarded_compactions.fetch_add(1, Ordering::Relaxed);
        }
        self.lifecycle = Lifecycle::Registered;
        self.segment = None;
        self.delta = DeltaStore::new(&self.types);
        self.complete_through = Timestamp::ZERO;
        self.last_received = Timestamp::ZERO;
        self.pruned = Timestamp::ZERO;
        self.subscription = None;
        self.from_compaction = false;
        self.epoch += 1;
        stats.resets.fetch_add(1, Ordering::Relaxed);
    }

    /// Applies queued records; returns whether any were received. Disconnect → reset.
    fn pump(&mut self, max: usize, stats: &ProjectionStats) -> bool {
        let Some(sub) = self.subscription.clone() else {
            return false;
        };
        if sub.disconnected() {
            self.reset(stats);
            return true;
        }
        let records = sub.take(max);
        for record in &records {
            let ts = record.commit_ts();
            assert_eq!(
                ts,
                self.last_received.next(),
                "commit stream gap for projection {}",
                self.def.id
            );
            self.last_received = ts;
            if ts <= self.complete_through {
                continue; // already in a segment built after a lagging consumer
            }
            debug_assert!(
                self.segment.as_ref().is_none_or(|s| ts > s.t0()),
                "a record at or below the segment's T0 reached the delta"
            );
            if let Record::Commit(c) = record.as_ref() {
                for m in c.mutations.iter().filter(|m| m.table == self.def.table) {
                    let values = match &m.op {
                        MutationOp::Put(row) => Some(project(&self.def.columns, row)),
                        MutationOp::Delete => None,
                    };
                    self.delta.apply(m.row_id, ts, values.as_deref());
                }
            }
            self.complete_through = ts;
        }
        !records.is_empty()
    }
}

/// Cancels the projection's pending compaction if `cancel(pin)` holds: drops it with its
/// maintenance pin and clears the request (compaction is optional work, requested again
/// later; Phase 10 spec, review finding 3). Returns whether it cancelled.
pub(crate) fn cancel_pending(
    locks: &crate::locks::LockStats,
    state: &RwLock<ProjectionState>,
    cancel: impl FnOnce(&SnapshotPin) -> bool,
) -> bool {
    let mut s = locks.write(state, LockClass::Projection);
    if !s.pending.as_ref().is_some_and(|p| cancel(&p.pin)) {
        return false;
    }
    s.pending = None;
    s.compact_requested = false;
    true
}

pub(crate) fn project(columns: &[ColumnId], row: &Row) -> Vec<Value> {
    columns
        .iter()
        .map(|c| row.values()[c.index()].clone())
        .collect()
}

/// The projection map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Projections = RwLock<BTreeMap<ProjectionId, Arc<RwLock<ProjectionState>>>>;

impl EngineInner {
    /// Builds a segment of `p` from the row store at `ts` (caller holds a pin at `ts`).
    fn build_segment(
        &self,
        def: &ProjectionDef,
        types: &[DataType],
        ts: Timestamp,
    ) -> Arc<Segment> {
        #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": build_nanos only
        let started = std::time::Instant::now();
        let authority = self.authority(def.table).expect("projected table exists");
        let rows: Vec<(RowId, Vec<Value>)> =
            crate::authority::scan_in_chunks(&*authority, ts, self.work_batch())
                .into_iter()
                .map(|(id, row)| (id, project(&def.columns, &row)))
                .collect();
        let n = rows.len();
        let segment = Arc::new(Segment::build(ts, types, self.config.block_rows, rows));
        let stats = &self.projection_stats;
        stats.builds.fetch_add(1, Ordering::Relaxed);
        stats.rows_built.fetch_add(n, Ordering::Relaxed);
        stats.build_nanos.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        segment
    }

    /// One maintenance step for one projection; returns whether it made progress.
    pub(crate) fn maintain_projection(&self, state: &RwLock<ProjectionState>) -> bool {
        let (lifecycle, def, types) = {
            let s = self.locks.read(state, LockClass::Projection);
            (s.lifecycle, s.def.clone(), s.types.clone())
        };
        if lifecycle == Lifecycle::Registered {
            let Ok((tb, pin, sub)) = self.subscribe_at_current() else {
                return false;
            };
            let segment = self.build_segment(&def, &types, tb);
            drop(pin);
            let mut s = self.locks.write(state, LockClass::Projection);
            s.delta = DeltaStore::for_segment(&segment);
            s.segment = Some(segment);
            s.complete_through = tb;
            s.last_received = tb;
            s.subscription = Some(sub);
            s.epoch += 1;
            s.from_compaction = false;
            let visible = Timestamp::new(self.visible_ts.load(Ordering::Acquire));
            s.lifecycle = if tb >= visible {
                Lifecycle::Ready
            } else {
                Lifecycle::CatchingUp
            };
            return true;
        }
        let mut progress = {
            let mut s = self.locks.write(state, LockClass::Projection);
            let before = s.last_received.get();
            let progress = s.pump(self.pump_batch(), &self.projection_stats);
            // Work: records pumped (ADR 0019 items).
            let records = s.last_received.get().saturating_sub(before);
            s.work(usize::try_from(records).unwrap_or(usize::MAX));
            progress
        };
        // Compaction Finish, or Begin.
        let (pending, requested, epoch) = {
            let s = self.locks.read(state, LockClass::Projection);
            (
                s.pending.is_some(),
                s.compact_requested && s.lifecycle != Lifecycle::Registered,
                s.epoch,
            )
        };
        if pending {
            let mut s = self.locks.write(state, LockClass::Projection);
            if let Some(p) = s.pending.take() {
                let t0 = s.segment.as_ref().map_or(Timestamp::ZERO, |seg| seg.t0());
                debug_assert_eq!(
                    p.epoch, s.epoch,
                    "only a reset intervenes, and it clears pending"
                );
                if p.epoch == s.epoch && p.t0 >= t0 {
                    s.delta = s.delta.after(p.t0, &p.segment);
                    // Exempt work until Phase 11 (Phase 10 spec): delta versions copied.
                    let copied = s.delta.version_count();
                    s.exempt_work(copied);
                    s.complete_through = s.complete_through.max(p.t0);
                    s.segment = Some(p.segment);
                    s.from_compaction = true;
                    s.epoch += 1;
                    s.compact_requested = false;
                    self.projection_stats
                        .compactions
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            progress = true;
        } else if requested {
            let pin = crate::registry::SnapshotRegistry::pin_current(
                &self.registry,
                &self.visible_ts,
                crate::registry::PinKind::Maintenance(
                    crate::registry::MaintenancePurpose::Compaction,
                ),
                self.clock(),
            );
            let t0 = pin.ts();
            let segment = self.build_segment(&def, &types, t0);
            let mut s = self.locks.write(state, LockClass::Projection);
            if s.epoch == epoch && s.lifecycle != Lifecycle::Registered {
                s.pending = Some(Pending {
                    segment,
                    t0,
                    pin,
                    epoch,
                });
            }
            progress = true;
        }
        let visible = Timestamp::new(self.visible_ts.load(Ordering::Acquire));
        let mut s = self.locks.write(state, LockClass::Projection);
        if s.lifecycle == Lifecycle::CatchingUp && s.complete_through >= visible {
            s.lifecycle = Lifecycle::Ready;
        }
        progress
    }

    /// Prunes every projection's delta at `horizon` (called by GC after the store lock is
    /// released; Phase 10 spec, "Incremental representation prunes"): first the coverage
    /// lower bound rises (before anything is removed), then steps of at most `work_batch`
    /// change-list entries, one write hold each, then slot compaction if due (exempt work).
    pub(crate) fn prune_projections(&self, horizon: Timestamp) {
        for state in self.projection_states() {
            {
                let mut s = self.locks.write(&state, LockClass::Projection);
                s.pruned = s.pruned.max(horizon);
            }
            loop {
                let mut s = self.locks.write(&state, LockClass::Projection);
                let step = s.delta.prune_step(horizon, self.work_batch());
                s.work(step.work);
                if !step.more {
                    break;
                }
            }
            let mut s = self.locks.write(&state, LockClass::Projection);
            let copied = s.delta.compact_slots();
            s.exempt_work(copied);
        }
    }

    /// Cancels every pending compaction for which `cancel(pin age, pin ts)` holds, dropping
    /// its maintenance pin (Phase 10 spec, review finding 3); returns how many.
    pub(crate) fn cancel_compactions(
        &self,
        cancel: impl Fn(std::time::Duration, Timestamp) -> bool,
    ) -> u64 {
        let now = self.clock().now();
        let n = self
            .projection_states()
            .iter()
            .filter(|state| {
                cancel_pending(&self.locks, state, |pin| {
                    cancel(now.saturating_since(pin.created()), pin.ts())
                })
            })
            .count() as u64;
        self.retention
            .cancelled_compactions
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        n
    }

    /// Requests a compaction of `p` (performed by maintenance in two steps).
    /// A cancelled compaction (see [`cancel_pending`]) must be requested again.
    pub(crate) fn request_compaction(&self, p: ProjectionId) {
        if let Some(state) = self.projection_state(p) {
            self.locks
                .write(&state, LockClass::Projection)
                .compact_requested = true;
        }
    }

    pub(crate) fn projection_states(&self) -> Vec<Arc<RwLock<ProjectionState>>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.projections).values().cloned().collect()
    }

    pub(crate) fn projection_state(&self, p: ProjectionId) -> Option<Arc<RwLock<ProjectionState>>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.projections).get(&p).cloned()
    }
}

/// Projection read paths of [`Txn`] (Phase 11 item 4: split out of `txn.rs`, unchanged).
impl Txn<'_> {
    /// Resolves and validates a projection scan: projection in the snapshot's catalog, then the
    /// filter column (must be projected) and its type.
    fn projection_query(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<(ProjectionDef, Vec<DataType>, Option<usize>)> {
        let store = self.engine.store_read();
        let def = store
            .catalog
            .projection_def(self.snapshot.catalog_version, p)?
            .clone();
        let table = store
            .catalog
            .table_def(self.snapshot.catalog_version, def.table)?;
        let types = def
            .columns
            .iter()
            .map(|c| table.columns[c.index()].data_type)
            .collect();
        let position = match filter {
            None => None,
            Some(f) => {
                let pos = def
                    .columns
                    .iter()
                    .position(|c| *c == f.column)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "filter column is not in the projection".to_owned(),
                    })?;
                f.validate(table.columns[f.column.index()].data_type)?;
                Some(pos)
            }
        };
        Ok((def, types, position))
    }

    /// The write-set overlay for projected rows: own rows of the table are removed, then own
    /// inserted and updated rows are added projected and filtered.
    fn overlay_projected(
        &self,
        def: &ProjectionDef,
        rows: Vec<(RowId, Vec<Value>)>,
        filter: Option<(usize, &ValueRange)>,
    ) -> Vec<(RowId, Vec<Value>)> {
        let mut out: BTreeMap<RowId, Vec<Value>> = rows.into_iter().collect();
        for ((t, id), op) in &self.writes {
            if *t != def.table {
                continue;
            }
            out.remove(id);
            if let WriteOp::Insert(row) | WriteOp::Update(row) = op {
                let values = project(&def.columns, row);
                if filter.is_none_or(|(c, f)| f.matches(&values[c])) {
                    out.insert(*id, values);
                }
            }
        }
        out.into_iter().collect()
    }

    /// The transaction's own writes to the projection's table, projected (Phase 7b spec).
    fn projected_overlay(&self, def: &ProjectionDef) -> Overlay {
        self.writes
            .range((def.table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == def.table)
            .map(|((_, id), op)| {
                let values = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row) => Some(project(&def.columns, row)),
                    WriteOp::Delete(_) => None,
                };
                (*id, values)
            })
            .collect()
    }

    /// Projection scan through the column path (ADR 0007); `NotCovered` if the projection cannot
    /// answer this snapshot. Rows in `RowId` order, with the write-set overlay.
    pub(crate) fn scan_projection_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let all: Vec<usize> = (0..def.columns.len()).collect();
        self.scan_positions(p, &def, &all, position.zip(filter))
    }

    /// [`Txn::scan_projection`] returning only `columns` (projected columns, in this order;
    /// Phase 7b spec, "Transaction API"); only they are decoded.
    pub(crate) fn scan_projection_columns_unguarded(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let positions = columns
            .iter()
            .map(|c| {
                def.columns
                    .iter()
                    .position(|x| x == c)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "column is not in the projection".to_owned(),
                    })
            })
            .collect::<Result<Vec<usize>>>()?;
        self.scan_positions(p, &def, &positions, position.zip(filter))
    }

    fn scan_positions(
        &self,
        p: ProjectionId,
        def: &ProjectionDef,
        positions: &[usize],
        filter: Option<(usize, &ValueRange)>,
    ) -> Result<Batch> {
        let overlay = self.projected_overlay(def);
        let state = self
            .engine
            .projection_state(p)
            .ok_or(Error::UnknownProjection { projection: p })?;
        let ts = self.snapshot.read_ts;
        let mut s = self.engine.locks.read(&state, LockClass::Projection);
        let coverage = s.coverage();
        let Some(segment) = s
            .segment
            .clone()
            .filter(|_| coverage.is_some_and(|c| c.contains(ts)))
        else {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage,
            });
        };
        let (batch, stats) = s
            .delta
            .merge_scan(&segment, ts, positions, filter, &overlay);
        // Exempt work until Phase 11 (Phase 10 spec): segment rows plus delta rows visited.
        let visited = segment.len() + s.delta.rows();
        s.exempt_work(visited);
        let counters = &self.engine.projection_stats;
        counters.column_scans.fetch_add(1, Ordering::Relaxed);
        if !segment.is_empty() && stats.delta_rows > 0 {
            counters.merged_scans.fetch_add(1, Ordering::Relaxed);
        }
        if s.from_compaction && ts > segment.t0() {
            counters
                .post_compaction_scans
                .fetch_add(1, Ordering::Relaxed);
        }
        if stats.pruned_blocks > 0 {
            counters.pruned_scans.fetch_add(1, Ordering::Relaxed);
        }
        counters
            .hidden_by_tombstone
            .fetch_add(stats.hidden_by_tombstone, Ordering::Relaxed);
        Ok(batch)
    }

    /// The projection scan computed from the row store: the reference and fallback path.
    pub(crate) fn scan_projected_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, types, position) = self.projection_query(p, filter)?;
        let rows: Vec<(RowId, Vec<Value>)> = self
            .scan_committed(&*self.authority_of(def.table))
            .into_iter()
            .map(|(id, row)| (id, project(&def.columns, &row)))
            .filter(|(_, values)| {
                position
                    .zip(filter)
                    .is_none_or(|(c, f)| f.matches(&values[c]))
            })
            .collect();
        Ok(Batch::from_rows(
            &types,
            self.overlay_projected(&def, rows, position.zip(filter)),
        ))
    }

    /// Values of `ids` from the first projection that covers `read_ts`; `None` if none does
    /// (or, counted in `fetch_fallbacks`, if the projection lacks a row).
    pub(crate) fn fetch_from_projections(
        &self,
        projections: &[ProjectionDef],
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Option<Batch> {
        let ts = self.snapshot.read_ts;
        let stats = &self.engine.index_stats;
        for p in projections {
            let Some(state) = self.engine.projection_state(p.id) else {
                continue;
            };
            let mut s = self.engine.locks.read(&state, LockClass::Projection);
            let Some(segment) = s
                .segment
                .clone()
                .filter(|_| s.coverage().is_some_and(|c| c.contains(ts)))
            else {
                continue;
            };
            // Exempt work until Phase 11 (Phase 10 spec, projection reads): rows fetched.
            s.exempt_work(ids.len());
            let positions: Vec<usize> = columns
                .iter()
                .map(|c| p.columns.iter().position(|x| x == c).expect("projected"))
                .collect();
            return match s.delta.fetch(&segment, ts, ids, &positions) {
                Some(batch) => {
                    stats.projection_fetches.fetch_add(1, Ordering::Relaxed);
                    Some(batch)
                }
                None => {
                    debug_assert!(false, "projection {} lacks an index row", p.id);
                    stats.fetch_fallbacks.fetch_add(1, Ordering::Relaxed);
                    None
                }
            };
        }
        None
    }

    /// Whether projection `p` covers the snapshot now (checked under its lock, released).
    pub(crate) fn projection_covers(&self, p: ProjectionId) -> bool {
        self.engine.projection_state(p).is_some_and(|state| {
            let s = self.engine.locks.read(&state, LockClass::Projection);
            s.coverage()
                .is_some_and(|c| c.contains(self.snapshot.read_ts))
        })
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, TableId};
    use nexdb_log::CommitRecord;

    #[test]
    #[should_panic(expected = "commit stream gap")]
    fn a_gap_in_the_stream_panics() {
        let table = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: ColumnId::ZERO,
        };
        let def = ProjectionDef {
            id: ProjectionId::ZERO,
            name: "p".to_owned(),
            table: TableId::ZERO,
            columns: vec![ColumnId::ZERO],
        };
        let mut state = ProjectionState::new(def, &table);
        let sub = std::sync::Arc::new(Subscription::new(8));
        state.subscription = Some(sub.clone());
        state.lifecycle = Lifecycle::CatchingUp;
        state.last_received = Timestamp::new(2);
        state.complete_through = Timestamp::new(2);
        sub.push(std::sync::Arc::new(Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(4),
            txn_id: nexdb_core::TxnId::new(1),
            catalog_version: nexdb_core::CatalogVersion::new(1),
            mutations: Vec::new(),
        })));
        state.pump(8, &ProjectionStats::default());
    }
}
