//! Owned sessions and the engine's close (docs/internals/mvcc-and-transactions.md): owned transactions move
//! between real threads (`owned_txns_cross_threads`), and 1 000 closes race 8 writers, one of
//! them held in a write stall (`close_stress`): no acknowledged commit is lost, a commit
//! refused with `Closed` is not there either, and nothing is written after the close.

#![allow(clippy::unwrap_used)]
// The test is about leaving the engine's borrow: owned transactions move into
// `std::thread::spawn` threads (not scoped), which ADR-0011 forbids engine code only.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_model::seed;
use rizzdb_txn::{
    Engine, EngineConfig, EngineInner, LsmConfig, OwnedTxn, Session, TestHooks, WorkerPool,
};

fn table(name: &str) -> TableDefInput {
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
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

/// The rows of `t` as the model's key → value map.
fn contents(tx: &OwnedTxn, t: TableId) -> BTreeMap<i64, Row> {
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => (k, r),
            _ => panic!("int keys"),
        })
        .collect()
}

fn keys_of(e: &EngineInner, t: TableId) -> BTreeSet<i64> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

/// Owned transactions begun on one thread are moved into spawned threads, read and commit
/// there (one is handed from a thread to another before it commits), and a read-only one keeps
/// its snapshot on another thread; the result equals the model.
#[test]
fn owned_txns_cross_threads() {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let s: Session = e.session();
    let mut model = BTreeMap::new();
    let mut seed_tx = s.begin().unwrap();
    for k in 0..10 {
        seed_tx.insert(t, row(k)).unwrap();
        model.insert(k, row(k));
    }
    seed_tx.commit().unwrap();
    let before = model.clone();
    let reader = s.begin_read_only().unwrap();
    // Four writers, each with a transaction begun here and moved to its thread. All four
    // begin before the first thread starts, so none can see another's commit.
    let txns: Vec<_> = (1..=4i64).map(|w| (w, s.begin().unwrap())).collect();
    let writers: Vec<_> = txns
        .into_iter()
        .map(|(w, tx)| {
            std::thread::spawn(move || {
                let mut tx = tx;
                assert_eq!(contents(&tx, t).len(), 10, "the snapshot of its begin");
                for k in w * 100..w * 100 + 25 {
                    tx.insert(t, row(k)).unwrap();
                }
                tx.commit().unwrap().unwrap()
            })
        })
        .collect();
    for w in 1..=4i64 {
        for k in w * 100..w * 100 + 25 {
            model.insert(k, row(k));
        }
    }
    // A transaction begun on one thread, handed to another, which commits it.
    let (send, receive) = std::sync::mpsc::channel::<OwnedTxn>();
    let s2 = s.clone();
    let producer = std::thread::spawn(move || {
        let mut tx = s2.begin().unwrap();
        tx.insert(t, row(1_000)).unwrap();
        send.send(tx).unwrap();
    });
    let consumer = std::thread::spawn(move || {
        let mut tx = receive.recv().unwrap();
        tx.insert(t, row(1_001)).unwrap();
        tx.commit().unwrap().unwrap()
    });
    model.insert(1_000, row(1_000));
    model.insert(1_001, row(1_001));
    let mut commits: Vec<_> = writers.into_iter().map(|h| h.join().unwrap()).collect();
    producer.join().unwrap();
    commits.push(consumer.join().unwrap());
    let distinct: BTreeSet<_> = commits.iter().collect();
    assert_eq!(distinct.len(), commits.len(), "one timestamp per commit");
    // The read-only transaction, moved to a thread, still reads its snapshot.
    let old = std::thread::spawn(move || contents(&reader, t))
        .join()
        .unwrap();
    assert_eq!(old, before);
    let now = s.begin_read_only().unwrap();
    assert_eq!(contents(&now, t), model);
}

/// Writers of the stress iteration.
const WRITERS: usize = 8;

