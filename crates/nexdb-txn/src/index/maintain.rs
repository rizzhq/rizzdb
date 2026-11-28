//! Engine glue: the handover build, the index task's step, GC's prune and
//! the index map's accessors.

use nexdb_core::{IndexId, Result, RowId, Timestamp};

use crate::EngineInner;
use crate::handover::SyncBuild;
use crate::repr::RepId;
use crate::root::{Lifecycle, RepControl, Root};
use crate::sync::{Arc, Ordering, read};
use crate::synchronous::{Episode, SyncWriter};

#[cfg(feature = "testing")]
use super::PruneHook;
use super::{
    IndexShared, IndexStats, IndexWriter, PRUNE_INSTALL_CONTAINERS, PRUNE_TRIGGER_MIN, PruneCursor,
    bump, keeps_of, select_batch,
};

/// The handover build of an index: bitmaps and the latest-value table from the authority at
/// `Tb`, read in chunks; D empty.
pub(crate) struct IndexBuild {
    pub(super) shared: Arc<IndexShared>,
    pub(super) stats: std::sync::Arc<IndexStats>,
    pub(super) limit: u32,
}

#[cfg(all(test, not(loom)))]
impl IndexBuild {
    /// The handover build of index `i` of `e` (tests: a fresh build to compare with).
    pub(crate) fn for_tests(e: &EngineInner, i: IndexId) -> Self {
        Self {
            shared: e.index_state(i).expect("an index"),
            stats: e.index_stats.clone(),
            limit: u32::MAX - 1,
        }
    }
}

impl SyncBuild for IndexBuild {
    fn rep(&self) -> RepId {
        RepId::Index(self.shared.def.id)
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn build(&self, engine: &EngineInner, tb: Timestamp) -> Result<Box<dyn SyncWriter>> {
        let def = &self.shared.def;
        let authority = engine
            .table(def.table)
            .expect("indexed table exists")
            .reader
            .clone();
        let mut writer = IndexWriter::new(
            self.shared.clone(),
            self.stats.clone(),
            def.table,
            self.limit,
            tb,
        );
        // Phase 14 item 1: rows stream into the writer chunk by chunk (the transient heap is
        // one chunk; no collected row set).
        engine.debug_assert_readable(tb);
        let mut cursor = authority.scan(
            tb,
            crate::table::RowIdRange::all(),
            crate::table::Projection::Rows,
            None,
        )?;
        loop {
            let chunk = cursor.next_chunk(engine.work_batch())?;
            for (id, _, row) in &chunk.fetched.into_rows() {
                // Phase 24b: one row read for every position (M5: their codes or bands).
                writer.load(id.sequence, row);
                bump(&self.stats.build_rows_read, 1);
            }
            if !chunk.more {
                break;
            }
        }
        bump(&self.stats.builds, 1);
        Ok(Box::new(writer))
    }
}

impl EngineInner {
    /// One task step of an index (the caller holds its maintenance mutex): the handover while
    /// not attached; once attached, a per-row prune pass of each position whose D is large
    /// (`|D_p| > max(4 096, rows / 8)`, Phase 24b) at the version horizon GC last pruned the
    /// authorities at, loaded fresh
    /// (Phase 11 spec, "Per-row prune at `H`"). Returns whether it made progress (a prune
    /// that removed nothing, e.g. while the horizon is held, is no progress).
    pub(crate) fn maintain_index(&self, shared: &Arc<IndexShared>) -> bool {
        let build = IndexBuild {
            shared: shared.clone(),
            stats: self.index_stats.clone(),
            limit: self.config.test_max_index_codes(),
        };
        if self.handover_step(&build) == crate::Step::Progress {
            return true;
        }
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        // Phase 24b: the size trigger is per position (`|D_p| > max(4 096, rows / 8)`), and
        // only the large positions are pruned.
        let large: Vec<usize> = {
            let root = shared.rep.root.load(&self.locks);
            match &*root {
                Root::Live(r) => (0..r.positions.len())
                    .filter(|p| r.position(*p).dirty.len() > PRUNE_TRIGGER_MIN.max(r.rows / 8))
                    .collect(),
                Root::Empty => Vec::new(),
            }
        };
        if large.is_empty() {
            return false;
        }
        bump(&self.index_stats.size_prunes, 1);
        let horizon = Timestamp::new(self.version_horizon.load(Ordering::Acquire));
        let mut pruned = false;
        for p in large {
            pruned |= self.prune_position(shared, p, horizon, &mut std::thread::yield_now);
        }
        pruned
    }

