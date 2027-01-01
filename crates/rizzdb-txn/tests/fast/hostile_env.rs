//! Deterministic hostile-environment fault tests (`ADR-0011`, `ADR-0017`, `docs/internals/storage-and-wal.md`):
//! bounded-path allocation failure, file-descriptor exhaustion (`EMFILE`) during open/compaction/
//! backup, clock-driven I/O latency & stalls, and forward/backward `SimClock` jumps.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, MemoryClass, MemoryManager, Row, TableDefInput, Value,
};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    BackupOptions, Clock, Engine, EngineConfig, LsmConfig, Maintenance, PinPolicy, RowStorage,
    SimClock,
};

fn kv_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("hostile_kv"),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_row(k: i64, tag: &str) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::text(&format!("{tag}-{k}-{}", "x".repeat(96))),
    ])
}

/// Simulated allocation failure on bounded memory paths (`MemoryManager::set_fail_allocations`)
/// returns `Error::MemoryBudgetExceeded` cleanly with zero leaked bytes and leaves the engine
/// unpoisoned and consistent for subsequent commits and reads.
#[test]
fn bounded_allocation_failure_returns_error_and_preserves_consistency() {
    let vfs = SimVfs::new(0xA110_C001);
    let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        lsm: LsmConfig::tiny(),
        inline_value_threshold: 48,
        ..EngineConfig::default()
    };
    let engine = Engine::create(shared, cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Commit baseline rows before injecting allocation failures.
    {
        let mut tx = engine.begin();
        for k in 0..8i64 {
            tx.insert(tid, make_row(k, "pre")).unwrap();
        }
        tx.commit().unwrap();
    }

    let mm = engine.memory_manager();
    let before_query_used = mm.used(MemoryClass::Query);
    let before_cache_used = mm.used(MemoryClass::Cache);

    // Enable simulated bounded-path OOM failure.
    mm.set_fail_allocations(true);
    assert!(mm.fail_allocations());

    // Bounded hard and try reservations must fail cleanly with MemoryBudgetExceeded / None.
    let err = mm
        .reserve_hard(MemoryClass::Query, 4096)
        .expect_err("hard reservation must fail under simulated OOM");
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
    assert!(
        !mm.try_claim_bounded(MemoryClass::Query, 1024),
        "try_claim_bounded must return false under simulated OOM"
    );
    assert!(
        mm.try_reserve(MemoryClass::Cache, 1024).is_none(),
        "cache try_reserve must return None under simulated OOM"
    );
    // Zero leaked reservations on failure.
    assert_eq!(mm.used(MemoryClass::Query), before_query_used);
    assert_eq!(mm.used(MemoryClass::Cache), before_cache_used);

    // Also verify standalone MemoryManager::unlimited() still honors set_fail_allocations.
    let unlim = MemoryManager::unlimited();
    unlim.set_fail_allocations(true);
    assert!(matches!(
        unlim.reserve_hard(MemoryClass::Query, 64),
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    // Engine must stay unpoisoned and consistent; clearing OOM restores normal writes & queries.
    assert!(!engine.poisoned());
    mm.set_fail_allocations(false);
    let guard = mm
        .reserve_hard(MemoryClass::Query, 1024)
        .expect("query reservation succeeds after clearing OOM");
    drop(guard);
    assert_eq!(mm.used(MemoryClass::Query), before_query_used);

    {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(8, "post")).unwrap();
        tx.commit().unwrap();
    }
    let rows = engine.begin_read_only().scan(tid).unwrap();
    assert_eq!(rows.len(), 9);
    drop(engine);

    let reopened = Engine::open(Arc::new(vfs), cfg).unwrap();
    assert_eq!(reopened.begin_read_only().scan(tid).unwrap().len(), 9);
}

/// File-descriptor exhaustion (`EMFILE` via `SimVfs::set_max_open_handles`) during open,
/// compaction/checkpoint, and online backup fails cleanly without corrupting committed data;
/// raising the limit allows all operations to succeed.
#[test]
fn emfile_during_open_compaction_and_backup_fails_cleanly_and_recovers() {
    let vfs = SimVfs::new(0xE0F1_1E01);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: DurableConfig {
            segment_size: 2048,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            max_open_runs: 4,
            l0_trigger: 2,
            ..LsmConfig::tiny()
        },
        inline_value_threshold: 48,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    for batch in 0..4i64 {
        let mut tx = engine.begin();
        for j in 0..6i64 {
            tx.insert(tid, make_row(batch * 6 + j, "seed")).unwrap();
        }
        tx.commit().unwrap();
        engine.checkpoint().unwrap();
    }

    // 1. EMFILE during online backup (destination fd limit = 0): backup fails cleanly, destination
    //    remains clean/empty (no leaked partial backup), source stays healthy.
    let dest = SimVfs::new(0xBACC_E0F1);
    dest.set_max_open_handles(Some(0));
    let backup_err = engine
        .backup(Arc::new(dest.clone()), BackupOptions {})
        .expect_err("backup with 0 dest fds must fail with EMFILE");
    assert!(
        matches!(&backup_err, Error::Io(io) if io.message.contains("EMFILE")),
        "expected EMFILE error, got {backup_err:?}"
    );
    assert!(
        !engine.poisoned(),
        "destination EMFILE must not poison source"
    );
    dest.set_max_open_handles(None);
    engine
        .backup(Arc::new(dest.clone()), BackupOptions {})
        .expect("backup succeeds once dest fd limit is lifted");
    let backup_eng = Engine::open(Arc::new(dest), cfg.clone()).unwrap();
    assert_eq!(backup_eng.begin_read_only().scan(tid).unwrap().len(), 24);
    drop(backup_eng);

    // 2. EMFILE during compaction / checkpoint on source: cap open handles at current count so
    //    opening/creating new compaction runs fails with EMFILE, then lift cap and verify all
    //    rows survive and compaction/checkpoint complete cleanly.
    {
        let mut tx = engine.begin();
        for k in 24..30i64 {
            tx.insert(tid, make_row(k, "pre_emfile")).unwrap();
        }
        tx.commit().unwrap();
    }
    let current_fds = vfs.open_handles_total();
    vfs.set_max_open_handles(Some(current_fds));
    let _ = engine.maintain_storage();
    let cp_res = engine.checkpoint();
    assert!(
        cp_res.is_err(),
        "checkpoint needing new files under tight fd cap should report an error"
    );
    vfs.set_max_open_handles(None);

    // Source may have recovered or need reopen if a WAL/manifest op failed; either way zero rows
    // are lost across reopen.
    let poisoned = engine.poisoned();
    drop(engine);
    let reopen_vfs = if poisoned {
        vfs.crash(0xE0F1_C0A5)
    } else {
        vfs.clone()
    };

    // 3. EMFILE during Engine::open (limit = 0): returns EMFILE cleanly without corrupting disk;
    //    lifting limit opens all 30 committed rows cleanly.
    reopen_vfs.set_max_open_handles(Some(0));
    let Err(open_err) = Engine::open(Arc::new(reopen_vfs.clone()), cfg.clone()) else {
        panic!("open with 0 fds must fail");
    };
    assert!(
        matches!(&open_err, Error::Io(io) if io.message.contains("EMFILE")),
        "expected EMFILE on open, got {open_err:?}"
    );
    reopen_vfs.set_max_open_handles(None);

    let live = Engine::open(Arc::new(reopen_vfs), cfg).unwrap();
    assert_eq!(live.begin_read_only().scan(tid).unwrap().len(), 30);
    live.checkpoint().unwrap();
}

/// Deterministic I/O latency & stall injection (`SimVfs::set_io_delay` / `set_io_stall_matching`
/// wired to `SimClock::advance`) advances simulated time without real-time sleeps, triggers
/// time-based snapshot pin revocation (`PinPolicy::RevokeAfter`), and keeps committed state intact.
#[test]
fn injected_io_latency_and_stalls_drive_clock_and_pin_timeouts() {
    let clock = SimClock::new();
    let vfs = SimVfs::new(0x5100_1010);
    let clock_for_hook = Arc::clone(&clock);
    vfs.set_io_delay(Duration::from_millis(5));
    vfs.set_io_stall_matching("wal-", Duration::from_millis(250));
    vfs.set_io_delay_hook(Some(Arc::new(move |_op, _file, d| {
        clock_for_hook.advance(d);
    })));

    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        clock: clock.clone(),
        pin_policy: PinPolicy {
            read_write_limit: Duration::from_secs(1),
            ..PinPolicy::default()
        },
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Open a read-write transaction, then perform WAL-stalled commits so injected I/O stalls push
    // `SimClock` deterministically past the 1s read_write_limit (with zero wall-clock sleep!).
    let stale_rw = engine.begin();
    let t0 = clock.now();
    for k in 0..8i64 {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(k, "slow")).unwrap();
        tx.commit().unwrap();
    }
    assert!(
        vfs.injected_delay() >= Duration::from_secs(1),
        "expected >= 1s injected delay, got {:?}",
        vfs.injected_delay()
    );
    assert!(
        clock.now().saturating_since(t0) >= Duration::from_secs(1),
        "SimClock did not advance from injected I/O stalls"
    );

    // Stale read-write txn exceeds the 1s read_write_limit -> must fail cleanly with SnapshotTooOld.
    let stale_res = stale_rw.scan(tid);
    assert!(
        matches!(stale_res, Err(Error::SnapshotTooOld { .. })),
        "expected SnapshotTooOld after slow-I/O clock advance, got {stale_res:?}"
    );
    drop(stale_res);
    drop(stale_rw);

    // Fresh reads and commits still see every committed row cleanly.
    let rows = engine.begin_read_only().scan(tid).unwrap();
    assert_eq!(rows.len(), 8);
    vfs.clear_faults();
    drop(engine);

    let reopened = Engine::open(Arc::new(vfs), cfg).unwrap();
    assert_eq!(reopened.begin_read_only().scan(tid).unwrap().len(), 8);
}

