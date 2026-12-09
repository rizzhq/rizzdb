//! Concurrency and crash-recovery regression tests for direct-run `Engine::bulk_load` (ADR-0051).

#![allow(clippy::unwrap_used)]
// Concurrency race tests spawn real writer threads over `SimVfs`.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{CheckpointHook, Engine, EngineConfig, EngineInner, LsmConfig, RowStorage};

fn kv_table(name: &str) -> TableDefInput {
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

fn kv_row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn lsm_config(column_tables: &[&str]) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        column_primary_tables: column_tables.iter().map(|s| (*s).to_owned()).collect(),
        durable: DurableConfig {
            segment_size: 4096,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::default(),
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn scan_kv(e: &EngineInner, t: TableId) -> BTreeMap<i64, i64> {
    let r = e.begin_read_only();
    let rows = r.scan(t).unwrap();
    let mut map = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for (row_id, row) in rows {
        assert!(
            ids.insert(row_id),
            "duplicate RowId {row_id:?} in table {t}"
        );
        let Value::Int64(k) = row.values()[0] else {
            panic!("expected Int64 key");
        };
        let Value::Int64(v) = row.values()[1] else {
            panic!("expected Int64 val");
        };
        assert!(
            map.insert(k, v).is_none(),
            "duplicate primary key {k} in table {t}"
        );
    }
    map
}

/// A1: a transaction started before a direct `bulk_load` must receive `WriteConflict` when
/// committing a write into the bulk-loaded table (preventing duplicate primary keys).
fn assert_pre_bulk_txn_conflicts(column_primary: bool) {
    let cfg = if column_primary {
        lsm_config(&["t"])
    } else {
        lsm_config(&[])
    };
    let vfs = SimVfs::new(101);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(kv_table("t")).unwrap();

    // Start two transactions before `bulk_load`: one collides on key 1, one writes a disjoint key.
    let mut tx_dup = e.begin();
    assert_eq!(tx_dup.scan(t).unwrap().len(), 0);
    let mut tx_disjoint = e.begin();
    assert_eq!(tx_disjoint.scan(t).unwrap().len(), 0);

    let loaded = e
        .bulk_load(t, (1..=100).map(|k| kv_row(k, k * 10)))
        .unwrap();
    assert_eq!(loaded, 100);

    // Pre-load transaction inserting an already-loaded primary key must conflict cleanly.
    tx_dup.insert(t, kv_row(1, -1)).unwrap();
    assert!(
        matches!(tx_dup.commit(), Err(Error::WriteConflict { table, .. }) if table == t),
        "pre-load txn colliding on PK must fail with WriteConflict (column_primary={column_primary})"
    );

    // Pre-load transaction inserting a disjoint key must also fail with WriteConflict against the
    // table-level bulk-load horizon.
    tx_disjoint.insert(t, kv_row(999, -999)).unwrap();
    assert!(
        matches!(tx_disjoint.commit(), Err(Error::WriteConflict { table, .. }) if table == t),
        "pre-load txn writing bulk-loaded table must fail with WriteConflict"
    );

    // Post-load transaction sees all 100 rows, rejects duplicate PK, and inserts a new PK cleanly.
    let mut tx_post = e.begin();
    assert!(matches!(
        tx_post.insert(t, kv_row(1, -2)),
        Err(Error::DuplicateKey { .. })
    ));
    tx_post.insert(t, kv_row(101, 1010)).unwrap();
    tx_post.commit().unwrap();

    let rows = scan_kv(&e, t);
    assert_eq!(rows.len(), 101);
    assert_eq!(rows.get(&1), Some(&10));
    assert_eq!(rows.get(&101), Some(&1010));

    // Crash recovery preserves all 101 unique rows.
    let crashed = vfs.crash(102);
    drop(e);
    let reopened = Engine::open(shared(&crashed), cfg).unwrap();
    assert_eq!(scan_kv(&reopened, t), rows);
}

#[test]
fn direct_bulk_load_conflicts_with_pre_load_writer_row() {
    assert_pre_bulk_txn_conflicts(false);
}

#[test]
fn direct_bulk_load_conflicts_with_pre_load_writer_column() {
    assert_pre_bulk_txn_conflicts(true);
}

/// A2: if another table `other` receives an acknowledged commit between its freeze and
/// `checkpoint_flushing`'s capture (leaving `other.replay_from < t0`), `bulk_load(target, ...)`
/// must never raise `other`'s `replay_from` past that WAL-only commit and lose it on crash.
fn assert_other_table_lagging_replay_from_survives_crash(column_primary: bool) {
    let cfg = if column_primary {
        lsm_config(&["target", "other"])
    } else {
        lsm_config(&[])
    };
    let vfs = SimVfs::new(201);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (other, _) = e.create_table(kv_table("other")).unwrap();
    let (target, _) = e.create_table(kv_table("target")).unwrap();

    // Seed `other` without checkpointing yet so `bulk_load`'s `checkpoint_flushing()` flushes
    // `other` and fires `checkpoint_hook`, letting us inject a post-capture commit to `other`
    // (`other.replay_from < visible_ts`) that lives only in the WAL.
    {
        let mut tx = e.begin();
        tx.insert(other, kv_row(1, 100)).unwrap();
        tx.commit().unwrap();
    }

    let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let injected_c = Arc::clone(&injected);
    e.set_checkpoint_hook(Some(Arc::new(move |eng: &EngineInner| {
        if !injected_c.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let mut tx = eng.begin();
            tx.insert(other, kv_row(2, 200)).unwrap();
            tx.commit().unwrap();
        }
    }) as CheckpointHook));

    let loaded = e.bulk_load(target, (1..=50).map(|k| kv_row(k, k))).unwrap();
    assert_eq!(loaded, 50);
    e.set_checkpoint_hook(None);
    assert!(injected.load(std::sync::atomic::Ordering::SeqCst));

    // Crash immediately without another checkpoint: both `other`'s WAL-only commit (k=2) and
    // `target`'s 50 bulk-loaded rows must survive recovery.
    let crashed = vfs.crash(202);
    drop(e);
    let reopened = Engine::open(shared(&crashed), cfg).unwrap();
    let other_rows = scan_kv(&reopened, other);
    assert_eq!(other_rows.get(&1), Some(&100));
    assert_eq!(
        other_rows.get(&2),
        Some(&200),
        "acknowledged commit to other table lost across bulk_load + crash (column_primary={column_primary})"
    );
    assert_eq!(scan_kv(&reopened, target).len(), 50);
}

#[test]
fn bulk_load_preserves_other_table_wal_only_commit_on_crash_row() {
    assert_other_table_lagging_replay_from_survives_crash(false);
}

#[test]
fn bulk_load_preserves_other_table_wal_only_commit_on_crash_column() {
    assert_other_table_lagging_replay_from_survives_crash(true);
}

/// A3: an uncommitted `Txn::insert` allocating `next_sequence` lock-free before `bulk_load`
/// finishes must never collide on `RowId(0)` with the bulk load.
fn assert_no_row_id_collision_with_uncommitted_insert(column_primary: bool) {
    let cfg = if column_primary {
        lsm_config(&["t"])
    } else {
        lsm_config(&[])
    };
    let vfs = SimVfs::new(301);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(kv_table("t")).unwrap();

    // Uncommitted insert allocates sequence 0 lock-free on `t` before `bulk_load` runs.
    let mut tx = e.begin();
    tx.insert(t, kv_row(999, 9990)).unwrap();

    let loaded = e.bulk_load(t, (1..=40).map(|k| kv_row(k, k * 10))).unwrap();
    assert_eq!(loaded, 40);

    // Committing `tx` either succeeds (via batched fallback, keeping all 41 rows with distinct
    // RowIds) or conflicts cleanly; in no case may key 1..=40 be overwritten or duplicated.
    let tx_committed = match tx.commit() {
        Ok(_) => true,
        Err(Error::WriteConflict { .. }) => false,
        Err(other) => panic!("unexpected commit error: {other:?}"),
    };

    let rows = scan_kv(&e, t);
    for k in 1..=40 {
        assert_eq!(rows.get(&k), Some(&(k * 10)), "bulk row {k} missing");
    }
    if tx_committed {
        assert_eq!(rows.get(&999), Some(&9990));
        assert_eq!(rows.len(), 41);
    } else {
        assert_eq!(rows.len(), 40);
    }

    let crashed = vfs.crash(302);
    drop(e);
    let reopened = Engine::open(shared(&crashed), cfg).unwrap();
    assert_eq!(scan_kv(&reopened, t), rows);
}

#[test]
fn bulk_load_sequence_claim_prevents_rowid_collision_row() {
    assert_no_row_id_collision_with_uncommitted_insert(false);
}

#[test]
fn bulk_load_sequence_claim_prevents_rowid_collision_column() {
    assert_no_row_id_collision_with_uncommitted_insert(true);
}

/// A4: a concurrent commit to another table while `bulk_load` is streaming its input iterator
/// must not discard the consumed iterator with `WriteConflict`; it falls back transparently
/// through the staged runs and commits every row.
#[test]
fn bulk_load_mid_stream_other_table_commit_falls_back_cleanly() {
    let cfg = lsm_config(&["target"]);
    let vfs = SimVfs::new(401);
    let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
    let (other, _) = e.create_table(kv_table("other")).unwrap();
    let (target, _) = e.create_table(kv_table("target")).unwrap();

    let e_iter = Arc::clone(&e);
    let rows_iter = (1..=100).map(move |k| {
        if k == 50 {
            let mut tx = e_iter.begin();
            tx.insert(other, kv_row(777, 7770)).unwrap();
            tx.commit().unwrap();
        }
        kv_row(k, k * 2)
    });

    let loaded = e.bulk_load(target, rows_iter).unwrap();
    assert_eq!(loaded, 100);
    assert_eq!(scan_kv(&e, other).get(&777), Some(&7770));
    let target_rows = scan_kv(&e, target);
    assert_eq!(target_rows.len(), 100);
    assert_eq!(target_rows.get(&50), Some(&100));

    let crashed = vfs.crash(402);
    drop(e);
    let reopened = Engine::open(shared(&crashed), cfg).unwrap();
    assert_eq!(scan_kv(&reopened, other).get(&777), Some(&7770));
    assert_eq!(scan_kv(&reopened, target), target_rows);
}

/// Differential race + crash test: `bulk_load` racing concurrent writers to BOTH the target table
/// (overlapping and disjoint keys) and another table, taking power-loss `SimVfs::crash` snapshots
/// across rounds (row and column storage) and verifying PK uniqueness and every acknowledged
/// commit after recovery.
#[test]
fn bulk_load_concurrent_writers_and_crash_differential() {
    for column_primary in [false, true] {
        let cfg = if column_primary {
            lsm_config(&["t0", "t1", "t2", "t3", "other"])
        } else {
            lsm_config(&[])
        };
        let vfs = SimVfs::new(if column_primary { 511 } else { 501 });
        let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (other, _) = e.create_table(kv_table("other")).unwrap();

        let acked_other: Arc<Mutex<BTreeSet<i64>>> = Arc::new(Mutex::new(BTreeSet::new()));
        let mut next_other_key = 1i64;

        for round in 0..4usize {
            let (target, _) = e.create_table(kv_table(&format!("t{round}"))).unwrap();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            type CrashSnapshots = Arc<Mutex<Vec<(SimVfs, BTreeSet<i64>)>>>;
            let crash_snapshots: CrashSnapshots = Arc::new(Mutex::new(Vec::new()));

            // Writer 1: continuously commits to `other` and captures mid-flight crash snapshots.
            let e_other = Arc::clone(&e);
            let stop_o = Arc::clone(&stop);
            let ack_o = Arc::clone(&acked_other);
            let vfs_o = vfs.clone();
            let snaps_o = Arc::clone(&crash_snapshots);
            let base_k = next_other_key;
            let h_other = std::thread::spawn(move || {
                let mut k = base_k;
                for step in 0..20 {
                    if stop_o.load(std::sync::atomic::Ordering::Acquire) && step >= 4 {
                        break;
                    }
                    let mut tx = e_other.begin();
                    tx.insert(other, kv_row(k, k * 3)).unwrap();
                    if tx.commit().is_ok() {
                        let mut guard = ack_o.lock().unwrap();
                        guard.insert(k);
                        if step % 5 == 0 {
                            snaps_o.lock().unwrap().push((
                                vfs_o.crash(600 + u64::try_from(k).unwrap()),
                                guard.clone(),
                            ));
                        }
                    }
                    k += 1;
                }
                k
            });

            // Writer 2: races `target` with overlapping PKs (1..=10) and disjoint PKs (1000..1010).
            let e_same = Arc::clone(&e);
            let stop_s = Arc::clone(&stop);
            let acked_target: Arc<Mutex<BTreeSet<i64>>> = Arc::new(Mutex::new(BTreeSet::new()));
            let ack_t = Arc::clone(&acked_target);
            let h_same = std::thread::spawn(move || {
                for i in 0..10i64 {
                    if stop_s.load(std::sync::atomic::Ordering::Acquire) && i >= 3 {
                        break;
                    }
                    for key in [i + 1, 1000 + i] {
                        let mut tx = e_same.begin();
                        match tx.insert(target, kv_row(key, -key)) {
                            Ok(_) => match tx.commit() {
                                Ok(_) => {
                                    ack_t.lock().unwrap().insert(key);
                                }
                                Err(Error::WriteConflict { .. } | Error::DuplicateKey { .. }) => {}
                                Err(err) => panic!("unexpected target commit error: {err:?}"),
                            },
                            Err(Error::DuplicateKey { .. }) => {}
                            Err(err) => panic!("unexpected target insert error: {err:?}"),
                        }
                    }
                }
            });

            // Main thread runs `bulk_load` onto `target` with keys 1..=200.
            let bulk_res = e.bulk_load(target, (1..=200).map(|k| kv_row(k, k * 10)));
            stop.store(true, std::sync::atomic::Ordering::Release);
            next_other_key = h_other.join().unwrap();
            h_same.join().unwrap();

            let bulk_ok = match bulk_res {
                Ok(n) => {
                    assert_eq!(n, 200);
                    true
                }
                Err(Error::DuplicateKey { .. } | Error::WriteConflict { .. }) => false,
                Err(err) => panic!("unexpected bulk_load error: {err:?}"),
            };

            // Verify live state: unique PKs, every acked commit present.
            let live_target = scan_kv(&e, target);
            let live_other = scan_kv(&e, other);
            if bulk_ok {
                for k in 1..=200 {
                    assert!(live_target.contains_key(&k), "missing bulk key {k}");
                }
            }
            for &k in acked_target.lock().unwrap().iter() {
                assert!(live_target.contains_key(&k), "missing acked target key {k}");
            }
            for &k in acked_other.lock().unwrap().iter() {
                assert_eq!(
                    live_other.get(&k),
                    Some(&(k * 3)),
                    "missing acked other key {k}"
                );
            }

            // Recover every mid-flight crash snapshot and verify all keys acked prior to that
            // snapshot survived and PKs remain unique.
            for (crashed, required_other) in crash_snapshots.lock().unwrap().drain(..) {
                let recovered = Engine::open(shared(&crashed), cfg.clone()).unwrap();
                let rec_other = scan_kv(&recovered, other);
                for k in required_other {
                    assert_eq!(
                        rec_other.get(&k),
                        Some(&(k * 3)),
                        "lost acked other key {k} in mid-flight crash (round {round}, column_primary={column_primary})"
                    );
                }
                // `scan_kv` asserts zero duplicate primary keys on `target`.
                let _ = scan_kv(&recovered, target);
            }
        }

        // Final crash recovery must match live state on every table.
        let final_other = scan_kv(&e, other);
        let crashed = vfs.crash(999);
        drop(e);
        let reopened = Engine::open(shared(&crashed), cfg).unwrap();
        assert_eq!(scan_kv(&reopened, other), final_other);
    }
}
