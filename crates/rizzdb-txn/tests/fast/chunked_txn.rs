//! Integration tests for chunked WAL transactions and write-set spill (`ADR-0081`).

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

fn kv_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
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
        let tid = rtx.table(&rizzdb_core::ObjectName::in_public("t")).unwrap();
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

#[test]
fn chunked_commit_into_table_with_unflushed_older_commits_row_and_column() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(8201));
        let mut cfg = spill_config(4 * 1024, 16 * 1024, 64 * 1024);
        cfg.row_storage = storage;
        cfg.lsm.run_target_bytes = 8 * 1024;
        cfg.lsm.l0_trigger = 2;
        cfg.maintenance = rizzdb_txn::Maintenance::Manual;
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (tid, _) = e.create_table(kv_table("docs")).unwrap();
        // Add a secondary ordered index and a bitmap index to exercise all trees + derived deltas.
        let _ = e
            .create_ordered_index_ready(
                "idx_val",
                tid,
                vec![ColumnId::new(1)],
                false,
                std::time::Duration::from_secs(30),
            )
            .unwrap();
        let _ = e.create_index("bm_val", tid, ColumnId::new(1)).unwrap();
        e.checkpoint().unwrap();

        // Commit small older rows and leave them UNFLUSHED in the active memtable (DUR-1 setup).
        for i in 0..5i64 {
            let mut tx = e.begin();
            tx.insert(
                tid,
                Row::new(vec![Value::Int64(i), Value::text(&format!("older-{i}"))]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert!(
            e.lsm_status(tid).unwrap().memtable_bytes > 0,
            "older commits must sit unflushed in memtable ({storage:?})"
        );

        // Large chunked commit (spills + writes multiple [commit_ts, commit_ts] L0 runs).
        let payload = "x".repeat(250);
        let mut big = e.begin();
        for i in 100..500i64 {
            big.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("chunk-{i:04}-{payload}")),
                ]),
            )
            .unwrap();
        }
        big.commit().unwrap();

        // Another older-unflushed + chunked commit cycle, plus IntraL0 compaction & reopen.
        let mut small = e.begin();
        small
            .insert(tid, Row::new(vec![Value::Int64(50), Value::text("mid")]))
            .unwrap();
        small.commit().unwrap();

        let mut big2 = e.begin();
        for i in 500..700i64 {
            big2.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("chunk2-{i:04}-{payload}")),
                ]),
            )
            .unwrap();
        }
        big2.commit().unwrap();

        e.maintain_storage();
        e.checkpoint().unwrap();

        // Also test WAL replay of a chunked commit after unflushed older commits (without checkpoint).
        let mut small2 = e.begin();
        small2
            .insert(
                tid,
                Row::new(vec![Value::Int64(51), Value::text("tail-old")]),
            )
            .unwrap();
        small2.commit().unwrap();

        let mut big3 = e.begin();
        for i in 700..900i64 {
            big3.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("chunk3-{i:04}-{payload}")),
                ]),
            )
            .unwrap();
        }
        big3.commit().unwrap();

        let snap = Arc::new(vfs.crash(vfs.ops()));
        drop(e);

        let reopened = Engine::open(snap, cfg.clone()).unwrap();
        let rtx = reopened.begin_read_only();
        let tid2 = rtx
            .table(&rizzdb_core::ObjectName::in_public("docs"))
            .unwrap();
        let rows = rtx.scan(tid2).unwrap();
        assert_eq!(
            rows.len(),
            5 + 400 + 1 + 200 + 1 + 200,
            "all rows preserved across direct L0 + WAL recovery ({storage:?})"
        );
        assert!(rtx.get_by_pk(tid2, &[Value::Int64(0)]).unwrap().is_some());
        assert!(rtx.get_by_pk(tid2, &[Value::Int64(250)]).unwrap().is_some());
        assert!(rtx.get_by_pk(tid2, &[Value::Int64(899)]).unwrap().is_some());
    }
}

