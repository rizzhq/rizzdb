//! Fallible authority reads: a test authority that fails its reads
//! (`testing::ReadFaults`, `StorageCorrupted`) and its commit admission (`Io`) surfaces the
//! error through `Txn` reads and writes, `Txn::commit`'s `prepare`, representation builds, a
//! checkpoint and recovery's validation reads, without poisoning the engine and without partial
//! writes; other tables keep answering, and everything works again once the fault is gone.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Value,
};
use rizzdb_log::files::{file_name, parse_file_name};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::testing::ReadFaults;
use rizzdb_txn::{Engine, EngineConfig, Lifecycle, SimClock, TestHooks};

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
        primary_key: vec![ColumnId::ZERO],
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
        clock: clock.clone(),
        test: TestHooks {
            read_faults: Some(faults.clone()),
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn setup() -> Setup {
    setup_ordered(false)
}

/// `other_first`: `other` gets the lower `TableId`, so a checkpoint writes its file before it
/// reads the faulted table.
fn setup_ordered(other_first: bool) -> Setup {
    let vfs = Arc::new(SimVfs::new(13));
    let faults = ReadFaults::new(FAULTY);
    let clock = SimClock::new();
    let mut cfg = config(&faults, &clock);
    if other_first {
        // The attempt's full-state table file is retired by the failed checkpoint; an LSM
        // table's flush outputs survive it by design (`lsm_storage.rs`): pinned to the
        // reference authority.
        cfg.row_storage = rizzdb_txn::RowStorage::Reference;
    }
    let engine = Engine::create(vfs.clone(), cfg).unwrap();
    let (faulty, other) = if other_first {
        let (other, _) = engine.create_table(kv(OTHER)).unwrap();
        let (faulty, _) = engine.create_table(kv(FAULTY)).unwrap();
        (faulty, other)
    } else {
        let (faulty, _) = engine.create_table(kv(FAULTY)).unwrap();
        let (other, _) = engine.create_table(kv(OTHER)).unwrap();
        (faulty, other)
    };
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
    let range = rizzdb_model::history::value_range(
        &e.begin().table_def(f).unwrap(),
        std::ops::Bound::Included(Value::Int64(0)),
        std::ops::Bound::Unbounded,
    );
    for ro in [false, true] {
        let tx = if ro { e.begin_read_only() } else { e.begin() };
        assert!(is_injected(&tx.get(f, s.faulty_ids[0]).unwrap_err()));
        assert!(is_injected(
            &tx.get_by_pk(f, &[Value::Int64(1)]).unwrap_err()
        ));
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

/// A hook that passes the read-write age limit and lets GC's horizon computation exclude
/// every pin older than that (run inside a faulted read or an admission check).
fn excluding_hook(s: &Arc<Setup>) -> rizzdb_txn::testing::ReadHook {
    let weak = Arc::downgrade(s);
    Arc::new(move || {
        if let Some(s) = weak.upgrade() {
            let limit = EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            }
            .pin_policy
            .read_write_limit;
            s.clock.advance(limit + std::time::Duration::from_nanos(1));
            let _ = s.engine.horizons();
        }
    })
}

fn assert_too_old<T: std::fmt::Debug>(r: Result<T, Error>, read_ts: rizzdb_core::Timestamp) {
    match r {
        Err(Error::SnapshotTooOld { requested, .. }) => assert_eq!(requested, read_ts),
        other => panic!("expected SnapshotTooOld, got {other:?}"),
    }
}

/// A pin excluded while its read fails reports `SnapshotTooOld`, not the read error: `Txn`
/// reads, and the writes that read (insert's uniqueness check, update, delete), return an
/// error only after the read guard's leave check, and a failed write buffers nothing.
#[test]
fn an_excluded_reader_reports_snapshot_too_old_before_the_read_error() {
    let s = Arc::new(setup());
    s.faults.set_on_read(Some(excluding_hook(&s)));
    s.faults.fail_reads(true);
    let (f, ids) = (s.faulty, &s.faulty_ids);
    // A fresh transaction per operation: each pin is excluded inside its own failing read.
    for op in 0..4 {
        let mut tx = s.engine.begin();
        let read_ts = tx.snapshot().read_ts;
        match op {
            0 => assert_too_old(tx.get(f, ids[0]), read_ts),
            1 => assert_too_old(tx.insert(f, row(9, 9)), read_ts),
            2 => assert_too_old(tx.update(f, ids[0], row(0, 7)), read_ts),
            _ => assert_too_old(tx.delete(f, ids[1]), read_ts),
        }
        assert!(!tx.has_writes(), "op {op}: nothing buffered");
    }
    s.faults.set_on_read(None);
    assert!(!s.engine.poisoned());
}

/// `prepare` checks liveness before the admission checks and again after them (an admission
/// may wait, item 6's stall): an expired transaction reports `SnapshotTooOld`, never the
/// admission's error, and a pin excluded during the admission is not committed.
#[test]
fn prepare_checks_liveness_around_the_admission() {
    let s = Arc::new(setup());
    let (f, o) = (s.faulty, s.other);
    let limit = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
    .pin_policy
    .read_write_limit;
    // Expired before commit, admission armed: SnapshotTooOld, not Io.
    s.faults.fail_admit(true);
    let mut tx = s.engine.begin();
    let read_ts = tx.snapshot().read_ts;
    tx.insert(f, row(20, 20)).unwrap();
    s.clock.advance(limit + std::time::Duration::from_nanos(1));
    let before = s.engine.visible_ts();
    assert_too_old(tx.commit(), read_ts);
    s.faults.fail_admit(false);
    // Excluded during the admission (which succeeds): SnapshotTooOld, nothing committed.
    s.faults.set_on_admit(Some(excluding_hook(&s)));
    let mut tx = s.engine.begin();
    let read_ts = tx.snapshot().read_ts;
    tx.insert(f, row(21, 21)).unwrap();
    tx.update(o, s.other_ids[0], row(0, 8)).unwrap();
    assert_too_old(tx.commit(), read_ts);
    s.faults.set_on_admit(None);
    assert_eq!(s.engine.visible_ts(), before, "nothing committed");
    let tx = s.engine.begin();
    assert_eq!(tx.get_by_pk(f, &[Value::Int64(20)]).unwrap(), None);
    assert_eq!(tx.get_by_pk(f, &[Value::Int64(21)]).unwrap(), None);
    assert_eq!(tx.get(o, s.other_ids[0]).unwrap(), Some(row(0, 0)));
    assert!(!s.engine.poisoned());
}

/// Index queries over the faulted table: a dirty candidate's recheck (`index_lookup`,
/// `facet_counts`) and the row-store fetch of an index scan (`fetch_from_store`) return the read
/// error; an id-only scan needs no read and answers; nothing is poisoned and the answers are exact
/// once the fault is gone.
#[test]
fn index_queries_surface_read_errors_of_rechecks_and_fetches() {
    use std::sync::atomic::Ordering::Relaxed;
    let s = setup();
    let (e, f) = (&s.engine, s.faulty);
    let (i, _) = e.create_index("i", f, ColumnId::new(1)).unwrap();
    for _ in 0..16 {
        if e.index_lifecycle(i) == Some(Lifecycle::Attached) {
            break;
        }
        e.maintain();
    }
    assert_eq!(e.index_lifecycle(i), Some(Lifecycle::Attached));
    // Row 0 moves from v = 0 to v = 5: dirty (a candidate of both values, rechecked).
    let mut tx = e.begin();
    tx.update(f, s.faulty_ids[0], row(0, 5)).unwrap();
    tx.commit().unwrap();
    s.faults.fail_reads(true);
    let tx = e.begin_read_only();
    let failures = s.faults.failures();
    let rechecked = e.index_stats().rechecked.load(Relaxed);
    assert!(is_injected(
        &tx.index_lookup(i, &Value::Int64(0)).unwrap_err()
    ));
    assert!(is_injected(&tx.facet_counts(i).unwrap_err()));
    assert_eq!(
        s.faults.failures(),
        failures + 2,
        "one failing recheck each"
    );
    // v = 1 has a clean candidate only: no recheck; the fetch of its values fails.
    let fetches = e.index_stats().store_fetches.load(Relaxed);
    assert!(is_injected(
        &tx.index_scan(i, &Value::Int64(1), &[ColumnId::ZERO])
            .unwrap_err()
    ));
    assert_eq!(
        e.index_stats().store_fetches.load(Relaxed),
        fetches + 1,
        "the error came from the row-store fetch"
    );
    assert_eq!(
        tx.index_scan(i, &Value::Int64(1), &[]).unwrap().row_ids,
        vec![s.faulty_ids[1]],
        "exact ids without a read"
    );
    assert_eq!(s.faults.failures(), failures + 3);
    assert_eq!(e.index_stats().rechecked.load(Relaxed), rechecked);
    assert!(!e.poisoned());
    drop(tx);
    s.faults.fail_reads(false);
    let tx = e.begin_read_only();
    assert!(tx.index_lookup(i, &Value::Int64(0)).unwrap().is_empty());
    assert_eq!(
        tx.index_lookup(i, &Value::Int64(5)).unwrap(),
        vec![(s.faulty_ids[0], row(0, 5))]
    );
    assert_eq!(
        tx.facet_counts(i).unwrap(),
        vec![
            (Value::Int64(1), 1),
            (Value::Int64(2), 1),
            (Value::Int64(5), 1)
        ]
    );
    assert_eq!(
        tx.index_scan(i, &Value::Int64(1), &[ColumnId::ZERO])
            .unwrap()
            .row_ids,
        vec![s.faulty_ids[1]]
    );
}

/// Review of 29c item 3, finding 1 (B13's fixed point): the facet and bitmap-scan reads
/// (`facet_counts_filtered`, `bitmap_scan` with a failing recheck and with a failing fetch from
/// the store, `facet_candidates`) return the injected error and leave the index scan counters
/// (`index_scans`, `candidates`, `rechecked`, `false_positives`) unchanged: the transaction
/// counts after the read. Once the fault is gone the same four calls answer and count.
#[test]
fn failed_facet_reads_count_no_index_scan() {
    use rizzdb_txn::{BitmapScan, FacetRequest, FacetSelect};
    use std::sync::atomic::Ordering::Relaxed;
    let s = setup();
    let (e, f) = (&s.engine, s.faulty);
    let (i, _) = e.create_index("i", f, ColumnId::new(1)).unwrap();
    for _ in 0..16 {
        if e.index_lifecycle(i) == Some(Lifecycle::Attached) {
            break;
        }
        e.maintain();
    }
    assert_eq!(e.index_lifecycle(i), Some(Lifecycle::Attached));
    // Row 0 moves from v = 0 to v = 5: dirty, a candidate of both values (rechecked).
    let mut tx = e.begin();
    tx.update(f, s.faulty_ids[0], row(0, 5)).unwrap();
    tx.commit().unwrap();
    let counts = FacetRequest {
        rows: None,
        rows_not: None,
        table: f,
        filters: vec![],
        selections: vec![],
        counts: vec![i.into()],
    };
    let scan = |v: i64| BitmapScan {
        table: f,
        conds: vec![FacetSelect::new(i, 0, vec![Value::Int64(v)])],
    };
    let stats = || {
        let st = e.index_stats();
        [
            st.index_scans.load(Relaxed),
            st.candidates.load(Relaxed),
            st.rechecked.load(Relaxed),
            st.false_positives.load(Relaxed),
        ]
    };
    let calls = |tx: &rizzdb_txn::Txn<'_>| {
        [
            tx.facet_counts_filtered(&counts).map(drop),
            // v = 0: only the dirty row 0, whose recheck reads.
            tx.bitmap_scan(&scan(0), &[ColumnId::ZERO]).map(drop),
            // v = 2: the clean row 2 only, no recheck; the fetch of its values reads.
            tx.bitmap_scan(&scan(2), &[ColumnId::ZERO]).map(drop),
            tx.facet_candidates(&counts, &[ColumnId::new(1)]).map(drop),
        ]
    };
    s.faults.fail_reads(true);
    let tx = e.begin_read_only();
    let (before, failures) = (stats(), s.faults.failures());
    let fetches = e.index_stats().store_fetches.load(Relaxed);
    for (n, got) in calls(&tx).into_iter().enumerate() {
        assert!(is_injected(&got.unwrap_err()), "call {n}");
    }
    assert_eq!(s.faults.failures(), failures + 4, "one failing read each");
    assert_eq!(
        e.index_stats().store_fetches.load(Relaxed),
        fetches + 1,
        "the v = 2 scan failed in the fetch from the store"
    );
    assert_eq!(stats(), before, "a failed read counts no index scan");
    assert!(!e.poisoned());
    drop(tx);
    s.faults.fail_reads(false);
    let tx = e.begin_read_only();
    for (n, got) in calls(&tx).into_iter().enumerate() {
        got.unwrap_or_else(|err| panic!("call {n}: {err:?}"));
    }
    assert_eq!(stats()[0], before[0] + 4, "each read counts one index scan");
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
    assert_eq!(tx.get_by_pk(f, &[Value::Int64(10)]).unwrap(), None);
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
    assert_eq!(tx.get_by_pk(f, &[Value::Int64(10)]).unwrap(), None);
    drop(tx);
    // Retried after the fault cleared: committed.
    faults.fail_admit(false);
    assert_eq!(write(&e).unwrap(), Some(before.next().next()));
    assert_eq!(
        e.begin()
            .get_by_pk(f, &[Value::Int64(10)])
            .unwrap()
            .map(|r| r.1),
        Some(row(10, 10))
    );
}

/// Two indexes built from the faulted table: each failed build is a failed attempt (backoff,
/// `build_failures`), the engine
/// keeps committing to the table, and both attach and answer exactly once the reads succeed
/// again.
#[test]
fn builds_count_a_read_error_as_a_failed_attempt() {
    let s = setup();
    let (e, f) = (&s.engine, s.faulty);
    s.faults.fail_reads(true);
    let (p, _) = e.create_index("p", f, ColumnId::ZERO).unwrap();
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
    assert_ne!(e.index_lifecycle(p), Some(Lifecycle::Attached));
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
        if e.index_lifecycle(p) == Some(Lifecycle::Attached)
            && e.index_lifecycle(i) == Some(Lifecycle::Attached)
        {
            break;
        }
    }
    assert_eq!(e.index_lifecycle(p), Some(Lifecycle::Attached));
    assert_eq!(e.index_lifecycle(i), Some(Lifecycle::Attached));
    let tx = e.begin();
    let ids: Vec<RowId> = tx
        .index_lookup(i, &Value::Int64(1))
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, vec![s.faulty_ids[0], s.faulty_ids[1]]);
    assert_eq!(tx.facet_counts(p).unwrap().len(), 3, "one key per row");
}

