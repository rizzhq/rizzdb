//! Concurrency and crash-recovery regression tests for direct-run `Engine::bulk_load` (docs/internals/storage-and-wal.md).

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
        name: rizzdb_core::ObjectName::in_public(name),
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

/// Regression test (`ADR-0003`, `docs/internals/storage-and-wal.md`): direct-run `Engine::bulk_load` advances `next_txn_id`
/// and publishes `Record::Commit` to active `Engine::subscribe_at_current` subscribers (and
/// `ShadowValidator`) for both single-record (`<= 5,000` rows) and streamed-batch (`> 5,000` rows)
/// loads on row and column-primary LSM tables.
#[test]
fn bulk_load_publishes_to_commit_stream_subscribers_and_shadow_validator() {
    use rizzdb_log::{MutationOp, Record};
    use rizzdb_txn::testing::ShadowValidator;

    for column_primary in [false, true] {
        let cfg = if column_primary {
            lsm_config(&["small_t", "large_t", "after_t"])
        } else {
            lsm_config(&[])
        };
        let vfs = SimVfs::new(if column_primary { 1202 } else { 1201 });
        let e = Engine::create(shared(&vfs), cfg).unwrap();
        let mut validator = ShadowValidator::attach(&e).unwrap();

        let (small_t, _) = e.create_table(kv_table("small_t")).unwrap();
        let (large_t, _) = e.create_table(kv_table("large_t")).unwrap();
        let (after_t, _) = e.create_table(kv_table("after_t")).unwrap();

        let (sub_base_ts, pin, sub) = e.subscribe_at_current().unwrap();
        drop(pin);

        // 1. Direct-run path (<= 5,000 rows) with an active commit-stream subscriber.
        assert_eq!(
            e.bulk_load(small_t, (1..=64).map(|k| kv_row(k, k * 7)))
                .unwrap(),
            64
        );
        // 2. Large path (> 5,000 rows) streaming 5,000-row batches so subscribers stay bounded.
        assert_eq!(
            e.bulk_load(large_t, (1..=5_200).map(|k| kv_row(k, k + 1)))
                .unwrap(),
            5_200
        );
        // 3. Ordinary commit immediately afterward must allocate strictly increasing `commit_ts`
        // and `txn_id`.
        let mut tx = e.begin();
        tx.insert(after_t, kv_row(1, 42)).unwrap();
        let post_ts = tx.commit().unwrap().unwrap();

        validator.drain();

        let mut prev_ts = sub_base_ts;
        let mut prev_txn_id = None;
        let mut small_puts = 0usize;
        let mut large_puts = 0usize;
        let mut after_puts = 0usize;
        loop {
            let batch = sub.take(64);
            if batch.is_empty() {
                break;
            }
            for published in batch {
                let Record::Commit(c) = &published.record else {
                    panic!("expected Record::Commit, got {:?}", published.record);
                };
                assert_eq!(c.commit_ts, prev_ts.next(), "non-dense commit_ts");
                prev_ts = c.commit_ts;
                if let Some(last_id) = prev_txn_id {
                    assert!(c.txn_id > last_id, "non-increasing txn_id");
                }
                prev_txn_id = Some(c.txn_id);
                for m in &c.mutations {
                    if matches!(m.op, MutationOp::Put(_)) {
                        if m.table == small_t {
                            small_puts += 1;
                        } else if m.table == large_t {
                            large_puts += 1;
                        } else if m.table == after_t {
                            after_puts += 1;
                        }
                    }
                }
            }
        }
        sub.cancel();
        assert_eq!(prev_ts, post_ts);
        assert_eq!(small_puts, 64);
        assert_eq!(large_puts, 5_200);
        assert_eq!(after_puts, 1);
    }
}

