//! Phase 13b item 1: fallible authority reads. A test authority that fails its reads
//! (`testing::ReadFaults`, `StorageCorrupted`) and its commit admission (`Io`) surfaces the
//! error through `Txn` reads and writes, `Txn::commit`'s `prepare`, representation builds, a
//! checkpoint and recovery's validation reads, without poisoning the engine and without partial
//! writes; other tables keep answering, and everything works again once the fault is gone.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, KeyRange, Row, RowId, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::testing::ReadFaults;
use nexdb_txn::{Engine, EngineConfig, Lifecycle, SimClock};

const FAULTY: &str = "faulty";
const OTHER: &str = "other";

fn kv(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: ColumnId::ZERO,
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn is_injected(r: &Error) -> bool {
    *r == ReadFaults::read_error(FAULTY)
}

struct Setup {
    vfs: Arc<SimVfs>,
    faults: Arc<ReadFaults>,
    clock: Arc<SimClock>,
    engine: Engine,
    faulty: TableId,
    other: TableId,
    /// Rows `k = 0..3, v = k` of both tables.
    faulty_ids: Vec<RowId>,
    other_ids: Vec<RowId>,
}

fn config(faults: &Arc<ReadFaults>, clock: &Arc<SimClock>) -> EngineConfig {
    EngineConfig {
        read_faults: Some(faults.clone()),
        clock: clock.clone(),
        ..EngineConfig::default()
    }
}

fn setup() -> Setup {
    let vfs = Arc::new(SimVfs::new(13));
    let faults = ReadFaults::new(FAULTY);
    let clock = SimClock::new();
    let engine = Engine::create(vfs.clone(), config(&faults, &clock)).unwrap();
    let (faulty, _) = engine.create_table(kv(FAULTY)).unwrap();
    let (other, _) = engine.create_table(kv(OTHER)).unwrap();
    let mut tx = engine.begin();
    let faulty_ids = (0..3)
        .map(|k| tx.insert(faulty, row(k, k)).unwrap())
        .collect();
    let other_ids = (0..3)
        .map(|k| tx.insert(other, row(k, k)).unwrap())
        .collect();
    tx.commit().unwrap();
    Setup {
        vfs,
        faults,
        clock,
        engine,
        faulty,
        other,
        faulty_ids,
        other_ids,
    }
}

/// Every `Txn` read of the faulted table returns the authority's error; writes that read
/// (insert's uniqueness check, update, delete) fail with it and buffer nothing; the other
/// table answers in the same transaction, which still commits; nothing is poisoned.
#[test]
fn txn_reads_and_writes_surface_the_read_error() {
    let s = setup();
    let (e, f, o) = (&s.engine, s.faulty, s.other);
    s.faults.fail_reads(true);
    let range = KeyRange {
        lower: std::ops::Bound::Included(Value::Int64(0)),
        upper: std::ops::Bound::Unbounded,
    };
    for ro in [false, true] {
        let tx = if ro { e.begin_read_only() } else { e.begin() };
        assert!(is_injected(&tx.get(f, s.faulty_ids[0]).unwrap_err()));
        assert!(is_injected(&tx.get_by_pk(f, &Value::Int64(1)).unwrap_err()));
        assert!(is_injected(&tx.scan(f).unwrap_err()));
        assert!(is_injected(&tx.scan_range(f, &range).unwrap_err()));
        assert_eq!(tx.get(o, s.other_ids[0]).unwrap(), Some(row(0, 0)));
        assert_eq!(tx.scan(o).unwrap().len(), 3);
    }
    let mut tx = e.begin();
    assert!(is_injected(&tx.insert(f, row(9, 9)).unwrap_err()));
    assert!(is_injected(
        &tx.update(f, s.faulty_ids[0], row(0, 7)).unwrap_err()
    ));
    assert!(is_injected(&tx.delete(f, s.faulty_ids[1]).unwrap_err()));
    assert!(!tx.has_writes(), "nothing buffered");
    tx.update(o, s.other_ids[0], row(0, 7)).unwrap();
    let before = e.visible_ts();
    assert_eq!(tx.commit().unwrap(), Some(before.next()));
    assert!(!e.poisoned());
    assert!(s.faults.failures() >= 11);

    s.faults.fail_reads(false);
    let tx = e.begin();
    assert_eq!(tx.get(f, s.faulty_ids[0]).unwrap(), Some(row(0, 0)));
    assert_eq!(tx.scan_range(f, &range).unwrap().len(), 3);
    assert_eq!(tx.get(o, s.other_ids[0]).unwrap(), Some(row(0, 7)));
}

/// A pin excluded while its read fails reports `SnapshotTooOld`, not the read error: `Txn`
/// reads return an error only after the read guard's leave check.
#[test]
fn an_excluded_reader_reports_snapshot_too_old_before_the_read_error() {
    let s = Arc::new(setup());
    let weak = Arc::downgrade(&s);
    s.faults.set_on_read(Some(Arc::new(move || {
        // The read-write age limit passes during the read, and GC's horizon computation
        // excludes the pin.
        if let Some(s) = weak.upgrade() {
            let limit = EngineConfig::default().pin_policy.read_write_limit;
            s.clock.advance(limit + std::time::Duration::from_nanos(1));
            let _ = s.engine.horizons();
        }
    })));
    s.faults.fail_reads(true);
    let tx = s.engine.begin();
    let read_ts = tx.snapshot().read_ts;
    match tx.get(s.faulty, s.faulty_ids[0]) {
        Err(Error::SnapshotTooOld { requested, .. }) => assert_eq!(requested, read_ts),
        other => panic!("expected SnapshotTooOld, got {other:?}"),
    }
    s.faults.set_on_read(None);
    assert!(!s.engine.poisoned());
}

/// `Txn::commit`'s `prepare` fails before the commit mutex: nothing is written (no
/// timestamp is used, no row of either table is visible, the WAL holds nothing after a reopen),
/// nothing is poisoned, and the same transaction succeeds when retried.
#[test]
fn a_failed_admission_writes_nothing_and_is_retryable() {
    let s = setup();
    let (e, f, o) = (&s.engine, s.faulty, s.other);
    let write = |e: &Engine| {
        let mut tx = e.begin();
        tx.insert(f, row(10, 10)).unwrap();
        tx.update(o, s.other_ids[1], row(1, 11)).unwrap();
        tx.commit()
    };
    s.faults.fail_admit(true);
    let before = e.visible_ts();
    match write(e) {
        Err(Error::Io { op, .. }) => assert_eq!(op, "admit_write"),
        other => panic!("expected the admission's Io, got {other:?}"),
    }
    assert_eq!(e.visible_ts(), before, "no timestamp assigned");
    assert!(!e.poisoned());
    let tx = e.begin();
    assert_eq!(tx.get_by_pk(f, &Value::Int64(10)).unwrap(), None);
    assert_eq!(tx.get(o, s.other_ids[1]).unwrap(), Some(row(1, 1)));
    drop(tx);
    // A transaction that does not write the faulted table is admitted.
    let mut tx = e.begin();
    tx.update(o, s.other_ids[2], row(2, 12)).unwrap();
    assert_eq!(tx.commit().unwrap(), Some(before.next()));
    // Nothing of the failed commit reached the WAL.
    let Setup {
        vfs,
        faults,
        clock,
        engine,
        ..
    } = s;
    drop(engine);
    let e = Engine::open(vfs.clone(), config(&faults, &clock)).unwrap();
    assert_eq!(e.visible_ts(), before.next());
    let tx = e.begin();
    assert_eq!(tx.get_by_pk(f, &Value::Int64(10)).unwrap(), None);
    drop(tx);
    // Retried after the fault cleared: committed.
    faults.fail_admit(false);
    assert_eq!(write(&e).unwrap(), Some(before.next().next()));
    assert_eq!(
        e.begin()
            .get_by_pk(f, &Value::Int64(10))
            .unwrap()
            .map(|r| r.1),
        Some(row(10, 10))
    );
}

/// A projection and an index built from the faulted table: each failed build is a failed
/// attempt (backoff, `build_failures`), the engine keeps committing to the table, and both
/// attach and answer exactly once the reads succeed again.
#[test]
fn builds_count_a_read_error_as_a_failed_attempt() {
    let s = setup();
    let (e, f) = (&s.engine, s.faulty);
    s.faults.fail_reads(true);
    let (p, _) = e
        .create_projection("p", f, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    let (i, _) = e.create_index("i", f, ColumnId::new(1)).unwrap();
    for _ in 0..8 {
        e.maintain();
    }
    assert!(
        e.sync_stats()
            .build_failures
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 2
    );
    assert_ne!(e.projection_lifecycle(p), Some(Lifecycle::Attached));
    assert_ne!(e.index_lifecycle(i), Some(Lifecycle::Attached));
    assert!(!e.poisoned());
    // Commits to the other table go on (every write to the faulted one reads it first).
    let mut tx = e.begin();
    tx.update(s.other, s.other_ids[0], row(0, 5)).unwrap();
    tx.commit().unwrap();
    s.faults.fail_reads(false);
    let mut tx = e.begin();
    tx.update(f, s.faulty_ids[0], row(0, 1)).unwrap();
    tx.commit().unwrap();
    for _ in 0..64 {
        s.clock.advance(std::time::Duration::from_secs(1)); // past every backoff
        e.maintain();
        if e.projection_lifecycle(p) == Some(Lifecycle::Attached)
            && e.index_lifecycle(i) == Some(Lifecycle::Attached)
        {
            break;
        }
    }
    assert_eq!(e.projection_lifecycle(p), Some(Lifecycle::Attached));
    assert_eq!(e.index_lifecycle(i), Some(Lifecycle::Attached));
    let tx = e.begin();
    let ids: Vec<RowId> = tx
        .index_lookup(i, &Value::Int64(1))
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, vec![s.faulty_ids[0], s.faulty_ids[1]]);
    assert_eq!(tx.scan_projection(p, None).unwrap().row_ids.len(), 3);
}

/// A checkpoint whose table read fails returns the error and installs nothing; the next one
/// succeeds and a reopen reads the data back. GC runs with the faulted table (its passes do
/// not read the reference authority).
#[test]
fn a_checkpoint_read_error_installs_nothing() {
    let s = setup();
    let e = &s.engine;
    let manifest = e.current_manifest();
    s.faults.fail_reads(true);
    assert!(is_injected(&e.checkpoint().unwrap_err()));
    assert_eq!(e.current_manifest(), manifest, "nothing installed");
    assert!(!e.poisoned());
    e.gc();
    s.faults.fail_reads(false);
    e.checkpoint().unwrap();
    assert!(e.current_manifest().checkpoint_ts > manifest.checkpoint_ts);
    let Setup {
        vfs,
        faults,
        clock,
        engine,
        faulty,
        ..
    } = s;
    drop(engine);
    let e = Engine::open(vfs, config(&faults, &clock)).unwrap();
    assert_eq!(e.begin().scan(faulty).unwrap().len(), 3);
}

/// Recovery's validation reads (an update replayed from the WAL reads the superseded row):
/// a read error fails `Engine::open` with it, whatever the invalid-record policy; with the
/// fault gone the same directory opens.
#[test]
fn a_validation_read_error_fails_recovery() {
    let s = setup();
    let mut tx = s.engine.begin();
    tx.update(s.faulty, s.faulty_ids[2], row(2, 22)).unwrap();
    tx.commit().unwrap();
    let Setup {
        vfs,
        faults,
        clock,
        engine,
        faulty,
        ..
    } = s;
    drop(engine);
    faults.fail_reads(true);
    let err = Engine::open(vfs.clone(), config(&faults, &clock)).unwrap_err();
    assert!(is_injected(&err), "{err:?}");
    faults.fail_reads(false);
    let e = Engine::open(vfs, config(&faults, &clock)).unwrap();
    assert_eq!(
        e.begin()
            .get_by_pk(faulty, &Value::Int64(2))
            .unwrap()
            .map(|r| r.1),
        Some(row(2, 22))
    );
}
