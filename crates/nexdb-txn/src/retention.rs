//! Version GC and retention (Phase 19 split of `lib.rs`; ADR 0017): GC passes, live and
//! retained bytes, the retention metrics and their counters.

use crate::{EngineInner, GcStats, Horizons, PinAges, Revocation, locks};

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
    /// Pending compactions cancelled with their pins.
    pub cancelled_compactions: u64,
}

/// Counters behind [`RetentionStats`].
#[derive(Debug, Default)]
pub(crate) struct RetentionCounters {
    over_budget: std::sync::atomic::AtomicBool,
    over_budget_passes: std::sync::atomic::AtomicU64,
    pub(crate) cancelled_compactions: std::sync::atomic::AtomicU64,
}

impl EngineInner {
    /// Publishes the conflict horizon (commits prune the recent-change table up to it) and
    /// reclaims versions below the version horizon (ADR 0017).
    pub fn gc(&self) -> GcStats {
        // Serialized: concurrent callers wait (Phase 10 spec, "GC, retention budget").
        let _rank = locks::ranked(locks::rank::GC);
        let _gc = self
            .gc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = self.config.pin_policy;
        // 1. Compaction builds whose pins are older than the guarantee are cancelled
        // (asynchronously: they drop their pins at their next chunk boundary).
        let now = self.clock().now();
        self.cancel_compactions(|age, _| age > policy.read_only_guarantee);
        let mut horizons = self.horizons(); // excludes expired read-write pins
        // 2. The budget loop (ADR 0017): revoke old read-only horizon holders while over.
        let mut over_budget = false;
        loop {
            let retained = self.retained_bytes(horizons);
            if retained <= policy.retention_budget.bytes(self.live_bytes()) {
                break;
            }
            match self.registry.revoke_horizon_holder(
                &self.visible_ts,
                now,
                policy.read_only_guarantee,
            ) {
                Revocation::Revoked { .. } => {}
                Revocation::HolderProtected
                    if self.cancel_compactions(|_, ts| ts == horizons.version) > 0 =>
                {
                    // Asynchronous (Phase 11, ADR 0016 amendment 9): the build drops its pin
                    // at its next chunk boundary and the horizon advances on the next pass;
                    // GC does not wait for it under the GC mutex.
                    break;
                }
                Revocation::HolderProtected => {
                    over_budget = true;
                    self.retention
                        .over_budget_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Revocation::NothingPinned => break,
            }
            horizons = self.horizons();
        }
        self.retention
            .over_budget
            .store(over_budget, std::sync::atomic::Ordering::Relaxed);
        // 3. Publish the conflict horizon; commits prune the recent-change table up to it.
        self.conflict_horizon.fetch_max(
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
        for authority in self.authorities() {
            loop {
                let step = authority.prune(horizon, self.work_batch());
                stats.versions_removed += step.stats.versions_removed;
                stats.rows_removed += step.stats.rows_removed;
                if !step.more {
                    break;
                }
            }
        }
        self.version_horizon
            .fetch_max(horizon.get(), std::sync::atomic::Ordering::Release);
        self.prune_projections(horizon);
        self.prune_indexes(horizon);
        stats
    }

    /// Retained bytes of every authority between `horizons` (ADR 0017).
    fn retained_bytes(&self, horizons: Horizons) -> u64 {
        self.authorities()
            .iter()
            .map(|a| a.retained_bytes(horizons.version, horizons.conflict))
            .sum()
    }

    /// Live data size of every authority.
    fn live_bytes(&self) -> u64 {
        self.authorities().iter().map(|a| a.live_bytes()).sum()
    }

    /// Retention metrics now (ADR 0017).
    pub fn retention(&self) -> RetentionStats {
        let horizons = self.registry.current_horizons(&self.visible_ts);
        let live_bytes = self.live_bytes();
        let (expirations, revocations) = self.registry.exclusions();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        RetentionStats {
            horizons,
            ages: self.pin_ages(),
            retained_bytes: self.retained_bytes(horizons),
            live_bytes,
            budget: self.config.pin_policy.retention_budget.bytes(live_bytes),
            over_budget: self.retention.over_budget.load(relaxed),
            revocations,
            over_budget_passes: self.retention.over_budget_passes.load(relaxed),
            expirations,
            cancelled_compactions: self.retention.cancelled_compactions.load(relaxed),
        }
    }
}
