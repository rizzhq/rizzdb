//! Serialized commit section state, unwind poison guard, and `CommitGuard` RAII release.

use rizzdb_core::TableId;
use rizzdb_log::{CatalogHistory, Durable, Record};
use rizzdb_sync::sync::{Arc, AtomicBool, Ordering};

use crate::catalog::CatalogSnapshot;
use crate::{Subscription, anatomy, conflict, pipeline};

// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct CommitSection {
    /// The WAL writer and the row-free meta state (no row mirror).
    pub durable: Durable,
    /// The recent-change table commit validation reads (ADR-0017); empty after recovery.
    pub conflicts: conflict::ConflictTable,
    /// Commit-stream subscriptions; pushed to inside the commit section (ADR-0003).
    pub subscriptions: Vec<std::sync::Arc<Subscription>>,
    /// The catalog history: extended by every DDL commit after its WAL write (`Arc::make_mut`);
    /// a checkpoint's capture clones the `Arc`. A DDL commit while a checkpoint still holds the
    /// captured `Arc` deep-copies the history inside the commit section: O(DDL records),
    /// bounded by the catalog's size, not by rows (an append-only shared form is a possible
    /// optimization if DDL volume grows). Otherwise the push is in place.
    pub history: std::sync::Arc<CatalogHistory>,
    /// The publish queue (ADR-0023 decision 2): commits sequenced (appended, keys recorded,
    /// `assigned_ts` advanced) and not yet published, in `commit_ts` order. Whoever holds the
    /// section publishes its publishable head (flat combining); a draining acquisition
    /// publishes all of it.
    pub queue: std::collections::VecDeque<pipeline::Pending>,
    /// The section's copy of the catalog snapshot: equal to the engine's cell; replaced by DDL
    /// before the cell. The publish step and the sequence step's schema check read it, never
    /// the transaction's own snapshot.
    pub catalog: Arc<CatalogSnapshot>,
    /// Existing tables with in-flight staged or FK-referenced `CREATE UNIQUE INDEX` backfills
    /// after WAL commit (`ADR-0060`): concurrent writers to these tables receive `SchemaChanged`
    /// until every tracked index reaches `IndexReady` or is dropped/failed, so no duplicate can
    /// race `Phase::Flag` (including across crash recovery or when background workers are 0).
    pub staged_unique_building:
        std::collections::HashMap<TableId, std::collections::HashSet<rizzdb_core::IndexId>>,
}

impl CommitSection {
    /// Adds a durably committed catalog record to the history (in place, or after one copy if a
    /// checkpoint's capture still shares it).
    pub(crate) fn push_history(&mut self, record: &Record) {
        if let Record::Catalog(c) = record {
            std::sync::Arc::make_mut(&mut self.history)
                .push(c)
                .expect("engine bug: a validated DDL record does not extend the history");
        }
    }

    /// Fences concurrent DML writers to `table` until unique index `index` finishes building.
    pub(crate) fn fence_unique_build(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        self.staged_unique_building
            .entry(table)
            .or_default()
            .insert(index);
    }

    /// Releases the unique-build fence for `index` on `table` (when it becomes ready, fails, or is
    /// dropped).
    pub(crate) fn unfence_unique_build(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.staged_unique_building.entry(table)
        {
            e.get_mut().remove(&index);
            if e.get().is_empty() {
                e.remove();
            }
        }
    }

    /// Releases all unique-build fences for `table` (when the table is dropped or truncated).
    pub(crate) fn unfence_table_unique_builds(&mut self, table: TableId) {
        self.staged_unique_building.remove(&table);
    }
}

impl CommitSection {
    /// Pushes a published record to every subscription; a full queue disconnects it.
    pub fn publish(&mut self, record: &Record, images: &[Option<rizzdb_core::Row>]) {
        rizzdb_sync::stream::publish_to(&mut self.subscriptions, record, images);
    }
}

