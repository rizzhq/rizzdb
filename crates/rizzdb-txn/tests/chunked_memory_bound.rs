//! Heap-bound and scaling oracle for chunked transactions (`ADR-0081`) under a tight
//! `memory_budget` (`ADR-0014`) with active background checkpoint and storage threads.
//!
//! Uses a counting global allocator (`stats_alloc`) over `OsVfs` (so on-disk spill/WAL/run files
//! do not count toward heap) and runs a single test function so concurrent tests cannot perturb
//! process-wide live-byte readings.

// Uses `StdVfs` over a temporary directory so on-disk spill/WAL/run files do not count toward
// `stats_alloc` live heap bytes (`ADR-0011` test seam exception for temp dir creation/cleanup).
#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::alloc::System;
use std::path::Path;
use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn live_bytes(region: &Region<'_, System>) -> usize {
    let s = region.change();
    s.bytes_allocated.saturating_sub(s.bytes_deallocated)
}

fn test_table() -> TableDefInput {
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "val".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "pad".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn tight_config() -> EngineConfig {
    // Tight 2 MiB engine budget with aggressive 64 KiB `checkpoint_wal_bytes` so the background
    // checkpoint thread actively races `commit_section()` / `drain_or_chunked()` during chunked
    // commits (`ADR-0081`).
    let mut lsm = LsmConfig::standard();
    lsm.memory_budget = 2 << 20;
    lsm.row_cache_bytes = 256 << 10;
    lsm.checkpoint_wal_bytes = 64 << 10;
    lsm.run_target_bytes = 256 << 10;
    lsm.level_base_bytes = 512 << 10;
    lsm.group_entries = [64, 256];
    lsm.group_bytes = [8 << 10, 32 << 10];
    lsm.cluster_bytes = 64 << 10;

    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm,
        maintenance: Maintenance::Background { workers: 2 },
        write_set_spill_bytes: 64 << 10,
        max_row_locks_per_transaction: 256,
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 256 << 10;
    cfg
}

struct RunStats {
    peak_live_bytes: usize,
    flushes_after_insert: u64,
    mem_after_insert: u64,
    mem_after_update: u64,
    write_buffer_bytes: u64,
}

fn run_chunked_workload(dir: &Path, rows: usize) -> RunStats {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let region = Region::new(GLOBAL);
    let mut peak = 0usize;
    let mut sample = |r: &Region<'_, System>| {
        peak = peak.max(live_bytes(r));
    };

    let pad = "x".repeat(250);
    let (table, flushes_after_insert, mem_after_insert, mem_after_update, write_buffer_bytes) = {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let engine = Engine::create(vfs, tight_config()).unwrap();
        let (table, _) = engine.create_table(test_table()).unwrap();

        // 1. Chunked INSERT of `rows` rows (exceeds write_set_spill_bytes and checkpoint_wal_bytes).
        let mut tx = engine.begin();
        for i in 0..rows {
            let id = i64::try_from(i).unwrap();
            tx.insert(
                table,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(id % 100),
                    Value::text(&pad),
                ]),
            )
            .unwrap();
            if i % 256 == 0 {
                sample(&region);
            }
        }
        tx.commit().unwrap().expect("chunked insert committed");
        sample(&region);

        let m_ins = engine.metrics();
        let flushes_after_insert = m_ins.lsm.flushes;
        let mem_after_insert = m_ins.lsm.memtable_bytes;
        let write_buffer_bytes = m_ins.lsm.write_buffer_bytes;

        // 2. Chunked UPDATE of all `rows` rows (triggers row-lock escalation + write-set spill).
        let mut tx = engine.begin();
        let ids: Vec<_> = tx
            .scan(table)
            .unwrap()
            .into_iter()
            .map(|(rid, _)| rid)
            .collect();
        assert_eq!(ids.len(), rows);
        let changed = [ColumnId::new(1)];
        for chunk in ids.chunks(256) {
            tx.update_batch_with(table, chunk, &changed, |row, out| {
                let Value::Int64(v) = row.values()[1] else {
                    panic!("expected Int64");
                };
                out[0] = Value::Int64(v + 1);
                Ok(())
            })
            .unwrap();
            sample(&region);
        }
        tx.commit().unwrap().expect("chunked update committed");
        sample(&region);

        let m_upd = engine.metrics();
        let mem_after_update = m_upd.lsm.memtable_bytes;
        engine.close().unwrap();
        (
            table,
            flushes_after_insert,
            mem_after_insert,
            mem_after_update,
            write_buffer_bytes,
        )
    };
    let leaked_after_close = live_bytes(&region);
    assert!(
        leaked_after_close <= 256 << 10,
        "expected Engine::close() to release memory, still live: {leaked_after_close} bytes"
    );

    // 3. Reopen (WAL replay + recovery cache cap) and verify exact row count and updated sum.
    {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let reopened = Engine::open(vfs, tight_config()).unwrap();
        sample(&region);
        let tx = reopened.begin_read_only();
        let scanned = tx.scan(table).unwrap();
        assert_eq!(scanned.len(), rows);
        let sum: i64 = scanned
            .iter()
            .map(|(_, r)| match r.values()[1] {
                Value::Int64(v) => v,
                ref other => panic!("expected Int64, got {other:?}"),
            })
            .sum();
        let expected_sum: i64 = (0..rows).map(|i| i64::try_from(i % 100 + 1).unwrap()).sum();
        assert_eq!(sum, expected_sum);
        sample(&region);
        reopened.close().unwrap();
    }

    let _ = std::fs::remove_dir_all(dir);
    RunStats {
        peak_live_bytes: peak,
        flushes_after_insert,
        mem_after_insert,
        mem_after_update,
        write_buffer_bytes,
    }
}