/// Hostile forward and backward `SimClock` jumps (`jump_forward` by days, `jump_backward` past 0)
/// never panic, underflow, lose commits, or wedge GC / maintenance timers.
#[test]
fn sim_clock_forward_and_backward_jumps_preserve_commits_and_gc() {
    let clock = SimClock::new();
    let vfs = SimVfs::new(0xC10C_7001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        clock: clock.clone(),
        lsm: LsmConfig::tiny(),
        inline_value_threshold: 48,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Seed initial rows, then jump forward 30 days.
    for k in 0..6i64 {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(k, "v0")).unwrap();
        tx.commit().unwrap();
    }
    let pin = engine.begin_read_only();
    clock.jump_forward(Duration::from_secs(30 * 86_400));

    // Overwrite all keys while clock is far in the future, then jump backward 60 days (saturating
    // at 0 — a non-monotonic backward clock jump!).
    for k in 0..6i64 {
        let mut tx = engine.begin();
        let (rid, _) = tx.get_by_pk(tid, &[Value::Int64(k)]).unwrap().unwrap();
        tx.update(tid, rid, make_row(k, "v1")).unwrap();
        tx.commit().unwrap();
    }
    clock.jump_backward(Duration::from_secs(60 * 86_400));
    assert_eq!(clock.now().0, 0);

    // Pinned snapshot and new commits must both remain healthy after backward jump.
    assert_eq!(pin.scan(tid).unwrap().len(), 6);
    let _ = engine.gc();
    drop(pin);

    // Jump forward again and confirm GC + checkpoint + subsequent writes still make progress.
    clock.jump_forward(Duration::from_secs(3600));
    for k in 6..10i64 {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(k, "v2")).unwrap();
        tx.commit().unwrap();
    }
    let _ = engine.gc();
    engine.checkpoint().unwrap();
    let _ = engine.maintain_storage();
    let _ = engine.gc();

    let rows = engine.begin_read_only().scan(tid).unwrap();
    assert_eq!(rows.len(), 10);
    drop(engine);

    let reopened = Engine::open(Arc::new(vfs), cfg).unwrap();
    assert_eq!(reopened.begin_read_only().scan(tid).unwrap().len(), 10);
}

