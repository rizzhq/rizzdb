//! Unified database metrics snapshot and text/JSON exposition formatters.

use std::fmt::Write as _;

use rizzdb_txn::EngineMetrics;

/// Point-in-time snapshot of database-wide engine and query-memory metrics.
///
/// Returned by [`crate::Database::metrics`] and [`crate::Connection::metrics`], and exposed by
/// the standalone server's metrics endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DatabaseMetrics {
    /// Storage, WAL, retention/GC, LSM, block cache, and secondary index metrics.
    pub engine: EngineMetrics,
    /// Bytes currently charged to the database's [`crate::QueryMemoryPool`] (`0` if unlimited).
    pub query_memory_used_bytes: u64,
    /// Configured query memory pool limit in bytes (`None` if unlimited).
    pub query_memory_limit_bytes: Option<u64>,
}

impl DatabaseMetrics {
    /// Renders this snapshot in Prometheus text exposition format (0.0.4).
    #[must_use]
    pub fn to_prometheus(&self) -> String {
        let mut out = String::with_capacity(2048);
        let e = &self.engine;
        let r = &e.retention;
        let l = &e.lsm;
        let c = &e.block_cache;
        let i = &e.indexes;

        let mut metric = |name: &str, kind: &str, help: &str, val: u64| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {val}");
        };

        // Timestamps / commit watermarks
        metric(
            "rizzdb_assigned_ts",
            "gauge",
            "Highest commit timestamp assigned so far.",
            e.assigned_ts.get(),
        );
        metric(
            "rizzdb_durable_ts",
            "gauge",
            "Highest commit timestamp synced to durable storage.",
            e.durable_ts.get(),
        );
        metric(
            "rizzdb_visible_ts",
            "gauge",
            "Highest commit timestamp visible to new snapshots.",
            e.visible_ts.get(),
        );

        // WAL
        metric(
            "rizzdb_wal_appended_bytes_total",
            "counter",
            "Encoded WAL frame bytes appended since open.",
            e.wal_appended_bytes,
        );
        metric(
            "rizzdb_wal_retained_bytes",
            "gauge",
            "WAL bytes retained across uncleaned segments.",
            e.wal_retained_bytes,
        );
        metric(
            "rizzdb_wal_segment_size_bytes",
            "gauge",
            "Configured WAL segment size in bytes.",
            e.wal_segment_size,
        );

        // Retention & GC
        metric(
            "rizzdb_version_horizon",
            "gauge",
            "Oldest pinned snapshot timestamp of any kind (or visible_ts).",
            r.horizons.version.get(),
        );
        metric(
            "rizzdb_conflict_horizon",
            "gauge",
            "Oldest pinned read-write snapshot timestamp (or visible_ts).",
            r.horizons.conflict.get(),
        );
        metric(
            "rizzdb_pins_read_write",
            "gauge",
            "Active read-write transaction snapshot pins.",
            r.ages.read_write.count as u64,
        );
        metric(
            "rizzdb_pins_read_only",
            "gauge",
            "Active read-only transaction snapshot pins.",
            r.ages.read_only.count as u64,
        );
        metric(
            "rizzdb_retention_retained_bytes",
            "gauge",
            "Retained historical version bytes across authorities.",
            r.retained_bytes,
        );
        metric(
            "rizzdb_retention_live_bytes",
            "gauge",
            "Live version bytes across authorities.",
            r.live_bytes,
        );
        metric(
            "rizzdb_retention_budget_bytes",
            "gauge",
            "Retention budget in bytes.",
            r.budget,
        );
        metric(
            "rizzdb_gc_passes_total",
            "counter",
            "Total version GC passes executed.",
            r.gc_passes,
        );
        metric(
            "rizzdb_gc_versions_removed_total",
            "counter",
            "Total obsolete versions removed by GC.",
            r.gc_versions_removed,
        );
        metric(
            "rizzdb_gc_over_budget_passes_total",
            "counter",
            "GC passes that ended over the retention budget.",
            r.over_budget_passes,
        );
        metric(
            "rizzdb_snapshot_revocations_total",
            "counter",
            "Read-only snapshots revoked for retention budget.",
            r.revocations,
        );
        metric(
            "rizzdb_txn_expirations_total",
            "counter",
            "Read-write transactions expired by pin age limit.",
            r.expirations,
        );

