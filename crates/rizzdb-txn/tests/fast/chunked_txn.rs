//! Integration tests for chunked WAL transactions and write-set spill (`ADR-0081`).

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

fn kv_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "val".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
    }
}

fn spill_config(spill_bytes: usize, memtable_bytes: usize, segment_size: u64) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.write_set_spill_bytes = spill_bytes;
    cfg.row_storage = RowStorage::Lsm;
    cfg.lsm = cfg.lsm.with_memtable_bytes(memtable_bytes);
    cfg.durable.segment_size = segment_size;
    cfg.durable.preallocate = false;
    cfg
}

fn text_of(v: &Value) -> &str {
    match v {
        Value::Text(s) => s,
        other => panic!("expected Text, got {other:?}"),
    }
}

#[test]
fn write_set_spill_read_your_writes_run_merge_and_reopen() {
    let vfs = Arc::new(SimVfs::new(8101));
    let cfg = spill_config(4 * 1024, 32 * 1024, 64 * 1024);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("items")).unwrap();

    let payload = "a".repeat(200);
    let mut tx = e.begin();
    let mut rids = Vec::new();
    // 400 rows * ~220 B = ~88 KiB -> >20 spills -> triggers MAX_SPILL_RUNS merge on both
    // write runs and key runs.
    for i in 0..400i64 {
        let rid = tx
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("{i:04}-{payload}")),
                ]),
            )
            .unwrap();
        rids.push(rid);
    }

    // Duplicate PK against spilled own_keys must still be rejected.
    let dup = tx.insert(tid, Row::new(vec![Value::Int64(7), Value::text("dup")]));
    assert!(matches!(dup, Err(Error::DuplicateKey { .. })));

    // Read-your-writes across spilled runs (by RowId and by PK).
    let r0 = tx.get(tid, rids[0]).unwrap().unwrap();
    assert_eq!(r0.values()[0], Value::Int64(0));
    let (pk_rid, pk_row) = tx.get_by_pk(tid, &[Value::Int64(123)]).unwrap().unwrap();
    assert_eq!(pk_rid, rids[123]);
    assert!(text_of(&pk_row.values()[1]).starts_with("0123-"));

    // Update a spilled row, delete a spilled insert (WriteOp::Cancelled + key tombstone),
    // and re-insert the deleted PK.
    tx.update(
        tid,
        rids[10],
        Row::new(vec![Value::Int64(10), Value::text("updated-10")]),
    )
    .unwrap();
    tx.delete(tid, rids[20]).unwrap();
    assert!(tx.get(tid, rids[20]).unwrap().is_none());
    assert!(tx.get_by_pk(tid, &[Value::Int64(20)]).unwrap().is_none());
    let new_rid20 = tx
        .insert(
            tid,
            Row::new(vec![Value::Int64(20), Value::text("reinserted-20")]),
        )
        .unwrap();
    assert_eq!(
        tx.get_by_pk(tid, &[Value::Int64(20)]).unwrap().unwrap().0,
        new_rid20
    );

    // Overlaid scan across all spilled + in-memory rows.
    let scanned = tx.scan(tid).unwrap();
    assert_eq!(scanned.len(), 400);

    // Overlaid PK ordered-index count, extremes, and chunked range stream across spilled writes.
    let pk_id = tx.table_def(tid).unwrap().primary_key_index.unwrap();
    assert_eq!(
        tx.index_range_count(pk_id, &rizzdb_core::KeyRange::all())
            .unwrap(),
        400
    );
    assert_eq!(
        tx.index_extreme(pk_id, &rizzdb_core::KeyRange::all(), false)
            .unwrap(),
        Some(vec![Value::Int64(0)])
    );
    assert_eq!(
        tx.index_extreme(pk_id, &rizzdb_core::KeyRange::all(), true)
            .unwrap(),
        Some(vec![Value::Int64(399)])
    );
    let mut range = rizzdb_core::KeyRange::all();
    let mut streamed_ids = Vec::new();
    let mut saw_updated_10 = false;
    let mut saw_reinserted_20 = false;
    loop {
        let (batch, resume) = tx
            .index_range_chunk_columns(pk_id, &range, &[ColumnId::new(0), ColumnId::new(1)], 25)
            .unwrap();
        for row_idx in 0..batch.len() {
            let Value::Int64(k) = batch.columns[0].get(row_idx) else {
                panic!("expected Int64 key");
            };
            if k == 10 {
                assert_eq!(batch.columns[1].get(row_idx), Value::text("updated-10"));
                saw_updated_10 = true;
            } else if k == 20 {
                assert_eq!(batch.columns[1].get(row_idx), Value::text("reinserted-20"));
                saw_reinserted_20 = true;
            }
            streamed_ids.push(k);
        }
        match resume {
            Some(last) => {
                range = rizzdb_core::KeyRange {
                    lower: std::ops::Bound::Excluded(last),
                    upper: std::ops::Bound::Unbounded,
                };
            }
            None => break,
        }
    }
    assert_eq!(streamed_ids, (0..400_i64).collect::<Vec<_>>());
    assert!(saw_updated_10 && saw_reinserted_20);

    tx.commit().unwrap().unwrap();
    drop(e);

    // Zero leftover spill files after clean commit.
    let leftovers: Vec<String> = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("txn-spill-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover spill files: {leftovers:?}");

    // Reopen from WAL + manifest and verify every row.
    let e2 = Engine::open(vfs, cfg).unwrap();
    let rtx = e2.begin_read_only();
    let rows = rtx.scan(tid).unwrap();
    assert_eq!(rows.len(), 400);
    assert_eq!(
        rtx.get_by_pk(tid, &[Value::Int64(10)])
            .unwrap()
            .unwrap()
            .1
            .values()[1],
        Value::text("updated-10")
    );
    assert_eq!(
        rtx.get_by_pk(tid, &[Value::Int64(20)])
            .unwrap()
            .unwrap()
            .1
            .values()[1],
        Value::text("reinserted-20")
    );
}

