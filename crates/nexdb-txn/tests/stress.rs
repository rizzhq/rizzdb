//! Exit criteria 2 and 3: real threads run transactions concurrently with GC, historical reads
//! and checkpoints; the recorded history, sequentialized by commit order, must be reproduced
//! exactly by the reference model.

// ADR 0011 allows real threads in non-deterministic stress tests.
#![allow(clippy::disallowed_methods, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use nexdb_core::{Error, Row, TableId, Timestamp, Value};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::history::{Op, OpResult, RowSpec, items_table};
use nexdb_model::{Model, ModelTxn, seed};
use nexdb_txn::{Engine, EngineConfig, TestHooks, Txn};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const ITEMS: TableId = TableId::ZERO;

/// Sets the flag when dropped, so background loops stop even when an assertion in the scope
/// panics (otherwise `thread::scope` would wait on them forever).
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
const KEYS: i64 = 8;

/// Seeds the maintenance stress tests run at least and at most.
const MIN_SEEDS: u64 = 20;
const MAX_SEEDS: u64 = 400;

fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 1 << 16,
            phase_probe: None,
            ..DurableConfig::default()
        },
        ..EngineConfig::default()
    }
}

fn spec(rng: &mut ChaCha8Rng) -> RowSpec {
    RowSpec {
        category: Arc::from("c"),
        value: Some(f64::from(rng.random_range(0..100))),
        payload: None,
    }
}

enum End {
    Commit {
        result: Result<Option<Timestamp>, Error>,
        decided_at: Option<Timestamp>,
    },
    Abort,
}

struct TxnRecord {
    thread: usize,
    read_ts: Timestamp,
    ops: Vec<(Op, OpResult)>,
    end: End,
}

/// Runs one data op on the engine with the Phase 0 executor's semantics.
fn run_op(txn: &mut Txn<'_>, op: &Op) -> OpResult {
    let lookup = |txn: &Txn<'_>, key: i64| {
        txn.get_by_pk(ITEMS, &[Value::Int64(key)])
            .unwrap()
            .map(|(id, _)| id)
    };
    match op {
        Op::Insert { key, row, .. } => match txn.insert(ITEMS, row.to_row(*key)) {
            Ok(id) => OpResult::Inserted(id),
            Err(e) => OpResult::Failed(e),
        },
        Op::Update { key, row, .. } => match lookup(txn, *key) {
            None => OpResult::KeyNotVisible,
            Some(id) => match txn.update(ITEMS, id, row.to_row(*key)) {
                Ok(()) => OpResult::Done,
                Err(e) => OpResult::Failed(e),
            },
        },
        Op::Delete { key, .. } => match lookup(txn, *key) {
            None => OpResult::KeyNotVisible,
            Some(id) => match txn.delete(ITEMS, id) {
                Ok(()) => OpResult::Done,
                Err(e) => OpResult::Failed(e),
            },
        },
        Op::GetByPk { key, .. } => {
            OpResult::Row(txn.get_by_pk(ITEMS, &[Value::Int64(*key)]).unwrap())
        }
        Op::Scan { .. } => OpResult::Rows(txn.scan(ITEMS).unwrap()),
        _ => unreachable!("not a data op"),
    }
}

