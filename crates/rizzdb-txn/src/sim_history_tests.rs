//! Long seeded histories over the whole engine on the simulation executor (ADR-0011): every
//! background task (storage flushes and compactions, checkpoints, GC, WAL spares, index
//! builds), every transaction driver and simulated time follow one seed, so a failing
//! interleaving reproduces with `RIZZDB_SEED=<seed>`.
//!
//! The workload is a bank: transfers between accounts, accounts opened and closed with a zero
//! balance, read-only audits, foreground checkpoints and GC, and an index built while it runs.
//! The oracles: every snapshot sums to the bank's total; every read equals the commit-order
//! replay of the acknowledged writes at the read's timestamp; the final state equals the
//! replay; and an image of the disk taken at any moment recovers to a prefix of the commit
//! order that holds every commit acknowledged before it.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_sync::sync::{Mutex, lock};

use crate::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage, SimConfig, SimExecutor};

const ACCOUNTS: i64 = 8;
const INITIAL: i64 = 100;
const TOTAL: i64 = ACCOUNTS * INITIAL;
const DRIVERS: usize = 4;
const OPS: usize = 200;
/// Opened accounts get keys from here.
const OPENED: i64 = 1000;

type Writes = Vec<(i64, Option<i64>)>;

/// What the drivers observed, checked at the end against the replay of `commits`.
#[derive(Default)]
struct Log {
    /// Acknowledged commits: timestamp and written values (`None`: deleted).
    commits: Vec<(Timestamp, Writes)>,
    /// Reads: snapshot timestamp, key and the value read.
    reads: Vec<(Timestamp, i64, Option<i64>)>,
    /// Audits: snapshot timestamp and the whole table.
    audits: Vec<(Timestamp, BTreeMap<i64, i64>)>,
    /// Disk images: the image and the highest timestamp acknowledged before it was taken.
    images: Vec<(SimVfs, Option<Timestamp>)>,
    /// Commits refused by first-committer-wins.
    conflicts: usize,
}

/// What one history covered.
#[derive(Clone, Copy, Debug, Default)]
struct Tally {
    commits: usize,
    conflicts: usize,
    audits: usize,
    images: usize,
}

fn bank_table() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("bank"),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(i) => *i,
        other => panic!("expected Int64, got {other:?}"),
    }
}

fn config(sim: &Arc<SimExecutor>) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Executor(sim.clone()),
        clock: sim.clock(),
        durable: DurableConfig {
            segment_size: 4096,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            // The checkpoint task's WAL-volume rule fires within a history.
            checkpoint_wal_bytes: 2 << 10,
            ..LsmConfig::tiny()
        },
        gc_interval: Duration::from_millis(50),
        ..EngineConfig::default()
    }
}

fn scan(engine: &Engine, t: TableId) -> (Timestamp, BTreeMap<i64, i64>) {
    let tx = engine.begin_read_only();
    let ts = tx.snapshot().read_ts;
    let map = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| (int(&r.values()[0]), int(&r.values()[1])))
        .collect();
    (ts, map)
}

/// The replay of `commits` (in timestamp order) up to `ts`.
fn replay(commits: &[(Timestamp, Writes)], ts: Timestamp) -> BTreeMap<i64, i64> {
    let mut state: BTreeMap<i64, i64> = (0..ACCOUNTS).map(|k| (k, INITIAL)).collect();
    for (_, writes) in commits.iter().take_while(|(c, _)| *c <= ts) {
        for (k, v) in writes {
            match v {
                Some(v) => state.insert(*k, *v),
                None => state.remove(k),
            };
        }
    }
    state
}