        // LSM
        metric(
            "rizzdb_lsm_flushes_total",
            "counter",
            "LSM memtable flushes installed.",
            l.flushes,
        );
        metric(
            "rizzdb_lsm_flush_bytes_total",
            "counter",
            "Bytes written by LSM flushes.",
            l.flush_bytes,
        );
        metric(
            "rizzdb_lsm_compactions_total",
            "counter",
            "LSM compactions installed.",
            l.compactions,
        );
        metric(
            "rizzdb_lsm_compaction_bytes_total",
            "counter",
            "Bytes written by LSM compactions.",
            l.compaction_bytes,
        );
        metric(
            "rizzdb_lsm_stalls_total",
            "counter",
            "Write commits stalled by LSM backpressure.",
            l.stalls,
        );
        metric(
            "rizzdb_lsm_open_run_files",
            "gauge",
            "Currently open LSM run file descriptors.",
            l.open_run_files as u64,
        );
        metric(
            "rizzdb_lsm_max_open_runs",
            "gauge",
            "Configured bound on open LSM run file descriptors.",
            l.max_open_runs as u64,
        );
        metric(
            "rizzdb_lsm_memtable_bytes",
            "gauge",
            "Heap bytes currently held across LSM memtables.",
            l.memtable_bytes,
        );
        metric(
            "rizzdb_lsm_write_buffer_bytes",
            "gauge",
            "Configured LSM write-buffer budget in bytes.",
            l.write_buffer_bytes,
        );
        metric(
            "rizzdb_lsm_scan_rows_examined_total",
            "counter",
            "Rows examined by columnar scans.",
            l.scan.rows_examined,
        );
        metric(
            "rizzdb_lsm_scan_rows_skipped_total",
            "counter",
            "Rows skipped by zone maps or constant slots.",
            l.scan.rows_skipped,
        );

        // Block cache
        metric(
            "rizzdb_block_cache_hits_total",
            "counter",
            "Block cache hits.",
            c.hits,
        );
        metric(
            "rizzdb_block_cache_misses_total",
            "counter",
            "Block cache misses.",
            c.misses,
        );
        metric(
            "rizzdb_block_cache_evictions_total",
            "counter",
            "Block cache capacity evictions.",
            c.evictions,
        );
        metric(
            "rizzdb_block_cache_bytes",
            "gauge",
            "Bytes currently charged to the block cache.",
            c.bytes,
        );
        metric(
            "rizzdb_block_cache_capacity_bytes",
            "gauge",
            "Configured block cache capacity in bytes.",
            c.capacity_bytes,
        );
        metric(
            "rizzdb_block_cache_blocks",
            "gauge",
            "Blocks currently held in the block cache.",
            c.blocks,
        );

        // Indexes
        metric(
            "rizzdb_index_scans_total",
            "counter",
            "Lookups and facet queries answered through secondary indexes.",
            i.index_scans,
        );
        metric(
            "rizzdb_index_representation_bytes",
            "gauge",
            "Estimated resident heap bytes of attached secondary indexes.",
            i.representation_bytes,
        );

        // Query memory pool
        metric(
            "rizzdb_query_memory_used_bytes",
            "gauge",
            "Bytes currently charged to the query memory pool.",
            self.query_memory_used_bytes,
        );
        if let Some(limit) = self.query_memory_limit_bytes {
            metric(
                "rizzdb_query_memory_limit_bytes",
                "gauge",
                "Configured query memory pool limit in bytes.",
                limit,
            );
        }

        // Unified memory manager
        let m = &e.memory;
        metric(
            "rizzdb_memory_budget_bytes",
            "gauge",
            "Configured unified engine memory budget in bytes.",
            m.total_budget,
        );
        metric(
            "rizzdb_memory_used_bytes",
            "gauge",
            "Total bytes currently accounted by the unified memory manager.",
            m.total_used(),
        );
        metric(
            "rizzdb_memory_peak_bytes",
            "gauge",
            "Peak simultaneous bytes accounted by the unified memory manager.",
            m.peak_total,
        );
        metric(
            "rizzdb_memory_reclaims_total",
            "counter",
            "Cache reclamation passes triggered by unified memory pressure.",
            m.reclaims,
        );
        metric(
            "rizzdb_memory_untracked_bytes",
            "gauge",
            "Live process-wide allocated bytes not accounted by the unified memory manager (0 when no process allocator hook is installed).",
            m.untracked_bytes,
        );
        if let Some(process_allocated) = m.process_allocated_bytes {
            metric(
                "rizzdb_memory_process_allocated_bytes",
                "gauge",
                "Live process-wide heap bytes reported by the installed global allocator.",
                process_allocated,
            );
        }
        if m.process_allocated_bytes.is_some() && m.soft_process_limit_bytes > 0 {
            metric(
                "rizzdb_memory_soft_limit_bytes",
                "gauge",
                "Configured soft admission-control ceiling on live process-wide allocated bytes.",
                m.soft_process_limit_bytes,
            );
        }
        // Background checksum scrubbing
        let s = &e.scrub;
        metric(
            "rizzdb_scrub_steps_total",
            "counter",
            "Incremental background scrub steps executed.",
            s.steps,
        );
        metric(
            "rizzdb_scrub_files_total",
            "counter",
            "Total files checksum-verified by background scrubbing.",
            s.files_scrubbed,
        );
        metric(
            "rizzdb_scrub_bytes_total",
            "counter",
            "Total on-disk bytes verified by background scrubbing.",
            s.bytes_scrubbed,
        );
        metric(
            "rizzdb_scrub_corruptions_total",
            "counter",
            "Total latent corruption findings reported by background scrubbing.",
            s.corruption_count,
        );
        metric(
            "rizzdb_scrub_last_step_ok",
            "gauge",
            "Whether the most recent background scrub step found zero corruptions (1=ok, 0=failed).",
            u64::from(s.last_step_ok),
        );