/// The id-named files in the directory.
fn id_files(vfs: &SimVfs) -> std::collections::BTreeSet<String> {
    vfs.list()
        .unwrap()
        .into_iter()
        .filter(|n| parse_file_name(n).is_some())
        .collect()
}

/// The id-named files `engine`'s current manifest references.
fn referenced(engine: &Engine) -> std::collections::BTreeSet<String> {
    engine
        .current_manifest()
        .files()
        .map(|(k, f)| file_name(f.id, k))
        .collect()
}

/// A checkpoint whose table read fails returns the error and installs nothing; the files the
/// attempt created are retired and deleted by the next checkpoint's cleanup (the directory
/// then holds exactly the referenced id-named files); a reopen reads the data back. GC runs
/// with the faulted table (its passes do not read the reference authority). `other_first`:
/// the mixed case, where the other table's file was written before the faulted table's read
/// failed.
fn checkpoint_read_error_installs_nothing(other_first: bool) {
    let s = setup_ordered(other_first);
    let e = &s.engine;
    let mut tx = e.begin();
    tx.update(s.other, s.other_ids[0], row(0, 3)).unwrap();
    tx.commit().unwrap();
    let manifest = e.current_manifest();
    let before = id_files(&s.vfs);
    s.faults.fail_reads(true);
    assert!(is_injected(&e.checkpoint().unwrap_err()));
    assert_eq!(e.current_manifest(), manifest, "nothing installed");
    let attempt: Vec<String> = id_files(&s.vfs).difference(&before).cloned().collect();
    assert!(
        attempt.iter().any(|n| n.ends_with(".sys")),
        "the system file was written: {attempt:?}"
    );
    assert_eq!(
        attempt.iter().filter(|n| n.ends_with(".tbl")).count(),
        usize::from(other_first),
        "the other table's file is written only before the failing read: {attempt:?}"
    );
    assert!(!e.poisoned());
    e.gc();
    s.faults.fail_reads(false);
    e.checkpoint().unwrap();
    assert!(e.current_manifest().checkpoint_ts > manifest.checkpoint_ts);
    let now = id_files(&s.vfs);
    for f in &attempt {
        assert!(!now.contains(f), "{f} of the failed attempt deleted");
    }
    assert_eq!(now, referenced(e), "exactly the referenced files");
    let Setup {
        vfs,
        faults,
        clock,
        engine,
        faulty,
        other,
        other_ids,
        ..
    } = s;
    drop(engine);
    let e = Engine::open(vfs, config(&faults, &clock)).unwrap();
    assert_eq!(e.begin().scan(faulty).unwrap().len(), 3);
    assert_eq!(e.begin().get(other, other_ids[0]).unwrap(), Some(row(0, 3)));
}