/// A WAL write/sync failure during chunked transaction chunk streaming (`ADR-0003`, `ADR-0081`)
/// poisons both the WAL writer and `Engine::poisoned()` immediately so callers and health probes
/// observe the poisoned state instead of seeing `poisoned() == false` followed by `Error::Poisoned`.
#[test]
fn chunked_wal_chunk_failure_poisons_engine() {
    let vfs = SimVfs::new(0xC00B_9015);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        write_set_spill_bytes: 256,
        durable: DurableConfig {
            segment_size: 2048,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Commit a baseline row cleanly.
    {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(0, "ok")).unwrap();
        tx.commit().unwrap();
    }

    // Build a spilled/chunked transaction, then fail all WAL writes before committing chunks.
    let mut tx = engine.begin();
    for k in 1..20i64 {
        tx.insert(tid, make_row(k, "chunked")).unwrap();
    }
    vfs.fail_writes(1.0);
    let err = tx
        .commit()
        .expect_err("chunked commit must fail when WAL writes fail");
    assert!(
        matches!(err, Error::CommitOutcomeUnknown | Error::Io(_)),
        "unexpected error: {err:?}"
    );
    assert!(
        engine.poisoned(),
        "WAL chunk failure must immediately mark Engine::poisoned() == true"
    );

    // Clearing faults must keep the poisoned engine poisoned until restart, and crash recovery
    // preserves the baseline committed row cleanly.
    vfs.clear_faults();
    assert!(engine.poisoned());
    drop(engine);
    let recovered = Engine::open(Arc::new(vfs.crash(0xC00B_0001)), cfg).unwrap();
    let rows = recovered.begin_read_only().scan(tid).unwrap();
    assert_eq!(rows.len(), 1);
}