        let _ = writeln!(
            out,
            "# HELP rizzdb_memory_class_bytes Live bytes accounted per memory class."
        );
        let _ = writeln!(out, "# TYPE rizzdb_memory_class_bytes gauge");
        for class in rizzdb_core::MemoryClass::ALL {
            let _ = writeln!(
                out,
                "rizzdb_memory_class_bytes{{class=\"{}\"}} {}",
                class.as_str(),
                m.used(class)
            );
        }
        let _ = writeln!(
            out,
            "# HELP rizzdb_memory_share_bytes Fixed byte share cap per memory class."
        );
        let _ = writeln!(out, "# TYPE rizzdb_memory_share_bytes gauge");
        for class in rizzdb_core::MemoryClass::ALL {
            let _ = writeln!(
                out,
                "rizzdb_memory_share_bytes{{class=\"{}\"}} {}",
                class.as_str(),
                m.share(class)
            );
        }

        out
    }

    /// Renders this snapshot as a compact JSON object.
    #[must_use]
    pub fn to_json(&self) -> String {
        let e = &self.engine;
        let r = &e.retention;
        let l = &e.lsm;
        let c = &e.block_cache;
        let i = &e.indexes;
        let s = &e.scrub;
        let m = &e.memory;
        let limit_json = match self.query_memory_limit_bytes {
            Some(v) => v.to_string(),
            None => "null".to_owned(),
        };
        let proc_alloc_json = match m.process_allocated_bytes {
            Some(v) => v.to_string(),
            None => "null".to_owned(),
        };
        format!(
            concat!(
                "{{\"timestamps\":{{\"assigned\":{},\"durable\":{},\"visible\":{}}},",
                "\"wal\":{{\"appended_bytes\":{},\"retained_bytes\":{},\"segment_size_bytes\":{}}},",
                "\"retention\":{{\"version_horizon\":{},\"conflict_horizon\":{},",
                "\"pins_read_write\":{},\"pins_read_only\":{},",
                "\"retained_bytes\":{},\"live_bytes\":{},\"budget_bytes\":{},\"over_budget\":{},",
                "\"gc_passes\":{},\"gc_versions_removed\":{},\"over_budget_passes\":{},",
                "\"revocations\":{},\"expirations\":{}}},",
                "\"lsm\":{{\"flushes\":{},\"flush_bytes\":{},\"compactions\":{},\"compaction_bytes\":{},",
                "\"stalls\":{},\"open_run_files\":{},\"max_open_runs\":{},",
                "\"memtable_bytes\":{},\"write_buffer_bytes\":{},",
                "\"scan_rows_examined\":{},\"scan_rows_skipped\":{}}},",
                "\"block_cache\":{{\"hits\":{},\"misses\":{},\"evictions\":{},\"inserts\":{},",
                "\"bytes\":{},\"capacity_bytes\":{},\"blocks\":{}}},",
                "\"indexes\":{{\"builds\":{},\"index_scans\":{},\"candidates\":{},\"false_positives\":{},",
                "\"ordered_entries_asked\":{},\"representation_bytes\":{}}},",
                "\"scrub\":{{\"steps\":{},\"files_scrubbed\":{},\"bytes_scrubbed\":{},\"corruption_count\":{},\"last_step_ok\":{}}},",
                "\"memory\":{{\"budget_bytes\":{},\"used_bytes\":{},\"peak_bytes\":{},\"reclaims\":{},\"process_allocated_bytes\":{},\"untracked_bytes\":{},\"soft_limit_bytes\":{}}},",
                "\"query_memory\":{{\"used_bytes\":{},\"limit_bytes\":{}}}}}"
            ),
            e.assigned_ts.get(),
            e.durable_ts.get(),
            e.visible_ts.get(),
            e.wal_appended_bytes,
            e.wal_retained_bytes,
            e.wal_segment_size,
            r.horizons.version.get(),
            r.horizons.conflict.get(),
            r.ages.read_write.count,
            r.ages.read_only.count,
            r.retained_bytes,
            r.live_bytes,
            r.budget,
            r.over_budget,
            r.gc_passes,
            r.gc_versions_removed,
            r.over_budget_passes,
            r.revocations,
            r.expirations,
            l.flushes,
            l.flush_bytes,
            l.compactions,
            l.compaction_bytes,
            l.stalls,
            l.open_run_files,
            l.max_open_runs,
            l.memtable_bytes,
            l.write_buffer_bytes,
            l.scan.rows_examined,
            l.scan.rows_skipped,
            c.hits,
            c.misses,
            c.evictions,
            c.inserts,
            c.bytes,
            c.capacity_bytes,
            c.blocks,
            i.builds,
            i.index_scans,
            i.candidates,
            i.false_positives,
            i.ordered_entries_asked,
            i.representation_bytes,
            s.steps,
            s.files_scrubbed,
            s.bytes_scrubbed,
            s.corruption_count,
            s.last_step_ok,
            m.total_budget,
            m.total_used(),
            m.peak_total,
            m.reclaims,
            proc_alloc_json,
            m.untracked_bytes,
            m.soft_process_limit_bytes,
            self.query_memory_used_bytes,
            limit_json,
        )
    }
}