/// Fast smoke test for extended `rizzdb_model::history` operations (`BulkLoad`, `FtsIndex`,
/// `JsonBitmapIndex`, `JsonShredded`, and `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`) across
/// `Reference`, `Lsm`, and `Column` storage, including crash recovery.
#[test]
fn extended_model_history_smoke() {
    use rizzdb_model::Model;
    use rizzdb_model::history::{HistoryConfig, Op, OpResult, execute, generate};

    let hcfg = HistoryConfig {
        transactions: 36,
        max_open: 4,
        ddl_ratio: 0.05,
        json_shredded: true,
        fts_ratio: 0.45,
        json_bitmap_ratio: 0.45,
        extra_table_ratio: 0.25,
        ..HistoryConfig::default()
    };

    // Pick a deterministic seed that exercises live FTS, live JSON bitmap, BulkLoad, Truncate, and Drop.
    let (seed, ops, expected) = (0..128u64)
        .find_map(|s| {
            let ops = generate(s, &hcfg);
            let ok_shape = ops.iter().any(|o| matches!(o, Op::BulkLoadExtra { .. }))
                && ops.iter().any(|o| matches!(o, Op::TruncateExtraTable))
                && ops.iter().any(|o| matches!(o, Op::DropExtraTable));
            if !ok_shape {
                return None;
            }
            let mut model = Model::new();
            let expected = execute(&mut model, &ops);
            model.check_invariants();
            let live_fts = ops
                .iter()
                .zip(&expected)
                .any(|(o, r)| matches!((o, r), (Op::FtsSearch { .. }, OpResult::DocIds(_))));
            let live_jbm = ops
                .iter()
                .zip(&expected)
                .any(|(o, r)| matches!((o, r), (Op::JsonBitmapQuery { .. }, OpResult::Rows(_))));
            (live_fts && live_jbm).then_some((s, ops, expected))
        })
        .expect("seed exercising all extended model ops");

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let clock = rizzdb_txn::SimClock::new();
        let seeded_exec = rizzdb_txn::SeededExecutor::new(seed, clock.clone());
        let mut cfg = EngineConfig {
            row_storage: storage,
            clock: clock.clone(),
            maintenance: rizzdb_txn::Maintenance::Executor(seeded_exec.clone()),
            lsm: LsmConfig::tiny(),
            ..EngineConfig::default()
        };
        cfg.test.skip_dml_row_locks = true;
        if storage == RowStorage::Column {
            crate::common::small_column_blocks(&mut cfg);
        }
        let vfs = SimVfs::new(seed ^ 0x777);
        let engine = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let mut target = crate::common::EngineTarget::new(&engine);
        let mut stepped = 0u64;
        let actual = rizzdb_model::history::execute_steps(&mut target, &ops, |_, _| {
            stepped += seeded_exec.run_steps(2);
        });
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "storage={storage:?} op {i}: {:?}", ops[i]);
        }
        assert!(target.fts_searches > 0);
        assert!(target.json_bitmap_reads + target.json_bitmap_fallbacks > 0);
        assert!(target.bulk_loads > 0);
        if storage != RowStorage::Reference {
            assert!(
                stepped > 0,
                "expected SeededExecutor::run_steps to step tasks"
            );
        }

        let live_items = engine.begin_read_only().scan(TableId::ZERO).unwrap();
        let crashed = vfs.crash(seed ^ 0x888);
        drop(target);
        drop(engine);
        cfg.maintenance =
            rizzdb_txn::Maintenance::Executor(rizzdb_txn::SeededExecutor::new(seed ^ 0x999, clock));
        let reopened = Engine::open(shared(&crashed), cfg).unwrap();
        assert_eq!(
            reopened.begin_read_only().scan(TableId::ZERO).unwrap(),
            live_items
        );
    }
}

/// Fast smoke test for the black-box multi-threaded Snapshot Isolation concurrency history checker
/// across `Reference`, `Lsm`, and `Column` storage (`ADR-0002`, `ADR-0003`).
#[test]
fn snapshot_isolation_blackbox_concurrency_history_smoke() {
    for (idx, storage) in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        crate::common::si_checker::run_si_concurrency_history_check(
            0x5100 + idx as u64,
            storage,
            4,
            12,
        );
    }
}