#[test]
fn orphan_chunk_reopen_advances_next_txn_id_and_subsequent_chunked_commit_reopens() {
    let vfs = Arc::new(SimVfs::new(8202));
    let mut cfg = spill_config(4 * 1024, 32 * 1024, 32 * 1024);
    cfg.durable.preallocate = false;
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();

    // Commit one small row so segment 1 exists and has a valid header.
    let mut tx0 = e.begin();
    tx0.insert(tid, Row::new(vec![Value::Int64(1), Value::text("seed")]))
        .unwrap();
    tx0.commit().unwrap();
    e.close().unwrap();

    // Inject an uncommitted orphan KIND_TXN_CHUNK frame with a higher txn_id (matching a crash
    // mid-chunked-WAL write before TXN_COMMIT) into the active WAL segment.
    let wal_name = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("wal-") && n.ends_with(".log"))
        .max()
        .expect("wal segment");
    let mut data = vfs.open(&wal_name).unwrap().read_all().unwrap();
    let header = rizzdb_log::wal::SegmentHeader::parse(&data).unwrap();
    let orphan_txn_id = rizzdb_core::TxnId::new(100);
    let mut chunk_payload =
        rizzdb_log::codec::encode_txn_chunk(&rizzdb_log::record::TxnChunkRecord {
            txn_id: orphan_txn_id,
            chunk_no: 0,
            mutations: vec![rizzdb_log::RowMutation {
                table: tid,
                row_id: rizzdb_core::RowId::new(999),
                op: rizzdb_log::record::MutationOp::Put(Row::new(vec![
                    Value::Int64(999),
                    Value::text("orphan"),
                ])),
            }],
        });
    // Ensure a valid frame is appended and synced.
    let frame = header.frame(&chunk_payload, rizzdb_core::Timestamp::new(1));
    chunk_payload.clear();
    data.extend_from_slice(&frame);
    vfs.overwrite(&wal_name, data);

    // Reopen quietly: recovery must advance next_txn_id past orphan_txn_id (100).
    let e2 = Engine::open(vfs.clone(), cfg.clone()).unwrap();
    let tid2 = e2
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let payload = "p".repeat(200);
    let mut big = e2.begin();
    for i in 10..210i64 {
        big.insert(
            tid2,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("row-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    big.commit().unwrap();
    e2.close().unwrap();

    // Second reopen must succeed without WalCorrupted duplicate-chunk / chunk-count mismatch.
    let e3 = Engine::open(vfs.clone(), cfg).unwrap();
    let rtx = e3.begin_read_only();
    let tid3 = rtx.table(&rizzdb_core::ObjectName::in_public("t")).unwrap();
    assert_eq!(rtx.scan(tid3).unwrap().len(), 201);
}

#[test]
fn savepoint_spill_nested_rollback_and_spilled_remove_write_undo() {
    let vfs = Arc::new(SimVfs::new(8203));
    let cfg = spill_config(4 * 1024, 32 * 1024, 64 * 1024);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("sp")).unwrap();
    let payload = "s".repeat(250);

    let mut tx = e.begin();
    // 1. Insert 60 rows pre-savepoint -> triggers spill before any savepoint.
    let mut pre_rids = Vec::new();
    for i in 0..60i64 {
        let rid = tx
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("pre-{i}-{payload}")),
                ]),
            )
            .unwrap();
        pre_rids.push(rid);
    }

    // 2. Unpinned savepoint over spilled + in-memory writes; delete a pre-savepoint spilled row
    //    (exercising remove_write + remove_own_key undo on spilled entries) and roll back.
    let sp0 = tx.savepoint();
    tx.delete(tid, pre_rids[0]).unwrap();
    assert!(tx.get(tid, pre_rids[0]).unwrap().is_none());
    assert!(tx.get_by_pk(tid, &[Value::Int64(0)]).unwrap().is_none());
    tx.rollback_to(sp0);
    assert!(
        tx.get(tid, pre_rids[0]).unwrap().is_some(),
        "pre-savepoint spilled row must survive rollback of remove_write"
    );
    assert!(
        tx.get_by_pk(tid, &[Value::Int64(0)]).unwrap().is_some(),
        "pre-savepoint spilled PK must survive rollback of remove_own_key"
    );

    // 3. Nested savepoints with unpinned writes + spilling inside inner savepoint + rollback.
    let sp1 = tx.savepoint();
    let mid_rid = tx
        .insert(
            tid,
            Row::new(vec![Value::Int64(1000), Value::text("mid-sp1")]),
        )
        .unwrap();
    let sp2 = tx.savepoint();
    // Delete mid_rid and pre_rids[1] inside sp2, then insert 100 big rows to force multi-level
    // spill_with_savepoints!
    tx.delete(tid, mid_rid).unwrap();
    tx.delete(tid, pre_rids[1]).unwrap();
    for i in 2000..2100i64 {
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("inner-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    assert_eq!(tx.scan(tid).unwrap().len(), 60 + 1 - 2 + 100);

    // Roll back sp2: mid_rid and pre_rids[1] must reappear, all 2000..2100 rows must vanish!
    tx.rollback_to(sp2);
    assert!(tx.get(tid, mid_rid).unwrap().is_some());
    assert!(tx.get(tid, pre_rids[1]).unwrap().is_some());
    assert!(tx.get_by_pk(tid, &[Value::Int64(1000)]).unwrap().is_some());
    assert!(tx.get_by_pk(tid, &[Value::Int64(2000)]).unwrap().is_none());
    assert_eq!(tx.scan(tid).unwrap().len(), 61);

    // Insert another spilling batch inside sp1, release sp1, and commit.
    for i in 3000..3080i64 {
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("kept-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    tx.release_savepoint(sp1);
    tx.commit().unwrap();
    e.close().unwrap();

    let e2 = Engine::open(vfs, cfg).unwrap();
    let rtx = e2.begin_read_only();
    let tid2 = rtx
        .table(&rizzdb_core::ObjectName::in_public("sp"))
        .unwrap();
    assert_eq!(rtx.scan(tid2).unwrap().len(), 60 + 1 + 80);
    assert!(rtx.get_by_pk(tid2, &[Value::Int64(0)]).unwrap().is_some());
    assert!(rtx.get_by_pk(tid2, &[Value::Int64(1)]).unwrap().is_some());
    assert!(
        rtx.get_by_pk(tid2, &[Value::Int64(1000)])
            .unwrap()
            .is_some()
    );
    assert!(
        rtx.get_by_pk(tid2, &[Value::Int64(2000)])
            .unwrap()
            .is_none()
    );
    assert!(
        rtx.get_by_pk(tid2, &[Value::Int64(3079)])
            .unwrap()
            .is_some()
    );
}

#[test]
fn chunked_fk_orphans_prevented_all_commit_orders() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(8301));
        let mut cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
        cfg.row_storage = storage;
        cfg.test.skip_dml_row_locks = true;
        let e = Engine::create(vfs.clone(), cfg).unwrap();

        let (parent, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("parent"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "code".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "pad".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (parent_code_idx, _) = e
            .create_ordered_index("parent_code_uq", parent, vec![ColumnId::new(1)], true)
            .unwrap();
        e.wait_index_ready(parent_code_idx, std::time::Duration::from_secs(10))
            .unwrap();

        let (child, _) = e.create_table(kv_table("child")).unwrap();

        // Seed parent rows (1..=4 plus extra rows so chunked parent delete can spill).
        let pad = "p".repeat(120);
        let mut seed = e.begin();
        let mut parent_rids = Vec::new();
        for i in 1..=80i64 {
            let rid = seed
                .insert(
                    parent,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::Int64(i * 10),
                        Value::text(&pad),
                    ]),
                )
                .unwrap();
            parent_rids.push(rid);
        }
        seed.commit().unwrap();

        // Case A: Chunked child asserts parent PK(1) & commits FIRST -> concurrent normal parent
        // delete of PK(1) MUST abort with WriteConflict (no orphan).
        let mut child_a = e.begin();
        let mut parent_a = e.begin();
        assert!(
            child_a
                .assert_pk_exists(parent, &[Value::Int64(1)])
                .unwrap()
        );
        for i in 0..80i64 {
            child_a
                .insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }
        parent_a.delete(parent, parent_rids[0]).unwrap();
        child_a.commit().unwrap().unwrap();
        assert!(
            matches!(parent_a.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] normal parent delete must conflict with earlier chunked child key_ref"
        );

        // Case B: Normal parent delete of PK(2) commits FIRST -> concurrent chunked child
        // asserting parent PK(2) MUST abort with WriteConflict.
        let mut child_b = e.begin();
        let mut parent_b = e.begin();
        assert!(
            child_b
                .assert_pk_exists(parent, &[Value::Int64(2)])
                .unwrap()
        );
        for i in 100..180i64 {
            child_b
                .insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }
        parent_b.delete(parent, parent_rids[1]).unwrap();
        parent_b.commit().unwrap().unwrap();
        assert!(
            matches!(child_b.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] chunked child must conflict with earlier normal parent delete"
        );

        // Case C: Chunked child asserts parent PK(3) & commits FIRST -> concurrent chunked parent
        // delete (spilled across 40 rows including PK(3)) MUST abort with WriteConflict.
        let mut child_c = e.begin();
        let mut parent_c = e.begin();
        assert!(
            child_c
                .assert_pk_exists(parent, &[Value::Int64(3)])
                .unwrap()
        );
        for i in 200..280i64 {
            child_c
                .insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }
        for &rid in &parent_rids[2..45] {
            parent_c.delete(parent, rid).unwrap();
        }
        child_c.commit().unwrap().unwrap();
        assert!(
            matches!(parent_c.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] chunked parent delete must conflict with earlier chunked child"
        );

        // Case D: Chunked parent delete (including PK(4)) commits FIRST -> concurrent chunked
        // child asserting PK(4) MUST abort with WriteConflict.
        let mut child_d = e.begin();
        let mut parent_d = e.begin();
        assert!(
            child_d
                .assert_pk_exists(parent, &[Value::Int64(4)])
                .unwrap()
        );
        for i in 300..380i64 {
            child_d
                .insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }
        for &rid in &parent_rids[3..50] {
            parent_d.delete(parent, rid).unwrap();
        }
        parent_d.commit().unwrap().unwrap();
        assert!(
            matches!(child_d.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] chunked child must conflict with earlier chunked parent delete"
        );

        // Case E: Unique-index parent reference in chunked child vs concurrent normal parent
        // update moving unique key away.
        let mut child_e = e.begin();
        let mut parent_e = e.begin();
        let probe_row = Row::new(vec![Value::Int64(0), Value::Int64(600), Value::text("")]);
        assert!(
            child_e
                .assert_unique_index_exists(parent, parent_code_idx, &probe_row)
                .unwrap()
        );
        for i in 400..480i64 {
            child_e
                .insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }
        parent_e
            .update(
                parent,
                parent_rids[59],
                Row::new(vec![
                    Value::Int64(60),
                    Value::Int64(9999),
                    Value::text(&pad),
                ]),
            )
            .unwrap();
        child_e.commit().unwrap().unwrap();
        assert!(
            matches!(parent_e.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] normal parent unique-key update must conflict with earlier chunked child key_ref"
        );
    }
}

