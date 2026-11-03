//! Bitmap index lifecycle, maintenance and pruning (Phase 5 spec, "Index state", ADR 0008), and
//! the index read paths of [`Txn`] (Phase 11 item 4).
//!
//! Maintenance is the only code that sets bits; pruning only removes bits. Locks: the index map
//! is a leaf; the store lock and an index lock are never held together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;

use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, PartitionId, ProjectionDef, Result, Row, RowId,
    SnapshotInterval, TableId, Timestamp, Value,
};
use nexdb_log::{MutationOp, Record};
use roaring::RoaringTreemap;

use crate::EngineInner;
use crate::authority::{Authority, RetainedValues};
use crate::locks::{LockClass, LockStats};
use crate::projection::Lifecycle;
use crate::stream::Subscription;
use crate::sync::{Arc, Ordering, RwLock, read};
use crate::txn::{Txn, WriteOp, overlay};

/// Value → `RowId.sequence` of every row that may hold it (a superset).
pub(crate) type Bitmaps = BTreeMap<Value, RoaringTreemap>;

pub(crate) struct IndexState {
    pub def: IndexDef,
    pub lifecycle: Lifecycle,
    /// Bumped by every reset; builds and prunes check it before installing.
    epoch: u64,
    /// Copy-on-write: queries clone the `Arc` under the read lock.
    pub bitmaps: std::sync::Arc<Bitmaps>,
    /// Rows whose bits may be inexact for some covered snapshot (Phase 7c spec, "Dirty set"):
    /// for every covered snapshot and every row outside it, a bit is set iff the row's
    /// visible version has that value. Copy-on-write like `bitmaps`, captured with them.
    pub dirty: std::sync::Arc<RoaringTreemap>,
    /// The same rows, with the last pumped commit that touched each.
    dirty_since: BTreeMap<u64, Timestamp>,
    /// `dirty_since` ordered by timestamp (Phase 10): a prune at `H` visits only the dirty rows
    /// last touched at or below `H`.
    dirty_by_ts: BTreeSet<(Timestamp, u64)>,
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
    /// Pumps and prunes that had to copy the bitmaps because a query held them
    /// (copy-on-write).
    pub bitmap_clones: AtomicUsize,
    /// Prune rounds skipped because the index moved past the computed keep-sets.
    pub prunes_skipped: AtomicUsize,
    /// Candidates in the dirty set, rechecked against the row store (Phase 7c).
    pub rechecked: AtomicUsize,
    /// Pumps and prunes that had to copy the dirty set because a query held it.
    pub dirty_clones: AtomicUsize,
    /// Index scans whose columns came from a projection.
    pub projection_fetches: AtomicUsize,
    /// Index scans whose columns came from the row store.
    pub store_fetches: AtomicUsize,
    /// Projection fetches that found a row missing (index and projection disagree); the scan
    /// then read the row store. Expected 0.
    pub fetch_fallbacks: AtomicUsize,
}

/// What a prune knows about the dirty rows of a batch, by `RowId.sequence`: the values among
/// a row's retained versions at the horizon, its latest value, and whether its only retained
/// version is the one visible at the horizon (`settled`, Phase 7c spec "Dirty set"). A row
/// the authority no longer holds (reclaimed) has no entry; a row whose retained chain was too
/// long to walk in one hold is `None` and is left as it is (bits and dirty entry kept).
pub(crate) type RowKeeps = BTreeMap<u64, Option<RetainedValues>>;

/// The keep-sets of a prefix of a batch of dirty rows, captured under one authority hold
/// (`Authority::retained_values`, at most `max` retained versions walked), with the
/// `applied_through` they reflect and the length of the prefix.
pub(crate) fn row_keeps_bounded(
    authority: &dyn Authority,
    def: &IndexDef,
    horizon: Timestamp,
    batch: &[u64],
    max: usize,
) -> (Timestamp, usize, RowKeeps) {
    let ids: Vec<RowId> = batch
        .iter()
        .map(|seq| RowId::new(PartitionId::ZERO, *seq))
        .collect();
    let retained = authority.retained_values(horizon, def.column, &ids, max);
    let rows = retained
        .rows
        .into_iter()
        .map(|(id, keep)| (id.sequence, keep))
        .collect();
    (retained.applied_through, retained.examined, rows)
}

/// The keep-sets of a whole batch (tests: the batch is small enough for one hold).
#[cfg(any(test, loom))]
pub(crate) fn row_keeps(
    authority: &dyn Authority,
    def: &IndexDef,
    horizon: Timestamp,
    batch: &[u64],
) -> (Timestamp, RowKeeps) {
    let (applied, examined, keep) = row_keeps_bounded(authority, def, horizon, batch, usize::MAX);
    assert_eq!(examined, batch.len(), "the whole batch in one hold");
    (applied, keep)
}

/// Bitmap containers in a set of bitmaps (the exempt-work unit of a copy-on-write clone).
fn containers(bitmaps: &Bitmaps) -> usize {
    bitmaps
        .values()
        .flat_map(|t| t.bitmaps())
        .map(|(_, b)| b.statistics().n_containers as usize)
        .sum()
}

