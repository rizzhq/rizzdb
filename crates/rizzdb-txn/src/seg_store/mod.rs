//! Thin `EngineInner` / `Txn` adapter over [`rizzdb_seg`] (`docs/internals/indexes-and-segments.md`, `ADR-0041`).

pub(crate) mod build;
#[cfg(test)]
mod contract_tests;
pub(crate) mod query;
#[cfg(all(test, shuttle))]
mod shuttle_tests;

pub(crate) use rizzdb_seg::{
    BlockCacheAdapter, BuildContext, BuildExecutor, BuildState, CapturedSegmentIndex,
    DEFAULT_MAX_DELTA_BYTES, DerivedIndexStore, FlushSegParams, LiveSegmentIndex,
    MIN_DERIVED_DELTA_BYTES, MIN_MAX_DELTA_BYTES, MaintainOutcome, MergeSegParams, OpenSegParams,
    PreparedSegCommit, RecoveredSegLive, RecoveredSegMap, SegWriteOp, SegmentFamily,
    SegmentedIndexStore, SnapshotParts, StagedSegmentCheckpoint, TempSegSpill, cleanup_temp_segs,
    collect_clean_run_groups, decode_run_chunk, derived_max_delta_bytes,
    finish_base_segment_reader, for_each_clean_group, recovery, remove_seg_file,
    run_clean_run_waves, scan_table_columns_bounded, uncached_segment_cache,
    write_single_base_segment,
};

use rizzdb_core::{IndexId, Result, Timestamp};

use crate::{EngineInner, Executor, TaskName};

/// Bridges `rizzdb-txn`'s [`Executor`] onto [`rizzdb_seg::BuildExecutor`] without leaking
/// engine task types into `rizzdb-seg`.
pub(crate) struct ExecutorBuildAdapter<'a>(pub(crate) &'a dyn Executor);

impl BuildExecutor for ExecutorBuildAdapter<'_> {
    fn concurrent_workers(&self) -> usize {
        self.0.concurrent_workers()
    }

    fn run_build_tasks(
        &self,
        index: IndexId,
        tasks: Vec<Box<dyn FnOnce() -> Result<()> + Send>>,
    ) -> Result<()> {
        crate::executor::run_parallel(Some(self.0), TaskName::Build(index), tasks).map(|_| ())
    }
}

impl EngineInner {
    /// Runs one maintenance step for a single derived index `id` owned by `store`, dispatching
    /// `PendingRetry` rebuilds through `EngineInner::retry_pending_seg_build`.
    pub(crate) fn maintain_derived_one(
        &self,
        store: &dyn DerivedIndexStore,
        id: IndexId,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        match store.maintain_live_by_id(
            id,
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            &self.lsm_env,
            version_horizon,
        )? {
            MaintainOutcome::Idle => Ok(false),
            MaintainOutcome::Progressed => Ok(true),
            MaintainOutcome::NeedsRetry => self.retry_pending_derived_by_id(id),
        }
    }

    /// Runs one maintenance pass across every derived index owned by `store`, including
    /// `PendingRetry` rebuilds.
    pub(crate) fn maintain_derived_store_all(
        &self,
        store: &dyn DerivedIndexStore,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let (mut did_work, pending) = store.maintain_live_all(
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            &self.lsm_env,
            version_horizon,
        )?;
        for id in pending {
            if self.retry_pending_derived_by_id(id)? {
                did_work = true;
            }
        }
        Ok(did_work)
    }