#[test]
fn chunked_child_rejects_concurrent_parent_drop_table_and_drop_index() {
    let vfs = Arc::new(SimVfs::new(8302));
    let cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
    let e = Engine::create(vfs, cfg).unwrap();

    let (parent, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("parent"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "code".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (uq_idx, _) = e
        .create_ordered_index("parent_code_uq", parent, vec![ColumnId::new(1)], true)
        .unwrap();
    e.wait_index_ready(uq_idx, std::time::Duration::from_secs(10))
        .unwrap();
    let (child, _) = e.create_table(kv_table("child")).unwrap();

    let mut seed = e.begin();
    seed.insert(parent, Row::new(vec![Value::Int64(1), Value::Int64(10)]))
        .unwrap();
    seed.commit().unwrap();

    let pad = "d".repeat(120);

    // 1. Concurrent DROP INDEX on referenced unique parent index -> SchemaChanged.
    let mut tx1 = e.begin();
    assert!(
        tx1.assert_unique_index_exists(
            parent,
            uq_idx,
            &Row::new(vec![Value::Int64(0), Value::Int64(10)]),
        )
        .unwrap()
    );
    for i in 0..80i64 {
        tx1.insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
            .unwrap();
    }
    let mut ddl1 = e.begin();
    ddl1.drop_index(uq_idx).unwrap();
    ddl1.commit().unwrap();
    assert_eq!(
        tx1.commit().unwrap_err(),
        Error::SchemaChanged { table: parent }
    );

    // 2. Concurrent DROP TABLE on referenced parent table -> UnknownTable.
    let mut tx2 = e.begin();
    assert!(tx2.assert_pk_exists(parent, &[Value::Int64(1)]).unwrap());
    for i in 100..180i64 {
        tx2.insert(child, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
            .unwrap();
    }
    let mut ddl2 = e.begin();
    ddl2.drop_table(parent).unwrap();
    ddl2.commit().unwrap();
    assert!(matches!(tx2.commit(), Err(Error::UnknownTable { .. })));
}

#[test]
fn chunked_commit_enforces_adr0030_online_unique_index_completion() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(8303));
        let mut cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
        cfg.row_storage = storage;
        cfg.maintenance = rizzdb_txn::Maintenance::Manual;
        let e = Engine::create(vfs, cfg).unwrap();

        let (t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t_online_chunked"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "u".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "pad".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();

        let pad = "u".repeat(150);
        let mut init = e.begin();
        let existing_rid = init
            .insert(
                t,
                Row::new(vec![Value::Int64(1), Value::Int64(10), Value::text(&pad)]),
            )
            .unwrap();
        init.commit().unwrap();

        let (u_idx, _) = e
            .create_ordered_index("t_online_chunked_u", t, vec![ColumnId::new(1)], true)
            .unwrap();

        // Transaction begins before `index_complete` flips, inserts rows that spill (taking
        // `commit_chunked`), recording `complete = false` on `u_idx`.
        let mut tx_unprobed = e.begin();
        // Second transaction also begins before `index_complete` flips, but only updates a
        // non-unique column on an existing row + inserts into an unrelated table to trigger spill.
        let (other, _) = e.create_table(kv_table("other")).unwrap();
        let mut tx_unchanged = e.begin();

        for i in 2..80i64 {
            tx_unprobed
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::Int64(i * 10),
                        Value::text(&pad),
                    ]),
                )
                .unwrap();
        }
        tx_unchanged
            .update(
                t,
                existing_rid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(10),
                    Value::text("updated-pad"),
                ]),
            )
            .unwrap();
        for i in 0..80i64 {
            tx_unchanged
                .insert(other, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
                .unwrap();
        }

        // Advance online unique-index build past phase 4 (`index_complete = true`) before IndexReady.
        for _ in 0..1_000 {
            if e.index_build_state(u_idx).is_none_or(|s| s.phase >= 4) {
                break;
            }
            e.build_step(u_idx);
        }

        assert_eq!(
            tx_unprobed.commit().unwrap_err(),
            Error::SchemaChanged { table: t },
            "[{storage:?}] chunked commit with unprobed unique tuple must abort after index_complete flips"
        );
        // Updating a non-unique column (keeping existing unique tuple) must NOT falsely fail.
        tx_unchanged.commit().unwrap().unwrap();
        e.wait_index_ready(u_idx, std::time::Duration::from_secs(10))
            .unwrap();
    }
}

#[test]
fn chunked_commit_non_indexed_patch_emits_no_spurious_secondary_index_entries() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(8304));
        let mut cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
        cfg.row_storage = storage;
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();

        let (t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("patched"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "k".to_owned(),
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
            })
            .unwrap();
        let (k_idx, _) = e
            .create_ordered_index("patched_k", t, vec![ColumnId::new(1)], false)
            .unwrap();
        e.wait_index_ready(k_idx, std::time::Duration::from_secs(10))
            .unwrap();

        let mut seed = e.begin();
        let mut rids = Vec::new();
        for i in 0..80i64 {
            let rid = seed
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::Int64(i % 10),
                        Value::text(&format!("init-{i}")),
                    ]),
                )
                .unwrap();
            rids.push(rid);
        }
        seed.commit().unwrap();

        // Patch ONLY the non-indexed `val` column across all 80 rows with large text so it spills
        // and commits via `commit_chunked`, taking the `skip_index` fast path.
        let big_val = "v".repeat(200);
        let mut tx = e.begin();
        for (i, &rid) in rids.iter().enumerate() {
            tx.update_columns(
                t,
                rid,
                &[(ColumnId::new(2), Value::text(&format!("{i}-{big_val}")))],
            )
            .unwrap();
        }
        tx.commit().unwrap().unwrap();

        let rtx = e.begin_read_only();
        assert_eq!(
            rtx.index_range_count(k_idx, &rizzdb_core::KeyRange::all())
                .unwrap(),
            80,
            "[{storage:?}] secondary index must have exact row count after non-indexed chunked patch"
        );
        drop(rtx);

        let report = e.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
        assert!(
            report.is_ok(),
            "[{storage:?}] verify must pass cleanly after non-indexed chunked patch: {report:?}"
        );
        e.close().unwrap();

        let e2 = Engine::open(vfs, cfg).unwrap();
        let rtx2 = e2.begin_read_only();
        let k_idx2 = rtx2.index("public", "patched_k").unwrap();
        assert_eq!(
            rtx2.index_range_count(k_idx2, &rizzdb_core::KeyRange::all())
                .unwrap(),
            80
        );
    }
}