/// One driver's transaction: a transfer, an account opened or closed, an audit, a
/// checkpoint, a GC pass or think time, by the run's random numbers.
fn driver_op(sim: &SimExecutor, engine: &Engine, t: TableId, vfs: &SimVfs, log: &Mutex<Log>) {
    let pick = sim.random() % 100;
    match pick {
        0..55 => {
            let a = i64::try_from(sim.random() % ACCOUNTS as u64).unwrap();
            let b =
                (a + 1 + i64::try_from(sim.random() % (ACCOUNTS as u64 - 1)).unwrap()) % ACCOUNTS;
            let amount = i64::try_from(sim.random() % 20).unwrap();
            let mut tx = engine.begin();
            let ts = tx.snapshot().read_ts;
            let (ra, va) = tx.get_by_pk(t, &[Value::Int64(a)]).unwrap().unwrap();
            let (rb, vb) = tx.get_by_pk(t, &[Value::Int64(b)]).unwrap().unwrap();
            let (va, vb) = (int(&va.values()[1]), int(&vb.values()[1]));
            lock(log)
                .reads
                .extend([(ts, a, Some(va)), (ts, b, Some(vb))]);
            if let Err(e) = tx.update(t, ra, row(a, va - amount)) {
                handle_write_err(sim, e, log);
                return;
            }
            if let Err(e) = tx.update(t, rb, row(b, vb + amount)) {
                handle_write_err(sim, e, log);
                return;
            }
            commit(
                sim,
                tx,
                vec![(a, Some(va - amount)), (b, Some(vb + amount))],
                log,
            );
        }
        55..65 => {
            let k = OPENED + i64::try_from(sim.random() % 16).unwrap();
            let mut tx = engine.begin();
            let ts = tx.snapshot().read_ts;
            let found = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap();
            lock(log)
                .reads
                .push((ts, k, found.as_ref().map(|(_, r)| int(&r.values()[1]))));
            let writes = match found {
                Some((id, r)) if int(&r.values()[1]) == 0 => {
                    if let Err(e) = tx.delete(t, id) {
                        handle_write_err(sim, e, log);
                        return;
                    }
                    vec![(k, None)]
                }
                Some(_) => return,
                None => {
                    tx.insert(t, row(k, 0)).unwrap();
                    vec![(k, Some(0))]
                }
            };
            commit(sim, tx, writes, log);
        }
        65..78 => {
            let (ts, map) = scan(engine, t);
            assert_eq!(map.values().sum::<i64>(), TOTAL, "audit at {ts:?}: {map:?}");
            sim.record(&format!("audit {ts:?}"));
            lock(log).audits.push((ts, map));
        }
        78..82 => {
            engine.checkpoint().unwrap();
            sim.record("checkpoint");
        }
        82..86 => {
            let stats = engine.gc();
            sim.record(&format!("gc {stats:?}"));
        }
        86..90 => {
            // An image of the disk as a crash would leave it now.
            let acked = lock(log).commits.iter().map(|(ts, _)| *ts).max();
            let image = vfs.crash(sim.random());
            lock(log).images.push((image, acked));
            sim.record("image");
        }
        _ => sim.sleep(Duration::from_millis(sim.random() % 50)),
    }
}

fn handle_write_err(sim: &SimExecutor, err: Error, log: &Mutex<Log>) {
    match err {
        Error::WriteConflict { .. } | Error::DeadlockDetected => {
            sim.record("conflict");
            lock(log).conflicts += 1;
        }
        other => panic!("write failed: {other:?}"),
    }
}

fn commit(sim: &SimExecutor, tx: crate::Txn<'_>, writes: Writes, log: &Mutex<Log>) {
    match tx.commit() {
        Ok(Some(ts)) => {
            sim.record(&format!("commit {ts:?} {writes:?}"));
            lock(log).commits.push((ts, writes));
        }
        Ok(None) => panic!("a transaction with writes committed nothing"),
        // A concurrent ordered-index DDL refuses an older snapshot's write (ADR-0029).
        Err(Error::WriteConflict { .. } | Error::SchemaChanged { .. }) => {
            sim.record("conflict");
            lock(log).conflicts += 1;
        }
        Err(e) => panic!("commit failed: {e:?}"),
    }
}