#[test]
fn a_checkpoint_read_error_installs_nothing() {
    checkpoint_read_error_installs_nothing(false);
}

#[test]
fn a_checkpoint_failing_after_another_tables_file_retires_it() {
    checkpoint_read_error_installs_nothing(true);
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
            .get_by_pk(faulty, &[Value::Int64(2)])
            .unwrap()
            .map(|r| r.1),
        Some(row(2, 22))
    );
}

/// A batch stream of the faulted table returns the read error (at open or
/// from a `next()`) and then ends; the other table streams; with the fault gone, a new stream
/// reads every row.
#[test]
fn a_batch_stream_surfaces_the_read_error_and_ends() {
    let s = setup();
    let (e, f, o) = (&s.engine, s.faulty, s.other);
    let cols = [ColumnId::ZERO, ColumnId::new(1)];
    s.faults.fail_reads(true);
    let tx = e.begin_read_only();
    match tx.table_columns(f, &cols, &[]) {
        Err(err) => assert!(is_injected(&err), "{err:?}"),
        Ok(mut stream) => {
            let first = stream.next().unwrap();
            assert!(is_injected(&first.unwrap_err()));
            assert!(stream.next().is_none(), "the stream ended");
        }
    }
    assert!(is_injected(
        &tx.scan_table_columns(f, &cols, &[]).unwrap_err()
    ));
    let rows: usize = tx.rows(o).unwrap().map(|b| b.unwrap().row_ids.len()).sum();
    assert_eq!(rows, 3);
    s.faults.fail_reads(false);
    let rows: usize = tx
        .table_columns(f, &cols, &[])
        .unwrap()
        .map(|b| b.unwrap().row_ids.len())
        .sum();
    assert_eq!(rows, 3);
    assert!(!e.poisoned());
}