/// Direct-run `Engine::bulk_load` (`ADR-0003`, `docs/internals/storage-and-wal.md`):
/// 1. If creating the next WAL segment (`wal-*.log`) fails *after* `MANIFEST-*` has already
///    durably installed `load_ts`, `bulk_load` completes in-memory LSM + subscriber + `visible_ts`
///    publication and poisons the engine so live reads match post-crash recovery.
/// 2. An already-poisoned engine rejects subsequent `bulk_load` calls with `Err(Error::Poisoned)`
///    without modifying `MANIFEST-*`.
#[test]
fn bulk_load_poison_and_post_install_wal_rollover_failure_stay_consistent() {
    let vfs = SimVfs::new(0x5150);
    let make_cfg = || EngineConfig {
        row_storage: RowStorage::Lsm,
        wal_preallocation: rizzdb_txn::WalPreallocation::Off,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let e = Engine::create(shared(&vfs), make_cfg()).unwrap();
    let (t1, _) = e.create_table(kv_table("bulk_wal_fail_1")).unwrap();
    let (t2, _) = e.create_table(kv_table("bulk_wal_fail_2")).unwrap();
    let (_, pin, sub) = e.subscribe_at_current().unwrap();
    drop(pin);

    // Fail `vfs.create("wal-...")` so `bulk_load_write`, `write_system_file`, and
    // `manifest.install_edit` all succeed on disk, and only `advance_for_bulk_load`'s post-install
    // WAL segment rollover fails!
    vfs.fail_creates_matching("wal-");
    let loaded = e
        .bulk_load(t1, (0..12i64).map(|k| kv_row(k, k * 10)))
        .unwrap();
    assert_eq!(loaded, 12);
    assert!(
        e.poisoned(),
        "post-install WAL rollover failure must poison engine"
    );

    // Live read-only snapshot and commit-stream subscriber see all 12 durable rows!
    assert_eq!(e.begin_read_only().scan(t1).unwrap().len(), 12);
    let batch = sub.take(16);
    assert_eq!(batch.len(), 1);
    match &batch[0].record {
        rizzdb_log::Record::Commit(c) => assert_eq!(c.mutations.len(), 12),
        other => panic!("expected 12-row commit notification, got {other:?}"),
    }
    sub.cancel();

    // Subsequent `bulk_load` on the poisoned engine fails immediately with `Error::Poisoned`
    // without touching `t2` in `MANIFEST-*`.
    vfs.clear_faults();
    let err = e
        .bulk_load(t2, (0..5i64).map(|k| kv_row(k, k)))
        .unwrap_err();
    assert!(
        matches!(err, Error::Poisoned),
        "expected Poisoned, got {err:?}"
    );
    drop(sub);
    drop(e);

    // Crash and reopen: recovered disk state matches live state (`t1` has 12 rows, `t2` has 0).
    let reopened = Engine::open(shared(&vfs.crash(0x5151)), make_cfg()).unwrap();
    let ro = reopened.begin_read_only();
    assert_eq!(ro.scan(t1).unwrap().len(), 12);
    assert_eq!(ro.scan(t2).unwrap().len(), 0);
}

/// When `manifest.install_edit` fails on `sync_data` during direct `bulk_load` while the manifest
/// frame actually survives on disk ("sync failed, data survived"), the engine must poison itself
/// so no later ordinary commit can reuse `load_ts` and be silently lost on recovery (`docs/internals/storage-and-wal.md`).
#[test]
fn bulk_load_manifest_sync_survived_poisons_and_prevents_lost_commit() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        for (force_roll, close_cleanly) in [(false, false), (false, true), (true, false)] {
            let vfs = SimVfs::new(
                0x5160
                    + u64::from(close_cleanly)
                    + 2 * u64::from(force_roll)
                    + if storage == RowStorage::Column { 8 } else { 0 },
            );
            let make_cfg = || EngineConfig {
                row_storage: storage,
                maintenance: rizzdb_txn::Maintenance::Manual,
                wal_preallocation: rizzdb_txn::WalPreallocation::Off,
                lsm: if force_roll {
                    LsmConfig::tiny()
                } else {
                    LsmConfig::default()
                },
                ..EngineConfig::default()
            };
            let e = Engine::create(shared(&vfs), make_cfg()).unwrap();
            let (t1, _) = e.create_table(kv_table("other_tbl")).unwrap();
            let (t2, _) = e.create_table(kv_table("bulk_tbl")).unwrap();
            {
                let mut tx = e.begin();
                tx.insert(t1, kv_row(1, 100)).unwrap();
                tx.commit().unwrap();
            }
            e.checkpoint_flushing().unwrap();

            // Inject "sync failed, data survived" on `MANIFEST-*` during the direct bulk_load edit
            // (armed on the first yielded row, after `bulk_load`'s initial `checkpoint_flushing`).
            // With an open manifest log (`force_roll == false`), `append_frame` writes the edit
            // frame and persists it despite returning `Error::Io`, so `bulk_load` must report
            // `Error::CommitOutcomeUnknown` (`ADR-0003`). With a closed log (`force_roll == true`),
            // `install_edit` takes the `roll` path and unlinks the failed new manifest, returning
            // `Error::Io`.
            let mut armed = false;
            let err = e
                .bulk_load(
                    t2,
                    (1..=100i64).map(|k| {
                        if !armed {
                            armed = true;
                            if force_roll {
                                e.close_manifest_log();
                            }
                            vfs.fail_syncs_survived_matching("MANIFEST-");
                        }
                        kv_row(k, k * 10)
                    }),
                )
                .unwrap_err();
            if force_roll {
                assert!(
                    matches!(err, Error::Io(_)),
                    "[{storage:?}] expected definite manifest roll Io error, got {err:?}"
                );
            } else {
                assert!(
                    matches!(err, Error::CommitOutcomeUnknown),
                    "[{storage:?}] ambiguous manifest sync must return CommitOutcomeUnknown, got {err:?}"
                );
            }
            assert!(
                e.poisoned(),
                "[{storage:?}] ambiguous non-replayable bulk_load manifest sync must poison engine"
            );

            // Clear faults: any subsequent commit must be rejected with `Poisoned` rather than
            // reusing `load_ts` and being silently dropped after restart.
            vfs.clear_faults();
            let mut tx = e.begin();
            tx.insert(t1, kv_row(2, 200)).unwrap();
            assert!(
                matches!(tx.commit(), Err(Error::Poisoned)),
                "[{storage:?}] subsequent commit on poisoned engine must fail"
            );

            let reopened_vfs = if close_cleanly {
                let _ = e.close();
                shared(&vfs)
            } else {
                drop(e);
                shared(&vfs.crash(0x5161))
            };
            let reopened = Engine::open(reopened_vfs, make_cfg()).unwrap();
            let ro = reopened.begin_read_only();
            let t1_rows = ro.scan(t1).unwrap();
            assert_eq!(t1_rows.len(), 1, "original committed row must survive");
            assert_eq!(t1_rows[0].1.values()[0], Value::Int64(1));
            let expected_t2 = if force_roll { 0 } else { 100 };
            assert_eq!(ro.scan(t2).unwrap().len(), expected_t2);
        }
    }
}