/// One history of `seed`; returns the run's report and what it covered.
fn history(seed: u64) -> (crate::SimReport, Tally) {
    let tally = Arc::new(std::sync::Mutex::new(Tally::default()));
    let out = tally.clone();
    let report = SimExecutor::run(SimConfig::new(seed), move |sim| {
        let vfs = SimVfs::new(seed);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Arc::new(Engine::create(shared, config(sim)).unwrap());
        let (t, _) = engine.create_table(bank_table()).unwrap();
        {
            let mut tx = engine.begin();
            for k in 0..ACCOUNTS {
                tx.insert(t, row(k, INITIAL)).unwrap();
            }
            tx.commit().unwrap();
        }
        let log = Arc::new(Mutex::new(Log::default()));
        let drivers: Vec<_> = (0..DRIVERS)
            .map(|d| {
                let (sim, engine, vfs, log) =
                    (sim.clone(), engine.clone(), vfs.clone(), log.clone());
                sim.clone().spawn_driver(move || {
                    for op in 0..OPS {
                        if d == 0 && op == OPS / 2 {
                            // An index built online while the others write.
                            engine
                                .create_ordered_index("bank_v", t, vec![ColumnId::new(1)], false)
                                .unwrap();
                            sim.record("index");
                        }
                        if d == 1 && op == OPS / 3 {
                            // A bitmap index, maintained by its own task.
                            engine
                                .create_index("bank_v_bitmap", t, ColumnId::new(1))
                                .unwrap();
                            sim.record("bitmap");
                        }
                        driver_op(&sim, &engine, t, &vfs, &log);
                    }
                })
            })
            .collect();
        for d in drivers {
            d.join().unwrap();
        }
        let mut log = Arc::try_unwrap(log)
            .ok()
            .expect("the drivers are done")
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        log.commits.sort_by_key(|(ts, _)| *ts);
        for (ts, k, v) in &log.reads {
            assert_eq!(
                replay(&log.commits, *ts).get(k).copied(),
                *v,
                "read of {k} at {ts:?}"
            );
        }
        for (ts, map) in &log.audits {
            assert_eq!(&replay(&log.commits, *ts), map, "audit at {ts:?}");
        }
        let (ts, live) = scan(&engine, t);
        assert_eq!(replay(&log.commits, ts), live, "final state at {ts:?}");
        *out.lock().unwrap() = Tally {
            commits: log.commits.len(),
            conflicts: log.conflicts,
            audits: log.audits.len(),
            images: log.images.len() + 1,
        };
        let last = log.commits.last().map(|(ts, _)| *ts);
        log.images.push((vfs.crash(sim.random()), last));
        drop(engine);
        for (image, acked) in log.images {
            let shared: Arc<dyn Vfs> = Arc::new(image);
            let recovered = Engine::open(shared, config(sim)).unwrap();
            let (_, state) = scan(&recovered, t);
            let prefix = std::iter::once(Timestamp::ZERO)
                .chain(log.commits.iter().map(|(ts, _)| *ts))
                .filter(|ts| acked.is_none_or(|a| *ts >= a))
                .find(|ts| replay(&log.commits, *ts) == state);
            assert!(
                prefix.is_some(),
                "recovered state is no prefix holding every commit acknowledged before the image (up to {acked:?}): {state:?}"
            );
            sim.record(&format!("recovered {prefix:?}"));
        }
    });
    let tally = *tally.lock().unwrap();
    (report, tally)
}

#[test]
fn shuttle_sim_bank_history_reproduces_and_holds_its_oracles() {
    let mut seeds = rizzdb_seed::history_seeds(8);
    seeds.truncate(if rizzdb_seed::env_seed().is_some() {
        1
    } else {
        8
    });
    let mut total = Tally::default();
    let mut progress = BTreeMap::new();
    let shuttle = |test: &str| rizzdb_seed::shuttle_command("rizzdb-txn", test);
    rizzdb_seed::for_seeds_reproducing(seeds, shuttle, |seed| {
        let (first, tally) = history(seed);
        assert_eq!(
            first,
            history(seed).0,
            "seed {seed}: the same seed, the same run"
        );
        if std::env::var_os("SIM_LOG").is_some() {
            eprintln!("seed {seed}: {tally:?} {first:?}");
        }
        total.commits += tally.commits;
        total.conflicts += tally.conflicts;
        total.audits += tally.audits;
        total.images += tally.images;
        for (kind, n) in first.progress {
            *progress.entry(kind).or_insert(0) += n;
        }
    });
    if rizzdb_seed::env_seed().is_some() {
        return;
    }
    // What the histories exercise (summed over the seeds, so one quiet seed passes).
    assert!(total.conflicts > 0 && total.audits > 0, "{total:?}");
    for kind in ["storage", "checkpoint", "build", "gc", "index"] {
        assert!(
            progress.get(kind).is_some_and(|n| *n > 0),
            "no {kind} progress: {progress:?}"
        );
    }
}