    fn retry_pending_derived_by_id(&self, id: IndexId) -> Result<bool> {
        if let Some(live) = self.bitmap_segments.get(id) {
            return self.retry_pending_seg_build(&self.bitmap_segments, &live);
        }
        if let Some(live) = self.json_bitmaps.get(id) {
            return self.retry_pending_seg_build(&self.json_bitmaps, &live);
        }
        if let Some(live) = self.fts.get(id) {
            return self.retry_pending_seg_build(&self.fts, &live);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod wait_ready_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rizzdb_core::{ColumnId, IndexDef, IndexId, TableId, Timestamp};
    use rizzdb_log::Vfs;
    use rizzdb_seg::SegmentIndexState;

    use super::*;
    use crate::Clock;
    use crate::bitmap_segments::BitmapFamily;

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn wait_ready_timeout_parks_and_wakes_immediately_on_notify() {
        let clock = crate::SystemClock::new();
        let def = IndexDef::bitmap(
            IndexId::new(1),
            "idx_test",
            TableId::new(1),
            ColumnId::new(0),
        );
        let state = SegmentIndexState::<BitmapFamily> {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapFamily::empty_delta(&Vec::new()),
            replay_from: Timestamp::ZERO,
            lower: Timestamp::ZERO,
            upper: Timestamp::ZERO,
            build_state: BuildState::ActiveScan {
                scan_ts: Timestamp::ZERO,
                staged_deltas: Vec::new(),
            },
            stale_manifest_replay_from: None,
            dropped: false,
            accounted_bytes: 0,
        };
        let live = Arc::new(LiveSegmentIndex::<BitmapFamily>::new(
            def,
            Vec::new(),
            state,
        ));
        // 1. Timeout expires promptly when still building and not notified.
        let t0 = clock.now();
        let none = live.wait_ready_timeout(Duration::from_millis(20), &clock, &|| false);
        assert!(none.is_none());
        let elapsed = clock.now().saturating_since(t0);
        assert!(
            elapsed >= Duration::from_millis(15) && elapsed < Duration::from_secs(2),
            "unexpected timeout wait duration: {elapsed:?}"
        );

        // 2. Wakes immediately when build completes and notifies `ready_cv`.
        let live_bg = Arc::clone(&live);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            let mut st = live_bg.state.lock();
            st.build_state = BuildState::Live;
            let old = live_bg.publish_locked(&st);
            drop(st);
            drop(old);
            live_bg.ready_cv.notify_all();
        });

        let t1 = clock.now();
        let got = live.wait_ready_timeout(Duration::from_secs(5), &clock, &|| false);
        let wake_elapsed = clock.now().saturating_since(t1);
        handle.join().unwrap();
        assert!(got.is_some(), "expected snapshot after ready_cv wakeup");
        assert!(
            wake_elapsed < Duration::from_secs(1),
            "wait_ready_timeout should wake immediately on notify, took {wake_elapsed:?}"
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn wait_ready_timeout_routes_through_clock_before_wait_and_on_advance() {
        let vfs = rizzdb_log::SimVfs::new(42);
        vfs.halt_after(0);
        let _ = vfs.list();
        assert!(vfs.halted());
        let clock = crate::testing::SimHaltClock::with_step(vfs, Duration::from_secs(5));
        let def = IndexDef::bitmap(
            IndexId::new(2),
            "idx_halt",
            TableId::new(1),
            ColumnId::new(0),
        );
        let state = SegmentIndexState::<BitmapFamily> {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapFamily::empty_delta(&Vec::new()),
            replay_from: Timestamp::ZERO,
            lower: Timestamp::ZERO,
            upper: Timestamp::ZERO,
            build_state: BuildState::ActiveScan {
                scan_ts: Timestamp::ZERO,
                staged_deltas: Vec::new(),
            },
            stale_manifest_replay_from: None,
            dropped: false,
            accounted_bytes: 0,
        };
        let live = LiveSegmentIndex::<BitmapFamily>::new(def, Vec::new(), state);
        let wall = std::time::Instant::now();
        let got = live.wait_ready_timeout(Duration::from_secs(60), &*clock, &|| false);
        assert!(got.is_none());
        assert!(
            wall.elapsed() < Duration::from_secs(1),
            "60s timeout on halted SimHaltClock must resolve via before_wait without sleeping, took {:?}",
            wall.elapsed()
        );
    }
}