/// Runs `txns` random transactions and records what the engine answered.
///
/// Workers start together at `start` and yield before each commit, so their transactions
/// overlap even when the threads share a few busy cores (otherwise a worker can finish all its
/// transactions within one time slice).
fn worker(
    engine: &Engine,
    start: &Barrier,
    thread: usize,
    seed: u64,
    txns: usize,
) -> Vec<TxnRecord> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (thread as u64).wrapping_mul(0x9e37_79b9));
    let mut out = Vec::new();
    start.wait();
    for _ in 0..txns {
        let mut txn = engine.begin();
        let read_ts = txn.snapshot().read_ts;
        let mut ops = Vec::new();
        for _ in 0..rng.random_range(1..6) {
            let key = rng.random_range(0..KEYS);
            let op = match rng.random_range(0..100) {
                0..30 => Op::Insert {
                    txn: 0,
                    key,
                    row: spec(&mut rng),
                },
                30..55 => Op::Update {
                    txn: 0,
                    key,
                    row: spec(&mut rng),
                },
                55..70 => Op::Delete { txn: 0, key },
                70..90 => Op::GetByPk { txn: 0, key },
                _ => Op::Scan { txn: 0 },
            };
            let result = run_op(&mut txn, &op);
            ops.push((op, result));
        }
        std::thread::yield_now();
        let end = if rng.random_bool(0.1) {
            txn.abort();
            End::Abort
        } else {
            // Phase 20: mixed durability; the model is indifferent (no crash here).
            if rng.random_bool(0.3) {
                txn.set_durability(nexdb_txn::Durability::Async);
            }
            let (result, trace) = txn.commit_traced();
            if let Some(t) = trace {
                assert!(t.visible <= t.assigned, "visible_ts <= assigned_ts");
            }
            // Validated against every commit up to `assigned_ts`, in-flight ones included.
            End::Commit {
                result,
                decided_at: trace.map(|t| t.assigned),
            }
        };
        out.push(TxnRecord {
            thread,
            read_ts,
            ops,
            end,
        });
    }
    out
}

/// Replays one data op on the model, mirroring engine-assigned `RowId`s.
fn replay_op(model: &mut Model, txn: &mut ModelTxn, op: &Op, recorded: &OpResult) -> OpResult {
    let lookup = |txn: &ModelTxn, model: &Model, key: i64| {
        txn.get_by_pk(model, ITEMS, &[Value::Int64(key)])
            .unwrap()
            .map(|(id, _)| id)
    };
    match (op, recorded) {
        (Op::Insert { key, row, .. }, OpResult::Inserted(id)) => {
            match txn.insert_as(model, ITEMS, *id, row.to_row(*key)) {
                Ok(()) => OpResult::Inserted(*id),
                Err(e) => OpResult::Failed(e),
            }
        }
        (Op::Insert { key, row, .. }, _) => match txn.insert(model, ITEMS, row.to_row(*key)) {
            Ok(id) => OpResult::Inserted(id),
            Err(e) => OpResult::Failed(e),
        },
        (Op::Update { key, row, .. }, _) => match lookup(txn, model, *key) {
            None => OpResult::KeyNotVisible,
            Some(id) => match txn.update(model, ITEMS, id, row.to_row(*key)) {
                Ok(()) => OpResult::Done,
                Err(e) => OpResult::Failed(e),
            },
        },
        (Op::Delete { key, .. }, _) => match lookup(txn, model, *key) {
            None => OpResult::KeyNotVisible,
            Some(id) => match txn.delete(model, ITEMS, id) {
                Ok(()) => OpResult::Done,
                Err(e) => OpResult::Failed(e),
            },
        },
        (Op::GetByPk { key, .. }, _) => {
            OpResult::Row(txn.get_by_pk(model, ITEMS, &[Value::Int64(*key)]).unwrap())
        }
        (Op::Scan { .. }, _) => OpResult::Rows(txn.scan(model, ITEMS).unwrap()),
        _ => unreachable!(),
    }
}

