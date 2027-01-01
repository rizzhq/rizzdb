//! Black-box Snapshot Isolation concurrency history runner and verifier (`ADR-0002`, `ADR-0003`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use rand::prelude::*;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Value,
};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::testing::ShadowValidator;
use rizzdb_txn::{Durability, Engine, EngineConfig, RowStorage};

#[derive(Clone, Debug)]
enum ReadObs {
    Point {
        key: i64,
        prior_writes: BTreeMap<i64, Option<i64>>,
        got: Option<i64>,
    },
    Scan {
        prior_writes: BTreeMap<i64, Option<i64>>,
        got: BTreeMap<i64, i64>,
    },
}

#[derive(Clone, Debug)]
enum TxnOutcome {
    CommittedWrite {
        commit_ts: u64,
        net_writes: BTreeMap<i64, Option<i64>>,
    },
    CommittedReadOnly,
    WriteConflict {
        touched_keys: BTreeSet<i64>,
        ceiling_ts: u64,
    },
    SchemaChanged,
    Aborted,
}

#[derive(Clone, Debug)]
struct TxnTrace {
    begin_floor_ts: u64,
    read_ts: u64,
    reads: Vec<ReadObs>,
    outcome: TxnOutcome,
}

fn si_table(name: &str) -> TableDefInput {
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
            ColumnDef {
                name: "tag".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_row(ncols: usize, k: i64, v: i64) -> Row {
    let mut vals = vec![
        Value::Int64(k),
        Value::Int64(v),
        Value::text(&format!("t{v}")),
    ];
    while vals.len() < ncols {
        vals.push(Value::Int64(v % 7));
    }
    Row::new(vals)
}

fn extract_kv(row: &Row) -> (i64, i64) {
    let Value::Int64(k) = row.values()[0] else {
        panic!("expected Int64 key");
    };
    let Value::Int64(v) = row.values()[1] else {
        panic!("expected Int64 value");
    };
    assert!(row.values().len() >= 3, "unexpected column count");
    (k, v)
}

#[allow(clippy::disallowed_methods)]
pub fn run_si_concurrency_history_check(
    seed: u64,
    storage: RowStorage,
    threads: usize,
    txns_per_thread: usize,
) {
    const KEY_SPACE: i64 = 12;
    const INIT_KEYS: i64 = 8;

    let mut cfg = EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 8192,
            ..DurableConfig::default()
        },
        ..EngineConfig::default()
    };
    if storage == RowStorage::Column {
        super::small_column_blocks(&mut cfg);
    }

    let vfs = SimVfs::new(seed ^ 0x51a7_c0de);
    let shared_vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let engine = Arc::new(Engine::create(Arc::clone(&shared_vfs), cfg.clone()).unwrap());
    let mut validator = ShadowValidator::attach(&engine).unwrap();

    let (table, _) = engine.create_table(si_table("si_kv")).unwrap();
    let mut init_tx = engine.begin();
    let mut initial_state = BTreeMap::new();
    for k in 0..INIT_KEYS {
        let v = (k + 1) * 10;
        init_tx.insert(table, make_row(3, k, v)).unwrap();
        initial_state.insert(k, v);
    }
    let init_ts = init_tx
        .commit()
        .unwrap()
        .expect("initial load commits")
        .get();
    validator.drain();

    let highest_acked_ts = Arc::new(AtomicU64::new(init_ts));
    let traces: Arc<Mutex<Vec<TxnTrace>>> = Arc::new(Mutex::new(Vec::new()));
    let barrier = Arc::new(Barrier::new(threads + 1));
    let workers_done = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let e = Arc::clone(&engine);
        let acked = Arc::clone(&highest_acked_ts);
        let out = Arc::clone(&traces);
        let bar = Arc::clone(&barrier);
        let worker_seed = seed
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add((tid as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95));
        handles.push(std::thread::spawn(move || {
            let mut rng = ChaCha8Rng::seed_from_u64(worker_seed);
            let mut local_traces = Vec::with_capacity(txns_per_thread);
            bar.wait();

            for step_idx in 0..txns_per_thread {
                let read_only = rng.random_bool(0.2);
                let begin_floor_ts = acked.load(Ordering::SeqCst);
                let mut tx = if read_only {
                    e.begin_read_only()
                } else {
                    let mut t = e.begin();
                    t.set_durability(Durability::Sync);
                    t
                };
                let read_ts = tx.snapshot().read_ts.get();
                let ncols = tx.table_def(table).unwrap().columns.len();

                let mut start_cache: BTreeMap<i64, Option<(RowId, i64)>> = BTreeMap::new();
                let mut local_writes: BTreeMap<i64, Option<i64>> = BTreeMap::new();
                let mut local_row_ids: BTreeMap<i64, Option<RowId>> = BTreeMap::new();
                let mut touched_keys: BTreeSet<i64> = BTreeSet::new();
                let mut reads = Vec::new();

                let mut early_conflict = false;
                let n_ops = rng.random_range(2..=6);
                for _ in 0..n_ops {
                    let action = if read_only {
                        rng.random_range(0..2)
                    } else {
                        rng.random_range(0..5)
                    };
                    match action {
                        0 => {
                            let key = rng.random_range(0..KEY_SPACE);
                            let got_row = tx.get_by_pk(table, &[Value::Int64(key)]).unwrap();
                            let got = got_row.as_ref().map(|(rid, r)| {
                                assert_eq!(r.values().len(), ncols);
                                let (rk, rv) = extract_kv(r);
                                assert_eq!(rk, key);
                                if !local_writes.contains_key(&key) {
                                    start_cache.insert(key, Some((*rid, rv)));
                                }
                                rv
                            });
                            if got.is_none() && !local_writes.contains_key(&key) {
                                start_cache.insert(key, None);
                            }
                            reads.push(ReadObs::Point {
                                key,
                                prior_writes: local_writes.clone(),
                                got,
                            });
                        }
                        1 => {
                            let scanned = tx.scan(table).unwrap();
                            let mut map = BTreeMap::new();
                            for (rid, r) in scanned {
                                assert_eq!(r.values().len(), ncols);
                                let (rk, rv) = extract_kv(&r);
                                assert!(map.insert(rk, rv).is_none(), "duplicate PK {rk} in scan");
                                if !local_writes.contains_key(&rk) {
                                    start_cache.insert(rk, Some((rid, rv)));
                                }
                            }
                            for k in 0..KEY_SPACE {
                                if !map.contains_key(&k) && !local_writes.contains_key(&k) {
                                    start_cache.entry(k).or_insert(None);
                                }
                            }
                            reads.push(ReadObs::Scan {
                                prior_writes: local_writes.clone(),
                                got: map,
                            });
                        }
                        _ => {
                            let key = rng.random_range(0..KEY_SPACE);
                            let cur = if let Some(&ov) = local_writes.get(&key) {
                                ov.map(|v| (local_row_ids[&key].expect("live row_id"), v))
                            } else {
                                let fetched = tx
                                    .get_by_pk(table, &[Value::Int64(key)])
                                    .unwrap()
                                    .map(|(rid, r)| (rid, extract_kv(&r).1));
                                start_cache.insert(key, fetched);
                                reads.push(ReadObs::Point {
                                    key,
                                    prior_writes: local_writes.clone(),
                                    got: fetched.map(|(_, v)| v),
                                });
                                fetched
                            };

                            let new_val = ((tid as i64 + 1) * 10_000)
                                + (step_idx as i64 * 100)
                                + rng.random_range(1..99);
                            match cur {
                                None => {
                                    let rid =
                                        tx.insert(table, make_row(ncols, key, new_val)).unwrap();
                                    local_writes.insert(key, Some(new_val));
                                    local_row_ids.insert(key, Some(rid));
                                    touched_keys.insert(key);
                                }
                                Some((rid, _)) if rng.random_bool(0.3) => {
                                    match tx.delete(table, rid) {
                                        Ok(()) => {
                                            local_writes.insert(key, None);
                                            local_row_ids.insert(key, None);
                                            touched_keys.insert(key);
                                        }
                                        Err(
                                            Error::WriteConflict { .. } | Error::DeadlockDetected,
                                        ) => {
                                            early_conflict = true;
                                            break;
                                        }
                                        Err(e) => panic!("unexpected delete error: {e:?}"),
                                    }
                                }
                                Some((rid, _)) => {
                                    match tx.update(table, rid, make_row(ncols, key, new_val)) {
                                        Ok(()) => {
                                            local_writes.insert(key, Some(new_val));
                                            local_row_ids.insert(key, Some(rid));
                                            touched_keys.insert(key);
                                        }
                                        Err(
                                            Error::WriteConflict { .. } | Error::DeadlockDetected,
                                        ) => {
                                            early_conflict = true;
                                            break;
                                        }
                                        Err(e) => panic!("unexpected update error: {e:?}"),
                                    }
                                }
                            }
                            // Immediate read-your-writes check inside the same transaction.
                            let echo = tx
                                .get_by_pk(table, &[Value::Int64(key)])
                                .unwrap()
                                .map(|(_, r)| extract_kv(&r).1);
                            assert_eq!(echo, local_writes[&key], "read-your-writes mismatch");
                        }
                    }
                }

                // Compute net key effects relative to `start_cache`: an insert followed by delete
                // on a key absent at `read_ts` cancels to an empty net write on that key.
                let mut net_writes = BTreeMap::new();
                for (&k, &final_val) in &local_writes {
                    let start_present = start_cache.get(&k).copied().flatten().is_some();
                    if start_present || final_val.is_some() {
                        net_writes.insert(k, final_val);
                    }
                }

                let outcome = if early_conflict || (!read_only && rng.random_bool(0.18)) {
                    tx.abort();
                    TxnOutcome::Aborted
                } else {
                    match tx.commit() {
                        Ok(Some(cts)) => {
                            let c = cts.get();
                            assert!(!net_writes.is_empty(), "empty write set committed with ts");
                            acked.fetch_max(c, Ordering::SeqCst);
                            TxnOutcome::CommittedWrite {
                                commit_ts: c,
                                net_writes,
                            }
                        }
                        Ok(None) => {
                            assert!(
                                net_writes.is_empty(),
                                "non-empty write set returned Ok(None)"
                            );
                            TxnOutcome::CommittedReadOnly
                        }
                        Err(Error::WriteConflict { .. }) => {
                            let ceiling_ts = e.assigned_ts().get();
                            assert!(!touched_keys.is_empty(), "read-only transaction conflicted");
                            TxnOutcome::WriteConflict {
                                touched_keys,
                                ceiling_ts,
                            }
                        }
                        Err(Error::SchemaChanged { table: tbl }) => {
                            assert_eq!(tbl, table);
                            assert!(
                                !net_writes.is_empty(),
                                "read-only transaction hit SchemaChanged"
                            );
                            TxnOutcome::SchemaChanged
                        }
                        Err(other) => panic!("unexpected commit error: {other:?}"),
                    }
                };

                local_traces.push(TxnTrace {
                    begin_floor_ts,
                    read_ts,
                    reads,
                    outcome,
                });
            }

            out.lock().unwrap().extend(local_traces);
        }));
    }

    // Concurrent DDL + bulk_load + storage maintenance thread running alongside writers.
    let e_aux = Arc::clone(&engine);
    let bar_aux = Arc::clone(&barrier);
    let done_aux = Arc::clone(&workers_done);
    let ddl_handle = std::thread::spawn(move || {
        bar_aux.wait();
        let mut ddl_ts = None;
        for round in 0..2usize {
            let aux_name = format!("si_aux_{round}");
            let (aux_t, _) = e_aux.create_table(si_table(&aux_name)).unwrap();
            let count = e_aux
                .bulk_load(aux_t, (0..24i64).map(|k| make_row(3, k, k * 5)))
                .unwrap();
            assert_eq!(count, 24);
            if round == 0 {
                let (_, ts) = e_aux
                    .add_column(
                        table,
                        ColumnDef {
                            name: "extra_col".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        Value::Int64(0),
                    )
                    .unwrap();
                ddl_ts = Some(ts.get());
            }
            let _ = e_aux.maintain_storage();
            if done_aux.load(Ordering::Acquire) {
                break;
            }
        }
        ddl_ts
    });

    for h in handles {
        h.join().unwrap();
    }
    workers_done.store(true, Ordering::Release);
    let ddl_ts = ddl_handle.join().unwrap();

    // Ensure ShadowValidator agrees with every published commit (including DDL & bulk_load).
    validator.drain();
    assert!(validator.records() > 0);

    let all_traces = traces.lock().unwrap().clone();
    verify_si_traces(&initial_state, init_ts, ddl_ts, &all_traces, &engine, table);

    // Crash and reopen: every acknowledged Sync commit and bulk-loaded auxiliary table must match.
    let live_final: BTreeMap<i64, i64> = engine
        .begin_read_only()
        .scan(table)
        .unwrap()
        .into_iter()
        .map(|(_, r)| extract_kv(&r))
        .collect();
    let crashed = vfs.crash(seed ^ 0xdead_beef);
    drop(validator);
    drop(engine);
    let reopened = Engine::open(Arc::new(crashed), cfg).unwrap();
    let recovered_final: BTreeMap<i64, i64> = reopened
        .begin_read_only()
        .scan(table)
        .unwrap()
        .into_iter()
        .map(|(_, r)| extract_kv(&r))
        .collect();
    assert_eq!(recovered_final, live_final, "post-crash SI state mismatch");
    let aux0 = reopened
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("si_aux_0"))
        .unwrap();
    assert_eq!(reopened.begin_read_only().scan(aux0).unwrap().len(), 24);
}