#[test]
fn chunked_commit_conflicts_and_interleaving() {
    let vfs = Arc::new(SimVfs::new(8102));
    let mut cfg = spill_config(4 * 1024, 64 * 1024, 64 * 1024);
    cfg.test.skip_dml_row_locks = true;
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("items")).unwrap();

    // Seed 200 rows.
    let payload = "p".repeat(150);
    let mut seed = e.begin();
    let mut rids = Vec::new();
    for i in 0..200i64 {
        rids.push(
            seed.insert(tid, Row::new(vec![Value::Int64(i), Value::text(&payload)]))
                .unwrap(),
        );
    }
    seed.commit().unwrap();

    // 1. Concurrent small commit on overlapping row aborts the chunked commit with WriteConflict.
    let mut big = e.begin();
    for (i, &rid) in rids.iter().enumerate() {
        big.update(
            tid,
            rid,
            Row::new(vec![
                Value::Int64(i as i64),
                Value::text(&format!("big-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    let mut small = e.begin();
    small
        .update(
            tid,
            rids[50],
            Row::new(vec![Value::Int64(50), Value::text("small-winner")]),
        )
        .unwrap();
    small.commit().unwrap();
    assert!(matches!(big.commit(), Err(Error::WriteConflict { .. })));

    // 2. Chunked commit wins; concurrent small txn that started before it must conflict on
    //    any row modified by the chunked commit.
    let mut loser = e.begin();
    let mut big2 = e.begin();
    for (i, &rid) in rids.iter().enumerate() {
        big2.update(
            tid,
            rid,
            Row::new(vec![
                Value::Int64(i as i64),
                Value::text(&format!("win-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    big2.commit().unwrap();

    loser
        .update(
            tid,
            rids[120],
            Row::new(vec![Value::Int64(120), Value::text("stale-small")]),
        )
        .unwrap();
    assert!(matches!(loser.commit(), Err(Error::WriteConflict { .. })));

    // Reopen and verify WAL replay ignores the aborted chunked txn and preserves the winner.
    drop(e);
    let e2 = Engine::open(vfs, cfg).unwrap();
    let rtx = e2.begin_read_only();
    assert!(
        text_of(
            &rtx.get_by_pk(tid, &[Value::Int64(120)])
                .unwrap()
                .unwrap()
                .1
                .values()[1]
        )
        .starts_with("win-120-")
    );
}

#[test]
fn chunked_commit_exceeds_max_record_and_rejects_oversized_single_row() {
    let vfs = Arc::new(SimVfs::new(8103));
    let mut cfg = EngineConfig::default();
    cfg.write_set_spill_bytes = 2 * 1024 * 1024;
    // Keep values inline in this test so it specifically exercises chunked WAL framing
    // (`MAX_CHUNK` rejection and multi-chunk `> MAX_RECORD` commits; `ADR-0081`).
    cfg.inline_value_threshold = 8 * 1024 * 1024;
    cfg.row_storage = RowStorage::Lsm;
    cfg.lsm = cfg.lsm.with_memtable_bytes(4 * 1024 * 1024);
    cfg.durable.preallocate = false;
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("blobs")).unwrap();

    // Single row > MAX_CHUNK (4 MiB) must be rejected immediately.
    let huge = "z".repeat(4 * 1024 * 1024 + 1024);
    let mut tx_bad = e.begin();
    assert!(matches!(
        tx_bad.insert(tid, Row::new(vec![Value::Int64(0), Value::text(&huge)])),
        Err(Error::TransactionTooLarge { .. })
    ));
    drop(tx_bad);

    // 18 MiB (> MAX_RECORD = 16 MiB) in one transaction commits cleanly via chunked WAL.
    let one_mib = "m".repeat(1024 * 1024);
    let mut tx = e.begin();
    for i in 0..18i64 {
        tx.insert(tid, Row::new(vec![Value::Int64(i), Value::text(&one_mib)]))
            .unwrap();
    }
    tx.commit().unwrap().unwrap();
    drop(e);

    let e2 = Engine::open(vfs, cfg).unwrap();
    let rtx = e2.begin_read_only();
    assert_eq!(rtx.scan(tid).unwrap().len(), 18);
}

#[test]
fn chunked_insert_and_update_crash_at_every_operation() {
    let cfg = spill_config(3 * 1024, 8 * 1024, 16 * 1024);
    let payload = "c".repeat(300);

    // Record base state + trace a chunked INSERT + chunked UPDATE on a fresh SimVfs.
    let run_workload =
        |vfs: Arc<SimVfs>, halt_after: Option<u64>| -> (Arc<SimVfs>, u64, bool, bool) {
            let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
            let (tid, _) = e.create_table(kv_table("t")).unwrap();
            // Seed 20 rows in a normal small commit.
            let mut s = e.begin();
            let mut rids = Vec::new();
            for i in 0..20i64 {
                rids.push(
                    s.insert(tid, Row::new(vec![Value::Int64(i), Value::text("seed")]))
                        .unwrap(),
                );
            }
            s.commit().unwrap();

            let start_ops = vfs.ops();
            if let Some(k) = halt_after {
                vfs.halt_after(k);
            }

            // Chunked INSERT of 30 more rows (spills + multi-chunk WAL + spill_only L0 flushes).
            let mut tx1 = e.begin();
            for i in 20..50i64 {
                if tx1
                    .insert(
                        tid,
                        Row::new(vec![
                            Value::Int64(i),
                            Value::text(&format!("ins-{i}-{payload}")),
                        ]),
                    )
                    .is_err()
                {
                    drop(tx1);
                    drop(e);
                    let delta = vfs.ops().saturating_sub(start_ops);
                    return (vfs, delta, false, false);
                }
            }
            let c1 = tx1.commit().is_ok();
            if !c1 {
                drop(e);
                let delta = vfs.ops().saturating_sub(start_ops);
                return (vfs, delta, false, false);
            }

            // Chunked UPDATE of all 20 seed rows.
            let mut tx2 = e.begin();
            for (i, &rid) in rids.iter().enumerate() {
                if tx2
                    .update(
                        tid,
                        rid,
                        Row::new(vec![
                            Value::Int64(i as i64),
                            Value::text(&format!("upd-{i}-{payload}")),
                        ]),
                    )
                    .is_err()
                {
                    drop(tx2);
                    drop(e);
                    let delta = vfs.ops().saturating_sub(start_ops);
                    return (vfs, delta, true, false);
                }
            }
            let c2 = tx2.commit().is_ok();
            drop(e);
            let delta = vfs.ops().saturating_sub(start_ops);
            (vfs, delta, c1, c2)
        };

    // First run to completion to count total VFS operations during the two chunked commits.
    let probe_vfs = Arc::new(SimVfs::new(8104));
    let (_probe_vfs, total_ops, c1, c2) = run_workload(probe_vfs, None);
    assert!(c1 && c2);
    assert!(total_ops > 15, "expected many VFS ops, got {total_ops}");

    // Crash at every single VFS operation during the chunked INSERT + UPDATE.
    for k in 0..=total_ops {
        let vfs = Arc::new(SimVfs::new(8104));
        let (vfs, _, _c1, _c2) = run_workload(vfs, Some(k));
        let crashed = Arc::new(vfs.crash(k));
        let reopened = Engine::open(crashed.clone(), cfg.clone()).unwrap();
        let rtx = reopened.begin_read_only();
        let tid = rtx.table("t").unwrap();
        let rows = rtx.scan(tid).unwrap();
        let count = rows.len();
        assert!(
            count == 20 || count == 50,
            "at crash op {k}: partial row count {count}"
        );
        if count == 50 {
            // Check update atomicity on seed rows 0..20: either ALL are "seed" or ALL are "upd-*".
            let updated_count = (0..20i64)
                .filter(|&i| {
                    text_of(
                        &rtx.get_by_pk(tid, &[Value::Int64(i)])
                            .unwrap()
                            .unwrap()
                            .1
                            .values()[1],
                    )
                    .starts_with("upd-")
                })
                .count();
            assert!(
                updated_count == 0 || updated_count == 20,
                "at crash op {k}: partial update ({updated_count}/20)"
            );
        }
        // Recovery must remove every leftover `txn-spill-*.tmp` file.
        let leftovers: Vec<String> = crashed
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("txn-spill-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "at crash op {k}: leftover spill files {leftovers:?}"
        );
    }
}
