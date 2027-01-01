//! Heap-bound and scaling oracle for the unified [`rizzdb_core::MemoryManager`] (`ADR-0088`) under
//! a tight `memory_budget` (`ADR-0014`) across five workloads (`N` vs `4*N` rows):
//! 1. Chunked DML (`INSERT` + `UPDATE`) with active background checkpoint/storage threads (`ADR-0081`),
//! 2. WAL recovery replay on reopen,
//! 3. LSM level-0 compaction,
//! 4. Online ordered-index build,
//! 5. Columnar scan (`RowStorage::Column`).
//!
//! Uses a counting global allocator (`CountingAlloc`) over `StdVfs` (so on-disk spill/WAL/run files
//! do not count toward heap). Under `cargo nextest`, each test runs in its own process; a static
//! mutex also serializes tests under plain `cargo test` so process-wide live-byte readings stay
//! isolated.

// Uses `StdVfs` over a temporary directory so on-disk spill/WAL/run files do not count toward
// `CountingAlloc` live heap bytes (`ADR-0011` test seam exception for temp dir creation/cleanup).
#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::alloc::System;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, CountingAlloc, DataType, MemoryClass, Row, TableDefInput, Value,
};
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage};

#[global_allocator]
static GLOBAL: CountingAlloc<System> = CountingAlloc::new();

struct LiveRegion(usize);

impl LiveRegion {
    fn new() -> Self {
        Self(GLOBAL.live())
    }
}

fn live_bytes(region: &LiveRegion) -> usize {
    GLOBAL.live().saturating_sub(region.0)
}

fn test_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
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

