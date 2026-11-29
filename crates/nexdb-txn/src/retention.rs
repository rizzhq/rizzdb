//! Version GC and retention (Phase 19 split of `lib.rs`; ADR 0017): GC passes, live and
//! retained bytes, the retention metrics and their counters.

use crate::{EngineInner, GcStats, Horizons, PinAges, Revocation, locks};
use nexdb_base::locks::ranked;

/// Retention metrics (ADR 0017; the engine has no logger, so over-budget is a flag and a
/// counter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionStats {
    /// Both horizons now.
    pub horizons: Horizons,
    /// Oldest pin ages per kind and maintenance purpose.
    pub ages: PinAges,
    /// Retained bytes between the horizons now (all authorities).
    pub retained_bytes: u64,
    /// Live data size now (all authorities).
    pub live_bytes: u64,
    /// The budget for that live size.
    pub budget: u64,
    /// The last GC ended over budget with nothing revocable (the guarantee won).
    pub over_budget: bool,
    /// Read-only snapshots revoked.
    pub revocations: u64,
    /// GC passes that ended over budget.
    pub over_budget_passes: u64,
    /// Read-write transactions excluded for their age.
    pub expirations: u64,
}

/// Counters behind [`RetentionStats`].
#[derive(Debug, Default)]
pub(crate) struct RetentionCounters {
    over_budget: std::sync::atomic::AtomicBool,
    over_budget_passes: std::sync::atomic::AtomicU64,
}

impl EngineInner {
    /// Publishes the conflict horizon (commits prune the recent-change table up to it) and
    /// reclaims versions below the version horizon (ADR 0017).
    pub fn gc(&self) -> GcStats {
        // Serialized: concurrent callers wait (Phase 10 spec, "GC, retention budget").
        let _rank = ranked(locks::rank::GC);
        let _gc = self
            .snapshots
            .gc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = self.config.pin_policy;
        // 1. (Phase 25b: the projection compactions GC cancelled are deleted with projections.)
        let now = self.clock().now();
        let mut horizons = self.horizons(); // excludes expired read-write pins
        // 2. The budget loop (ADR 0017): revoke old read-only horizon holders while over.
        let mut over_budget = false;
        loop {
            let retained = self.retained_bytes(horizons);
            if retained <= policy.retention_budget.bytes(self.live_bytes()) {
                break;
            }
            match self.snapshots.registry.revoke_horizon_holder(
                &self.commit.visible_ts,
                now,
                policy.read_only_guarantee,
            ) {
                Revocation::Revoked { .. } => {}
                Revocation::HolderProtected => {
                    over_budget = true;
                    self.snapshots
                        .retention
                        .over_budget_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Revocation::NothingPinned => break,
            }
            horizons = self.horizons();
        }
        self.snapshots
            .retention
            .over_budget
            .store(over_budget, std::sync::atomic::Ordering::Relaxed);
        // 3. Publish the conflict horizon; commits prune the recent-change table up to it.
        self.snapshots.conflict_horizon.fetch_max(
            horizons.conflict.get(),
            std::sync::atomic::Ordering::Release,
        );
        let horizon = horizons.version;
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        // 4. Prune at the version horizon. Incremental: each step is one authority hold of at
        // most `work_batch` change-list entries (ADR 0019).
        for table in self.tables() {
            loop {
                let step = table.gc.prune(horizon, self.work_batch());
                stats.versions_removed += step.stats.versions_removed;
                stats.rows_removed += step.stats.rows_removed;
                if !step.more {
                    break;
                }
            }
        }
        self.snapshots
            .version_horizon
            .fetch_max(horizon.get(), std::sync::atomic::Ordering::Release);
        self.prune_indexes(horizon);
        stats
    }

    /// Retained bytes of every authority between `horizons` (ADR 0017).
    fn retained_bytes(&self, horizons: Horizons) -> u64 {
        self.tables()
            .iter()
            .map(|t| t.gc.retained_bytes(horizons.version, horizons.conflict))
            .sum()
    }

    /// Live data size of every authority.
    fn live_bytes(&self) -> u64 {
        self.tables().iter().map(|t| t.gc.live_bytes()).sum()
    }

    /// Retention metrics now (ADR 0017).
    pub fn retention(&self) -> RetentionStats {
        let horizons = self
            .snapshots
            .registry
            .current_horizons(&self.commit.visible_ts);
        let live_bytes = self.live_bytes();
        let (expirations, revocations) = self.snapshots.registry.exclusions();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        RetentionStats {
            horizons,
            ages: self.pin_ages(),
            retained_bytes: self.retained_bytes(horizons),
            live_bytes,
            budget: self.config.pin_policy.retention_budget.bytes(live_bytes),
            over_budget: self.snapshots.retention.over_budget.load(relaxed),
            revocations,
            over_budget_passes: self.snapshots.retention.over_budget_passes.load(relaxed),
            expirations,
        }
    }
}