fn verify(records: &[TxnRecord]) -> Model {
    // Engine-reported facts.
    let mut committed: Vec<(Timestamp, Timestamp)> = records
        .iter()
        .filter_map(|r| match &r.end {
            End::Commit {
                result: Ok(Some(ts)),
                decided_at,
            } => Some((*ts, decided_at.unwrap())),
            _ => None,
        })
        .collect();
    committed.sort();
    for (i, (ts, decided)) in committed.iter().enumerate() {
        assert_eq!(
            ts.get(),
            i as u64 + 2,
            "successful commit timestamps are dense"
        );
        assert_eq!(
            *ts,
            decided.next(),
            "a commit is decided at the previous timestamp"
        );
    }
    let mut last_own: HashMap<usize, Timestamp> = HashMap::new();
    for r in records {
        let last = last_own.entry(r.thread).or_insert(Timestamp::ZERO);
        assert!(
            r.read_ts >= *last,
            "a thread's snapshot includes its own last commit"
        );
        if let End::Commit {
            result: Ok(Some(ts)),
            ..
        } = &r.end
        {
            *last = *ts;
        }
    }

    // Sequentialize: (position, phase) with phases Begin 0, ops 1, other ends 2, successful commit 3.
    let mut events: Vec<((u64, u8), usize, usize)> = Vec::new(); // (key, txn index, step)
    for (i, r) in records.iter().enumerate() {
        events.push(((r.read_ts.get(), 0), i, 0));
        events.push(((r.read_ts.get(), 1), i, 1));
        let end = match &r.end {
            End::Commit {
                result: Ok(Some(ts)),
                ..
            } => (ts.get() - 1, 3),
            End::Commit {
                decided_at: Some(d),
                ..
            } => (d.get(), 2),
            _ => (r.read_ts.get(), 2),
        };
        events.push((end, i, 2));
    }
    events.sort();

    let mut model = Model::new();
    model.create_table(items_table()).unwrap();
    let mut open: HashMap<usize, ModelTxn> = HashMap::new();
    for (_, i, step) in events {
        let r = &records[i];
        match step {
            0 => {
                let txn = model.begin();
                assert_eq!(
                    txn.snapshot().read_ts,
                    r.read_ts,
                    "txn {i} begins at its read_ts"
                );
                open.insert(i, txn);
            }
            1 => {
                let mut txn = open.remove(&i).unwrap();
                for (op, recorded) in &r.ops {
                    let replayed = replay_op(&mut model, &mut txn, op, recorded);
                    assert_eq!(&replayed, recorded, "txn {i} op {op:?}");
                }
                open.insert(i, txn);
            }
            _ => {
                let txn = open.remove(&i).unwrap();
                match &r.end {
                    End::Abort => model.abort(txn),
                    End::Commit { result, .. } => {
                        assert_eq!(&model.commit(txn), result, "txn {i} commit")
                    }
                }
            }
        }
    }
    model.check_invariants();
    model
}

#[test]
fn concurrent_transactions_match_the_model() {
    let mut conflicts = 0usize;
    let mut overlapping = 0usize;
    // Rounds of 200 histories until the interleaving asserted below is reached (capped), since
    // it depends on scheduling; one history with `NEXDB_SEED`.
    let rounds = if seed::env_seed().is_some() { 1 } else { 10 };
    for _ in 0..rounds {
        seed::for_each_seed(200, |s| {
            let mut rng = ChaCha8Rng::seed_from_u64(s);
            // Phase 20: every fourth history runs 16 writers (group commit with in-flight
            // commits validated against `assigned_ts`).
            let threads = if s % 4 == 0 {
                16
            } else {
                rng.random_range(4..=8)
            };
            let vfs = SimVfs::new(s);
            let engine = Engine::create(Arc::new(vfs), config()).unwrap();
            let _validator = nexdb_txn::testing::ShadowValidator::attach(&engine).unwrap();
            engine.create_table(items_table()).unwrap();
            let done = AtomicBool::new(false);
            let start = Barrier::new(threads);
            let (records, historical): (Vec<TxnRecord>, Vec<(Timestamp, Vec<_>)>) =
                std::thread::scope(|scope| {
                    let _stop = StopOnDrop(&done);
                    let maintenance = scope.spawn(|| {
                        let mut seen = Vec::new();
                        let mut n = 0u64;
                        while !done.load(Ordering::Acquire) {
                            engine.gc();
                            let visible = engine.visible_ts().get();
                            if let Ok(view) =
                                engine.read_at(Timestamp::new(visible.saturating_sub(2)))
                            {
                                seen.push((view.snapshot().read_ts, view.scan(ITEMS).unwrap()));
                            }
                            n += 1;
                            if n.is_multiple_of(50) {
                                engine.checkpoint().unwrap();
                            }
                            std::thread::yield_now();
                        }
                        seen
                    });
                    let workers: Vec<_> = (0..threads)
                        .map(|t| {
                            (
                                t,
                                scope.spawn({
                                    let (e, start) = (&engine, &start);
                                    move || worker(e, start, t, s, 25)
                                }),
                            )
                        })
                        .collect();
                    let records = workers
                        .into_iter()
                        .flat_map(|(_, h)| h.join().unwrap())
                        .collect();
                    done.store(true, Ordering::Release);
                    (records, maintenance.join().unwrap())
                });
            let model = verify(&records);
            for (ts, rows) in &historical {
                assert_eq!(
                    rows,
                    &model.scan_at(ITEMS, *ts).unwrap(),
                    "concurrent read_at at {ts}"
                );
            }
            assert_eq!(engine.pin_count(), 0);
            conflicts += records
                .iter()
                .filter(|r| {
                    matches!(
                        r.end,
                        End::Commit {
                            result: Err(Error::WriteConflict { .. }),
                            ..
                        }
                    )
                })
                .count();
            // A transaction overlapped another if a commit landed between its snapshot and its own
            // decision point.
            overlapping += records
                .iter()
                .filter(
                    |r| matches!(r.end, End::Commit { decided_at: Some(d), .. } if d > r.read_ts),
                )
                .count();
        });
        if overlapping > 1_000 && conflicts > 100 {
            break;
        }
    }
    if seed::env_seed().is_none() {
        eprintln!("conflicts {conflicts}, overlapping transactions {overlapping}");
        assert!(
            overlapping > 1_000,
            "threads must actually interleave: {overlapping}"
        );
        assert!(
            conflicts > 100,
            "concurrent writers must conflict: {conflicts}"
        );
    }
}