/// A stream whose transaction's pin is excluded between two `next()` calls
/// reports `SnapshotTooOld` from the next one and then ends.
#[test]
fn a_batch_stream_of_an_excluded_pin_reports_snapshot_too_old() {
    let faults = ReadFaults::new(FAULTY);
    let clock = SimClock::new();
    let cfg = EngineConfig {
        stream_batch_rows: 1,
        ..config(&faults, &clock)
    };
    let e = Engine::create(Arc::new(SimVfs::new(14)), cfg).unwrap();
    let (t, _) = e.create_table(kv(OTHER)).unwrap();
    let mut tx = e.begin();
    for k in 0..5 {
        tx.insert(t, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
    let tx = e.begin();
    let read_ts = tx.snapshot().read_ts;
    let mut stream = tx.rows(t).unwrap();
    assert_eq!(stream.next().unwrap().unwrap().row_ids.len(), 1);
    let limit = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
    .pin_policy
    .read_write_limit;
    clock.advance(limit + std::time::Duration::from_nanos(1));
    let _ = e.horizons();
    assert_too_old(stream.next().unwrap(), read_ts);
    assert!(stream.next().is_none(), "the stream ended");
}

/// An ordered index on the faulted table (the wrapper forwards the
/// ordered-index methods of `ApplySink` and `TableReader`). With faults on, `index_range`,
/// `index_entries` and `get_by_unique` return the injected error and nothing is poisoned;
/// with faults off they answer, and the uniqueness probe refuses a taken tuple.
#[test]
fn ordered_index_reads_surface_the_read_error() {
    let faults = ReadFaults::new(FAULTY);
    let clock = SimClock::new();
    let e = Engine::create(Arc::new(SimVfs::new(14)), config(&faults, &clock)).unwrap();
    let (f, _) = e.create_table(kv(FAULTY)).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("faulty_v", f, vec![ColumnId::new(1)], true)
        .unwrap();
    let mut tx = e.begin();
    for k in 0..3 {
        tx.insert(f, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
    let col = rizzdb_core::IndexColumn {
        data_type: DataType::Int64,
        nullable: false,
        desc: false,
    };
    let all = rizzdb_core::KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap();
    faults.fail_reads(true);
    for ro in [false, true] {
        let tx = if ro { e.begin_read_only() } else { e.begin() };
        assert!(is_injected(&tx.index_range(i, &all, None).unwrap_err()));
        assert!(is_injected(&tx.index_entries(i, &all, None).unwrap_err()));
        assert!(is_injected(
            &tx.get_by_unique(i, &[Value::Int64(1)]).unwrap_err()
        ));
    }
    assert!(faults.failures() >= 6);
    assert!(!e.poisoned());
    faults.fail_reads(false);
    let tx = e.begin();
    assert_eq!(tx.index_range(i, &all, None).unwrap().len(), 3);
    assert_eq!(
        tx.get_by_unique(i, &[Value::Int64(1)])
            .unwrap()
            .map(|(_, r)| r),
        Some(row(1, 1))
    );
    let mut tx = e.begin();
    assert!(matches!(
        tx.insert(f, row(9, 1)),
        Err(Error::UniqueViolation { index, .. }) if index == i
    ));
}

/// An online build and a drop of a unique
/// ordered index on the faulted table, through the wrapper's `ApplySink` forwarding. The build
/// scans and installs (`index_backfilled`, `index_is_backfilled`: else it skips the backfill
/// and the index misses the rows before it), a writer whose uniqueness probe ran before the
/// completion flag commits with `SchemaChanged` (`set_index_complete`, `index_complete`), and
/// the drop removes the table's index tree (`index_dropped`).
#[test]
fn an_ordered_index_is_built_and_dropped_through_the_faulted_table() {
    let faults = ReadFaults::new(FAULTY);
    let clock = SimClock::new();
    let e = Engine::create(Arc::new(SimVfs::new(15)), config(&faults, &clock)).unwrap();
    let (f, _) = e.create_table(kv(FAULTY)).unwrap();
    let mut tx = e.begin();
    for k in 0..5 {
        tx.insert(f, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
    let (i, _) = e
        .create_ordered_index("faulty_v", f, vec![ColumnId::new(1)], true)
        .unwrap();
    assert_eq!(e.lsm_status(f).unwrap().index_trees, 1);
    let mut taker = e.begin();
    taker.insert(f, row(100, 100)).unwrap(); // probed before the flag
    for _ in 0..1_000 {
        if e.index_build_state(i).is_none_or(|s| s.phase >= 4) {
            break;
        }
        e.build_step(i);
    }
    assert_eq!(
        taker.commit().unwrap_err(),
        Error::SchemaChanged { table: f }
    );
    e.wait_index_ready(i, std::time::Duration::from_secs(60))
        .unwrap();
    let col = rizzdb_core::IndexColumn {
        data_type: DataType::Int64,
        nullable: false,
        desc: false,
    };
    let all = rizzdb_core::KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap();
    let rows: Vec<Row> = e
        .begin()
        .index_range(i, &all, None)
        .unwrap()
        .into_iter()
        .map(|(_, r)| r)
        .collect();
    assert_eq!(rows, (0..5).map(|k| row(k, k)).collect::<Vec<_>>());
    e.drop_index(i).unwrap();
    assert_eq!(
        e.lsm_status(f).unwrap().index_trees,
        0,
        "the tree left the table"
    );
    assert!(!e.poisoned());
}

/// Method-scoped `ReadFaults`: arming `ReadOp::KeyOwner` (and `ReadOp::IndexProbe` on a unique
/// ordered index) faults only the uniqueness probe while scans, point gets, and PK lookups on
/// the same table succeed, leaves no partial mutation, and succeeds once the one-shot fault
/// expires.
#[test]
fn single_method_read_fault_fails_uniqueness_probe_alone() {
    use rizzdb_txn::testing::ReadOp;
    let vfs = Arc::new(SimVfs::new(11));
    let faults = rizzdb_txn::testing::ReadFaults::new("faulty");
    let clock = rizzdb_txn::SimClock::new();
    let mut cfg = config(&faults, &clock);
    cfg.row_storage = rizzdb_txn::RowStorage::Lsm;
    let e = Engine::create(vfs, cfg).unwrap();
    let (f, _) = e.create_table(kv("faulty")).unwrap();
    for k in 0..3 {
        let mut tx = e.begin();
        tx.insert(f, row(k, k * 10)).unwrap();
        tx.commit().unwrap();
    }
    let (u_idx, _) = e
        .create_ordered_index("faulty_u_v", f, vec![ColumnId::new(1)], true)
        .unwrap();
    e.wait_index_ready(u_idx, std::time::Duration::from_secs(10))
        .unwrap();

    // Arm a one-shot fault on `KeyOwner` alone: scans and `get_by_pk` still succeed.
    faults.fail_op_times(ReadOp::KeyOwner, 1);
    assert_eq!(e.begin().scan(f).unwrap().len(), 3);
    assert!(
        e.begin()
            .get_by_pk(f, &[Value::Int64(1)])
            .unwrap()
            .is_some()
    );
    let mut tx = e.begin();
    let err = tx.insert(f, row(99, 990)).unwrap_err();
    assert!(is_injected(&err), "KeyOwner probe faulted: {err:?}");
    tx.abort();
    // Next insert succeeds immediately because the 1-shot fault was consumed.
    let mut tx = e.begin();
    tx.insert(f, row(99, 990)).unwrap();
    tx.commit().unwrap();

    // Arm a one-shot fault on `IndexProbe` (unique secondary-index check) alone.
    faults.fail_op_times(ReadOp::IndexProbe, 1);
    assert_eq!(e.begin().scan(f).unwrap().len(), 4);
    let mut tx = e.begin();
    let err = tx.insert(f, row(100, 1000)).unwrap_err();
    assert!(is_injected(&err), "IndexProbe faulted at insert: {err:?}");
    tx.abort();
    // Retry succeeds cleanly.
    let mut tx = e.begin();
    tx.insert(f, row(100, 1000)).unwrap();
    tx.commit().unwrap();
    assert_eq!(e.begin().scan(f).unwrap().len(), 5);
}

/// `TestHooks::before_attach` exercises both a non-empty attach tail and an `attach_overflows`
/// restart in a single real index build end-to-end without internal `LogBuild` mocks.
#[test]
fn before_attach_hook_drives_attach_tail_and_attach_overflow_end_to_end() {
    let vfs = Arc::new(SimVfs::new(17));
    let clock = rizzdb_txn::SimClock::new();
    let before_attach = rizzdb_txn::testing::BeforeAttachHook::new();
    let cfg = EngineConfig {
        clock: clock.clone(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        test: TestHooks {
            work_batch: 2,
            before_attach: Some(before_attach.clone()),
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    };
    let e = Arc::new(Engine::create(vfs, cfg).unwrap());
    let (t, _) = e.create_table(kv("t")).unwrap();
    for k in 0..4 {
        let mut tx = e.begin();
        tx.insert(t, row(k, k % 2)).unwrap();
        tx.commit().unwrap();
    }
    let (idx, _) = e.create_index("t_v", t, ColumnId::new(1)).unwrap();

    // 1. Non-empty attach tail in one build: commit 2 rows right before attach attempt 1.
    let e_tail = e.clone();
    let fired = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let fired_clone = fired.clone();
    before_attach.set(Some(Arc::new(move |_rep, attempt| {
        if attempt == 1 && fired_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            for k in 10..12 {
                let mut tx = e_tail.begin();
                tx.insert(t, row(k, 1)).unwrap();
                tx.commit().unwrap();
            }
        }
    })));
    assert_eq!(e.maintain(), rizzdb_txn::Step::Progress);
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        e.begin().index_lookup(idx, &Value::Int64(1)).unwrap().len(),
        4
    );

    // 2. Attach overflow in one build: exceed `FORCED_ATTACH_FACTOR * work_batch` (4 * 2 = 8)
    // right before the 3rd (final) attach attempt.
    e.rebuild_index(idx);
    let e_ovf = e.clone();
    let next_k = Arc::new(std::sync::atomic::AtomicI64::new(100));
    before_attach.set(Some(Arc::new(move |_rep, attempt| {
        let count = if attempt < 3 { 3 } else { 9 };
        for _ in 0..count {
            let k = next_k.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut tx = e_ovf.begin();
            tx.insert(t, row(k, 0)).unwrap();
            tx.commit().unwrap();
        }
    })));
    assert_eq!(e.maintain(), rizzdb_txn::Step::Progress);
    assert_eq!(
        e.sync_stats()
            .attach_overflows
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "overflow restarted the handover in one build"
    );
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Registered));
    before_attach.set(None);
    clock.advance(std::time::Duration::from_secs(1));
    assert_eq!(e.maintain(), rizzdb_txn::Step::Progress);
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));
    e.check_bitmap_index_fresh(idx).unwrap();
}

/// `check_bitmap_index_clean_rows` validates an attached bitmap index right after ordinary
/// updates and deletes (while `D` is non-empty and `check_bitmap_index_fresh` rejects it).
#[test]
fn check_bitmap_index_clean_rows_verifies_after_ordinary_commits() {
    let vfs = Arc::new(SimVfs::new(23));
    let cfg = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    let mut ids = Vec::new();
    for k in 0..6 {
        let mut tx = e.begin();
        ids.push(tx.insert(t, row(k, k % 3)).unwrap());
        tx.commit().unwrap();
    }
    let (idx, _) = e.create_index("t_v", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_index(idx, e.visible_ts(), std::time::Duration::from_secs(5)));
    e.check_bitmap_index_fresh(idx).unwrap();
    e.check_bitmap_index_clean_rows(idx).unwrap();

    // Hold an older snapshot so GC cannot prune the dirty mutations, then update row 0 and delete row 1.
    let _pin = e.begin_read_only();
    let mut tx = e.begin();
    tx.update(t, ids[0], row(0, 2)).unwrap();
    tx.delete(t, ids[1]).unwrap();
    tx.commit().unwrap();

    assert!(
        e.check_bitmap_index_fresh(idx).is_err(),
        "dirty rows differ from an empty-D fresh build"
    );
    e.check_bitmap_index_clean_rows(idx).unwrap();
}

/// `SimHaltClock` resolves the full `60 s` LSM `stall_timeout` on a halted `SimVfs` without
/// real-time sleeping.
#[test]
fn sim_halt_clock_finishes_60s_stall_timeout_on_halted_device_immediately() {
    let vfs = SimVfs::new(29);
    let cfg = EngineConfig {
        clock: rizzdb_txn::testing::SimHaltClock::new(vfs.clone()),
        row_storage: rizzdb_txn::RowStorage::Lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        lsm: rizzdb_txn::LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    assert_eq!(cfg.lsm.stall_timeout, std::time::Duration::from_secs(60));
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    let (idx, _) = e.create_index("t_v", t, ColumnId::new(1)).unwrap();
    let mut k = 0;
    while e.lsm_status(t).unwrap().frozen < 2 {
        let mut tx = e.begin();
        for i in 0..8 {
            tx.insert(t, row(k + i, i)).unwrap();
        }
        tx.commit().unwrap();
        k += 8;
    }
    vfs.halt_after(0);
    let mut tx = e.begin();
    tx.insert(t, row(99_999, 1)).unwrap();
    let err = tx.commit().unwrap_err();
    assert!(
        matches!(err, Error::WriteStalled { table, .. } if table == t),
        "expected WriteStalled after simulated 60 s timeout, got {err:?}"
    );
    assert!(vfs.halted());
    assert!(
        !e.wait_for_index(
            idx,
            e.visible_ts().next(),
            std::time::Duration::from_secs(60)
        ),
        "60 s wait_for_index must time out immediately on halted SimVfs without deadlocking"
    );
    let stats = e.lsm_stats();
    assert_eq!(stats.stall_timeouts, 1);
    assert!(stats.stall_nanos >= 60_000_000_000, "{stats:?}");
}

/// Engine end-to-end safety under `SimVfs` persistent `ENOSPC`, `create`/`rename`/`open`/`read`
/// faults, `wal-spare -> wal-*.log` post-rename sync faults, and synced-data bit rot.
#[test]
fn sim_vfs_enospc_bit_rot_spare_rename_and_vfs_faults_keep_engine_safe() {
    let vfs = SimVfs::new(37);
    let make_cfg = || EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        wal_preallocation: rizzdb_txn::WalPreallocation::On,
        durable: rizzdb_log::DurableConfig {
            segment_size: 2048,
            ..rizzdb_log::DurableConfig::default()
        },
        lsm: rizzdb_txn::LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), make_cfg()).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    for k in 0..10 {
        let mut tx = e.begin();
        tx.insert(t, row(k, k * 2)).unwrap();
        tx.commit().unwrap();
    }
    // Prepare a WAL spare (`wal-spare-*.spare`) and roll over onto it (`-> wal-*.log`).
    e.maintain_storage();
    for k in 10..45 {
        let mut tx = e.begin();
        tx.insert(t, row(k, k * 2)).unwrap();
        tx.commit().unwrap();
    }
    assert!(e.wal_spares_used().unwrap() >= 1);

    // 1. Persistent ENOSPC during flush/checkpoint fails cleanly without corrupting durable data;
    // clearing ENOSPC lets the flush + checkpoint succeed.
    vfs.set_enospc(true);
    assert!(e.checkpoint_flushing().is_err());
    assert!(!e.poisoned(), "failed checkpoint/flush does not poison");
    vfs.clear_faults();

    // 2. Rename / create / open / read faults during checkpoint fail cleanly and recover.
    vfs.fail_creates_matching("00");
    assert!(e.checkpoint_flushing().is_err());
    vfs.clear_faults();
    vfs.fail_renames_matching("MANIFEST");
    let _ = e.checkpoint_flushing();
    vfs.clear_faults();
    e.checkpoint_flushing().unwrap();

    // 3. Open & read faults on `.run` files surface I/O errors without panicking.
    let run_file = vfs
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n.ends_with(".run"))
        .expect("flushed .run file");
    vfs.fail_reads_matching(&run_file);
    assert!(e.begin().scan(t).is_err());
    vfs.clear_faults();
    assert_eq!(e.begin().scan(t).unwrap().len(), 45);

    // 4. `fail_syncs_matching("wal-0")` hits the spare-rolled active WAL segment (`wal-0*.log`).
    vfs.fail_syncs_matching("wal-0");
    let mut tx = e.begin();
    tx.insert(t, row(999, 1)).unwrap();
    assert!(tx.commit().is_err(), "post-rename spare WAL sync must fail");
    drop(e);

    // Recover from crash before bit-rot: all 45 durable rows are intact.
    let crashed = vfs.crash(1);
    let e2 = Engine::open(Arc::new(crashed.clone()), make_cfg()).unwrap();
    assert_eq!(e2.begin().scan(t).unwrap().len(), 45);
    drop(e2);

    // 5. Synced-data bit rot on the `.run` file's payload is caught by checksum verification
    // (`StorageCorrupted`) with zero panics.
    let len = crashed.durable_content(&run_file).unwrap().len();
    assert!(crashed.corrupt_synced_bit(&run_file, len / 2, 3));
    if let Ok(e3) = Engine::open(Arc::new(crashed.clone()), make_cfg()) {
        let err = e3.begin().scan(t).unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { .. }),
            "bit rot must surface StorageCorrupted, got {err:?}"
        );
    }
}
