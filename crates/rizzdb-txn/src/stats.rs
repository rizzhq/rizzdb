//! Engine statistics: maxima resets, the commit anatomy, lock,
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
    /// maximum and each section kind's longest hold. Empty with lock statistics off.
    pub fn take_anatomy_window(&self) -> anatomy::AnatomyWindow {
        self.commit.anatomy.take_window()
    }

    /// **Measurement only:** the slowest commits since the previous call:
    /// the slowest one taken apart (prepare, section wait, sequence, wait until visible) and how
    /// many took 100 ms or more, by the part that dominated. Empty with lock statistics off.
    pub fn take_slow_commits(&self) -> anatomy::SlowCommits {
        self.commit.commit_times.take()
    }

    /// Per lock class: hold-time histogram, maximum hold, maximum work per hold, and wait
    /// times (ADR-0019; all zero with `EngineConfig::lock_stats` off).
    pub fn lock_stats(&self) -> Vec<(LockClass, LockStatsSnapshot)> {
        self.locks.snapshot()
    }

    /// Durations of the WAL's `sync_data` calls since open (measurement; includes the leaders'
    /// and drains' syncs). Takes the commit mutex without draining; `None` if it is poisoned.
    pub fn wal_sync_stats(&self) -> Option<rizzdb_log::wal::SyncStats> {
        Some(self.sequence_section()?.durable.wal_sync_stats())
    }

    /// Encoded WAL frame bytes appended since open, frame headers included, segment headers
    /// not (`Durable::appended_bytes`; measurement). Lock-free.
    pub fn wal_appended_bytes(&self) -> u64 {
        self.commit
            .wal_appended
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The WAL bytes the database retains (measurement): the segments not yet
    /// deleted by a checkpoint's cleanup, each counted at the segment size (an upper bound for
    /// the last one when segments are not preallocated). Takes the segment list's leaf lock.
    pub fn wal_retained_bytes(&self) -> u64 {
        self.commit.wal_segments.count() as u64 * self.config.durable.segment_size
    }

    /// **Test only:** the rows and keys in the recent-change table (ADR-0017). Takes the
    /// commit mutex without draining; `None` if it is poisoned.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn conflict_table_len(&self) -> Option<(usize, usize)> {
        Some(self.sequence_section()?.conflicts.len())
    }

    /// **Test only:** the commits since open whose recent-change table prune stopped at its
    /// budget with prunable entries left. Takes the commit mutex without draining; `None` if
    /// it is poisoned.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn conflict_prunes_stopped(&self) -> Option<u64> {
        Some(self.sequence_section()?.conflicts.stopped_prunes())
    }

    /// The WAL segment size in use (capped at `LsmConfig::segment_cap` with LSM tables).
    pub fn wal_segment_size(&self) -> u64 {
        self.config.durable.segment_size
    }

    /// Run-wide counters of the synchronous framework.
    pub fn sync_stats(&self) -> &SyncStats {
        &self.reps.sync_stats
    }

    /// **Test only:** the table's last-mutation timestamp (the checkpoint capture's `last_mut`,
    /// or after recovery the last replayed commit that mutated it).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn table_last_mutation(&self, table: TableId) -> Timestamp {
        self.catalog_snapshot().last_mutation(table)
    }

    /// Number of keys in a table's key index (tests and measurements).
    pub fn key_index_len(&self, table: TableId) -> usize {
        crate::catalog::CommittedTableId::try_new(table)
            .and_then(|ct| self.table(ct))
            .map_or(0, |t| t.key_count())
    }

    /// The latest committed version of every live row with its commit timestamp, at
    /// `visible_ts`, read in chunks from a read-only pin (tests and measurements).
    ///
    /// # Errors
    ///
    /// An authority read error.
    pub fn latest_versions(
        &self,
        table: TableId,
    ) -> Result<Vec<(rizzdb_core::RowId, Timestamp, rizzdb_core::Row)>> {
        let Some(t) =
            crate::catalog::CommittedTableId::try_new(table).and_then(|ct| self.table(ct))
        else {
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
            crate::table::ScanRequest::rows(crate::table::RowIdRange::all()),
        )?;
        let mut rows = Vec::new();
        let reader = self.blob_reader.as_ref();
        loop {
            let chunk = cursor.next_chunk(self.work_batch())?;
            for (rid, ts, row) in chunk.fetched.into_rows() {
                // blob-budget: diagnostic/test latest_versions dump runs outside query ReadBudget
                rows.push((rid, ts, crate::blobs::resolve_row_owned(row, reader)?));
            }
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
        self.table(crate::catalog::CommittedTableId::try_new(table)?)?
            .sink_calls()
    }

    /// Number of versions held for a table (tests and measurements).
    pub fn version_count(&self, table: TableId) -> usize {
        crate::catalog::CommittedTableId::try_new(table)
            .and_then(|ct| self.table(ct))
            .map_or(0, |t| t.version_count())
    }

    /// Unified point-in-time observability snapshot covering commit watermarks, WAL bytes,
    /// version retention and GC passes, LSM storage, block cache, and secondary indexes.
    pub fn metrics(&self) -> EngineMetrics {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let cache = self.lsm_cache_stats();
        let idx = self.index_stats();
        let rep_bytes = self.representation_bytes();
        EngineMetrics {
            assigned_ts: self.assigned_ts(),
            durable_ts: self.durable_ts(),
            visible_ts: self.visible_ts(),
            wal_appended_bytes: self.wal_appended_bytes(),
            wal_retained_bytes: self.wal_retained_bytes(),
            wal_segment_size: self.wal_segment_size(),
            retention: self.retention(),
            lsm: self.lsm_stats(),
            block_cache: BlockCacheMetrics {
                hits: cache.hits,
                misses: cache.misses,
                evictions: cache.evictions,
                inserts: cache.inserts,
                bytes: cache.bytes,
                capacity_bytes: self.lsm_env.cache.capacity(),
                blocks: cache.blocks,
                filter_probes: cache.filter_probes,
                filter_negatives: cache.filter_negatives,
                filter_false_positives: cache.filter_false_positives,
            },
            indexes: IndexMetrics {
                builds: idx.builds.load(relaxed) as u64,
                resets: idx.resets.load(relaxed) as u64,
                disconnects: idx.disconnects.load(relaxed) as u64,
                rebuilds: idx.rebuilds.load(relaxed) as u64,
                index_scans: idx.index_scans.load(relaxed) as u64,
                candidates: idx.candidates.load(relaxed) as u64,
                false_positives: idx.false_positives.load(relaxed) as u64,
                bits_pruned: idx.bits_pruned.load(relaxed) as u64,
                apply_commits: idx.apply_commits.load(relaxed) as u64,
                rows_cleaned: idx.rows_cleaned.load(relaxed) as u64,
                ordered_entries_asked: idx.ordered_entries_asked.load(relaxed) as u64,
                representation_bytes: rep_bytes.total() as u64,
            },
            memory: self.lsm_env.memory.snapshot(),
            scrub: self.scrub_metrics(),
        }
    }
}