#[test]
fn chunked_insert_update_and_reopen_stay_bounded_across_4x_row_scaling() {
    let base =
        std::env::temp_dir().join(format!("rizzdb-chunked-mem-bound-{}", std::process::id()));
    let small = run_chunked_workload(&base.join("n"), 600);
    let large = run_chunked_workload(&base.join("4n"), 2_400);
    let _ = std::fs::remove_dir_all(&base);

    // 1. Chunked publish must flush frozen memtables rather than accumulating them in RAM even
    //    when the background checkpoint thread races `commit_section()` (`ADR-0081`).
    assert!(
        large.flushes_after_insert > 0,
        "expected chunked insert to flush memtables during publish, got 0 flushes (mem={})",
        large.mem_after_insert
    );
    assert!(
        large.mem_after_insert <= large.write_buffer_bytes,
        "memtable bytes {} exceeded write buffer {} after chunked insert",
        large.mem_after_insert,
        large.write_buffer_bytes
    );
    assert!(
        large.mem_after_update <= large.write_buffer_bytes,
        "memtable bytes {} exceeded write buffer {} after chunked update",
        large.mem_after_update,
        large.write_buffer_bytes
    );

    // 2. Scaling from N to 4*N rows must not scale peak live heap linearly with row count;
    //    both runs must stay bounded near the 2 MiB engine budget (+ fixed test/scan overhead).
    let ceiling = 8 << 20;
    assert!(
        large.peak_live_bytes <= ceiling,
        "4*N peak live heap {} bytes exceeded ceiling {} bytes (N peak={})",
        large.peak_live_bytes,
        ceiling,
        small.peak_live_bytes
    );
    let growth = large.peak_live_bytes.saturating_sub(small.peak_live_bytes);
    assert!(
        growth <= 2 << 20,
        "4*N peak live heap grew by {} bytes over N (N={}, 4*N={}); expected sublinear/O(1) bound",
        growth,
        small.peak_live_bytes,
        large.peak_live_bytes
    );
}