/// Sets the engine's poisoned flag if dropped while unwinding: wraps the authority apply and
/// the publication (ADR-0016: only an authority failure poisons; the std commit mutex is
/// poisoned by the same unwind).
pub(crate) struct PoisonOnUnwind<'a>(pub &'a AtomicBool);

impl Drop for PoisonOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

/// The commit-section guard: the timed commit mutex guard plus the thread's in-section flag
/// (released in that order); then the roots and writers retired during the section are
/// dropped, outside the commit mutex (`SyncReps::retired`).
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct CommitGuard<'a> {
    /// Always `Some` until dropped.
    pub(crate) timed: Option<
        rizzdb_sync::locks::Timed<'a, rizzdb_sync::sync::EngineMutexGuard<'a, CommitSection>>,
    >,
    pub(crate) flag: Option<rizzdb_sync::locks::SectionGuard>,
    /// `SyncStats::maintenance_holds` when a maintenance install holds the section: made even
    /// again before the mutex is released.
    pub(crate) maintenance: Option<&'a std::sync::atomic::AtomicU64>,
    /// The hold's anatomy while lock statistics are on, ended just before the release and
    /// recorded into the engine's counters just after it.
    pub(crate) anatomy: Option<(anatomy::Recorder, &'a anatomy::AnatomyStats)>,
    /// Shared read lock held while in the commit section so direct-run bulk loads can install
    /// a manifest edit atomically without racing commits (dropped after the commit mutex).
    pub(crate) _bulk: Option<rizzdb_sync::sync::RwLockReadGuard<'a, ()>>,
    pub(crate) _bulk_rank: Option<rizzdb_sync::locks::RankGuard>,
    /// Retired derived-index snapshots deferred until after `CommitSection` is released so
    /// closing segment file handles / evicting cache entries never runs inside the commit section.
    pub(crate) retired_snaps: Vec<Box<dyn std::any::Any + Send>>,
}

impl CommitGuard<'_> {
    /// Defers dropping a retired snapshot value until after `CommitSection` is released.
    pub(crate) fn defer_drop<T: Send + 'static>(&mut self, val: T) {
        self.retired_snaps.push(Box::new(val));
    }

    /// Labels the hold for the anatomy (no-op with lock statistics off).
    pub(crate) fn set_kind(&mut self, kind: anatomy::SectionKind) {
        if let Some((r, _)) = &mut self.anatomy {
            r.set_kind(kind);
        }
    }

    /// Attributes the time since the previous mark to `phase` (no-op with lock statistics
    /// off).
    pub(crate) fn mark(&mut self, phase: anatomy::CommitPhase) {
        if let Some((r, _)) = &mut self.anatomy {
            r.mark(phase);
        }
    }

    /// Marks the WAL write just done, split into append and sync (no-op with lock statistics
    /// off).
    pub(crate) fn mark_wal(&mut self) {
        if let Some((r, _)) = &mut self.anatomy {
            let last = self
                .timed
                .as_ref()
                .expect("held until dropped")
                .durable
                .wal_last_write();
            r.mark_wal(last);
        }
    }
}

impl std::ops::Deref for CommitGuard<'_> {
    type Target = CommitSection;
    fn deref(&self) -> &CommitSection {
        self.timed.as_ref().expect("held until dropped")
    }
}

impl std::ops::DerefMut for CommitGuard<'_> {
    fn deref_mut(&mut self) -> &mut CommitSection {
        self.timed.as_mut().expect("held until dropped")
    }
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if let Some(holds) = self.maintenance.take() {
            holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        // The hold ends here (its clock read before the release); it is recorded after the
        // release, so the recording is not part of the section.
        let anatomy = self
            .anatomy
            .take()
            .map(|(recorder, stats)| (recorder.finish(), stats));
        let retired_snaps = std::mem::take(&mut self.retired_snaps);
        drop(self.timed.take());
        drop(self.flag.take());
        drop(self._bulk.take());
        drop(self._bulk_rank.take());
        if let Some((anatomy, stats)) = anatomy {
            stats.record(&anatomy);
        }
        drop(retired_snaps);
    }
}