/// One iteration of `close_stress`: 8 writers (writer 0 on table `s`, whose storage task is
/// held inside its first flush until the close, so writer 0 stalls; the others on `w`) race the
/// `Engine`'s drop. Every commit acknowledged before the close is recovered after a crash, no
/// commit refused with `Closed` is, and nothing is appended, created or removed after the
/// close returned.
fn close_iteration(executor: &Arc<WorkerPool>, seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let vfs = SimVfs::new(seed);
    let config = || EngineConfig {
        durable: DurableConfig {
            segment_size: 4 << 10,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::default().with_memtable_bytes(2 << 10),
        test: TestHooks {
            work_batch: 16,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let mut cfg = config();
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(executor.clone());
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (stalled, _) = e.create_table(table("s")).unwrap();
    let (other, _) = e.create_table(table("w")).unwrap();
    e.checkpoint().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let lsm = e.lsm_status(stalled).is_some();
    if lsm {
        let r = release.clone();
        let hook = move || {
            while !r.load(SeqCst) {
                std::thread::sleep(Duration::from_micros(200));
            }
        };
        e.set_lsm_flush_hook(stalled, Some(Arc::new(hook))).unwrap();
    }
    let s = e.session();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let s = s.clone();
            let t = if w == 0 { stalled } else { other };
            let rows = rng.random_range(1..4);
            std::thread::spawn(move || {
                let mut acked = Vec::new();
                let base = i64::try_from(w).unwrap() * 1_000_000;
                for n in 0.. {
                    let mut tx = match s.begin() {
                        Ok(tx) => tx,
                        Err(Error::Closed) => break,
                        Err(e) => panic!("begin: {e:?}"),
                    };
                    let keys: Vec<i64> = (0..rows).map(|j| base + n * 8 + j).collect();
                    for k in &keys {
                        tx.insert(t, row(*k)).unwrap();
                    }
                    match tx.commit() {
                        Ok(_) => acked.extend(keys),
                        Err(Error::Closed) => break,
                        Err(e) => panic!("writer {w}: {e:?}"),
                    }
                }
                acked
            })
        })
        .collect();
    if lsm {
        // Writer 0 is held in a write stall (its table's flush waits for the close).
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while e.lsm_stats().stalls == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "writer 0 never stalled"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    std::thread::sleep(Duration::from_micros(rng.random_range(0..2_000)));
    let dropper = std::thread::spawn(move || drop(e));
    while !s.is_closed() {
        std::thread::yield_now();
    }
    release.store(true, SeqCst);
    dropper.join().unwrap();
    let files = vfs.list().unwrap();
    let appended = vfs.appended_bytes("");
    let acked: Vec<Vec<i64>> = writers.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        vfs.list().unwrap(),
        files,
        "no file created or removed after the close"
    );
    assert_eq!(
        vfs.appended_bytes(""),
        appended,
        "nothing appended after the close"
    );
    assert!(s.begin().is_err());
    drop(s); // the last reference: the engine's state drops and releases the lock
    assert_eq!(vfs.appended_bytes(""), appended, "nothing at the last drop");
    let crashed = vfs.crash(seed ^ 1);
    let e = Engine::open(shared(&crashed), config()).unwrap();
    let mut expected_s = BTreeSet::new();
    let mut expected_w = BTreeSet::new();
    for (w, keys) in acked.into_iter().enumerate() {
        if w == 0 {
            expected_s.extend(keys);
        } else {
            expected_w.extend(keys);
        }
    }
    assert_eq!(
        keys_of(&e, stalled),
        expected_s,
        "the stalled writer's commits"
    );
    assert_eq!(keys_of(&e, other), expected_w, "the other writers' commits");
}

/// Exit 6's targeted stress: 1 000 iterations of 8 writers and a close, one writer held in a
/// write stall (`RIZZDB_SEED` reruns one).
#[test]
fn close_stress() {
    let executor = WorkerPool::new(2);
    seed::for_each_seed(1_000, |s| close_iteration(&executor, s));
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
}