#[test]
fn readers_never_see_a_partial_transfer() {
    let engine = Engine::create(Arc::new(SimVfs::new(1)), config()).unwrap();
    let _validator = nexdb_txn::testing::ShadowValidator::attach(&engine).unwrap();
    engine.create_table(items_table()).unwrap();
    let mut txn = engine.begin();
    let row = |key: i64, value: f64| {
        Row::new(vec![
            Value::Int64(key),
            Value::text("c"),
            Value::float(value),
            Value::Null,
        ])
    };
    let a = txn.insert(ITEMS, row(1, 100.0)).unwrap();
    let b = txn.insert(ITEMS, row(2, 0.0)).unwrap();
    txn.commit().unwrap();
    let value = |r: &Row| match r.values()[2] {
        Value::Float64(f) => f.get(),
        _ => unreachable!(),
    };
    std::thread::scope(|scope| {
        for w in 0..4u64 {
            let e = &engine;
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(w);
                for _ in 0..300 {
                    let mut txn = e.begin();
                    let ra = txn.get(ITEMS, a).unwrap().unwrap();
                    let rb = txn.get(ITEMS, b).unwrap().unwrap();
                    let amount = f64::from(rng.random_range(-5..=5));
                    txn.update(ITEMS, a, row(1, value(&ra) - amount)).unwrap();
                    txn.update(ITEMS, b, row(2, value(&rb) + amount)).unwrap();
                    let _ = txn.commit(); // conflicts are expected and fine
                }
            });
        }
        for _ in 0..4 {
            let e = &engine;
            scope.spawn(move || {
                for _ in 0..500 {
                    let rows = e.begin().scan(ITEMS).unwrap();
                    let sum: f64 = rows.iter().map(|(_, r)| value(r)).sum();
                    assert!(
                        (sum - 100.0).abs() < 1e-9,
                        "partial transfer visible: sum {sum}"
                    );
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..200 {
                engine.gc();
                std::thread::yield_now();
            }
        });
    });
    assert!(
        engine.visible_ts() > Timestamp::new(2),
        "some transfers committed"
    );
}