fn verify_si_traces(
    initial_state: &BTreeMap<i64, i64>,
    init_ts: u64,
    ddl_ts: Option<u64>,
    traces: &[TxnTrace],
    engine: &Engine,
    table: TableId,
) {
    // 1. Collect all committed writes on `si_kv`, check distinct commit_ts > read_ts, and check
    // real-time happens-before (`read_ts >= begin_floor_ts`).
    type NetWrites = BTreeMap<i64, Option<i64>>;
    let mut commits: BTreeMap<u64, (u64, &NetWrites)> = BTreeMap::new();
    for tr in traces {
        assert!(
            tr.read_ts >= init_ts,
            "snapshot read_ts {} predates initial load {}",
            tr.read_ts,
            init_ts
        );
        assert!(
            tr.read_ts >= tr.begin_floor_ts,
            "real-time monotonicity violated: read_ts {} < begin_floor_ts {}",
            tr.read_ts,
            tr.begin_floor_ts
        );
        if let TxnOutcome::CommittedWrite {
            commit_ts,
            net_writes,
        } = &tr.outcome
        {
            assert!(
                *commit_ts > tr.read_ts,
                "commit_ts {commit_ts} <= read_ts {}",
                tr.read_ts
            );
            assert!(
                commits
                    .insert(*commit_ts, (tr.read_ts, net_writes))
                    .is_none(),
                "duplicate commit_ts {commit_ts}"
            );
        }
    }

    // 2. First-committer-wins exclusion: no two overlapping `(read_ts, commit_ts]` intervals may
    // commit net writes to the same key.
    let commit_list: Vec<(u64, u64, &NetWrites)> = commits
        .iter()
        .map(|(&cts, &(rts, writes))| (rts, cts, writes))
        .collect();
    for (i, &(r1, c1, w1)) in commit_list.iter().enumerate() {
        for &(r2, c2, w2) in &commit_list[i + 1..] {
            if r1 < c2 && r2 < c1 {
                for k in w1.keys() {
                    assert!(
                        !w2.contains_key(k),
                        "overlapping transactions ({r1}, {c1}] and ({r2}, {c2}] both modified key {k}"
                    );
                }
            }
        }
    }

    // Helper reconstructing exact `si_kv` state at arbitrary `ts`.
    let state_at = |ts: u64| -> BTreeMap<i64, i64> {
        let mut st = initial_state.clone();
        for (&cts, &(_, writes)) in commits.range(..=ts) {
            let _ = cts;
            for (&k, &val) in writes {
                match val {
                    Some(v) => {
                        st.insert(k, v);
                    }
                    None => {
                        st.remove(&k);
                    }
                }
            }
        }
        st
    };

    // 3. Verify every read observation in every transaction (committed, read-only, aborted, or
    // write-conflicted) and verify every `WriteConflict` was justified by a concurrent commit!
    for tr in traces {
        let base = state_at(tr.read_ts);
        for obs in &tr.reads {
            match obs {
                ReadObs::Point {
                    key,
                    prior_writes,
                    got,
                } => {
                    let expected = match prior_writes.get(key) {
                        Some(&ov) => ov,
                        None => base.get(key).copied(),
                    };
                    assert_eq!(
                        *got, expected,
                        "SI point-read anomaly at read_ts={} key={key}",
                        tr.read_ts
                    );
                }
                ReadObs::Scan { prior_writes, got } => {
                    let mut expected = base.clone();
                    for (&k, &ov) in prior_writes {
                        match ov {
                            Some(v) => {
                                expected.insert(k, v);
                            }
                            None => {
                                expected.remove(&k);
                            }
                        }
                    }
                    assert_eq!(*got, expected, "SI scan anomaly at read_ts={}", tr.read_ts);
                }
            }
        }

        if let TxnOutcome::WriteConflict {
            touched_keys,
            ceiling_ts,
        } = &tr.outcome
        {
            let justified = (*ceiling_ts > tr.read_ts)
                && commits
                    .range((tr.read_ts + 1)..=*ceiling_ts)
                    .any(|(_, &(_, writes))| touched_keys.iter().any(|k| writes.contains_key(k)));
            assert!(
                justified,
                "spurious WriteConflict at read_ts={}..={ceiling_ts} for keys {touched_keys:?}",
                tr.read_ts
            );
        }
        if matches!(tr.outcome, TxnOutcome::SchemaChanged) {
            assert!(
                ddl_ts.is_some_and(|dts| dts > tr.read_ts),
                "spurious SchemaChanged at read_ts={} with ddl_ts={ddl_ts:?}",
                tr.read_ts
            );
        }
    }

    // 4. Final live state equals `state_at(u64::MAX)`.
    let expected_final = state_at(u64::MAX);
    let actual_final: BTreeMap<i64, i64> = engine
        .begin_read_only()
        .scan(table)
        .unwrap()
        .into_iter()
        .map(|(_, r)| extract_kv(&r))
        .collect();
    assert_eq!(actual_final, expected_final, "final SI state mismatch");
}