/// `bulk_load_with_mode` explicitly reports whether the atomic direct path or the non-atomic
/// batched fallback ran, and `BulkLoadMode::DirectOnly` rejects ineligible tables or mid-stream
/// races without committing partial batches (`docs/internals/storage-and-wal.md`).
#[test]
fn bulk_load_with_mode_reports_path_and_enforces_direct_only() {
    use rizzdb_txn::{BulkLoadMode, BulkLoadPath};

    let vfs = SimVfs::new(0x5170);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (empty_t, _) = e.create_table(kv_table("direct_ok")).unwrap();
    let (race_t, _) = e.create_table(kv_table("direct_race")).unwrap();
    let (other_t, _) = e.create_table(kv_table("other")).unwrap();

    // 1. Eligible empty table succeeds on `DirectOnly` and reports `DirectAtomic`.
    let report = e
        .bulk_load_with_mode(
            empty_t,
            (1..=30i64).map(|k| kv_row(k, k)),
            BulkLoadMode::DirectOnly,
        )
        .unwrap();
    assert_eq!(report.rows, 30);
    assert_eq!(report.path, BulkLoadPath::DirectAtomic);
    assert_eq!(
        e.table_last_mutation(empty_t),
        e.visible_ts(),
        "DirectAtomic publish_bulk_load must advance table.last_mutation(load_ts)"
    );

    // 2. Now that `empty_t` is non-empty, `DirectOnly` rejects with `Unsupported` and zero new
    // rows, while `BestEffort` succeeds and reports `BatchedNonAtomic`.
    let err = e
        .bulk_load_with_mode(
            empty_t,
            (31..=40i64).map(|k| kv_row(k, k)),
            BulkLoadMode::DirectOnly,
        )
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "got {err:?}");
    assert_eq!(e.begin_read_only().scan(empty_t).unwrap().len(), 30);

    let report2 = e
        .bulk_load_with_mode(
            empty_t,
            (31..=40i64).map(|k| kv_row(k, k)),
            BulkLoadMode::BestEffort,
        )
        .unwrap();
    assert_eq!(report2.rows, 10);
    assert_eq!(report2.path, BulkLoadPath::BatchedNonAtomic);

    // 3. A concurrent commit on another table mid-stream aborts `DirectOnly` atomically with
    // `WriteConflict` and leaves zero rows in `race_t`.
    let mut fired = false;
    let racing_rows = (1..=25i64).map(|k| {
        if k == 10 && !fired {
            fired = true;
            let mut tx = e.begin();
            tx.insert(other_t, kv_row(999, 1)).unwrap();
            tx.commit().unwrap();
        }
        kv_row(k, k * 2)
    });
    let err = e
        .bulk_load_with_mode(race_t, racing_rows, BulkLoadMode::DirectOnly)
        .unwrap_err();
    assert!(matches!(err, Error::WriteConflict { .. }), "got {err:?}");
    assert_eq!(e.begin_read_only().scan(race_t).unwrap().len(), 0);
}