#[test]
fn spilled_writes_with_staged_ddl_unspills_or_rejects_without_data_loss() {
    let vfs = Arc::new(SimVfs::new(8305));
    let cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(kv_table("base")).unwrap();
    let payload = "m".repeat(200);

    // Case A: Spilled writes <= MAX_RECORD without active savepoints -> DDL cleanly unspills
    // and commits all spilled rows atomically with the staged DDL (including CREATE INDEX &
    // ADD COLUMN on the spilled table itself!).
    let mut tx_a = e.begin();
    for i in 0..80i64 {
        tx_a.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("row-{i}-{payload}")),
            ]),
        )
        .unwrap();
    }
    assert!(tx_a.has_writes());
    assert!(tx_a.has_changes());
    let tid_extra = tx_a
        .create_table_with_unique_indexes(
            kv_table("extra"),
            None,
            Default::default(),
            Vec::new(),
            false,
        )
        .unwrap()
        .unwrap();
    tx_a.insert(
        tid_extra,
        Row::new(vec![Value::Int64(1), Value::text("extra-row")]),
    )
    .unwrap();
    let _idx_id = tx_a
        .create_index_def(
            "base_val_idx",
            tid,
            rizzdb_core::IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
            false,
        )
        .unwrap()
        .unwrap();
    let _new_col = tx_a
        .add_column(
            tid,
            ColumnDef {
                name: "tag".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            Value::Int64(7),
        )
        .unwrap();
    tx_a.commit().unwrap().unwrap();

    let rtx = e.begin_read_only();
    let base_rows = rtx.scan(tid).unwrap();
    assert_eq!(base_rows.len(), 80, "zero spilled rows may be dropped");
    assert_eq!(base_rows[0].1.values()[2], Value::Int64(7));
    assert!(tid_extra.is_staged());
    let committed_extra = rtx
        .table(&rizzdb_core::ObjectName::in_public("extra"))
        .unwrap();
    assert_eq!(rtx.scan(committed_extra).unwrap().len(), 1);
    let base_val_idx = rtx.index("public", "base_val_idx").unwrap();
    assert_eq!(
        rtx.index_range_count(base_val_idx, &rizzdb_core::KeyRange::all())
            .unwrap(),
        80
    );
    drop(rtx);

    // Case B: Spilled writes WITH an active savepoint + staged DDL -> succeeds atomically via
    // chunked WAL (`KIND_CATALOG_AND_COMMIT` v2), and savepoint rollback unwinds both cleanly.
    let mut tx_b = e.begin();
    let sp = tx_b.savepoint();
    for i in 100..180i64 {
        tx_b.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("sp-{i}-{payload}")),
                Value::Int64(8),
            ]),
        )
        .unwrap();
    }
    let sp_inner = tx_b.savepoint();
    tx_b.create_table_with_unique_indexes(
        kv_table("rolled_back_sp"),
        None,
        Default::default(),
        Vec::new(),
        false,
    )
    .unwrap();
    tx_b.rollback_to(sp_inner);
    tx_b.create_table_with_unique_indexes(
        kv_table("committed_sp"),
        None,
        Default::default(),
        Vec::new(),
        false,
    )
    .unwrap();
    tx_b.release_savepoint(sp);
    tx_b.commit().unwrap().unwrap();
    assert_eq!(e.begin_read_only().scan(tid).unwrap().len(), 160);
    e.close().unwrap();

    let e2 = Engine::open(vfs, cfg).unwrap();
    let rtx2 = e2.begin_read_only();
    let tid2 = rtx2
        .table(&rizzdb_core::ObjectName::in_public("base"))
        .unwrap();
    assert_eq!(rtx2.scan(tid2).unwrap().len(), 160);
    assert!(
        rtx2.table(&rizzdb_core::ObjectName::in_public("rolled_back_sp"))
            .is_err()
    );
    assert!(
        rtx2.table(&rizzdb_core::ObjectName::in_public("committed_sp"))
            .is_ok()
    );
    drop(rtx2);
    e2.close().unwrap();

    // Case C: Spilled writes > MAX_RECORD (16 MiB) + staged DDL -> commits atomically via
    // chunked WAL (`KIND_CATALOG_AND_COMMIT` v2) and survives reopen cleanly.
    let vfs_c = Arc::new(SimVfs::new(8306));
    let mut cfg_c = spill_config(512 * 1024, 1024 * 1024, 4 * 1024 * 1024);
    cfg_c.inline_value_threshold = 64 * 1024;
    let ec = Engine::create(vfs_c.clone(), cfg_c.clone()).unwrap();
    let (tid_c, _) = ec.create_table(kv_table("big_tbl")).unwrap();
    let big = "x".repeat(45_000);
    let mut tx_c = ec.begin();
    for i in 0..400i64 {
        tx_c.insert(
            tid_c,
            Row::new(vec![Value::Int64(i), Value::text(&format!("{i:04}-{big}"))]),
        )
        .unwrap();
    }
    let staged_big_extra = tx_c
        .create_table_with_unique_indexes(
            kv_table("committed_big"),
            None,
            Default::default(),
            Vec::new(),
            false,
        )
        .unwrap()
        .unwrap();
    tx_c.insert(
        staged_big_extra,
        Row::new(vec![Value::Int64(1), Value::text("from-big-ddl")]),
    )
    .unwrap();
    tx_c.commit().unwrap().unwrap();
    ec.close().unwrap();

    let ec2 = Engine::open(vfs_c, cfg_c).unwrap();
    let rtx_c = ec2.begin_read_only();
    let tid_c2 = rtx_c
        .table(&rizzdb_core::ObjectName::in_public("big_tbl"))
        .unwrap();
    assert_eq!(rtx_c.scan(tid_c2).unwrap().len(), 400);
    let committed_big = rtx_c
        .table(&rizzdb_core::ObjectName::in_public("committed_big"))
        .unwrap();
    assert_eq!(rtx_c.scan(committed_big).unwrap().len(), 1);
    drop(rtx_c);

    // Case D: `add_column` as the VERY FIRST DDL operation directly after spilling writes
    // (must unspill before opening its internal savepoint).
    let mut tx_d = ec2.begin();
    for i in 10_000..10_020i64 {
        tx_d.insert(
            tid_c2,
            Row::new(vec![Value::Int64(i), Value::text(&format!("{i:05}-{big}"))]),
        )
        .unwrap();
    }
    tx_d.add_column(
        tid_c2,
        ColumnDef {
            name: "flag".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        },
        Value::Int64(42),
    )
    .unwrap();
    tx_d.commit().unwrap().unwrap();
    let rtx_d = ec2.begin_read_only();
    let rows_d = rtx_d.scan(tid_c2).unwrap();
    assert_eq!(rows_d.len(), 420);
    assert_eq!(
        rtx_d
            .get_by_pk(tid_c2, &[Value::Int64(10_000)])
            .unwrap()
            .unwrap()
            .1
            .values()[2],
        Value::Int64(42)
    );
}

