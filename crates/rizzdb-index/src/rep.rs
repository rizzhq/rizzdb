//! Representation identifiers, lifecycle states, and run-wide statistics shared between
//! `rizzdb-index` and `rizzdb-txn` (`ADR-0083`).

use std::sync::atomic::{AtomicU64 as StdAtomicU64, AtomicUsize};

use rizzdb_core::IndexId;
use rizzdb_sync::locks::WaitHistogram;

/// An index maintenance target (one background maintenance task per derived index).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepId {
    /// A derived index (bitmap, JSON path bitmap, or full-text).
    Index(IndexId),
}

/// Lifecycle of a derived index.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// Waiting to start building.
    Registered,
    /// Building initial base segment.
    Building,
    /// Catching up buffered writes.
    CatchingUp,
    /// Live and answering queries.
    Attached,
    /// Detached after a fault.
    Disconnected,
    /// Terminal build failure.
    Failed,
}

/// Run-wide counters for commit-section waits and maintenance episodes.
#[derive(Debug, Default)]
pub struct SyncStats {
    /// Representations disconnected after a fault.
    pub disconnects: StdAtomicU64,
    /// Representations that entered `Failed`.
    pub failed: StdAtomicU64,
    /// Failed build attempts.
    pub build_failures: StdAtomicU64,
    /// Build restarts.
    pub build_restarts: StdAtomicU64,
    /// Attaches recorded.
    pub attaches: StdAtomicU64,
    /// Attach retries.
    pub attach_retries: StdAtomicU64,
    /// Maximum attach records under commit section.
    pub max_attach_records: StdAtomicU64,
    /// Maximum attach mutations under commit section.
    pub max_attach_mutations: StdAtomicU64,
    /// Forced attaches.
    pub forced_attaches: StdAtomicU64,
    /// Maximum forced attach records.
    pub max_forced_attach_records: StdAtomicU64,
    /// Attach overflows.
    pub attach_overflows: StdAtomicU64,
    /// Catch-up slowdowns.
    pub catch_up_slowdowns: StdAtomicU64,
    /// Catch-up timeouts.
    pub catch_up_timeouts: StdAtomicU64,
    /// Maximum forced attach mutations.
    pub max_forced_attach_mutations: StdAtomicU64,
    /// Committers that waited for a maintenance section (maintenance priority).
    pub priority_waits: StdAtomicU64,
    /// Prune installs.
    pub prune_installs: StdAtomicU64,
    /// Codes handled by prune installs.
    pub prune_codes: StdAtomicU64,
    /// Maximum codes per prune install.
    pub max_prune_install: StdAtomicU64,
    /// Bitmap containers copied by prune installs.
    pub prune_containers: StdAtomicU64,
    /// Maximum containers per prune install.
    pub max_prune_containers: StdAtomicU64,
    /// Persistent-map nodes copied by prune installs.
    pub prune_nodes: StdAtomicU64,
    /// Synchronous applies under the commit section.
    pub applies: StdAtomicU64,
    /// Mutations applied under the commit section.
    pub apply_mutations: StdAtomicU64,
    /// Nanoseconds spent in synchronous applies.
    pub apply_nanos: StdAtomicU64,
    /// Commit-section holds by maintenance sections (odd while held).
    pub maintenance_holds: StdAtomicU64,
    /// Committers' waits for the commit mutex (lock statistics only).
    pub commit_waits: WaitHistogram,
    /// Subset of `commit_waits` overlapping a maintenance commit-section hold.
    pub maintenance_waits: WaitHistogram,
    /// Maintenance episodes currently in progress.
    pub maintenance_active: StdAtomicU64,
    /// Total maintenance episodes started.
    pub maintenance_episodes: StdAtomicU64,
}

/// Counts one maintenance episode while alive ([`SyncStats::maintenance_active`]).
pub struct Episode<'a>(&'a SyncStats);

impl<'a> Episode<'a> {
    /// Starts a maintenance episode.
    pub fn start(stats: &'a SyncStats) -> Self {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        stats.maintenance_episodes.fetch_add(1, relaxed);
        stats.maintenance_active.fetch_add(1, relaxed);
        Self(stats)
    }
}

impl Drop for Episode<'_> {
    fn drop(&mut self) {
        self.0
            .maintenance_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SyncStats {
    /// Resets the per-event maxima (measurement windows).
    pub fn reset_maxima(&self) {
        for m in [
            &self.max_attach_records,
            &self.max_attach_mutations,
            &self.max_forced_attach_records,
            &self.max_forced_attach_mutations,
            &self.max_prune_install,
            &self.max_prune_containers,
        ] {
            m.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Run-wide secondary-index counters for tests, metrics, and benchmarks.
#[derive(Debug, Default)]
pub struct IndexStats {
    /// Base segment builds.
    pub builds: AtomicUsize,
    /// Resets recorded.
    pub resets: AtomicUsize,
    /// Disconnects recorded.
    pub disconnects: AtomicUsize,
    /// Rebuild requests.
    pub rebuilds: AtomicUsize,
    /// Lookups and facet counts answered through a bitmap index.
    pub index_scans: AtomicUsize,
    /// Candidates rechecked.
    pub candidates: AtomicUsize,
    /// Candidates that failed the recheck.
    pub false_positives: AtomicUsize,
    /// Bits removed by pruning.
    pub bits_pruned: AtomicUsize,
    /// Bits kept by pruning for older snapshots.
    pub bits_kept_for_older: AtomicUsize,
    /// Prune rounds keeping older bits.
    pub prune_rounds_kept_for_older: AtomicUsize,
    /// Commits applied to bitmap indexes.
    pub apply_commits: AtomicUsize,
    /// `PMap` nodes path-copied.
    pub apply_nodes: AtomicUsize,
    /// Bitmap containers copied.
    pub apply_containers: AtomicUsize,
    /// Prune installs skipped.
    pub prunes_skipped: AtomicUsize,
    /// Prune read errors.
    pub prune_read_errors: AtomicUsize,
    /// Prune rows skipped.
    pub prune_rows_skipped: AtomicUsize,
    /// Prune passes skipped because busy.
    pub prunes_busy: AtomicUsize,
    /// Size-triggered prunes.
    pub size_prunes: AtomicUsize,
    /// Dirty-shed prunes.
    pub dirty_shed_prunes: AtomicUsize,
    /// Rows cleaned from dirty sets.
    pub rows_cleaned: AtomicUsize,
    /// Dirty candidates rechecked against row storage.
    pub rechecked: AtomicUsize,
    /// Index scans whose columns came from the table's row store.
    pub store_fetches: AtomicUsize,
    /// Index snapshots captured by plan-time estimates.
    pub estimate_captures: AtomicUsize,
    /// Rows read during index builds.
    pub build_rows_read: AtomicUsize,
    /// Index snapshots captured by facet/bitmap reads.
    pub facet_root_captures: AtomicUsize,
    /// Entries asked of storage by ordered-index reads.
    pub ordered_entries_asked: AtomicUsize,
}