#[test]
fn bulk_load_atomic_mode_is_all_or_nothing_on_fallback_and_error() {
    use rizzdb_txn::{BulkLoadMode, BulkLoadPath};

    let vfs = SimVfs::new(0xA701);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(kv_table("atomic_t")).unwrap();
    let (other_t, _) = e.create_table(kv_table("other_t")).unwrap();

    // Seed 1 row in `t` so direct-run is ineligible and Atomic must take SingleTxnAtomic.
    let mut tx = e.begin();
    tx.insert(t, kv_row(0, 0)).unwrap();
    tx.commit().unwrap();

    // Stream 6,000 valid rows (> 5,000 batch threshold) followed by a mid-stream error.
    // Under BulkLoadMode::Atomic, zero of the 6,000 rows may be committed.
    let failing_stream = (1..=6_001i64).map(|k| {
        if k == 6_001 {
            Err(Error::InvalidValue {
                message: "bad row at 6001".to_owned(),
            })
        } else {
            Ok(kv_row(k, k))
        }
    });
    let err = e
        .bulk_load_try_with_mode(t, failing_stream, BulkLoadMode::Atomic)
        .unwrap_err();
    assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");
    assert_eq!(
        e.begin_read_only().scan(t).unwrap().len(),
        1,
        "only the pre-existing seed row may remain"
    );

    // Valid Atomic fallback on non-empty table commits all rows via SingleTxnAtomic.
    let rep = e
        .bulk_load_with_mode(t, (1..=20i64).map(|k| kv_row(k, k)), BulkLoadMode::Atomic)
        .unwrap();
    assert_eq!(rep.rows, 20);
    assert_eq!(rep.path, BulkLoadPath::SingleTxnAtomic);
    assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 21);

    // Racing concurrent commit on `other_t` mid-stream forces post-write fallback via SingleTxnAtomic.
    let (race_t, _) = e.create_table(kv_table("atomic_race_t")).unwrap();
    let mut fired = false;
    let racing_rows = (1..=30i64).map(|k| {
        if k == 10 && !fired {
            fired = true;
            let mut tx = e.begin();
            tx.insert(other_t, kv_row(999, 1)).unwrap();
            tx.commit().unwrap();
        }
        kv_row(k, k * 2)
    });
    let rep2 = e
        .bulk_load_with_mode(race_t, racing_rows, BulkLoadMode::Atomic)
        .unwrap();
    assert_eq!(rep2.rows, 30);
    assert_eq!(rep2.path, BulkLoadPath::SingleTxnAtomic);
    assert_eq!(e.begin_read_only().scan(race_t).unwrap().len(), 30);
}