/// Phase 4, exit criterion 6, and Phase 11, exit criteria 1 and 7: with a real maintenance
/// thread, 4 writers, GC every 2 ms (rewrites and index prune installs, `work_batch = 7`),
/// compactions, run merges and checkpoints, 4 readers run forced column scans and forced index
/// lookups and facet counts at fresh snapshots without waiting: once the projection and the
/// index are attached, every forced read is answered and equals the row path at the same
/// snapshot (the row path is itself verified against the model by
/// `concurrent_transactions_match_the_model`).
#[test]
fn projection_scans_under_concurrency() {
    use nexdb_core::ColumnId;
    use nexdb_txn::ThreadExecutor;
    let (mut answered, mut compactions, mut rewrites, mut merges) = (0usize, 0usize, 0usize, 0u64);
    let (mut index_answered, mut prune_installs) = (0usize, 0u64);
    // At least 20 seeds, then more until the coverage asserted below is reached (capped): how
    // much maintenance runs between the writers' commits depends on the machine's load.
    for seed in 0..MAX_SEEDS {
        if seed >= MIN_SEEDS
            && compactions >= 20
            && rewrites >= 20
            && merges >= 20
            && prune_installs >= 20
        {
            break;
        }
        let executor = ThreadExecutor::new();
        let config = EngineConfig {
            block_rows: 8,
            executor: Some(executor.clone()),
            test: TestHooks {
                work_batch: 7,
                ..config().test
            },
            ..config()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(seed)), config).unwrap();
        let _validator = nexdb_txn::testing::ShadowValidator::attach(&engine).unwrap();
        engine.create_table(items_table()).unwrap();
        let (p, _) = engine
            .create_projection("p", ITEMS, vec![ColumnId::ZERO, ColumnId::new(2)])
            .unwrap();
        let (i, _) = engine.create_index("i", ITEMS, ColumnId::new(1)).unwrap();
        assert!(engine.wait_for_coverage(
            p,
            engine.visible_ts(),
            std::time::Duration::from_secs(10)
        ));
        assert!(engine.wait_for_index(i, engine.visible_ts(), std::time::Duration::from_secs(10)));
        let done = AtomicBool::new(false);
        let (a, ia) = std::thread::scope(|scope| {
            let _stop = StopOnDrop(&done);
            for w in 0..4u64 {
                let e = &engine;
                scope.spawn(move || {
                    let mut rng = ChaCha8Rng::seed_from_u64(seed * 31 + w);
                    for _ in 0..150 {
                        let mut txn = e.begin();
                        let key = rng.random_range(0..32);
                        let mut spec = spec(&mut rng);
                        spec.category = Arc::from(["a", "b", "c"][rng.random_range(0..3)]);
                        let row = spec.to_row(key);
                        match txn.get_by_pk(ITEMS, &[Value::Int64(key)]).unwrap() {
                            Some((id, _)) if rng.random_bool(0.3) => txn.delete(ITEMS, id).unwrap(),
                            Some((id, _)) => txn.update(ITEMS, id, row).unwrap(),
                            None => {
                                txn.insert(ITEMS, row).unwrap();
                            }
                        }
                        let _ = txn.commit();
                        std::thread::yield_now();
                    }
                });
            }
            scope.spawn(|| {
                let mut round = 0u32;
                while !done.load(Ordering::Acquire) {
                    if round.is_multiple_of(8) {
                        engine.compact(p);
                    }
                    if round.is_multiple_of(16) {
                        engine.checkpoint().unwrap();
                    }
                    engine.gc();
                    round += 1;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            });
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    let e = &engine;
                    scope.spawn(move || {
                        let (mut answered, mut index_answered) = (0, 0);
                        for round in 0..100 {
                            let txn = e.begin_read_only();
                            let ts = txn.snapshot().read_ts;
                            let batch = txn
                                .scan_projection(p, None)
                                .unwrap_or_else(|err| panic!("fresh snapshot {ts}: {err:?}"));
                            assert_eq!(batch, txn.scan_projected(p, None).unwrap(), "at {ts}");
                            answered += 1;
                            let v = Value::text(["a", "b", "c"][round % 3]);
                            let rows = txn
                                .index_lookup(i, &v)
                                .unwrap_or_else(|err| panic!("index at {ts}: {err:?}"));
                            assert_eq!(rows, txn.lookup_by_scan(i, &v).unwrap(), "at {ts}");
                            let facets = txn
                                .facet_counts(i)
                                .unwrap_or_else(|err| panic!("facets at {ts}: {err:?}"));
                            assert_eq!(facets, txn.facets_by_scan(i).unwrap(), "at {ts}");
                            index_answered += 1;
                            std::thread::yield_now();
                        }
                        (answered, index_answered)
                    })
                })
                .collect();
            let total = readers
                .into_iter()
                .map(|h| h.join().unwrap())
                .fold((0, 0), |(a, b), (x, y)| (a + x, b + y));
            done.store(true, Ordering::Release);
            total
        });
        answered += a;
        index_answered += ia;
        prune_installs += engine.sync_stats().prune_installs.load(Ordering::Relaxed);
        let st = engine.projection_stats();
        compactions += st.compactions.load(Ordering::Relaxed);
        rewrites += st.rewrites.load(Ordering::Relaxed);
        merges += engine.sync_stats().run_merges.load(Ordering::Relaxed);
        drop(engine);
        assert!(
            executor.panics().is_empty(),
            "maintenance panicked: {:?}",
            executor.panics()
        );
    }
    eprintln!(
        "answered {answered} (index {index_answered}), compactions {compactions}, rewrites {rewrites}, run merges {merges}, prune installs {prune_installs}"
    );
    assert!(
        prune_installs >= 20,
        "index prune installs ran under concurrency: {prune_installs}"
    );
    assert!(
        compactions >= 20,
        "compactions ran under concurrency: {compactions}"
    );
    assert!(rewrites >= 20, "rewrites ran under concurrency: {rewrites}");
    assert!(merges >= 20, "run merges ran under concurrency: {merges}");
}