/// Snapshot of LSM block-cache and Bloom-filter counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockCacheMetrics {
    /// Lookups that found the block in cache.
    pub hits: u64,
    /// Lookups that missed the cache.
    pub misses: u64,
    /// Capacity evictions.
    pub evictions: u64,
    /// Blocks inserted into the cache.
    pub inserts: u64,
    /// Charged bytes currently held in the cache.
    pub bytes: u64,
    /// Configured capacity of the block cache in bytes.
    pub capacity_bytes: u64,
    /// Blocks currently held in the cache.
    pub blocks: u64,
    /// Bloom filter probes on point reads.
    pub filter_probes: u64,
    /// Bloom filter negatives (run skipped).
    pub filter_negatives: u64,
    /// Bloom filter false positives.
    pub filter_false_positives: u64,
}

/// Snapshot of secondary-index counters and resident memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexMetrics {
    /// Bitmap index handover builds.
    pub builds: u64,
    /// Index resets (rebuilds + disconnects).
    pub resets: u64,
    /// Disconnects after a failed synchronous apply.
    pub disconnects: u64,
    /// Explicit rebuild requests.
    pub rebuilds: u64,
    /// Lookups and facet counts answered through indexes.
    pub index_scans: u64,
    /// Candidates rechecked against the row store.
    pub candidates: u64,
    /// Candidates that failed recheck.
    pub false_positives: u64,
    /// Bits removed by pruning.
    pub bits_pruned: u64,
    /// Commits applied synchronously to attached indexes.
    pub apply_commits: u64,
    /// Dirty-set rows cleaned by prune installs.
    pub rows_cleaned: u64,
    /// Entries requested from ordered indexes.
    pub ordered_entries_asked: u64,
    /// Estimated resident heap bytes of attached index representations.
    pub representation_bytes: u64,
}

/// Unified point-in-time metrics snapshot for an [`crate::Engine`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineMetrics {
    /// Highest commit timestamp assigned so far.
    pub assigned_ts: Timestamp,
    /// Highest commit timestamp synced to durable storage.
    pub durable_ts: Timestamp,
    /// Highest commit timestamp visible to new snapshots.
    pub visible_ts: Timestamp,
    /// Encoded WAL frame bytes appended since open.
    pub wal_appended_bytes: u64,
    /// WAL bytes currently retained across uncleaned segments.
    pub wal_retained_bytes: u64,
    /// Configured WAL segment size in bytes.
    pub wal_segment_size: u64,
    /// Retention, snapshot horizons, pin ages, and GC pass counters.
    pub retention: crate::RetentionStats,
    /// LSM flush, compaction, freeze, stall, open-file, and scan counters.
    pub lsm: crate::LsmStats,
    /// LSM block cache and Bloom filter counters.
    pub block_cache: BlockCacheMetrics,
    /// Secondary index counters and resident memory.
    pub indexes: IndexMetrics,
    /// Unified engine memory-manager accounting across all memory classes.
    pub memory: rizzdb_core::MemorySnapshot,
    /// Background checksum scrubbing counters and health status.
    pub scrub: ScrubMetrics,
}

/// Background checksum scrubbing counters reported via [`EngineMetrics::scrub`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubMetrics {
    /// Total incremental scrub steps executed.
    pub steps: u64,
    /// Total files verified across all scrub steps.
    pub files_scrubbed: u64,
    /// Total bytes verified across all scrub steps.
    pub bytes_scrubbed: u64,
    /// Total corruption findings detected by scrubbing.
    pub corruption_count: u64,
    /// Whether the most recent scrub step completed with zero corruption findings (`true` before
    /// the first scrub step).
    pub last_step_ok: bool,
}