#[test]
fn bulk_load_fallback_paths_poll_cancel_hook() {
    use rizzdb_txn::BulkLoadMode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let vfs = SimVfs::new(0xA702);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(kv_table("cancel_t")).unwrap();
    // Seed 1 row so direct bulk load is ineligible and fallback paths are taken.
    {
        let mut tx = e.begin();
        tx.insert(t, kv_row(0, 0)).unwrap();
        tx.commit().unwrap();
    }

    for mode in [BulkLoadMode::Atomic, BulkLoadMode::BestEffort] {
        let polls = AtomicUsize::new(0);
        let cancel = || {
            if polls.fetch_add(1, Ordering::Relaxed) >= 2 {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        };
        let err = e
            .bulk_load_try_with_mode_bounded(
                t,
                None,
                None,
                Some(&cancel),
                (1..=4_000i64).map(|k| Ok(kv_row(k, k))),
                mode,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::QueryCancelled { .. }),
            "mode {mode:?} fallback must poll cancel hook, got {err:?}"
        );
        assert!(
            polls.load(Ordering::Relaxed) >= 3,
            "mode {mode:?} must poll cancel across fallback rows"
        );
    }
    assert_eq!(
        e.begin_read_only().scan(t).unwrap().len(),
        1,
        "cancelled Atomic and first-batch BestEffort loads must leave only seed row"
    );
}

#[test]
fn bulk_key_sorter_streaming_ascending_and_midstream_demotion_with_duplicate_detection() {
    let make_cfg = || EngineConfig {
        row_storage: RowStorage::Column,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    };

    // 1. Strictly ascending keys across multiple key-buffer flushes (streaming fast path).
    let vfs_asc = SimVfs::new(0xB101);
    let e = Engine::create(shared(&vfs_asc), make_cfg()).unwrap();
    let (t, _) = e.create_table(kv_table("asc_t")).unwrap();
    e.bulk_load(t, (1..=3_000i64).map(|k| kv_row(k, k * 3)))
        .unwrap();
    e.close().unwrap();
    let e = Engine::open(shared(&vfs_asc), make_cfg()).unwrap();
    let ro = e.begin_read_only();
    assert_eq!(ro.scan(t).unwrap().len(), 3_000);
    for probe in [1i64, 512, 1_500, 2_999, 3_000] {
        let row = ro
            .get_by_pk(t, &[Value::Int64(probe)])
            .unwrap()
            .expect("ascending PK must resolve after reopen");
        assert_eq!(row.1.values()[1], Value::Int64(probe * 3));
    }
    drop(ro);
    e.close().unwrap();

    // 2. Ascending prefix followed by out-of-order keys (mid-stream demotion to k-way merge).
    let vfs_mix = SimVfs::new(0xB102);
    let e = Engine::create(shared(&vfs_mix), make_cfg()).unwrap();
    let (t, _) = e.create_table(kv_table("mix_t")).unwrap();
    let keys: Vec<i64> = (100..2_100i64).chain(1..100i64).collect();
    e.bulk_load(t, keys.iter().map(|&k| kv_row(k, k + 7)))
        .unwrap();
    e.close().unwrap();
    let e = Engine::open(shared(&vfs_mix), make_cfg()).unwrap();
    let ro = e.begin_read_only();
    assert_eq!(ro.scan(t).unwrap().len(), 2_099);
    for probe in [1i64, 99, 100, 1_500, 2_099] {
        let row = ro
            .get_by_pk(t, &[Value::Int64(probe)])
            .unwrap()
            .expect("demoted PK must resolve after reopen");
        assert_eq!(row.1.values()[1], Value::Int64(probe + 7));
    }
    drop(ro);
    e.close().unwrap();

    // 3. Ascending prefix followed by a duplicate key from an earlier streamed run must fail with
    //    `DuplicateKey` and leave zero committed rows.
    let vfs_dup = SimVfs::new(0xB103);
    let e = Engine::create(shared(&vfs_dup), make_cfg()).unwrap();
    let (t, _) = e.create_table(kv_table("dup_t")).unwrap();
    let dup_keys: Vec<i64> = (1..=2_000i64).chain(std::iter::once(42i64)).collect();
    let err = e
        .bulk_load(t, dup_keys.iter().map(|&k| kv_row(k, k)))
        .unwrap_err();
    assert!(
        matches!(err, Error::DuplicateKey { .. }),
        "expected DuplicateKey after streaming prefix demotion, got {err:?}"
    );
    assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 0);
    e.close().unwrap();
}