/// Phase 5, exit criterion 4: with a real maintenance thread, concurrent writers, GC and rebuild
/// requests, every answered index lookup and facet count equals the scan path at the same
/// snapshot.
#[test]
fn index_queries_under_concurrency() {
    use nexdb_core::ColumnId;
    use nexdb_txn::ThreadExecutor;
    const CATS: [&str; 4] = ["a", "b", "c", "d"];
    let (mut answered, mut not_covered) = (0usize, 0usize);
    let (mut skipped, mut discarded, mut pruned, mut resets) = (0usize, 0usize, 0usize, 0usize);
    let mut projection_fetches = 0usize;
    // At least 20 seeds, then more until the coverage asserted below is reached (capped).
    for seed in 0..MAX_SEEDS {
        if seed >= MIN_SEEDS
            && pruned >= 250
            && projection_fetches >= 50
            && resets >= 20
            && answered >= 1_000
        {
            break;
        }
        let executor = ThreadExecutor::new();
        let config = EngineConfig {
            stream_capacity: 64,
            executor: Some(executor.clone()),
            ..config()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(seed)), config).unwrap();
        let _validator = nexdb_txn::testing::ShadowValidator::attach(&engine).unwrap();
        engine.create_table(items_table()).unwrap();
        let (i, _) = engine.create_index("i", ITEMS, ColumnId::new(1)).unwrap();
        // A projection holding the scanned columns: index_scan fetches from it when it covers
        // (Phase 7c), while maintenance pumps, prunes and compacts it concurrently.
        let (p, _) = engine
            .create_projection(
                "p",
                ITEMS,
                vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
            )
            .unwrap();
        let scanned = [ColumnId::new(2), ColumnId::ZERO, ColumnId::new(1)];
        let done = AtomicBool::new(false);
        let (a, n) = std::thread::scope(|scope| {
            let _stop = StopOnDrop(&done);
            for w in 0..4u64 {
                let e = &engine;
                scope.spawn(move || {
                    let mut rng = ChaCha8Rng::seed_from_u64(seed * 31 + w);
                    for _ in 0..150 {
                        let mut txn = e.begin();
                        let key = rng.random_range(0..32);
                        let row = RowSpec {
                            category: Arc::from(CATS[rng.random_range(0..CATS.len())]),
                            value: None,
                            payload: None,
                        }
                        .to_row(key);
                        match txn.get_by_pk(ITEMS, &[Value::Int64(key)]).unwrap() {
                            Some((id, _)) if rng.random_bool(0.3) => txn.delete(ITEMS, id).unwrap(),
                            Some((id, _)) => txn.update(ITEMS, id, row).unwrap(),
                            None => {
                                txn.insert(ITEMS, row).unwrap();
                            }
                        }
                        let _ = txn.commit();
                        // Lets maintenance run between commits on a few busy cores.
                        std::thread::yield_now();
                    }
                });
            }
            scope.spawn(|| {
                let mut round = 0;
                let mut reset_this_seed = false;
                while !done.load(Ordering::Acquire) {
                    engine.gc();
                    round += 1;
                    // The first request after the index attaches always resets a built index,
                    // so slow machines still reach the reset count below.
                    let attached =
                        engine.index_lifecycle(i) == Some(nexdb_txn::SyncLifecycle::Attached);
                    if round % 10 == 0 || (attached && !reset_this_seed) {
                        reset_this_seed |= attached;
                        engine.rebuild_index(i);
                    }
                    if round % 7 == 0 {
                        engine.compact(p);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
            let readers: Vec<_> = (0..3u64)
                .map(|r| {
                    let e = &engine;
                    scope.spawn(move || {
                        let mut rng = ChaCha8Rng::seed_from_u64(seed * 7 + r);
                        let (mut answered, mut not_covered) = (0, 0);
                        for _ in 0..100 {
                            let txn = e.begin();
                            let ts = txn.snapshot().read_ts;
                            if !e.wait_for_index(i, ts, std::time::Duration::from_millis(200)) {
                                not_covered += 1;
                                continue;
                            }
                            let result = if rng.random_bool(0.5) {
                                let v = Value::text(CATS[rng.random_range(0..CATS.len())]);
                                txn.index_lookup(i, &v).and_then(|rows| {
                                    let expected = txn.lookup_by_scan(i, &v).unwrap();
                                    assert_eq!(rows, expected, "at {ts}");
                                    let batch = txn.index_scan(i, &v, &scanned)?;
                                    let projected: Vec<_> = expected
                                        .iter()
                                        .map(|(id, r)| {
                                            let v: Vec<Value> = scanned
                                                .iter()
                                                .map(|c| r.values()[c.index()].clone())
                                                .collect();
                                            (*id, v)
                                        })
                                        .collect();
                                    assert_eq!(batch.rows(), projected, "index_scan at {ts}");
                                    Ok(())
                                })
                            } else {
                                txn.facet_counts(i).map(|f| {
                                    assert_eq!(f, txn.facets_by_scan(i).unwrap(), "at {ts}")
                                })
                            };
                            match result {
                                Ok(()) => answered += 1,
                                Err(nexdb_core::Error::NotCovered { .. }) => not_covered += 1,
                                Err(e) => panic!("{e:?}"),
                            }
                        }
                        (answered, not_covered)
                    })
                })
                .collect();
            let totals = readers
                .into_iter()
                .map(|h| h.join().unwrap())
                .fold((0, 0), |(a, n), (x, y)| (a + x, n + y));
            done.store(true, Ordering::Release);
            totals
        });
        answered += a;
        not_covered += n;
        let st = engine.index_stats();
        skipped += st.prunes_skipped.load(Ordering::Relaxed);
        discarded += st.prune_rows_skipped.load(Ordering::Relaxed);
        pruned += st.bits_pruned.load(Ordering::Relaxed);
        resets += st.resets.load(Ordering::Relaxed);
        projection_fetches += st.projection_fetches.load(Ordering::Relaxed);
        assert_eq!(
            st.fetch_fallbacks.load(Ordering::Relaxed),
            0,
            "index and projection agree"
        );
        drop(engine);
        assert!(
            executor.panics().is_empty(),
            "maintenance panicked: {:?}",
            executor.panics()
        );
    }
    eprintln!(
        "answered {answered}, not covered or timed out {not_covered}, prunes skipped {skipped}, prune rows skipped {discarded}, bits pruned {pruned}, resets {resets}"
    );
    // The seed loop runs until these hold; prunes and prune rows skipped depend on timing
    // and are only reported.
    assert!(pruned >= 250, "bits pruned under concurrency: {pruned}");
    eprintln!("index scans fetched from the projection: {projection_fetches}");
    assert!(
        projection_fetches >= 50,
        "projection fetches: {projection_fetches}"
    );
    assert!(
        resets >= 20,
        "resets of a built index under concurrency: {resets}"
    );
    assert!(
        answered >= 1_000,
        "most concurrent index queries are answered: {answered}"
    );
}