/// If spilling an in-memory write set fails with an I/O error (`ENOSPC` / write failure;
/// `ADR-0081`), the failing `insert`/`update`/`delete` must not remain buffered in the
/// transaction's write set or become visible on subsequent reads or commit.
#[test]
fn write_set_spill_io_failure_leaves_failed_dml_unapplied() {
    let vfs = SimVfs::new(0x5B11_E001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        write_set_spill_bytes: 512,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    let mut tx = engine.begin();
    // Insert one row cleanly (below spill threshold on an empty write set).
    tx.insert(tid, make_row(1, "kept")).unwrap();

    // Now force write failures so spilling the existing write set before buffering key 2 fails.
    vfs.fail_writes(1.0);
    let mut failed_key = None;
    for k in 2..12i64 {
        if tx.insert(tid, make_row(k, "must_not_stick")).is_err() {
            failed_key = Some(k);
            break;
        }
    }
    let failed_key = failed_key.expect("expected write-set spill to fail under 100% write errors");
    vfs.clear_faults();

    // Both: earlier buffered write (key 1) must NOT be dropped by the failed spill, AND the
    // failing key must NOT be visible in point lookup or scan inside the same transaction.
    assert!(
        tx.get_by_pk(tid, &[Value::Int64(1)]).unwrap().is_some(),
        "earlier buffered write must survive a failed write-set spill"
    );
    assert!(
        tx.get_by_pk(tid, &[Value::Int64(failed_key)])
            .unwrap()
            .is_none(),
        "failed insert on spill error must not stick in txn write set"
    );
    let scanned: Vec<i64> = tx
        .scan(tid)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => unreachable!(),
        })
        .collect();
    assert!(
        scanned.contains(&1),
        "earlier buffered key 1 was lost after failed spill: {scanned:?}"
    );
    assert!(
        !scanned.contains(&failed_key),
        "failed key {failed_key} leaked into scan: {scanned:?}"
    );
    tx.commit().unwrap();
    assert!(
        engine
            .begin_read_only()
            .get_by_pk(tid, &[Value::Int64(1)])
            .unwrap()
            .is_some()
    );
    assert!(
        engine
            .begin_read_only()
            .get_by_pk(tid, &[Value::Int64(failed_key)])
            .unwrap()
            .is_none()
    );
}