#[test]
fn chunked_commit_cancelled_only_table_with_derived_index_does_not_deadlock() {
    let vfs = Arc::new(SimVfs::new(8307));
    let cfg = spill_config(4 * 1024, 64 * 1024, 128 * 1024);
    let e = Engine::create(vfs, cfg).unwrap();

    let (t_live, _) = e.create_table(kv_table("live_tbl")).unwrap();
    let (t_cancelled, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("cancelled_tbl"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "pad".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (_bm_idx, _) = e
        .create_index("cancelled_cat_bm", t_cancelled, ColumnId::new(1))
        .unwrap();

    let pad = "c".repeat(200);
    let mut tx = e.begin();
    // Spill inserts on `t_cancelled`, then delete every own insert on `t_cancelled` so it has
    // only `WriteOp::Cancelled`, while writing live rows to `t_live`.
    let mut cancelled_rids = Vec::new();
    for i in 0..40i64 {
        cancelled_rids.push(
            tx.insert(
                t_cancelled,
                Row::new(vec![Value::Int64(i), Value::text("a"), Value::text(&pad)]),
            )
            .unwrap(),
        );
    }
    for rid in cancelled_rids {
        tx.delete(t_cancelled, rid).unwrap();
    }
    for i in 0..40i64 {
        tx.insert(
            t_live,
            Row::new(vec![Value::Int64(i), Value::text(&format!("{i}-{pad}"))]),
        )
        .unwrap();
    }
    // Must complete cleanly without hanging in `publish_chunked_unlocked`.
    tx.commit().unwrap().unwrap();
    let rtx = e.begin_read_only();
    assert_eq!(rtx.scan(t_live).unwrap().len(), 40);
    assert_eq!(rtx.scan(t_cancelled).unwrap().len(), 0);
}

/// Metamorphic spill-equivalence oracle (`docs/internals/mvcc-and-transactions.md`): executes the exact same mix of
/// committed rows, spilled inserts/updates/patches/deletes, and `SAVEPOINT` + `ROLLBACK TO
/// SAVEPOINT` over spilled committed rows under `write_set_spill_bytes = 256` vs `4 MiB` across
/// both `RowStorage::Lsm` and `RowStorage::Column`, and asserts identical observable results on
/// every `Txn` read/scan/index/facet/FTS/JSON-bitmap/`BatchStream` path.
#[test]
fn write_overlay_metamorphic_spill_equivalence_all_access_paths() {
    use std::ops::Bound;

    use rizzdb_core::{Json, KeyRange, RowId, ValueRange};
    use rizzdb_txn::{FacetRequest, FacetSelect, JsonBitmapPred};

    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        gets: Vec<(i64, Option<Row>)>,
        pk_gets: Vec<(i64, Option<(RowId, Row)>)>,
        get_many: Vec<(RowId, Row)>,
        scan: Vec<(RowId, Row)>,
        scan_chunks: Vec<(RowId, Row)>,
        scan_range: Vec<(RowId, Row)>,
        scan_range_chunks: Vec<(RowId, Row)>,
        pk_min: Option<Vec<Value>>,
        pk_max: Option<Vec<Value>>,
        batch_stream_all: Vec<(RowId, Vec<Value>)>,
        batch_stream_filtered: Vec<(RowId, Vec<Value>)>,
        bm_lookup: Vec<(RowId, Row)>,
        bm_scan: Vec<(RowId, Vec<Value>)>,
        facet_counts: Vec<(Value, usize)>,
        facets_by_scan: Vec<(Value, usize)>,
        facet_filtered: Vec<(Value, usize)>,
        facet_candidates: Vec<(RowId, Vec<Value>)>,
        facet_candidate_ids: Vec<RowId>,
        ord_range: Vec<(RowId, Row)>,
        ord_count: u64,
        ord_min: Option<Vec<Value>>,
        ord_max: Option<Vec<Value>>,
        fts_ids: Vec<RowId>,
        jbm_ids: Vec<u64>,
    }

    fn batch_to_rows(b: &rizzdb_core::Batch) -> Vec<(RowId, Vec<Value>)> {
        b.row_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, b.columns.iter().map(|c| c.get(i)).collect()))
            .collect()
    }

    fn run_once(storage: RowStorage, spill_bytes: usize) -> (Snapshot, Snapshot) {
        let vfs = Arc::new(SimVfs::new(0x919E_0102));
        let mut cfg = spill_config(spill_bytes, 64 * 1024, 128 * 1024);
        cfg.row_storage = storage;
        let e = Engine::create(vfs.clone(), cfg).unwrap();

        let (tid, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "score".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "doc".to_owned(),
                        data_type: DataType::Json,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "note".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (ord_ix, _) = e
            .create_ordered_index(
                "docs_score_ix",
                tid,
                vec![ColumnId::new(2), ColumnId::new(0)],
                false,
            )
            .unwrap();
        e.wait_index_ready(ord_ix, std::time::Duration::from_secs(30))
            .unwrap();
        let (bm_ix, _) = e
            .create_index("docs_cat_bm", tid, ColumnId::new(1))
            .unwrap();
        let (jbm_ix, _) = e
            .create_json_bitmap_index("docs_doc_jbm", tid, ColumnId::new(3))
            .unwrap();
        let (_fts_ix, _) = e
            .create_fulltext_index("docs_note_fts", tid, vec![ColumnId::new(4)])
            .unwrap();

        let make_row = |id: i64, cat: &str, score: i64, env: &str, note: &str| {
            Row::new(vec![
                Value::Int64(id),
                Value::text(cat),
                Value::Int64(score),
                Value::Json(Json::parse(&format!(r#"{{"env":"{env}","id":{id}}}"#)).unwrap()),
                Value::text(note),
            ])
        };

        // 1. Seed 20 committed rows.
        let mut seed_rids = Vec::new();
        {
            let mut tx = e.begin();
            for i in 1..=20i64 {
                let cat = match i % 3 {
                    0 => "alpha",
                    1 => "beta",
                    _ => "gamma",
                };
                let env = if i % 2 == 0 { "prod" } else { "dev" };
                let note = if i % 2 == 0 {
                    format!("seeded nebula item {i}")
                } else {
                    format!("seeded pulsar item {i}")
                };
                let rid = tx
                    .insert(tid, make_row(i, cat, i * 10, env, &note))
                    .unwrap();
                seed_rids.push((i, rid));
            }
            let seed_ts = tx.commit().unwrap().unwrap();
            assert!(
                e.wait_for_index(bm_ix, seed_ts, std::time::Duration::from_secs(30)),
                "bitmap index did not cover seed commit"
            );
        }

        // 2. Open an explicit transaction that spills multiple runs at spill_bytes = 256.
        let pad = "x".repeat(160);
        let mut tx = e.begin();
        let mut new_rids = Vec::new();
        for i in 21..=50i64 {
            let cat = if i % 2 == 0 { "alpha" } else { "omega" };
            let env = if i % 3 == 0 { "prod" } else { "stage" };
            let note = if i % 2 == 0 {
                format!("spilled nebula {i} {pad}")
            } else {
                format!("spilled quasar {i} {pad}")
            };
            let rid = tx
                .insert(tid, make_row(i, cat, i * 10, env, &note))
                .unwrap();
            new_rids.push((i, rid));
        }

        // Full update, partial-column patch, and delete on committed rows.
        tx.update(
            tid,
            seed_rids[2].1, // id = 3
            make_row(3, "omega", 999, "prod", &format!("updated nebula {pad}")),
        )
        .unwrap();
        tx.update_columns(
            tid,
            seed_rids[3].1, // id = 4
            &[
                (ColumnId::new(1), Value::text("omega")),
                (ColumnId::new(2), Value::Int64(888)),
            ],
        )
        .unwrap();
        tx.delete(tid, seed_rids[4].1).unwrap(); // id = 5
        tx.delete(tid, seed_rids[5].1).unwrap(); // id = 6

        // Update and delete earlier spilled inserts.
        tx.update(
            tid,
            new_rids[0].1, // id = 21
            make_row(21, "alpha", 215, "prod", &format!("edited nebula {pad}")),
        )
        .unwrap();
        tx.delete(tid, new_rids[1].1).unwrap(); // id = 22

        // Savepoint + spill + rollback over committed rows (writes WriteOp::Cancelled over spilled
        // committed-row updates/deletes; committed rows 8..=13 MUST remain visible on all paths!).
        let sp = tx.savepoint();
        for &(id, rid) in &seed_rids[7..10] {
            tx.update(
                tid,
                rid,
                make_row(id, "rolled", 7777, "stage", &format!("rolled nebula {pad}")),
            )
            .unwrap();
        }
        for &(_, rid) in &seed_rids[10..13] {
            tx.delete(tid, rid).unwrap();
        }
        for i in 200..210i64 {
            tx.insert(
                tid,
                make_row(i, "rolled", i, "prod", &format!("rolled insert {pad}")),
            )
            .unwrap();
        }
        tx.rollback_to(sp);

        // Verify spilling actually occurred iff spill_bytes == 256 (positive-proof probe).
        let spill_files: Vec<_> = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("txn-spill-"))
            .collect();
        assert_eq!(
            !spill_files.is_empty(),
            spill_bytes == 256,
            "unexpected spill file state for spill_bytes={spill_bytes}: {spill_files:?}"
        );

        // Guard checks: non-overlaying fast paths MUST refuse tables with spilled writes.
        assert!(matches!(
            tx.scan_chunk(tid, None, 16),
            Err(Error::Unsupported { .. })
        ));
        assert_eq!(
            tx.scan_range_batch(tid, &KeyRange::all(), &[ColumnId::new(0)])
                .unwrap(),
            None
        );
        assert!(matches!(
            tx.scan_range_columns(tid, &KeyRange::all(), &[ColumnId::new(0)]),
            Err(Error::Unsupported { .. })
        ));

        let sample_snapshot = |t: &rizzdb_txn::Txn<'_>| -> Snapshot {
            let def = t.table_def(tid).unwrap().clone();
            let all_cols = [ColumnId::new(0), ColumnId::new(1), ColumnId::new(2)];
            let pk_range = KeyRange::from_values(
                &def,
                Bound::Included(&[Value::Int64(3)]),
                Bound::Included(&[Value::Int64(28)]),
            )
            .unwrap();

            let probe_ids = [1i64, 3, 4, 5, 8, 11, 21, 22, 25, 200];
            let gets: Vec<_> = seed_rids
                .iter()
                .chain(&new_rids)
                .filter(|(k, _)| probe_ids.contains(k))
                .map(|(k, rid)| (*k, t.get(tid, *rid).unwrap()))
                .collect();
            let pk_gets: Vec<_> = probe_ids
                .iter()
                .map(|&k| (k, t.get_by_pk(tid, &[Value::Int64(k)]).unwrap()))
                .collect();
            let many_rids: Vec<RowId> = seed_rids
                .iter()
                .take(15)
                .chain(new_rids.iter().take(10))
                .map(|(_, rid)| *rid)
                .collect();
            let get_many = t.get_many(tid, &many_rids).unwrap();

            let scan = t.scan(tid).unwrap();
            let mut scan_chunks = Vec::new();
            t.scan_chunks(tid, |chunk| {
                scan_chunks.extend(chunk);
                Ok(true)
            })
            .unwrap();
            // Lockstep merge must preserve strict ascending RowId order.
            assert!(
                scan_chunks.windows(2).all(|w| w[0].0 < w[1].0),
                "scan_chunks out of RowId order (spill_bytes={spill_bytes})"
            );

            let scan_range = t.scan_range(tid, &pk_range).unwrap();
            let mut scan_range_chunks = Vec::new();
            t.scan_range_chunks(tid, &pk_range, Some(7), |chunk| {
                scan_range_chunks.extend(chunk);
                Ok(true)
            })
            .unwrap();
            let pk_min = t.pk_extreme(tid, &pk_range, false).unwrap();
            let pk_max = t.pk_extreme(tid, &pk_range, true).unwrap();

            let mut batch_stream_all = Vec::new();
            for b in t.table_columns(tid, &all_cols, &[]).unwrap() {
                batch_stream_all.extend(batch_to_rows(&b.unwrap()));
            }
            let filter = [ValueRange {
                column: ColumnId::new(2),
                lower: Bound::Included(Value::Int64(100)),
                upper: Bound::Included(Value::Int64(300)),
            }];
            let mut batch_stream_filtered = Vec::new();
            for b in t
                .table_columns_filtered(tid, &all_cols, &filter, &[])
                .unwrap()
            {
                batch_stream_filtered.extend(batch_to_rows(&b.unwrap()));
            }

            let bm_lookup = t.index_lookup(bm_ix, &Value::text("omega")).unwrap();
            let bm_scan = batch_to_rows(
                &t.index_scan(bm_ix, &Value::text("alpha"), &all_cols)
                    .unwrap(),
            );
            let mut facet_counts = t.facet_counts(bm_ix).unwrap();
            facet_counts.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));
            let mut facets_by_scan = t.facets_by_scan(bm_ix).unwrap();
            facets_by_scan.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));

            let req = FacetRequest {
                rows: None,
                rows_not: None,
                table: tid,
                filters: vec![],
                selections: vec![FacetSelect::new(bm_ix, 0, vec![Value::text("omega")])],
                counts: vec![bm_ix.into()],
            };
            let mut facet_filtered = t
                .facet_counts_filtered(&req)
                .unwrap()
                .columns
                .into_iter()
                .next()
                .unwrap_or_default();
            facet_filtered.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));
            let facet_candidates = batch_to_rows(&t.facet_candidates(&req, &all_cols).unwrap());
            let facet_candidate_ids = t.facet_candidate_ids(&req, true).unwrap();

            let ord_range_key = KeyRange::all();
            let ord_range = t.index_range(ord_ix, &ord_range_key, None).unwrap();
            let ord_count = t.index_range_count(ord_ix, &ord_range_key).unwrap();
            let ord_min = t.index_extreme(ord_ix, &ord_range_key, false).unwrap();
            let ord_max = t.index_extreme(ord_ix, &ord_range_key, true).unwrap();

            let mut fts_ids = t
                .fts_search("docs_note_fts", "nebula", None, 100)
                .unwrap()
                .ids;
            fts_ids.sort_unstable();
            let prod_vals = [Value::text("prod")];
            let jbm_ids: Vec<u64> = t
                .json_bitmap_eval(
                    jbm_ix,
                    &[JsonBitmapPred::Values {
                        path: "$.env",
                        values: &prod_vals,
                    }],
                )
                .unwrap()
                .iter()
                .collect();

            Snapshot {
                gets,
                pk_gets,
                get_many,
                scan,
                scan_chunks,
                scan_range,
                scan_range_chunks,
                pk_min,
                pk_max,
                batch_stream_all,
                batch_stream_filtered,
                bm_lookup,
                bm_scan,
                facet_counts,
                facets_by_scan,
                facet_filtered,
                facet_candidates,
                facet_candidate_ids,
                ord_range,
                ord_count,
                ord_min,
                ord_max,
                fts_ids,
                jbm_ids,
            }
        };

        let uncommitted = sample_snapshot(&tx);
        // Estimate must not claim 0 when uncommitted rows match!
        let est_req = FacetRequest {
            rows: None,
            rows_not: None,
            table: tid,
            filters: vec![],
            selections: vec![FacetSelect::new(bm_ix, 0, vec![Value::text("omega")])],
            counts: vec![],
        };
        if let Some(est) = tx.facet_candidates_estimate(&est_req) {
            assert!(
                est.rows > 0,
                "facet_candidates_estimate must include spilled writes (spill_bytes={spill_bytes})"
            );
        }

        let commit_ts = tx.commit().unwrap().unwrap();
        assert!(
            e.wait_for_index(bm_ix, commit_ts, std::time::Duration::from_secs(30)),
            "bitmap index did not cover spilled commit"
        );
        let ro = e.begin_read_only();
        let committed = sample_snapshot(&ro);
        drop(ro);
        (uncommitted, committed)
    }

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let (base_uncomm, base_comm) = run_once(storage, 4 * 1024 * 1024);
        let (spill_uncomm, spill_comm) = run_once(storage, 256);
        assert_eq!(
            base_uncomm, spill_uncomm,
            "uncommitted spilled overlay diverged on {storage:?}"
        );
        assert_eq!(
            base_comm, spill_comm,
            "post-commit state diverged on {storage:?}"
        );
    }
}