fn swarm_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("swarm_docs"),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
            ColumnDef {
                name: "meta".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn swarm_config(sim: &Arc<SimExecutor>, storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        maintenance: Maintenance::Executor(sim.clone()),
        clock: sim.clock(),
        durable: DurableConfig {
            segment_size: 2048,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            checkpoint_wal_bytes: 2 << 10,
            max_open_runs: 4,
            ..LsmConfig::tiny()
        },
        inline_value_threshold: 48,
        write_set_spill_bytes: 256,
        gc_interval: Duration::from_millis(50),
        ..EngineConfig::default()
    }
}

fn whole_engine_swarm_seed(seed: u64) -> crate::SimReport {
    let storage = if seed % 2 == 0 {
        RowStorage::Lsm
    } else {
        RowStorage::Column
    };
    SimExecutor::run(SimConfig::new(seed), move |sim| {
        let vfs = SimVfs::new(seed);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Arc::new(Engine::create(shared, swarm_config(sim, storage)).unwrap());
        let (t, _) = engine.create_table(swarm_table()).unwrap();
        let (_ord, _) = engine
            .create_ordered_index("ix_swarm_cat", t, vec![ColumnId::new(1)], false)
            .unwrap();
        let (_bm, _) = engine
            .create_index("ix_swarm_cat_bm", t, ColumnId::new(1))
            .unwrap();
        let (_jbm, _) = engine
            .create_json_bitmap_index("ix_swarm_jbm", t, ColumnId::new(3))
            .unwrap();
        let (_fts, _) = engine
            .create_fulltext_index("ix_swarm_fts", t, vec![ColumnId::new(2)])
            .unwrap();

        let acked: Arc<Mutex<BTreeMap<i64, (i64, String)>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let backup_vfs = Arc::new(SimVfs::new(seed ^ 0xBACC_0001));
        let backup_done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Stage 1: concurrent writers (blobs, JSON, chunked batches, row locks, backup, GC).
        let drivers: Vec<_> = (0..3usize)
            .map(|d| {
                let (sim, engine, acked, backup_vfs, backup_done) = (
                    sim.clone(),
                    engine.clone(),
                    acked.clone(),
                    backup_vfs.clone(),
                    backup_done.clone(),
                );
                sim.clone().spawn_driver(move || {
                    for step in 0..32usize {
                        let key = i64::try_from(sim.random() % 10).unwrap();
                        let cat = key % 4;
                        let body = if step % 3 == 0 {
                            format!("alpha blob-{d}-{step}-{}", "x".repeat(96))
                        } else {
                            format!("alpha short-{d}-{step}")
                        };
                        let meta =
                            rizzdb_core::Json::parse(&format!(r#"{{"tag":"t{}","d":{d}}}"#, cat))
                                .unwrap();
                        let row = Row::new(vec![
                            Value::Int64(key),
                            Value::Int64(cat),
                            Value::text(&body),
                            Value::Json(meta),
                        ]);

                        let mut tx = engine.begin();
                        let existing = match tx.get_by_pk(t, &[Value::Int64(key)]) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if let Some((rid, _)) = existing {
                            if step % 5 == 0 {
                                let _ = tx.lock_row(
                                    t,
                                    rid,
                                    rizzdb_core::LockMode::Exclusive,
                                    rizzdb_core::LockWait::NoWait,
                                );
                            }
                            if tx.update(t, rid, row).is_err() {
                                continue;
                            }
                        } else if tx.insert(t, row).is_err() {
                            continue;
                        }
                        if tx.commit().is_ok() {
                            lock(&acked).insert(key, (cat, body));
                        }
                        if d == 0
                            && step == 16
                            && !backup_done.swap(true, std::sync::atomic::Ordering::AcqRel)
                        {
                            let _ = engine.backup(backup_vfs.clone(), crate::BackupOptions {});
                            sim.record("backup");
                        }
                        if step % 11 == 0 {
                            let _ = engine.gc();
                        }
                    }
                })
            })
            .collect();
        for d in drivers {
            d.join().unwrap();
        }

        // Stage 2: brief fault injection window (swarm-selected transient fault), then clear all
        // faults and verify liveness (engine recovers or continues and makes forward progress).
        match seed % 3 {
            0 => vfs.fail_writes(0.35),
            1 => vfs.set_enospc(true),
            _ => vfs.fail_syncs(0.35),
        }
        for step in 0..8usize {
            let mut tx = engine.begin();
            let key = 100 + i64::try_from(step).unwrap();
            let row = Row::new(vec![
                Value::Int64(key),
                Value::Int64(1),
                Value::text(&format!("alpha fault-{step}-{}", "y".repeat(80))),
                Value::Json(rizzdb_core::Json::parse(r#"{"tag":"t1"}"#).unwrap()),
            ]);
            if tx.insert(t, row).is_ok() {
                let _ = tx.commit();
            }
        }
        // Disable all faults -> liveness recovery phase.
        vfs.fail_writes(0.0);
        vfs.fail_syncs(0.0);
        vfs.set_enospc(false);

        let was_poisoned = engine.poisoned();
        drop(engine);

        let recovered_vfs = if was_poisoned {
            vfs.crash(seed ^ 0xFA01)
        } else {
            vfs
        };
        let live = Engine::open(Arc::new(recovered_vfs), swarm_config(sim, storage)).unwrap();
        // Liveness assertion: after faults stop and clean/crash reopen, fresh commits, reads,
        // checkpoint, and GC must all succeed.
        let liveness_key = 999i64;
        let mut ltx = live.begin();
        ltx.insert(
            t,
            Row::new(vec![
                Value::Int64(liveness_key),
                Value::Int64(3),
                Value::text(&format!("alpha liveness-ok-{}", "z".repeat(80))),
                Value::Json(rizzdb_core::Json::parse(r#"{"tag":"live"}"#).unwrap()),
            ]),
        )
        .unwrap();
        ltx.commit().unwrap();
        live.checkpoint().unwrap();
        let _ = live.gc();

        let ro = live.begin_read_only();
        let found = ro.get_by_pk(t, &[Value::Int64(liveness_key)]).unwrap();
        assert!(
            found.is_some(),
            "liveness commit not readable after post-fault recovery"
        );
        drop(ro);
        drop(live);

        // If online backup completed, verify it opens cleanly and is readable.
        if backup_done.load(std::sync::atomic::Ordering::Acquire)
            && !backup_vfs.list().unwrap().is_empty()
        {
            let b_eng = Engine::open(backup_vfs, swarm_config(sim, storage)).unwrap();
            let bro = b_eng.begin_read_only();
            let _ = bro.scan(t).unwrap();
        }
    })
}

#[test]
fn shuttle_sim_whole_engine_swarm_faults_and_liveness() {
    let mut seeds = rizzdb_seed::history_seeds(4);
    seeds.truncate(if rizzdb_seed::env_seed().is_some() {
        1
    } else {
        4
    });
    let shuttle = |test: &str| rizzdb_seed::shuttle_command("rizzdb-txn", test);
    rizzdb_seed::for_seeds_reproducing(seeds, shuttle, |seed| {
        let first = whole_engine_swarm_seed(seed);
        assert_eq!(
            first,
            whole_engine_swarm_seed(seed),
            "seed {seed}: whole-engine SimExecutor history must be deterministic"
        );
    });
}