fn tight_config(row_storage: RowStorage) -> EngineConfig {
    // Tight 2 MiB engine budget with aggressive 64 KiB `checkpoint_wal_bytes` so the background
    // checkpoint thread actively races `commit_section()` / `drain_or_chunked()` during chunked
    // commits (`ADR-0081`) and exercises unified `MemoryManager` pressure (`ADR-0088`).
    let mut lsm = LsmConfig::standard();
    lsm.memory_budget = 2 << 20;
    lsm.row_cache_bytes = 256 << 10;
    lsm.checkpoint_wal_bytes = 64 << 10;
    lsm.run_target_bytes = 256 << 10;
    lsm.level_base_bytes = 512 << 10;
    lsm.group_entries = [64, 256];
    lsm.group_bytes = [8 << 10, 32 << 10];
    lsm.cluster_bytes = 64 << 10;
    lsm.backfill_buffer_bytes = 128 << 10;

    let mut cfg = EngineConfig {
        row_storage,
        lsm,
        maintenance: Maintenance::Background { workers: 2 },
        write_set_spill_bytes: 64 << 10,
        max_row_locks_per_transaction: 256,
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 256 << 10;
    cfg
}

struct ChunkedStats {
    peak_live_bytes: usize,
    flushes_after_insert: u64,
    mem_after_insert: u64,
    mem_after_update: u64,
    write_buffer_bytes: u64,
}

fn run_chunked_and_recovery_workload(dir: &Path, rows: usize) -> ChunkedStats {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let region = LiveRegion::new();
    let mut peak = 0usize;
    let mut sample = |r: &LiveRegion| {
        peak = peak.max(live_bytes(r));
    };

    let pad = "x".repeat(250);
    let (table, flushes_after_insert, mem_after_insert, mem_after_update, write_buffer_bytes) = {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let engine = Engine::create(vfs, tight_config(RowStorage::Lsm)).unwrap();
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
        assert_eq!(m_ins.memory.total_budget, 2 << 20);
        assert_eq!(m_ins.memory.used(MemoryClass::TxnSpill), 0);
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
        assert_eq!(m_upd.memory.used(MemoryClass::TxnSpill), 0);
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

    // 3. Reopen (WAL replay under unified MaintenanceRecovery guard) and verify exact count & sum.
    {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let reopened = Engine::open(vfs, tight_config(RowStorage::Lsm)).unwrap();
        sample(&region);
        let m_open = reopened.metrics();
        assert_eq!(m_open.memory.used(MemoryClass::MaintenanceRecovery), 0);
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
    ChunkedStats {
        peak_live_bytes: peak,
        flushes_after_insert,
        mem_after_insert,
        mem_after_update,
        write_buffer_bytes,
    }
}

fn run_compaction_and_index_build_workload(dir: &Path, rows: usize) -> usize {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let region = LiveRegion::new();
    let mut peak = 0usize;
    let mut sample = |r: &LiveRegion| {
        peak = peak.max(live_bytes(r));
    };

    let pad = "p".repeat(250);
    {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let engine = Engine::create(vfs, tight_config(RowStorage::Lsm)).unwrap();
        let (table, _) = engine.create_table(test_table()).unwrap();

        // Populate multiple L0 runs across batches so compaction merges several runs.
        for start in (0..rows).step_by(200) {
            let mut tx = engine.begin();
            let end = (start + 200).min(rows);
            for i in start..end {
                let id = i64::try_from(i).unwrap();
                tx.insert(
                    table,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::Int64((id * 37) % 1_000),
                        Value::text(&pad),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
            engine.lsm_freeze(table).unwrap();
            engine.lsm_flush(table).unwrap();
            sample(&region);
        }

        // Checkpoint so the table has a manifest entry, then drain L0 via compaction.
        engine.checkpoint_flushing().unwrap();
        let _ = engine.lsm_drain_level0(table).unwrap();
        sample(&region);
        let m_cmp = engine.metrics();
        assert!(
            m_cmp.lsm.compactions > 0,
            "expected compaction to run during L0 drain"
        );
        assert_eq!(m_cmp.memory.used(MemoryClass::MaintenanceRecovery), 0);

        // Online ordered-index build on `val` under tight backfill_buffer_bytes.
        let (_idx, _) = engine
            .create_ordered_index("idx_items_val", table, vec![ColumnId::new(1)], false)
            .unwrap();
        assert!(engine.settle(Duration::from_secs(30)).unwrap());
        sample(&region);

        let m_idx = engine.metrics();
        assert_eq!(m_idx.memory.used(MemoryClass::MaintenanceRecovery), 0);
        engine.close().unwrap();
    }
    let leaked = live_bytes(&region);
    assert!(
        leaked <= 256 << 10,
        "expected compaction + online index build close to release heap, still live: {leaked}"
    );
    let _ = std::fs::remove_dir_all(dir);
    peak
}

fn run_columnar_scan_workload(dir: &Path, rows: usize) -> usize {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let region = LiveRegion::new();
    let mut peak = 0usize;
    let mut sample = |r: &LiveRegion| {
        peak = peak.max(live_bytes(r));
    };

    let pad = "c".repeat(250);
    {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
        let engine = Engine::create(vfs, tight_config(RowStorage::Column)).unwrap();
        let (table, _) = engine.create_table(test_table()).unwrap();

        let iter = (0..rows).map(|i| {
            let id = i64::try_from(i).unwrap();
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(id % 100),
                Value::text(&pad),
            ])
        });
        let loaded = engine.bulk_load(table, iter).unwrap();
        assert_eq!(loaded, rows);
        sample(&region);
        assert_eq!(
            engine
                .metrics()
                .memory
                .used(MemoryClass::MaintenanceRecovery),
            0,
            "bulk_load must release MaintenanceRecovery guard after completion"
        );

        let ro = engine.begin_read_only();
        let cols = [ColumnId::new(0), ColumnId::new(1)];
        let mut stream = ro.table_columns(table, &cols, &[]).unwrap();
        let mut count = 0usize;
        let mut sum = 0i64;
        for batch in &mut stream {
            let batch = batch.unwrap();
            count += batch.len();
            if let rizzdb_core::ColumnVec::Int64(vals) = batch.columns[1].data() {
                for v in vals.iter() {
                    sum += *v;
                }
            }
            sample(&region);
        }
        assert_eq!(count, rows);
        let expected_sum: i64 = (0..rows).map(|i| i64::try_from(i % 100).unwrap()).sum();
        assert_eq!(sum, expected_sum);
        drop(stream);
        drop(ro);
        engine.close().unwrap();
    }
    let leaked = live_bytes(&region);
    assert!(
        leaked <= 256 << 10,
        "expected columnar scan close to release heap, still live: {leaked}"
    );
    let _ = std::fs::remove_dir_all(dir);
    peak
}

const CEILING_BYTES: usize = 8 << 20;
const MAX_GROWTH_BYTES: usize = 2 << 20;

// Under `cargo nextest`, each `#[test]` runs in its own OS process; this lock also keeps
// process-wide `CountingAlloc` readings isolated when run via plain `cargo test`.
// lock: test-only serialization for process-wide CountingAlloc readings
static ALLOC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn workload_base_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "rizzdb-unified-mem-bound-{name}-{}",
        std::process::id()
    ))
}