#[test]
fn spilled_write_and_own_key_read_faults_propagate_without_resurrection_or_panic() {
    let vfs = SimVfs::new(0x44_0011);
    let cfg = EngineConfig {
        write_set_spill_bytes: 256,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("spill_fault_t"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "payload".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    let pad = "p".repeat(180);
    let mut tx = e.begin();
    let mut rids = Vec::new();
    for i in 1..=12i64 {
        let rid = tx
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("row-{i}-{pad}")),
                ]),
            )
            .unwrap();
        rids.push((i, rid));
    }
    assert!(
        vfs.list()
            .unwrap()
            .iter()
            .any(|n| n.starts_with("txn-spill-")),
        "expected spilled write-set file on disk"
    );

    // Update row 1 (which was spilled in run 0) so it lives in both memory and spill run 0,
    // while row 2 lives only in spill run 0.
    let sp = tx.savepoint();
    tx.update(
        tid,
        rids[0].1,
        Row::new(vec![Value::Int64(1), Value::text("in-mem-override")]),
    )
    .unwrap();

    // Inject VFS read failures on spill files: deleting row 1 (in mem + spill) or row 2
    // (spill-only) must propagate `Error::Io` instead of silently dropping the tombstone /
    // resurrecting the spilled insert or panicking in `remove_own_key`.
    vfs.fail_reads_matching("txn-spill-");
    let err1 = tx.delete(tid, rids[0].1).unwrap_err();
    assert!(
        matches!(err1, Error::Io(_)),
        "expected Io error when deleting mem+spilled row under spill read fault, got {err1:?}"
    );
    let err2 = tx.delete(tid, rids[1].1).unwrap_err();
    assert!(
        matches!(err2, Error::Io(_)),
        "expected Io error when deleting spilled-only row under spill read fault, got {err2:?}"
    );

    // Clear the injected read fault WITHOUT rolling back the savepoint first: both rows and
    // their PK lookups must still be completely consistent (no overlay/own_keys desync).
    vfs.clear_faults();
    assert!(
        tx.get_by_pk(tid, &[Value::Int64(1)]).unwrap().is_some(),
        "row 1 must remain intact in both overlay and own_keys after failed delete"
    );
    assert!(
        tx.get_by_pk(tid, &[Value::Int64(2)]).unwrap().is_some(),
        "row 2 must remain intact in both overlay and own_keys after failed delete"
    );

    tx.rollback_to(sp);
    tx.delete(tid, rids[0].1).unwrap();
    tx.delete(tid, rids[1].1).unwrap();
    assert_eq!(tx.get(tid, rids[0].1).unwrap(), None);
    assert_eq!(tx.get(tid, rids[1].1).unwrap(), None);
    assert_eq!(tx.get_by_pk(tid, &[Value::Int64(1)]).unwrap(), None);
    assert_eq!(tx.get_by_pk(tid, &[Value::Int64(2)]).unwrap(), None);
    tx.commit().unwrap();
}