impl IndexState {
    pub fn new(def: IndexDef) -> Self {
        Self {
            def,
            lifecycle: Lifecycle::Registered,
            epoch: 0,
            bitmaps: std::sync::Arc::default(),
            dirty: std::sync::Arc::default(),
            dirty_since: BTreeMap::new(),
            dirty_by_ts: BTreeSet::new(),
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

    /// The bitmaps and the dirty set if `ts` is covered, checked and cloned under the caller's
    /// one read lock (ADR 0008: atomic capture); otherwise the coverage for `NotCovered`.
    pub fn capture(&self, ts: Timestamp) -> Result<Captured, Option<SnapshotInterval>> {
        let coverage = self.coverage();
        if !coverage.is_some_and(|c| c.contains(ts)) {
            return Err(coverage);
        }
        Ok(Captured {
            bitmaps: self.bitmaps.clone(),
            dirty: self.dirty.clone(),
        })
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
        self.dirty = std::sync::Arc::default();
        self.dirty_since.clear();
        self.dirty_by_ts.clear();
        self.built_at = tb;
        self.complete_through = tb;
        self.pruned = Timestamp::ZERO;
        self.subscription = Some(sub);
        self.lifecycle = Lifecycle::CatchingUp;
        stats.builds.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Per-row prune, step 1 (index write hold): raises the coverage lower bound to `horizon`
    /// before anything is removed and returns the epoch the pass runs in; `None` while not
    /// built.
    pub(crate) fn begin_prune(&mut self, horizon: Timestamp) -> Option<u64> {
        if self.lifecycle == Lifecycle::Registered {
            return None;
        }
        self.pruned = self.pruned.max(horizon);
        Some(self.epoch)
    }

    /// Per-row prune, step 2 (index read hold): up to `max` dirty rows last touched at or below
    /// `horizon`, after the cursor `after`, in `(timestamp, sequence)` order.
    pub(crate) fn prune_batch(
        &self,
        horizon: Timestamp,
        after: Option<(Timestamp, u64)>,
        max: usize,
    ) -> Vec<(Timestamp, u64)> {
        let lower = after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        self.dirty_by_ts
            .range((lower, std::ops::Bound::Unbounded))
            .take_while(|(ts, _)| *ts <= horizon)
            .take(max)
            .copied()
            .collect()
    }

    /// Per-row prune, step 4 (index write hold), the RFC 8.4 per-row rule: for each batch row
    /// still dirty with `dirty_since <= applied` (no version pumped after the keep-sets were
    /// captured), removes its bits for values outside its keep-set (each value bitmap is
    /// intersected once with the batch), and removes it from the dirty set if it is settled or
    /// reclaimed and was last touched at or below `horizon`. Rows pumped after `applied` stay
    /// dirty and keep their bits. `None` if a reset intervened (the epoch moved); else the
    /// exempt work: the value bitmaps intersected (O(distinct values), not O(batch)) plus the
    /// bitmap containers and dirty entries copied by copy-on-write.
    pub(crate) fn apply_row_prune(
        &mut self,
        epoch: u64,
        horizon: Timestamp,
        applied: Timestamp,
        batch: &[u64],
        keep: &RowKeeps,
        stats: &IndexStats,
    ) -> Option<usize> {
        if self.lifecycle == Lifecycle::Registered || self.epoch != epoch {
            stats.prunes_skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // Rows whose chain was not walked (`Some(None)`) are left as they are.
        let eligible: RoaringTreemap = batch
            .iter()
            .copied()
            .filter(|seq| {
                self.dirty_since
                    .get(seq)
                    .is_some_and(|since| *since <= applied)
                    && !matches!(keep.get(seq), Some(None))
            })
            .collect();
        let empty = RetainedValues::default();
        let (mut removals, mut kept_for_older) = (Vec::new(), 0);
        // The intersection visits every value bitmap: exempt work in values intersected
        // (review of items 6b–10, finding 3; replaced by the per-row root in Phase 11).
        let mut exempt = 0;
        let values = if eligible.is_empty() {
            None
        } else {
            exempt += self.bitmaps.len();
            Some(self.bitmaps.iter())
        };
        for (value, bits) in values.into_iter().flatten() {
            let candidates = bits & &eligible;
            for seq in &candidates {
                let k = keep.get(&seq).and_then(Option::as_ref).unwrap_or(&empty);
                if !k.values.contains(value) {
                    removals.push((value.clone(), seq));
                } else if k.latest.as_ref() != Some(value) {
                    kept_for_older += 1;
                }
            }
        }
        if !removals.is_empty() {
            if std::sync::Arc::strong_count(&self.bitmaps) > 1 {
                stats.bitmap_clones.fetch_add(1, Ordering::Relaxed);
                exempt += containers(&self.bitmaps);
            }
            let bitmaps = std::sync::Arc::make_mut(&mut self.bitmaps);
            for (value, seq) in &removals {
                if let Some(bits) = bitmaps.get_mut(value) {
                    bits.remove(*seq);
                    if bits.is_empty() {
                        bitmaps.remove(value);
                    }
                }
            }
        }
        // Dirty rows whose bits are now exact for the new coverage (Phase 7c spec, "Dirty set").
        let clean: Vec<u64> = eligible
            .iter()
            .filter(|seq| {
                self.dirty_since[seq] <= horizon
                    && keep
                        .get(seq)
                        .is_none_or(|k| k.as_ref().is_some_and(|k| k.settled))
            })
            .collect();
        if !clean.is_empty() {
            if std::sync::Arc::strong_count(&self.dirty) > 1 {
                stats.dirty_clones.fetch_add(1, Ordering::Relaxed);
                exempt += self.dirty_since.len();
            }
            let dirty = std::sync::Arc::make_mut(&mut self.dirty);
            for seq in &clean {
                if let Some(since) = self.dirty_since.remove(seq) {
                    self.dirty_by_ts.remove(&(since, *seq));
                }
                dirty.remove(*seq);
            }
        }
        stats
            .bits_pruned
            .fetch_add(removals.len(), Ordering::Relaxed);
        stats
            .bits_kept_for_older
            .fetch_add(kept_for_older, Ordering::Relaxed);
        if kept_for_older > 0 {
            stats
                .prune_rounds_kept_for_older
                .fetch_add(1, Ordering::Relaxed);
        }
        Some(exempt)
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
        self.dirty = std::sync::Arc::default();
        self.dirty_since.clear();
        self.dirty_by_ts.clear();
        self.built_at = Timestamp::ZERO;
        self.complete_through = Timestamp::ZERO;
        self.pruned = Timestamp::ZERO;
        self.epoch += 1; // also for an unbuilt index: a build in flight must not install
    }

    /// Applies queued records; returns whether any were received and the exempt work of
    /// copy-on-write clones (bitmap containers and dirty entries copied). Disconnect → reset.
    fn pump(&mut self, max: usize, stats: &IndexStats) -> (bool, usize) {
        let Some(sub) = self.subscription.clone() else {
            return (false, 0);
        };
        if sub.disconnected() {
            stats.disconnects.fetch_add(1, Ordering::Relaxed);
            self.reset(stats);
            return (true, 0);
        }
        let records = sub.take(max);
        let column = self.def.column.index();
        let mut exempt = 0;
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
                    // Puts and deletes: older covered snapshots still see the old version.
                    let seq = m.row_id.sequence;
                    if let Some(old) = self.dirty_since.insert(seq, ts) {
                        self.dirty_by_ts.remove(&(old, seq));
                    }
                    self.dirty_by_ts.insert((ts, seq));
                    if std::sync::Arc::strong_count(&self.dirty) > 1 {
                        stats.dirty_clones.fetch_add(1, Ordering::Relaxed);
                        exempt += self.dirty_since.len();
                    }
                    std::sync::Arc::make_mut(&mut self.dirty).insert(m.row_id.sequence);
                    if let MutationOp::Put(row) = &m.op {
                        debug_assert_eq!(m.row_id.partition_id, PartitionId::ZERO);
                        if std::sync::Arc::strong_count(&self.bitmaps) > 1 {
                            stats.bitmap_clones.fetch_add(1, Ordering::Relaxed);
                            exempt += containers(&self.bitmaps);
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
        (!records.is_empty(), exempt)
    }
}

/// Coverage check and `Arc` clone under one read-lock acquisition (ADR 0008: atomic capture).
/// Queries and the loom model both go through this function.
pub(crate) fn capture(
    locks: &LockStats,
    state: &RwLock<IndexState>,
    ts: Timestamp,
) -> Result<Captured, Option<SnapshotInterval>> {
    locks.read(state, LockClass::Index).capture(ts)
}

/// What a query captures from an index: bitmaps and dirty set of the same state.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    pub bitmaps: std::sync::Arc<Bitmaps>,
    pub dirty: std::sync::Arc<RoaringTreemap>,
}

/// The index map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Indexes = RwLock<BTreeMap<IndexId, Arc<RwLock<IndexState>>>>;

impl EngineInner {
    /// One maintenance step for one index; returns whether it made progress.
    pub(crate) fn maintain_index(&self, state: &RwLock<IndexState>) -> bool {
        let (lifecycle, def, epoch) = {
            let s = self.locks.read(state, LockClass::Index);
            (s.lifecycle, s.def.clone(), s.epoch)
        };
        let progress = if lifecycle == Lifecycle::Registered {
            let Ok((tb, pin, sub)) = self.subscribe_at_current() else {
                return false;
            };
            let column = def.column.index();
            let mut bitmaps = Bitmaps::new();
            let authority = self.authority(def.table).expect("indexed table exists");
            for (id, row) in crate::authority::scan_in_chunks(&*authority, tb, self.work_batch()) {
                debug_assert_eq!(id.partition_id, PartitionId::ZERO);
                bitmaps
                    .entry(row.values()[column].clone())
                    .or_default()
                    .insert(id.sequence);
            }
            drop(pin);
            if !self.locks.write(state, LockClass::Index).install(
                epoch,
                tb,
                bitmaps,
                sub,
                &self.index_stats,
            ) {
                return true; // a rebuild request arrived during the build
            }
            true
        } else {
            let mut s = self.locks.write(state, LockClass::Index);
            let before = s.complete_through.get();
            let (progress, exempt) = s.pump(self.pump_batch(), &self.index_stats);
            // Work: records pumped (ADR 0019 items).
            let records = s.complete_through.get().saturating_sub(before);
            s.work(usize::try_from(records).unwrap_or(usize::MAX));
            s.exempt_work(exempt);
            progress
        };
        let visible = Timestamp::new(self.visible_ts.load(Ordering::Acquire));
        let mut s = self.locks.write(state, LockClass::Index);
        if s.lifecycle == Lifecycle::CatchingUp && s.complete_through >= visible {
            s.lifecycle = Lifecycle::Ready;
        }
        progress
    }

    /// Prunes every index at `horizon` row by row over its dirty set (Phase 10 spec,
    /// "Incremental representation prunes"; RFC 8.4): one write hold raises the coverage lower
    /// bound, then per batch of at most `work_batch` dirty rows a read hold takes the batch, an
    /// authority hold captures their keep-sets, and a write hold filters their bits. Rows
    /// outside the dirty set have exact bits and need nothing.
    pub(crate) fn prune_indexes(&self, horizon: Timestamp) {
        for state in self.index_states() {
            let Some((def, epoch)) = ({
                let mut s = self.locks.write(&state, LockClass::Index);
                let def = s.def.clone();
                s.begin_prune(horizon).map(|epoch| (def, epoch))
            }) else {
                continue;
            };
            let authority = self.authority(def.table).expect("indexed table exists");
            let mut after = None;
            loop {
                let batch = {
                    let mut s = self.locks.read(&state, LockClass::Index);
                    let batch = s.prune_batch(horizon, after, self.work_batch());
                    s.work(batch.len());
                    batch
                };
                if batch.is_empty() {
                    break;
                }
                let mut seqs: Vec<u64> = batch.iter().map(|(_, seq)| *seq).collect();
                // At most `work_batch` retained versions walked per authority hold: the hold
                // may cover only a prefix of the batch (review of items 6b–10, finding 5).
                let (applied, examined, keep) =
                    row_keeps_bounded(&*authority, &def, horizon, &seqs, self.work_batch());
                debug_assert!(examined >= 1, "a non-empty batch makes progress");
                let examined = examined.max(1);
                seqs.truncate(examined);
                after = Some(batch[examined - 1]);
                let mut s = self.locks.write(&state, LockClass::Index);
                let Some(exempt) =
                    s.apply_row_prune(epoch, horizon, applied, &seqs, &keep, &self.index_stats)
                else {
                    break; // reset meanwhile: the rebuild starts clean
                };
                s.work(seqs.len());
                s.exempt_work(exempt);
            }
        }
    }

    /// Resets an index; maintenance rebuilds it.
    pub(crate) fn request_rebuild(&self, i: IndexId) {
        if let Some(state) = self.index_state(i) {
            self.locks
                .write(&state, LockClass::Index)
                .reset(&self.index_stats);
            self.index_stats.rebuilds.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn index_states(&self) -> Vec<Arc<RwLock<IndexState>>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).values().cloned().collect()
    }

    pub(crate) fn index_state(&self, i: IndexId) -> Option<Arc<RwLock<IndexState>>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).get(&i).cloned()
    }
}

/// Counts rows per value of `column`, in value order (zero counts never appear).
fn facets(rows: &[(RowId, Row)], column: usize) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    for (_, row) in rows {
        *counts.entry(row.values()[column].clone()).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// Two-way merge of committed and own rows by `RowId` (they never share an id).
fn merge_by_id(
    committed: Vec<(RowId, Row)>,
    own: impl Iterator<Item = (RowId, Row)>,
) -> Vec<(RowId, Row)> {
    let mut own = own.peekable();
    let mut out = Vec::with_capacity(committed.len());
    for (id, row) in committed {
        while let Some(o) = own.next_if(|(o, _)| *o < id) {
            out.push(o);
        }
        out.push((id, row));
    }
    out.extend(own);
    out
}

/// Merges own rows (their values pushed) into a committed batch by `RowId`.
fn merge_batch(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &nexdb_core::TableDef,
    columns: &[ColumnId],
) -> Batch {
    if own.is_empty() {
        return committed;
    }
    let n = committed.len() + own.len();
    // Dictionary columns stay dictionary columns, so committed codes are copied.
    let mut out: Vec<nexdb_core::Column> = columns
        .iter()
        .zip(&committed.columns)
        .map(|(c, src)| match &src.data {
            nexdb_core::ColumnVec::Dict(d) => nexdb_core::Column {
                data: nexdb_core::ColumnVec::Dict(nexdb_core::Dict::new(d.dict.clone())),
                validity: Vec::with_capacity(n),
            },
            _ => nexdb_core::Column::with_capacity(table.columns[c.index()].data_type, n),
        })
        .collect();
    let mut row_ids = Vec::with_capacity(n);
    let mut own = own.iter().peekable();
    let push_own = |out: &mut Vec<nexdb_core::Column>, row: &Row| {
        for (col, c) in out.iter_mut().zip(columns) {
            col.push(&row.values()[c.index()]);
        }
    };
    for (i, id) in committed.row_ids.iter().enumerate() {
        while let Some((o, row)) = own.next_if(|(o, _)| o < id) {
            push_own(&mut out, row);
            row_ids.push(*o);
        }
        for (col, src) in out.iter_mut().zip(&committed.columns) {
            col.push_from(src, i);
        }
        row_ids.push(*id);
    }
    for (o, row) in own {
        push_own(&mut out, row);
        row_ids.push(*o);
    }
    Batch {
        row_ids,
        columns: out,
    }
}

/// Index read paths of [`Txn`] (Phase 11 item 4: split out of `txn.rs`, unchanged).
impl Txn<'_> {
    /// Resolves and validates an index query: index in the snapshot's catalog, then the value
    /// type (`Null` is a mismatch). The scan references perform the same checks.
    fn index_query(&self, i: IndexId, value: Option<&Value>) -> Result<IndexDef> {
        let store = self.engine.store_read();
        let def = store
            .catalog
            .index_def(self.snapshot.catalog_version, i)?
            .clone();
        if let Some(value) = value {
            let table = store
                .catalog
                .table_def(self.snapshot.catalog_version, def.table)?;
            if value.data_type() != Some(table.columns[def.column.index()].data_type) {
                return Err(Error::TypeMismatch { column: def.column });
            }
        }
        Ok(def)
    }

    /// Checks coverage and clones the bitmaps under one index read lock (ADR 0008: atomic
    /// capture), so a concurrent reset cannot hand a covered query empty bitmaps.
    fn index_capture(&self, def: &IndexDef) -> Result<crate::index::Captured> {
        let state = self
            .engine
            .index_state(def.id)
            .ok_or(Error::UnknownIndex { index: def.id })?;
        let ts = self.snapshot.read_ts;
        crate::index::capture(&self.engine.locks, &state, ts).map_err(|coverage| {
            Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage,
            }
        })
    }

    /// Committed rows holding `value` at `read_ts`, ascending, without the rows this
    /// transaction wrote (Phase 7c spec, "Exact candidates"): candidates outside the dirty set
    /// are exact; dirty ones are rechecked against the authority.
    fn committed_matches(
        &self,
        def: &IndexDef,
        captured: &crate::index::Captured,
        value: &Value,
        authority: &dyn Authority,
    ) -> Vec<RowId> {
        let column = def.column.index();
        let ts = self.snapshot.read_ts;
        let Some(bits) = captured.bitmaps.get(value) else {
            self.count_index_scan(0, 0, 0);
            return Vec::new();
        };
        let (mut rechecked, mut false_positives) = (0, 0);
        let mut ids = Vec::with_capacity(usize::try_from(bits.len()).unwrap_or(0));
        for seq in bits {
            let id = RowId::new(PartitionId::ZERO, seq);
            if self.writes.contains_key(&(def.table, id)) {
                continue; // the own write wins
            }
            if captured.dirty.contains(seq) {
                rechecked += 1;
                match authority.get(ts, id) {
                    Some(row) if row.values()[column] == *value => ids.push(id),
                    _ => false_positives += 1,
                }
            } else {
                ids.push(id);
            }
        }
        self.count_index_scan(
            usize::try_from(bits.len()).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        ids
    }

    fn count_index_scan(&self, candidates: usize, rechecked: usize, false_positives: usize) {
        let stats = &self.engine.index_stats;
        stats.index_scans.fetch_add(1, Ordering::Relaxed);
        stats.candidates.fetch_add(candidates, Ordering::Relaxed);
        stats.rechecked.fetch_add(rechecked, Ordering::Relaxed);
        stats
            .false_positives
            .fetch_add(false_positives, Ordering::Relaxed);
    }

    /// The transaction's own inserted and updated rows of `table` holding `value` in `column`,
    /// in `RowId` order.
    fn own_matches(&self, table: TableId, column: usize, value: &Value) -> Vec<(RowId, &Row)> {
        self.writes
            .range((table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == table)
            .filter_map(|((_, id), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row) if row.values()[column] == *value => {
                    Some((*id, row))
                }
                _ => None,
            })
            .collect()
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR 0008); `NotCovered` if the index cannot answer this snapshot.
    pub(crate) fn index_lookup_unguarded(
        &self,
        i: IndexId,
        value: &Value,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def)?;
        let ts = self.snapshot.read_ts;
        let authority = self.authority_of(def.table);
        let committed: Vec<(RowId, Row)> = self
            .committed_matches(&def, &captured, value, &*authority)
            .into_iter()
            .map(|id| match authority.get(ts, id) {
                Some(row) => Ok((id, row)),
                None => self.missing_index_row(id).map(|row| (id, row)),
            })
            .collect::<Result<_>>()?;
        let own = self.own_matches(def.table, def.column.index(), value);
        Ok(merge_by_id(
            committed,
            own.into_iter().map(|(id, r)| (id, r.clone())),
        ))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order)
    /// (Phase 7c spec, "Index scan returning a batch"): values come from a projection that
    /// covers the snapshot and holds every column, else from the row store; no row is cloned.
    pub(crate) fn index_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def)?;
        let table = self.table_def(def.table)?;
        let projections: Vec<ProjectionDef> = self
            .projections_of(def.table)
            .into_iter()
            .filter(|p| columns.iter().all(|c| p.columns.contains(c)))
            .collect();
        // A projection that covers the snapshot now (checked under its lock, released): if
        // there is none, the authority pass that rechecks also fetches the values.
        let covering = projections.iter().any(|p| self.projection_covers(p.id));
        let authority = self.authority_of(def.table);
        let ids = self.committed_matches(&def, &captured, value, &*authority);
        // No columns: the exact ids are the answer.
        let from_store = (!covering || columns.is_empty())
            .then(|| self.fetch_from_store(&*authority, &table, &ids, columns));
        let committed = match from_store {
            Some(batch) => batch?,
            None => match self.fetch_from_projections(&projections, &ids, columns) {
                Some(batch) => batch,
                None => self.fetch_from_store(&*authority, &table, &ids, columns)?,
            },
        };
        debug_assert_eq!(committed.row_ids, ids);
        let own = self.own_matches(def.table, def.column.index(), value);
        Ok(merge_batch(committed, &own, &table, columns))
    }