#[test]
fn chunked_dml_and_recovery_memory_bounds_hold_across_4x_row_scaling() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = workload_base_dir("chunked");

    // 1 + 2. Chunked DML (INSERT + UPDATE) & WAL recovery replay.
    let small = run_chunked_and_recovery_workload(&base.join("chunked-n"), 400);
    let large = run_chunked_and_recovery_workload(&base.join("chunked-4n"), 1_600);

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
    assert!(
        large.peak_live_bytes <= CEILING_BYTES,
        "chunked 4*N peak live heap {} bytes exceeded ceiling {} bytes (N peak={})",
        large.peak_live_bytes,
        CEILING_BYTES,
        small.peak_live_bytes
    );
    let chunked_growth = large.peak_live_bytes.saturating_sub(small.peak_live_bytes);
    assert!(
        chunked_growth <= MAX_GROWTH_BYTES,
        "chunked 4*N peak live heap grew by {} bytes over N (N={}, 4*N={}); expected O(1) bound",
        chunked_growth,
        small.peak_live_bytes,
        large.peak_live_bytes
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn compaction_and_index_build_memory_bounds_hold_across_4x_row_scaling() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = workload_base_dir("compaction");

    // 3 + 4. LSM compaction + online ordered-index build.
    let cmp_n = run_compaction_and_index_build_workload(&base.join("cmp-n"), 400);
    let cmp_4n = run_compaction_and_index_build_workload(&base.join("cmp-4n"), 1_600);
    assert!(
        cmp_4n <= CEILING_BYTES,
        "compaction+index 4*N peak live heap {cmp_4n} exceeded ceiling {CEILING_BYTES} (N={cmp_n})"
    );
    assert!(
        cmp_4n.saturating_sub(cmp_n) <= MAX_GROWTH_BYTES,
        "compaction+index 4*N grew by {} bytes over N (N={cmp_n}, 4*N={cmp_4n})",
        cmp_4n.saturating_sub(cmp_n)
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn columnar_scan_memory_bounds_hold_across_4x_row_scaling() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = workload_base_dir("columnar");

    // 5. Columnar bulk_load + streaming columnar scan.
    let col_n = run_columnar_scan_workload(&base.join("col-n"), 400);
    let col_4n = run_columnar_scan_workload(&base.join("col-4n"), 1_600);
    assert!(
        col_4n <= CEILING_BYTES,
        "columnar 4*N peak live heap {col_4n} exceeded ceiling {CEILING_BYTES} (N={col_n})"
    );
    assert!(
        col_4n.saturating_sub(col_n) <= MAX_GROWTH_BYTES,
        "columnar 4*N grew by {} bytes over N (N={col_n}, 4*N={col_4n})",
        col_4n.saturating_sub(col_n)
    );

    let _ = std::fs::remove_dir_all(&base);
}

fn run_derived_and_fts_base_build_workload(dir: &Path, storage: RowStorage, rows: usize) -> usize {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();

    let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).unwrap());
    let engine = Engine::create(vfs, tight_config(storage)).unwrap();
    let (docs, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // Populate high-cardinality strings, unique JSON values, and distinct FTS tokens across
    // multiple clean runs so parallel base builds exercise per-shard budgeting, overflow splitting,
    // `Value::heap_bytes()` key accounting, and temp `.seg` spilling under the 2 MiB budget.
    let pad = "s".repeat(64);
    for start in (0..rows).step_by(100) {
        let mut tx = engine.begin();
        let end = (start + 100).min(rows);
        for i in start..end {
            let id = i64::try_from(i).unwrap();
            let json = rizzdb_core::Json::parse(&format!(
                r#"{{"tier":"t{id}_{pad}","bucket":{},"tag":"k{id}"}}"#,
                id % 25,
            ))
            .unwrap();
            let body = format!(
                "alpha{id} beta{} gamma{} commonword {}",
                id % 97,
                id % 53,
                "token ".repeat(12)
            );
            tx.insert(
                docs,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&format!("cat_{id:06}_{pad}")),
                    Value::Json(json),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        engine.lsm_freeze(docs).unwrap();
        engine.lsm_flush(docs).unwrap();
    }
    engine.checkpoint().unwrap();

    let region = LiveRegion::new();
    let mut peak = 0usize;
    let (_bm, _) = engine
        .create_index("docs_cat_bm", docs, ColumnId::new(1))
        .unwrap();
    peak = peak.max(live_bytes(&region));
    let (_jbm, _) = engine
        .create_json_bitmap_index("docs_meta_jbm", docs, ColumnId::new(2))
        .unwrap();
    peak = peak.max(live_bytes(&region));
    let (_fts, _) = engine
        .create_fulltext_index("docs_body_fts", docs, vec![ColumnId::new(3)])
        .unwrap();
    peak = peak.max(live_bytes(&region));

    let maint_used = engine
        .memory_manager()
        .used(MemoryClass::MaintenanceRecovery);
    assert_eq!(
        maint_used, 0,
        "[{storage:?}] MaintenanceRecovery reservation leaked after base builds: {maint_used}"
    );
    let hits = engine
        .fts_search("docs_body_fts", "commonword", 10)
        .unwrap();
    assert_eq!(
        hits.total_hits, rows as u64,
        "[{storage:?}] expected all {rows} FTS docs"
    );
    engine.close().unwrap();
    let _ = std::fs::remove_dir_all(dir);
    peak
}

#[test]
fn derived_and_fts_base_build_memory_bounds_hold_under_tight_budget() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = workload_base_dir("derived-fts-build");

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let peak_n = run_derived_and_fts_base_build_workload(
            &base.join(format!("{storage:?}-n")),
            storage,
            400,
        );
        let peak_4n = run_derived_and_fts_base_build_workload(
            &base.join(format!("{storage:?}-4n")),
            storage,
            1_600,
        );
        assert!(
            peak_4n <= CEILING_BYTES,
            "[{storage:?}] derived+FTS 4*N peak live heap {peak_4n} exceeded ceiling {CEILING_BYTES} (N={peak_n})"
        );
        let growth = peak_4n.saturating_sub(peak_n);
        assert!(
            growth <= MAX_GROWTH_BYTES,
            "[{storage:?}] derived+FTS 4*N grew by {growth} bytes over N (N={peak_n}, 4*N={peak_4n}); expected O(1) bound"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}