#[test]
fn ordered_index_chunk_columns_meters_own_write_blobs_and_preserves_index_order() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct BudgetResources {
        cap: usize,
        held: AtomicUsize,
        peak: AtomicUsize,
        cancel: AtomicBool,
    }

    impl BudgetResources {
        fn new(cap: usize, cancelled: bool) -> Arc<Self> {
            Arc::new(Self {
                cap,
                held: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                cancel: AtomicBool::new(cancelled),
            })
        }

        fn held(&self) -> usize {
            self.held.load(Ordering::SeqCst)
        }

        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }
    }

    impl rizzdb_core::ctx::Resources for BudgetResources {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.cancel.load(Ordering::Acquire) {
                return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
            }
            Ok(())
        }

        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            self.check_cancel()?;
            if bytes == 0 {
                return Ok(());
            }
            let prev = self.held.fetch_add(bytes, Ordering::SeqCst);
            let next = prev.saturating_add(bytes);
            if next > self.cap {
                self.held.fetch_sub(bytes, Ordering::SeqCst);
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.cap,
                });
            }
            self.peak.fetch_max(next, Ordering::SeqCst);
            Ok(())
        }

        fn release(&self, bytes: usize) {
            if bytes > 0 {
                self.held.fetch_sub(bytes, Ordering::SeqCst);
            }
        }

        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    for (label, column_primary) in [("row", false), ("column", true)] {
        let vfs = Arc::new(SimVfs::new(9201 + u64::from(column_primary)));
        let cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
            inline_value_threshold: 64,
            column_primary_tables: if column_primary {
                vec!["docs".to_owned()]
            } else {
                Vec::new()
            },
            ..EngineConfig::default()
        };
        let e = Engine::create(vfs, cfg).unwrap();
        let (tid, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "sort_key".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (ix, _) = e
            .create_ordered_index("by_sort", tid, vec![ColumnId::new(1)], false)
            .unwrap();
        e.wait_index_ready(ix, std::time::Duration::from_secs(5))
            .unwrap();

        // Commit 20 rows whose secondary index order (`sort_key`) is reversed relative to RowId
        // and whose payloads spill to out-of-row `.blb` files (> 64 B threshold).
        let mut committed_rids = Vec::new();
        {
            let mut tx = e.begin();
            for i in 1..=20i64 {
                let sort_key = 1000 - i * 10;
                let payload = format!("committed-{i:02}-{}", "c".repeat(4096));
                let rid = tx
                    .insert(
                        tid,
                        Row::new(vec![
                            Value::Int64(i),
                            Value::Int64(sort_key),
                            Value::text(&payload),
                        ]),
                    )
                    .unwrap();
                committed_rids.push((i, rid));
            }
            tx.commit().unwrap();
        }

        // Open a write transaction that interleaves uncommitted inserts and updated committed
        // rows (carrying wide payloads / `.blb` refs) across the index order.
        let mut tx = e.begin();
        for &(i, rid) in committed_rids.iter().step_by(2) {
            let new_sort_key = 1000 - i * 10 - 1;
            let payload = format!("updated-{i:02}-{}", "u".repeat(4096));
            tx.update(
                tid,
                rid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::Int64(new_sort_key),
                    Value::text(&payload),
                ]),
            )
            .unwrap();
        }
        // Uncommitted-only high range (`sort_key` in 2000..=2190) so tight-budget tests prove
        // own-write resolution itself is metered even with zero committed rows in the chunk.
        for j in 0..20i64 {
            let id = 100 + j;
            let sort_key = 2190 - j * 10;
            let payload = format!("own-{id:03}-{}", "o".repeat(4096));
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(sort_key),
                    Value::text(&payload),
                ]),
            )
            .unwrap();
        }

        let cols = [ColumnId::new(0), ColumnId::new(1), ColumnId::new(2)];

        // 1. Generous budget: exact index-key ordering across mixed committed + own rows, exact
        //    payload resolution, nonzero peak budget charge, and zero leak after return.
        let generous = BudgetResources::new(2 * 1024 * 1024, false);
        {
            let _stmt =
                tx.enter_statement(rizzdb_core::ctx::SharedResources::new(generous.clone()));
            let (batch, resume) = tx
                .index_range_chunk_columns(ix, &rizzdb_core::KeyRange::all(), &cols, 100)
                .unwrap();
            assert!(resume.is_none(), "[{label}] expected single full chunk");
            assert_eq!(
                batch.len(),
                40,
                "[{label}] expected 20 committed + 20 own rows"
            );
            let mut prev_sort = i64::MIN;
            for r in 0..batch.len() {
                let Value::Int64(id) = batch.columns[0].get(r) else {
                    panic!("[{label}] expected Int64 id");
                };
                let Value::Int64(sk) = batch.columns[1].get(r) else {
                    panic!("[{label}] expected Int64 sort_key");
                };
                assert!(
                    sk > prev_sort,
                    "[{label}] index_range_chunk_columns must preserve index-key order: {sk} <= {prev_sort}"
                );
                prev_sort = sk;
                let expected = if id >= 100 {
                    format!("own-{id:03}-{}", "o".repeat(4096))
                } else if id % 2 == 1 {
                    format!("updated-{id:02}-{}", "u".repeat(4096))
                } else {
                    format!("committed-{id:02}-{}", "c".repeat(4096))
                };
                assert_eq!(
                    text_of(&batch.columns[2].get(r)),
                    expected,
                    "[{label}] payload mismatch for id={id}"
                );
            }
        }
        assert!(
            generous.peak() >= 40 * 4096,
            "[{label}] expected ReadBudget peak >= 160 KiB, got {}",
            generous.peak()
        );
        assert_eq!(
            generous.held(),
            0,
            "[{label}] ReadBudget leaked after return"
        );

        // 2. Tight budget on 100%-uncommitted wide range: must reject with MemoryBudgetExceeded
        //    and release all reservations cleanly.
        let own_only_range = rizzdb_core::KeyRange::from_typed_values(
            &[DataType::Int64],
            std::ops::Bound::Included(&[Value::Int64(2000)][..]),
            std::ops::Bound::Unbounded,
        )
        .unwrap();
        let tight = BudgetResources::new(24 * 1024, false);
        {
            let _stmt = tx.enter_statement(rizzdb_core::ctx::SharedResources::new(tight.clone()));
            let err = tx
                .index_range_chunk_columns(ix, &own_only_range, &cols, 100)
                .unwrap_err();
            assert!(
                matches!(err, Error::MemoryBudgetExceeded { .. }),
                "[{label}] expected MemoryBudgetExceeded on own-write wide chunk, got {err:?}"
            );
        }
        assert_eq!(
            tight.held(),
            0,
            "[{label}] ReadBudget leaked after MemoryBudgetExceeded"
        );

        // 3. Cooperative cancellation on own-write chunk: must return QueryCancelled with zero
        //    reservation leak.
        let cancelled = BudgetResources::new(2 * 1024 * 1024, true);
        {
            let _stmt =
                tx.enter_statement(rizzdb_core::ctx::SharedResources::new(cancelled.clone()));
            let err = tx
                .index_range_chunk_columns(ix, &own_only_range, &cols, 100)
                .unwrap_err();
            assert!(
                matches!(err, Error::QueryCancelled { .. }),
                "[{label}] expected QueryCancelled on own-write chunk, got {err:?}"
            );
        }
        assert_eq!(
            cancelled.held(),
            0,
            "[{label}] ReadBudget leaked after QueryCancelled"
        );

        tx.commit().unwrap();
        e.close().unwrap();
    }
}