    /// Values of `ids` (visible at `read_ts`) from the authority, typed.
    fn fetch_from_store(
        &self,
        authority: &dyn Authority,
        table: &nexdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if columns.is_empty() {
            return Ok(Batch {
                row_ids: ids.to_vec(),
                columns: Vec::new(),
            });
        }
        self.engine
            .index_stats
            .store_fetches
            .fetch_add(1, Ordering::Relaxed);
        let ts = self.snapshot.read_ts;
        let mut out: Vec<nexdb_core::Column> = columns
            .iter()
            .map(|c| {
                nexdb_core::Column::with_capacity(table.columns[c.index()].data_type, ids.len())
            })
            .collect();
        for id in ids {
            let row = match authority.get(ts, *id) {
                Some(row) => row,
                None => self.missing_index_row(*id)?,
            };
            for (col, c) in out.iter_mut().zip(columns) {
                col.push(&row.values()[c.index()]);
            }
        }
        Ok(Batch {
            row_ids: ids.to_vec(),
            columns: out,
        })
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index (Phase 7c spec, "Facet counts"): cardinalities for clean rows,
    /// rechecks for dirty ones, then the transaction's own writes.
    pub(crate) fn facet_counts_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let captured = self.index_capture(&def)?;
        let column = def.column.index();
        let ts = self.snapshot.read_ts;
        let authority = self.authority_of(def.table);
        let mut counts: BTreeMap<Value, i64> = BTreeMap::new();
        let (mut candidates, mut rechecked, mut false_positives) = (0u64, 0, 0);
        for (value, bits) in captured.bitmaps.iter() {
            candidates += bits.len();
            let dirty = bits & captured.dirty.as_ref();
            let mut n = i64::try_from(bits.len() - dirty.len()).expect("fits");
            for seq in &dirty {
                rechecked += 1;
                match authority.get(ts, RowId::new(PartitionId::ZERO, seq)) {
                    Some(row) if row.values()[column] == *value => n += 1,
                    _ => false_positives += 1,
                }
            }
            *counts.entry(value.clone()).or_default() += n;
        }
        for ((_, id), op) in self
            .writes
            .range((def.table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == def.table)
        {
            if let Some(row) = authority.get(ts, *id) {
                *counts.entry(row.values()[column].clone()).or_default() -= 1;
            }
            if let WriteOp::Insert(row) | WriteOp::Update(row) = op {
                *counts.entry(row.values()[column].clone()).or_default() += 1;
            }
        }
        self.count_index_scan(
            usize::try_from(candidates).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(counts
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(v, n)| (v, usize::try_from(n).expect("positive")))
            .collect())
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    pub(crate) fn lookup_by_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let column = def.column.index();
        let committed: Vec<(RowId, Row)> = self
            .scan_committed(&*self.authority_of(def.table))
            .into_iter()
            .filter(|(_, row)| row.values()[column] == *value)
            .collect();
        Ok(overlay(committed, &self.writes, def.table, |row| {
            row.values()[column] == *value
        }))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    pub(crate) fn facets_by_scan_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let committed = self.scan_committed(&*self.authority_of(def.table));
        let rows = overlay(committed, &self.writes, def.table, |_| true);
        Ok(facets(&rows, def.column.index()))
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sync::{read, write};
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

    /// Superset invariant and exactness of clean rows (Phase 7c spec, "Dirty set") at `ts`,
    /// checked directly against the row store; returns whether the index covered `ts`.
    fn check_superset(e: &Engine, ts: Timestamp) -> bool {
        let state = e.index_state(I).unwrap();
        let Ok(captured) = read(&state).capture(ts) else {
            return false;
        };
        let committed: BTreeMap<_, _> = e.authority(T).unwrap().scan(ts).into_iter().collect();
        for (id, row) in &committed {
            let value = &row.values()[1];
            assert!(
                captured
                    .bitmaps
                    .get(value)
                    .is_some_and(|b| b.contains(id.sequence)),
                "{id:?} = {value:?} missing at {ts}"
            );
        }
        for (value, bits) in captured.bitmaps.iter() {
            for seq in bits.iter().filter(|s| !captured.dirty.contains(*s)) {
                let row = committed.get(&nexdb_core::RowId::new(PartitionId::ZERO, seq));
                assert!(
                    row.is_some_and(|r| r.values()[1] == *value),
                    "clean row {seq} has a bit for {value:?} at {ts} but is {row:?}"
                );
            }
        }
        true
    }

    fn put(e: &Engine, key: i64, cat: i64) {
        let mut tx = e.begin();
        match tx.get_by_pk(T, &Value::Int64(key)).unwrap() {
            Some((rid, _)) => tx
                .update(T, rid, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                .unwrap(),
            None => {
                tx.insert(T, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Phase 7c spec review finding 1: a prune between the store applying a commit and the
    /// pump must not clean a row whose unpumped version keeps an old bit alive.
    #[test]
    fn prune_before_pump_keeps_a_row_with_newer_versions_dirty() {
        let e = engine();
        put(&e, 1, 0); // r = a
        e.maintain(); // built
        put(&e, 1, 1); // r = b
        let pin = e.read_at(e.visible_ts()).unwrap(); // sees b
        e.maintain(); // pumped: r dirty
        put(&e, 2, 7); // another row
        e.maintain();
        put(&e, 1, 0); // r = a again: in the store, not pumped
        e.gc(); // keeps a (the unpumped version) alive in bits[a]
        let ts = pin.snapshot().read_ts;
        assert!(check_superset(&e, ts), "covered at the pin");
        let lookup = pin.index_lookup(I, &Value::Int64(0)).unwrap();
        assert!(lookup.is_empty(), "r is b at the pin: {lookup:?}");
        e.maintain();
        assert!(check_superset(&e, e.visible_ts()));
    }

    /// Delete-only commits mark rows dirty; GC reclaiming a deleted row removes it from the
    /// dirty set.
    #[test]
    fn deletes_are_dirty_until_reclaimed() {
        let e = engine();
        put(&e, 1, 0);
        put(&e, 2, 0);
        e.maintain();
        let mut tx = e.begin();
        let (rid, _) = tx.get_by_pk(T, &Value::Int64(1)).unwrap().unwrap();
        tx.delete(T, rid).unwrap();
        tx.commit().unwrap();
        e.maintain();
        let state = e.index_state(I).unwrap();
        assert!(
            read(&state).dirty.contains(rid.sequence),
            "a delete is dirty"
        );
        assert!(check_superset(&e, e.visible_ts()));
        e.gc();
        assert!(read(&state).dirty.is_empty(), "reclaimed, then clean");
        assert!(read(&state).dirty_since.is_empty());
        assert!(check_superset(&e, e.visible_ts()));
        assert_eq!(
            e.begin().facet_counts(I).unwrap(),
            vec![(Value::Int64(0), 1)]
        );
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

    /// Runs the per-row index prune at `horizon` step by step (as `prune_indexes`, with
    /// batches of `batch`), calling `after_step` after every write hold.
    fn prune_stepwise(e: &Engine, horizon: Timestamp, batch: usize, mut after_step: impl FnMut()) {
        let state = e.index_state(I).unwrap();
        let Some(epoch) = write(&state).begin_prune(horizon) else {
            return;
        };
        let def = read(&state).def.clone();
        let authority = e.authority(T).unwrap();
        let mut after = None;
        loop {
            let b = read(&state).prune_batch(horizon, after, batch);
            let Some(&last) = b.last() else { break };
            after = Some(last);
            let seqs: Vec<u64> = b.iter().map(|(_, s)| *s).collect();
            let (applied, keep) = row_keeps(&*authority, &def, horizon, &seqs);
            write(&state)
                .apply_row_prune(epoch, horizon, applied, &seqs, &keep, &e.index_stats)
                .unwrap();
            after_step();
        }
    }

    /// Phase 10 exit criterion 7 (indexes): with batches of 1–3 rows, the superset invariant
    /// and exactness outside the dirty set hold after every step, and after a complete pass
    /// without a concurrent pump the dirty set equals P0's (rows last touched at or below the
    /// horizon that are reclaimed or settled leave it); `dirty`, `dirty_since` and
    /// `dirty_by_ts` agree.
    #[test]
    fn per_row_prune_matches_p0_dirty_set() {
        let mut passes = 0;
        for seed in 0..60 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let e = engine();
            let batch = rng.random_range(1..=3);
            let mut pins: Vec<ReadTxn<'_>> = Vec::new();
            let mut next_id = 0_i64;
            for _ in 0..60 {
                match rng.random_range(0..10) {
                    0..=5 => {
                        let key = rng.random_range(0..next_id.max(1));
                        let cat = rng.random_range(0..3);
                        if rng.random_bool(0.3) {
                            put(&e, next_id, cat);
                            next_id += 1;
                        } else if rng.random_bool(0.2) {
                            let mut tx = e.begin();
                            if let Some((rid, _)) = tx.get_by_pk(T, &Value::Int64(key)).unwrap() {
                                tx.delete(T, rid).unwrap();
                                tx.commit().unwrap();
                            }
                        } else {
                            put(&e, key, cat);
                        }
                    }
                    6 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                    7 if !pins.is_empty() => {
                        pins.swap_remove(rng.random_range(0..pins.len()));
                    }
                    _ => {
                        while e.maintain() != crate::Step::Idle {}
                        let horizon = e.horizons().version;
                        for a in e.authorities() {
                            while a.prune(horizon, 2).more {}
                        }
                        let state = e.index_state(I).unwrap();
                        let before: BTreeMap<u64, Timestamp> = read(&state).dirty_since.clone();
                        prune_stepwise(&e, horizon, batch, || {
                            for pin in &pins {
                                check_superset(&e, pin.snapshot().read_ts);
                            }
                            check_superset(&e, e.visible_ts());
                        });
                        // P0's rule over the whole dirty set, with keep-sets of every row.
                        let def = read(&state).def.clone();
                        let all: Vec<u64> = before.keys().copied().collect();
                        let (_, keep) = row_keeps(&*e.authority(T).unwrap(), &def, horizon, &all);
                        let expected: BTreeMap<u64, Timestamp> = before
                            .into_iter()
                            .filter(|(seq, since)| {
                                !(*since <= horizon
                                    && keep
                                        .get(seq)
                                        .is_none_or(|k| k.as_ref().is_some_and(|k| k.settled)))
                            })
                            .collect();
                        let s = read(&state);
                        if s.lifecycle != Lifecycle::Registered {
                            assert_eq!(s.dirty_since, expected, "seed {seed}");
                            passes += 1;
                        }
                        let by_ts: BTreeSet<(Timestamp, u64)> =
                            s.dirty_since.iter().map(|(seq, ts)| (*ts, *seq)).collect();
                        assert_eq!(s.dirty_by_ts, by_ts);
                        let dirty: RoaringTreemap = s.dirty_since.keys().copied().collect();
                        assert_eq!(*s.dirty, dirty);
                    }
                }
            }
        }
        assert!(passes > 200, "complete passes checked: {passes}");
    }

    /// The RFC 8.4 per-row rule: a row pumped after its keep-set was captured (`dirty_since >
    /// C`) is skipped: it stays dirty and keeps every bit.
    #[test]
    fn a_row_pumped_after_its_keep_set_is_skipped() {
        let e = engine();
        put(&e, 1, 0);
        while e.maintain() != crate::Step::Idle {}
        put(&e, 1, 1); // dirty: bits 0 and 1
        while e.maintain() != crate::Step::Idle {}
        let horizon = e.visible_ts();
        let state = e.index_state(I).unwrap();
        let epoch = write(&state).begin_prune(horizon).unwrap();
        let def = read(&state).def.clone();
        let seqs: Vec<u64> = read(&state)
            .prune_batch(horizon, None, 8)
            .iter()
            .map(|(_, s)| *s)
            .collect();
        assert_eq!(seqs.len(), 1);
        let (applied, keep) = row_keeps(&*e.authority(T).unwrap(), &def, horizon, &seqs);
        put(&e, 1, 2); // a version after C, pumped before the filter
        while e.maintain() != crate::Step::Idle {}
        write(&state)
            .apply_row_prune(epoch, horizon, applied, &seqs, &keep, &e.index_stats)
            .unwrap();
        let s = read(&state);
        assert!(s.dirty.contains(seqs[0]), "still dirty");
        for cat in 0..3 {
            assert!(
                s.bitmaps
                    .get(&Value::Int64(cat))
                    .is_some_and(|b| b.contains(seqs[0])),
                "bit {cat} kept"
            );
        }
        drop(s);
        // Without the newer pump, the next pass prunes the old bits and cleans the row.
        e.gc();
        let s = read(&state);
        assert!(!s.dirty.contains(seqs[0]));
        assert!(
            !s.bitmaps
                .get(&Value::Int64(0))
                .is_some_and(|b| b.contains(seqs[0]))
        );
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
        // Phase 10: only dirty rows last touched at or below the horizon are visited (rows
        // with newer versions wait for a later pass), so fewer bits are counted as kept for
        // an older version than by P0's whole-table rounds (observed 86 over 200 seeds).
        assert!(
            kept_for_older > 30,
            "bits kept for an older version: {kept_for_older}"
        );
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use super::*;
    use crate::reference::RefAuthority;
    use crate::store::{CatalogEntry, Store, apply_and_publish};
    use crate::sync::AtomicU64;
    use crate::sync::{read, write};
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
    fn setup() -> (Store, IndexState, std::sync::Arc<Subscription>) {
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
        let mut store = Store::default();
        let authority = std::sync::Arc::new(RefAuthority::new(
            table.clone(),
            Timestamp::new(1),
            0,
            std::sync::Arc::default(),
        ));
        store.add_table(
            CatalogEntry {
                commit_ts: Timestamp::new(1),
                version: CatalogVersion::new(1),
                def: table,
            },
            authority,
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
    /// a per-row prune whose keep-sets were computed before the commit (Phase 5 model, ported
    /// to the Phase 10 per-row prune: a pump between keep-set capture and filter never loses a
    /// bit).
    #[test]
    fn loom_prune_never_removes_a_bit_set_by_a_newer_pump() {
        for horizon in [2, 3] {
            prune_model(horizon);
        }
    }

    /// Prune at `horizon` ∥ commit ∥ pump; afterwards the bit of the newer value exists and row
    /// 0 is either dirty or exact (Phase 7c spec, "Dirty set").
    fn prune_model(horizon: u64) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(move || {
            let (store, state, sub) = setup();
            let store = Arc::new(RwLock::new(store));
            let state = Arc::new(RwLock::new(state));
            let stats = std::sync::Arc::new(IndexStats::default());
            let visible = Arc::new(AtomicU64::new(2));
            let (st, vis) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = commit(3, "b");
                apply_and_publish(
                    &LockStats::default(),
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
            // The per-row prune (Phase 10): begin, batch, keep-sets, filter, each its own hold.
            let h = Timestamp::new(horizon);
            let def = read(&state).def.clone();
            let epoch = write(&state).begin_prune(h).unwrap();
            let authority = read(&store).authority(T).clone();
            let batch: Vec<u64> = read(&state)
                .prune_batch(h, None, 8)
                .iter()
                .map(|(_, s)| *s)
                .collect();
            let (applied, keep) = row_keeps(&*authority, &def, h, &batch);
            write(&state).apply_row_prune(epoch, h, applied, &batch, &keep, &stats);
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
            let a = s
                .bitmaps
                .get(&Value::text("a"))
                .is_some_and(|b| b.contains(0));
            let b = s
                .bitmaps
                .get(&Value::text("b"))
                .is_some_and(|b| b.contains(0));
            assert!(
                s.dirty.contains(0) || (!a && b),
                "row 0 is clean but its bits are inexact (a {a}, b {b})"
            );
        });
    }

    /// The read-guard model (Phase 10 spec, "Liveness of a snapshot") extended to the
    /// representation prune steps: a reader (enter; index capture at 2; delta merge at 2 under
    /// the projection lock, refused below the pruned bound; leave) against GC (exclude the
    /// pin, compute the horizon, per-row index prune, delta coverage raise and one-entry
    /// prune steps). The reader returns the snapshot at 2 or `SnapshotTooOld`, never pruned
    /// data.
    #[test]
    fn loom_excluded_reader_never_sees_pruned_representations() {
        use crate::clock::{MonoTime, SimClock};
        use crate::registry::{PinKind, SnapshotRegistry};
        use nexdb_column::{DeltaStore, Overlay, Segment};
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let (store, mut index, sub) = setup(); // row 0 = "a" at 2, index built at 2
            let stats = std::sync::Arc::new(IndexStats::default());
            let record = commit(3, "b");
            store.apply_commit(&record);
            sub.push(std::sync::Arc::new(Record::Commit(record)));
            index.pump(8, &stats); // bits a and b, row 0 dirty since 3
            // A projection delta of row 0: values 2 at 2, 3 at 3, over an empty segment.
            let segment = Segment::build(Timestamp::new(1), &[DataType::Int64], 4, Vec::new());
            let mut delta = DeltaStore::for_segment(&segment);
            for t in [2, 3] {
                delta.apply(
                    RowId::new(PartitionId::ZERO, 0),
                    Timestamp::new(t),
                    Some(&[Value::Int64(i64::try_from(t).unwrap())]),
                );
            }
            let projection = Arc::new(RwLock::new((delta, Timestamp::ZERO)));
            let index = Arc::new(RwLock::new(index));
            let clock = SimClock::new();
            let visible = Arc::new(AtomicU64::new(2));
            let r = SnapshotRegistry::new();
            let pin = Arc::new(SnapshotRegistry::pin_current(
                &r,
                &visible,
                PinKind::ReadOnly,
                &*clock,
            ));
            visible.store(3, Ordering::Release);
            let authority = store.authority(T).clone();
            let (ix, pr, v, r2, p, st) = (
                index.clone(),
                projection.clone(),
                visible.clone(),
                r.clone(),
                pin.clone(),
                stats.clone(),
            );
            let gc = loom::thread::spawn(move || {
                r2.exclude(&p, &v);
                let h = r2
                    .horizons(&v, MonoTime(0), std::time::Duration::MAX)
                    .version;
                let def = read(&ix).def.clone();
                let epoch = write(&ix).begin_prune(h).unwrap();
                let batch: Vec<u64> = read(&ix)
                    .prune_batch(h, None, 1)
                    .iter()
                    .map(|(_, s)| *s)
                    .collect();
                let (applied, keep) = row_keeps(&*authority, &def, h, &batch);
                write(&ix).apply_row_prune(epoch, h, applied, &batch, &keep, &st);
                {
                    let mut w = write(&pr);
                    w.1 = w.1.max(h);
                }
                while write(&pr).0.prune_step(h, 1).more {}
            });
            let at = Timestamp::new(2);
            let reader = || -> nexdb_core::Result<(bool, Vec<(RowId, Vec<Value>)>)> {
                pin.check_live()?; // enter
                let bit = capture(&LockStats::default(), &index, at)
                    .map_err(|_| nexdb_core::Error::NotCovered {
                        table: T,
                        requested: at,
                        coverage: None,
                    })
                    .map(|c| {
                        c.bitmaps
                            .get(&Value::text("a"))
                            .is_some_and(|b| b.contains(0))
                    });
                let rows = {
                    let p = read(&projection);
                    (p.1 <= at).then(|| {
                        p.0.merge_scan(&segment, at, &[0], None, &Overlay::new())
                            .0
                            .rows()
                    })
                };
                pin.check_live()?; // leave: discards the results or errors above
                let bit = bit?;
                let rows = rows.expect("covered while live");
                Ok((bit, rows))
            };
            match reader() {
                Ok((bit, rows)) => {
                    assert!(bit, "row 0 = a at 2 has its bit");
                    assert_eq!(
                        rows,
                        vec![(RowId::new(PartitionId::ZERO, 0), vec![Value::Int64(2)])],
                        "the delta at 2"
                    );
                }
                Err(e) => assert!(
                    matches!(e, nexdb_core::Error::SnapshotTooOld { .. }),
                    "{e:?}"
                ),
            }
            gc.join().unwrap();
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
            if let Ok(captured) = capture(&LockStats::default(), &state, Timestamp::new(2)) {
                assert!(
                    captured
                        .bitmaps
                        .get(&Value::text("a"))
                        .is_some_and(|b| b.contains(0))
                );
                assert!(
                    captured.dirty.is_empty(),
                    "a reset never yields a dirty capture"
                );
            }
            resetter.join().unwrap();
        });
    }
}