/// Regression test (`ADR-0089`): a mid-record VFS write error inside `BlobFileWriter::append_blob`
/// must poison and discard the torn writer instead of leaving it active in `StagedBlobs`, so a
/// subsequent blob write in the same transaction allocates a fresh `.blb` file and intra-txn
/// scans never read corrupted offsets.
#[test]
fn blob_append_io_failure_never_corrupts_subsequent_staged_blob_reads() {
    let vfs = SimVfs::new(0xB10B_1118);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        inline_value_threshold: 32,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Case 1: first blob insert into a fresh `.blb` file fails mid-append; retrying a second blob
    // insert after faults clear must open a clean `.blb` file, scan cleanly, and commit cleanly.
    let mut tx = engine.begin();
    vfs.fail_writes(0.5);
    let mut saw_err = false;
    let mut succeeded_keys = Vec::new();
    for k in 1..25i64 {
        let payload = format!("blob-{k:02}-{}", "x".repeat(96));
        match tx.insert(tid, make_row(k, &payload)) {
            Ok(_) => succeeded_keys.push(k),
            Err(Error::Io(_)) => {
                saw_err = true;
                if !succeeded_keys.is_empty() {
                    break;
                }
            }
            Err(other) => panic!("unexpected insert error: {other:?}"),
        }
    }
    vfs.clear_faults();
    assert!(saw_err, "expected at least one injected blob write error");

    // A subsequent blob insert and full scan inside the same txn must never observe magic mismatch.
    tx.insert(tid, make_row(100, &format!("after-{}", "y".repeat(96))))
        .unwrap();
    let rows = tx.scan(tid).unwrap();
    assert_eq!(rows.len(), succeeded_keys.len() + 1);
    // If an earlier blob succeeded in the same `.blb` file before a later failure tore it, commit
    // must cleanly refuse rather than publishing a torn `.blb` file; otherwise commit succeeds.
    match tx.commit() {
        Ok(_) => {
            let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
            assert!(report.is_ok(), "verify findings: {:?}", report.findings);
        }
        Err(Error::Io(_)) => {
            let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
            assert!(report.is_ok(), "verify findings: {:?}", report.findings);
        }
        Err(other) => panic!("unexpected commit error: {other:?}"),
    }
}

/// Under `Maintenance::Manual` with a frozen `SimClock` and a long `stall_timeout`, a write stall
/// whose `help()` flush fails under injected I/O errors must fail cleanly with `WriteStalled`
/// instead of spinning indefinitely waiting for simulated time with no driver.
#[test]
fn manual_maintenance_frozen_sim_clock_fails_write_stalled_without_hanging() {
    let clock = SimClock::new();
    let vfs = SimVfs::new(0x57A1_1001);
    let mut lsm = LsmConfig::tiny();
    lsm.max_frozen = 2;
    lsm.stall_timeout = Duration::from_secs(60);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        clock: clock.clone(),
        lsm,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = engine.create_table(kv_table()).unwrap();

    // Fill and freeze `max_frozen` memtables so the next commit enters the stall loop.
    for k in 0..2i64 {
        let mut tx = engine.begin();
        tx.insert(tid, make_row(k, "seed")).unwrap();
        tx.commit().unwrap();
        assert!(engine.lsm_freeze(tid).unwrap());
    }

    // Fail writes so `help()` cannot flush a frozen memtable while `SimClock` stays frozen at 0.
    vfs.fail_writes(1.0);
    let mut tx = engine.begin();
    tx.insert(tid, make_row(99, "stalled")).unwrap();
    let err = tx
        .commit()
        .expect_err("stalled manual-maintenance commit under frozen SimClock must fail");
    assert!(
        matches!(&err, Error::WriteStalled(s) if s.table == tid),
        "expected WriteStalled for table {tid}, got {err:?}"
    );
    assert_eq!(engine.lsm_stats().stall_timeouts, 1);
    assert_eq!(clock.now().0, 0, "SimClock stayed frozen");

    // Once faults clear, the next commit helps flush and succeeds cleanly.
    vfs.clear_faults();
    let mut tx = engine.begin();
    tx.insert(tid, make_row(100, "recovered")).unwrap();
    tx.commit().unwrap();
    assert_eq!(engine.begin_read_only().scan(tid).unwrap().len(), 3);
}