#[test]
fn chunked_staged_ddl_reference_pk_deltas_and_cancelled_key_refs() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(0x9911 + storage as u64));
        let cfg = EngineConfig {
            row_storage: storage,
            write_set_spill_bytes: 256,
            lsm: rizzdb_txn::LsmConfig::tiny(),
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (parent, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("p_ref"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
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
            })
            .unwrap();
        let (bmp_ix, _) = e
            .create_index("p_ref_tag_bmp", parent, ColumnId::new(1))
            .unwrap();

        let mut seed_rids = Vec::new();
        {
            let mut tx = e.begin();
            for i in 1..=10i64 {
                let rid = tx
                    .insert(
                        parent,
                        Row::new(vec![Value::Int64(i), Value::text(&format!("seed-{i}"))]),
                    )
                    .unwrap();
                seed_rids.push((i, rid));
            }
            tx.commit().unwrap();
        }

        // Case 1: Spilled staged-DDL txn performing INSERT + UPDATE on keyed existing table AND
        // dropping its existing bitmap index must NOT emit duplicate/spurious PK IndexDeltas
        // (checked strictly by RefAuthority::check_index_deltas on RowStorage::Reference) and must
        // skip dropped derived indexes during publish_chunked_ddl_unlocked.
        {
            let mut tx = e.begin();
            let pad = "v".repeat(200);
            for &(i, rid) in &seed_rids {
                tx.update(
                    parent,
                    rid,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text(&format!("upd-{i}-{pad}")),
                    ]),
                )
                .unwrap();
            }
            for i in 11..=20i64 {
                tx.insert(
                    parent,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text(&format!("ins-{i}-{pad}")),
                    ]),
                )
                .unwrap();
            }
            tx.drop_index(bmp_ix).unwrap();
            tx.commit().unwrap();
        }

        // Case 2: Spilled writes with `key_refs` (via `assert_pk_exists`) that are subsequently all
        // cancelled (`had_dml == false`, `is_spilled() == true`, `has_key_refs() == true`) +
        // staged DDL must record `conflict_summary` via `record_chunked` without panicking in
        // `unspilled_writes()`.
        {
            let mut tx = e.begin();
            let st = tx
                .create_table_with_unique_indexes(
                    TableDefInput {
                        name: rizzdb_core::ObjectName::in_public("tmp_cancel"),
                        columns: vec![
                            ColumnDef {
                                name: "id".to_owned(),
                                data_type: DataType::Int64,
                                nullable: false,
                            },
                            ColumnDef {
                                name: "body".to_owned(),
                                data_type: DataType::Text,
                                nullable: false,
                            },
                        ],
                        primary_key: vec![ColumnId::ZERO],
                    },
                    None,
                    rizzdb_core::TableConstraints::default(),
                    vec![],
                    false,
                )
                .unwrap()
                .unwrap();
            let pad = "z".repeat(200);
            for i in 1..=10i64 {
                assert!(tx.assert_pk_exists(parent, &[Value::Int64(i)]).unwrap());
                tx.insert(
                    st,
                    Row::new(vec![Value::Int64(i), Value::text(&format!("{pad}-{i}"))]),
                )
                .unwrap();
            }
            // Dropping `tmp_cancel` cancels all spilled writes -> `had_dml == false`,
            // `is_spilled() == true`, `has_key_refs() == true`.
            tx.drop_table(st).unwrap();
            tx.commit().unwrap();
        }

        let ro = e.begin_read_only();
        assert_eq!(ro.scan(parent).unwrap().len(), 20);
        assert!(ro.index("public", "p_ref_tag_bmp").is_none());
        drop(ro);
        e.close().unwrap();

        let reopened = Engine::open(vfs, cfg).unwrap();
        let ro2 = reopened.begin_read_only();
        assert_eq!(ro2.scan(parent).unwrap().len(), 20);
        assert!(ro2.index("public", "p_ref_tag_bmp").is_none());
        drop(ro2);
        reopened.close().unwrap();
    }
}
