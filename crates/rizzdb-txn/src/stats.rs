//! Engine statistics (Phase 19 split of `lib.rs`): maxima resets, the commit anatomy, lock,
//! WAL and synchronous-maintenance statistics, and the row accessors tests read.

use rizzdb_core::{Result, TableId, Timestamp};

use crate::{
    EngineInner, LockClass, LockStatsSnapshot, PinKind, SnapshotRegistry, SyncStats, anatomy,
};

impl EngineInner {
    /// **Measurement only:** resets the maxima of the lock statistics and of [`SyncStats`], so
    /// a measurement window (the latency run) reports its own maxima.
    #[doc(hidden)]
    pub fn reset_maxima(&self) {
        self.locks.reset_maxima();
        self.reps.sync_stats.reset_maxima();
    }

    /// **Measurement only:** the commit-section anatomy of the window since the previous call
    /// (or since open): its longest hold taken apart into pipeline phases, each phase's
    /// maximum and each section kind's longest hold (Phase 13b item 2a). Empty with lock
    /// statistics off.
    pub fn take_anatomy_window(&self) -> anatomy::AnatomyWindow {
        self.commit.anatomy.take_window()
    }

    /// **Measurement only:** the slowest commits since the previous call (Phase 20 item 4):
    /// the slowest one taken apart (prepare, section wait, sequence, wait until visible) and how
    /// many took 100 ms or more, by the part that dominated. Empty with lock statistics off.
    pub fn take_slow_commits(&self) -> anatomy::SlowCommits {
        self.commit.commit_times.take()
    }

    /// Per lock class: hold-time histogram, maximum hold, maximum work per hold, and wait
    /// times (ADR 0019; all zero with `EngineConfig::lock_stats` off).
    pub fn lock_stats(&self) -> Vec<(LockClass, LockStatsSnapshot)> {
        self.locks.snapshot()
    }

    /// Durations of the WAL's `sync_data` calls since open (measurement; Phase 10 spec,
    /// "Group commit decision"; Phase 20: the leaders' and drains' syncs included). Takes the
    /// commit mutex without draining; `None` if it is poisoned.
    pub fn wal_sync_stats(&self) -> Option<rizzdb_log::wal::SyncStats> {
        Some(self.sequence_section()?.durable.wal_sync_stats())
    }

    /// Encoded WAL frame bytes appended since open, frame headers included, segment headers
    /// not (`Durable::appended_bytes`; measurement, Phase 22 item 0). Lock-free.
    pub fn wal_appended_bytes(&self) -> u64 {
        self.commit
            .wal_appended
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The WAL bytes the database retains (Phase 30b, measurement): the segments not yet
    /// deleted by a checkpoint's cleanup, each counted at the segment size (an upper bound for
    /// the last one when segments are not preallocated). Takes the segment list's leaf lock.
    pub fn wal_retained_bytes(&self) -> u64 {
        self.commit.wal_segments.count() as u64 * self.config.durable.segment_size
    }

    /// **Test only:** the rows and keys in the recent-change table (ADR 0017). Takes the
    /// commit mutex without draining; `None` if it is poisoned.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn conflict_table_len(&self) -> Option<(usize, usize)> {
        Some(self.sequence_section()?.conflicts.len())
    }

    /// **Test only:** the commits since open whose recent-change table prune stopped at its
    /// budget with prunable entries left (Phase 30a item 9). Takes the commit mutex without
    /// draining; `None` if it is poisoned.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn conflict_prunes_stopped(&self) -> Option<u64> {
        Some(self.sequence_section()?.conflicts.stopped_prunes())
    }

    /// The WAL segment size in use (Phase 13b: capped at `LsmConfig::segment_cap` with LSM
    /// tables; every latency run records it, review 13b-2.6).
    pub fn wal_segment_size(&self) -> u64 {
        self.config.durable.segment_size
    }

    /// Run-wide counters of the synchronous framework (Phase 11).
    pub fn sync_stats(&self) -> &SyncStats {
        &self.reps.sync_stats
    }

    /// **Test only:** the table's last-mutation timestamp (Phase 14: the checkpoint capture's
    /// `last_mut`; after recovery the last replayed commit that mutated it, code review of item
    /// 5a, M1).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn table_last_mutation(&self, table: TableId) -> Timestamp {
        self.catalog_snapshot().last_mutation(table)
    }

    /// Number of keys in a table's key index (tests and measurements).
    pub fn key_index_len(&self, table: TableId) -> usize {
        self.table(table).map_or(0, |t| t.key_count())
    }

    /// The latest committed version of every live row with its commit timestamp, at
    /// `visible_ts`, read in chunks from a read-only pin (tests and measurements).
    ///
    /// # Errors
    ///
    /// An authority read error (Phase 13b).
    pub fn latest_versions(
        &self,
        table: TableId,
    ) -> Result<Vec<(rizzdb_core::RowId, Timestamp, rizzdb_core::Row)>> {
        let Some(t) = self.table(table) else {
            return Ok(Vec::new());
        };
        // A read-only pin keeps the snapshot readable between chunks: an unpinned chunked scan
        // could lose versions to a commit and a GC step in between (review finding 3).
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        );
        self.debug_assert_readable(pin.ts());
        let mut cursor = t.reader.scan(
            pin.ts(),
            crate::table::RowIdRange::all(),
            crate::table::Projection::Rows,
            None,
        )?;
        let mut rows = Vec::new();
        loop {
            let chunk = cursor.next_chunk(self.work_batch())?;
            rows.extend(chunk.fetched.into_rows());
            if !chunk.more {
                return Ok(rows);
            }
        }
    }

    /// **Test only:** how often the engine called the table's `apply` and `schema_changed`
    /// (`None`: not counted by its storage; the reference table counts them).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn sink_calls(&self, table: TableId) -> Option<crate::SinkCalls> {
        self.table(table)?.sink_calls()
    }

    /// Number of versions held for a table (tests and measurements).
    pub fn version_count(&self, table: TableId) -> usize {
        self.table(table).map_or(0, |t| t.version_count())
    }
}