    /// GC's index step (Phase 11 spec, "GC"): a per-row prune pass at `horizon` over every
    /// attached index whose maintenance mutex is free (`try_lock`; a busy index is skipped),
    /// yielding between installs.
    pub(crate) fn prune_indexes(&self, horizon: Timestamp) {
        for shared in self.index_states() {
            let Some(mutex) = self.rep_mutex(RepId::Index(shared.def.id)) else {
                continue;
            };
            let _guard = match mutex.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    bump(&self.index_stats.prunes_busy, 1);
                    continue;
                }
            };
            self.prune_index(&shared, horizon, &mut std::thread::yield_now);
        }
    }

    /// One per-row prune pass of `shared` at `horizon` (RFC 8.4 rule; the caller holds the
    /// index's maintenance mutex). Per install: (1) a batch of at most `work_batch` dirty rows
    /// last touched at or below `horizon`, from a root (no lock); (2) their keep-sets at
    /// `horizon` (one authority hold of at most `work_batch` versions); (3) the install under
    /// the commit section, which stops if the index was rebuilt or disconnected; then
    /// `between` runs (GC yields). Returns whether it removed a bit or a row left D.
    ///
    /// Phase 24b: one pass per position, in order ([`Self::prune_position`]); returns whether
    /// any pruned.
    pub(crate) fn prune_index(
        &self,
        shared: &IndexShared,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let mut pruned = false;
        for p in 0..shared.positions.len() {
            pruned |= self.prune_position(shared, p, horizon, between);
        }
        pruned
    }

    /// One per-row prune pass of position `p` of `shared` at `horizon` (Phase 24b spec,
    /// "Prune"): the batch from `D_p`'s order, keep-sets mapped to `p`'s codes (bands), and
    /// installs of `p` only into the one root, each raising the index-wide `lower` (which only
    /// narrows coverage: the other positions stay supersets above it). Two positions'
    /// installs never interleave within one install; the cursor is this pass's, of `p`.
    pub(crate) fn prune_position(
        &self,
        shared: &IndexShared,
        p: usize,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let rep = RepId::Index(shared.def.id);
        let epoch = shared.rep.epoch();
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        let Some(authority) = self.table(shared.def.table) else {
            return false;
        };
        let mut pruned = false;
        let max = self.work_batch();
        let mut cursor = PruneCursor::default();
        // A prune install in progress, from the first install to the pass's end (latency
        // windows).
        let mut episode = None;
        loop {
            // 1. The batch, from a root.
            let batch = {
                let root = shared.rep.root.load(&self.locks);
                let Root::Live(root) = &*root else {
                    return pruned;
                };
                select_batch(root, p, horizon, &cursor, max)
            };
            if batch.is_empty() {
                return pruned;
            }
            let seqs: Vec<u64> = batch.iter().map(|(_, seq)| *seq).collect();
            #[cfg(feature = "testing")]
            if let Some(hook) = shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                hook(self, &seqs);
            }
            // 2. Keep-sets (at most `work_batch` versions walked: possibly only a prefix).
            // A read error ends the pass (Phase 13b spec, "Fallible reads and errors"): nothing
            // of this batch was installed; the next pass selects it again.
            let ids: Vec<RowId> = seqs.iter().map(|seq| RowId::new(*seq)).collect();
            let position = &shared.positions[p];
            let Ok(retained) = authority.gc.retained_values(
                horizon,
                position.column,
                &shared.defaults[p],
                &ids,
                max,
            ) else {
                bump(&self.index_stats.prune_read_errors, 1);
                return pruned;
            };
            let keeps = keeps_of(retained, position);
            debug_assert!(keeps.examined >= 1, "a non-empty batch makes progress");
            let rows = &batch[..keeps.examined.clamp(1, batch.len())];
            // 3. The install.
            if episode.is_none() {
                episode = Some(Episode::start(&self.sync_stats));
            }
            // Maintenance priority (code review of items 6 and 7, finding 2).
            let Some(mut guard) = self.maintenance_section() else {
                return pruned; // poisoned
            };
            let section = &mut *guard;
            let mut retired = section.sync.take_retired();
            // A panic in the install (an engine bug) disconnects the index, as a failed apply
            // does, instead of unwinding into the commit section, which would poison the
            // engine (ADR 0016: only an authority failure poisons).
            let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let writer = (shared.rep.epoch() == epoch)
                    .then(|| section.sync.get_mut(rep))
                    .flatten()
                    .and_then(|w| w.as_any_mut().downcast_mut::<IndexWriter>())?;
                let (next, done) = writer.install_prune(
                    p,
                    horizon,
                    rows,
                    &keeps,
                    cursor,
                    max,
                    PRUNE_INSTALL_CONTAINERS,
                );
                if done.changed {
                    writer.publish(&self.locks, &mut retired);
                }
                Some((next, done))
            }));
            let (next, done) = match installed {
                Ok(Some(installed)) => installed,
                Ok(None) => {
                    section.sync.retired = retired;
                    bump(&self.index_stats.prunes_skipped, 1);
                    return pruned; // rebuilt or disconnected meanwhile: the rebuild starts clean
                }
                Err(_) => {
                    if let Some(writer) = section.sync.get_mut(rep) {
                        writer.disconnect(&self.locks, &mut retired);
                    }
                    section.sync.retired = retired;
                    section.sync.retire(rep);
                    self.sync_stats
                        .disconnects
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return pruned;
                }
            };
            section.sync.retired = retired;
            pruned |= done.pruned;
            self.sync_stats
                .record_prune_install(done.codes, done.containers, done.nodes);
            shared.prune_installs[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            shared.rows_cleaned[p]
                .fetch_add(done.rows_cleaned, std::sync::atomic::Ordering::Relaxed);
            drop(guard); // retired roots are dropped here, outside the commit mutex
            cursor = next;
            between();
        }
    }

    /// Resets an index (a rebuild request, commit section); its task rebuilds it through the
    /// handover.
    pub(crate) fn request_rebuild(&self, i: IndexId) {
        if let Some(shared) = self.index_state(i) {
            if shared.rep.lifecycle() == Lifecycle::Attached {
                bump(&self.index_stats.resets, 1);
            }
            if self
                .request_sync_rebuild(RepId::Index(i), &shared.rep)
                .is_ok()
            {
                bump(&self.index_stats.rebuilds, 1);
            }
        }
    }

    /// **Test only:** sets a hook that runs in every prune install step of index `i` between
    /// the batch selection and the keep-set capture, with the batch's row sequences, holding
    /// the index's maintenance mutex (and, from GC, the GC mutex) but not the commit mutex:
    /// the hook may commit (deterministic interleavings of the RFC 8.4 per-row rule).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_index_prune_hook(&self, i: IndexId, hook: Option<PruneHook>) {
        if let Some(shared) = self.index_state(i) {
            *shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
        }
    }

    pub(crate) fn index_states(&self) -> Vec<Arc<IndexShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).values().cloned().collect()
    }

    pub(crate) fn index_state(&self, i: IndexId) -> Option<Arc<IndexShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).get(&i).cloned()
    }
}
