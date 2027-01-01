//! Shrinking stateful operation-sequence `proptest` on the `Txn` API against `rizzdb-model`:
//! interleaves point writes, multi-row chunked writes (write-set spill), out-of-row `.blb`
//! payloads, aborted transactions, pinned MVCC snapshots, `checkpoint`, `maintain` (flush/compact/
//! GC), clean reopens, and `SimVfs::crash` power-loss recovery across `RowStorage::Lsm` and
//! `RowStorage::Column`.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Timestamp, Value};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_model::Model;
use rizzdb_model::history::HistoryTarget;
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage, Txn};

const KEY_SPACE: i64 = 12;

#[derive(Clone, Debug)]
enum PayloadKind {
    Short(u16),
    Blob(u16),
    Null,
}

#[derive(Clone, Debug)]
enum TxnOp {
    Upsert {
        key: i64,
        cat: i64,
        payload: PayloadKind,
    },
    Delete {
        key: i64,
    },
    MultiRowBatch {
        start_key: i64,
        count: u8,
        tag: u16,
    },
    AbortedWrite {
        key: i64,
        tag: u16,
    },
    PinSnapshot,
    DropOldestSnapshot,
    Checkpoint,
    Maintain,
    CleanReopen,
    CrashReopen {
        crash_seed: u64,
    },
}

fn payload_strategy() -> impl Strategy<Value = PayloadKind> {
    prop_oneof![
        4 => (0u16..200).prop_map(PayloadKind::Short),
        3 => (0u16..200).prop_map(PayloadKind::Blob),
        2 => Just(PayloadKind::Null),
    ]
}

fn txn_op_strategy() -> impl Strategy<Value = TxnOp> {
    prop_oneof![
        6 => (0..KEY_SPACE, 0i64..4, payload_strategy())
            .prop_map(|(key, cat, payload)| TxnOp::Upsert { key, cat, payload }),
        3 => (0..KEY_SPACE).prop_map(|key| TxnOp::Delete { key }),
        2 => (0..KEY_SPACE, 2u8..6, 0u16..100)
            .prop_map(|(start_key, count, tag)| TxnOp::MultiRowBatch { start_key, count, tag }),
        2 => (0..KEY_SPACE, 0u16..100).prop_map(|(key, tag)| TxnOp::AbortedWrite { key, tag }),
        2 => Just(TxnOp::PinSnapshot),
        2 => Just(TxnOp::DropOldestSnapshot),
        2 => Just(TxnOp::Checkpoint),
        3 => Just(TxnOp::Maintain),
        2 => Just(TxnOp::CleanReopen),
        2 => any::<u64>().prop_map(|crash_seed| TxnOp::CrashReopen { crash_seed }),
    ]
}

fn table_def() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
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
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_value(p: &PayloadKind) -> Value {
    match p {
        PayloadKind::Short(tag) => Value::text(&format!("s-{tag:03}")),
        PayloadKind::Blob(tag) => Value::text(&format!("b-{tag:03}-{}", "x".repeat(96))),
        PayloadKind::Null => Value::Null,
    }
}

fn engine_cfg(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 1024,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 2 << 20,
            block_bytes: 256,
            run_target_bytes: 2048,
            level_base_bytes: 4096,
            l0_trigger: 2,
            max_open_runs: 4,
            manifest_roll_min: 1024,
            ..LsmConfig::tiny()
        }
        .with_memtable_bytes(2048),
        inline_value_threshold: 48,
        write_set_spill_bytes: 256,
        stream_batch_rows: 8,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn canonical_rows(rows: Vec<(rizzdb_core::RowId, Row)>) -> BTreeMap<i64, Vec<Value>> {
    let mut out = BTreeMap::new();
    for (_, r) in rows {
        let Value::Int64(k) = r.values()[0] else {
            panic!("expected Int64 key");
        };
        out.insert(k, r.values().to_vec());
    }
    out
}

fn verify_state(
    engine: &Engine,
    model: &Model,
    table: TableId,
    pins: &VecDeque<(Txn<'_>, Timestamp)>,
    step_label: &str,
) {
    let latest_ts = model.visible_ts();
    let expected_latest = canonical_rows(model.scan_at(table, latest_ts).unwrap());
    let ro = engine.begin_read_only();
    let got_latest = canonical_rows(ro.scan(table).unwrap());
    assert_eq!(
        got_latest, expected_latest,
        "full scan mismatch against rizzdb-model after {step_label}"
    );
    for k in 0..KEY_SPACE {
        let got_pk = ro
            .get_by_pk(table, &[Value::Int64(k)])
            .unwrap()
            .map(|(_, r)| r.values().to_vec());
        let want_pk = expected_latest.get(&k).cloned();
        assert_eq!(
            got_pk, want_pk,
            "get_by_pk({k}) mismatch against rizzdb-model after {step_label}"
        );
    }
    drop(ro);

    for (snap_tx, ts) in pins {
        let want_snap = canonical_rows(model.scan_at(table, *ts).unwrap());
        let got_snap = canonical_rows(snap_tx.scan(table).unwrap());
        assert_eq!(
            got_snap, want_snap,
            "pinned snapshot at ts={ts} diverged after {step_label}"
        );
    }
}

fn run_epoch(
    engine: &Engine,
    model: &mut Model,
    table: TableId,
    ops: &[TxnOp],
    start_idx: usize,
) -> Option<(usize, Option<u64>)> {
    let mut pins: VecDeque<(Txn<'_>, Timestamp)> = VecDeque::new();
    for (offset, op) in ops[start_idx..].iter().enumerate() {
        let idx = start_idx + offset;
        match op {
            TxnOp::Upsert { key, cat, payload } => {
                let row = Row::new(vec![
                    Value::Int64(*key),
                    Value::Int64(*cat),
                    make_value(payload),
                ]);
                let mut tx = engine.begin();
                let mut mtx = model.begin();
                let eng_existing = tx.get_by_pk(table, &[Value::Int64(*key)]).unwrap();
                let mod_existing = model.get_by_pk(&mtx, table, &[Value::Int64(*key)]).unwrap();
                assert_eq!(eng_existing.is_some(), mod_existing.is_some());
                if let (Some((eid, _)), Some((mid, _))) = (eng_existing, mod_existing) {
                    tx.update(table, eid, row.clone()).unwrap();
                    model.update(&mut mtx, table, mid, row).unwrap();
                } else {
                    tx.insert(table, row.clone()).unwrap();
                    model.insert(&mut mtx, table, row).unwrap();
                }
                tx.commit().unwrap();
                model.commit(mtx).unwrap();
            }
            TxnOp::Delete { key } => {
                let mut tx = engine.begin();
                let mut mtx = model.begin();
                let eng_existing = tx.get_by_pk(table, &[Value::Int64(*key)]).unwrap();
                let mod_existing = model.get_by_pk(&mtx, table, &[Value::Int64(*key)]).unwrap();
                assert_eq!(eng_existing.is_some(), mod_existing.is_some());
                if let (Some((eid, _)), Some((mid, _))) = (eng_existing, mod_existing) {
                    tx.delete(table, eid).unwrap();
                    model.delete(&mut mtx, table, mid).unwrap();
                    tx.commit().unwrap();
                    model.commit(mtx).unwrap();
                } else {
                    tx.abort();
                    model.abort(mtx);
                }
            }
            TxnOp::MultiRowBatch {
                start_key,
                count,
                tag,
            } => {
                let mut tx = engine.begin();
                let mut mtx = model.begin();
                for d in 0..i64::from(*count) {
                    let k = (*start_key + d) % KEY_SPACE;
                    let row = Row::new(vec![
                        Value::Int64(k),
                        Value::Int64(k % 4),
                        Value::text(&format!("batch-{tag:03}-{k}-{}", "z".repeat(88))),
                    ]);
                    let eng_existing = tx.get_by_pk(table, &[Value::Int64(k)]).unwrap();
                    let mod_existing = model.get_by_pk(&mtx, table, &[Value::Int64(k)]).unwrap();
                    assert_eq!(eng_existing.is_some(), mod_existing.is_some());
                    if let (Some((eid, _)), Some((mid, _))) = (eng_existing, mod_existing) {
                        tx.update(table, eid, row.clone()).unwrap();
                        model.update(&mut mtx, table, mid, row).unwrap();
                    } else {
                        tx.insert(table, row.clone()).unwrap();
                        model.insert(&mut mtx, table, row).unwrap();
                    }
                }
                tx.commit().unwrap();
                model.commit(mtx).unwrap();
            }
            TxnOp::AbortedWrite { key, tag } => {
                let row = Row::new(vec![
                    Value::Int64(*key),
                    Value::Int64(99),
                    Value::text(&format!("aborted-{tag:03}-{}", "q".repeat(80))),
                ]);
                let mut tx = engine.begin();
                if let Some((eid, _)) = tx.get_by_pk(table, &[Value::Int64(*key)]).unwrap() {
                    tx.update(table, eid, row).unwrap();
                } else {
                    tx.insert(table, row).unwrap();
                }
                tx.abort();
            }
            TxnOp::PinSnapshot => {
                if pins.len() < 3 {
                    let snap_tx = engine.begin_read_only();
                    let ts = model.visible_ts();
                    pins.push_back((snap_tx, ts));
                }
            }
            TxnOp::DropOldestSnapshot => {
                pins.pop_front();
            }
            TxnOp::Checkpoint => {
                engine.checkpoint().unwrap();
            }
            TxnOp::Maintain => {
                for _ in 0..4 {
                    engine.maintain();
                    engine.maintain_storage();
                }
            }
            TxnOp::CleanReopen => {
                verify_state(
                    engine,
                    model,
                    table,
                    &pins,
                    &format!("before step {idx} CleanReopen"),
                );
                return Some((idx + 1, None));
            }
            TxnOp::CrashReopen { crash_seed } => {
                return Some((idx + 1, Some(*crash_seed)));
            }
        }
    }
    verify_state(engine, model, table, &pins, "final");
    None
}

fn run_txn_sequence(storage: RowStorage, ops: &[TxnOp]) {
    let mut vfs = Arc::new(SimVfs::new(0x7478_0001));
    let cfg = engine_cfg(storage);
    let mut engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let mut model = Model::new();

    let (table, _) = engine.create_table(table_def()).unwrap();
    let (model_table, _) = model.create_table(table_def()).unwrap();
    assert_eq!(table, model_table);

    let mut pos = 0;
    while let Some((next_pos, crash_seed)) = run_epoch(&engine, &mut model, table, ops, pos) {
        if let Some(seed) = crash_seed {
            let mode = match seed % 4 {
                0 => rizzdb_log::CrashMode::Kill9,
                1 => rizzdb_log::CrashMode::PowerLossDropUnsynced,
                2 => rizzdb_log::CrashMode::PowerLossTornPrefix,
                _ => rizzdb_log::CrashMode::PowerLossSparseSectors,
            };
            engine.abort_without_shutdown();
            drop(engine);
            vfs = Arc::new(vfs.crash_with(seed, mode));
        } else {
            drop(engine);
        }
        engine = Engine::open(vfs.clone(), cfg.clone()).unwrap();
        let empty = VecDeque::new();
        verify_state(
            &engine,
            &model,
            table,
            &empty,
            &format!("reopen after step {} (crash={crash_seed:?})", next_pos - 1),
        );
        pos = next_pos;
    }
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    #[test]
    fn stateful_txn_sequence_matches_model_row(
        ops in proptest::collection::vec(txn_op_strategy(), 1..20),
    ) {
        run_txn_sequence(RowStorage::Lsm, &ops);
    }

    #[test]
    fn stateful_txn_sequence_matches_model_column(
        ops in proptest::collection::vec(txn_op_strategy(), 1..20),
    ) {
        run_txn_sequence(RowStorage::Column, &ops);
    }
}

/// Regression test (`ADR-0081`, `ADR-0083`): a chunked commit (`KIND_TXN_COMMIT`) whose table
/// already flushed past `ts` while derived bitmap/FTS segments have `derived_replay_from < ts`
/// must still be replayed into derived segments on recovery, and subsequent seal/backup after an
/// aborted chunked txn must not clobber the active WAL segment.
#[test]
fn chunked_commit_replays_into_derived_indexes_and_survives_seal_backup() {
    let vfs = Arc::new(SimVfs::new(0xC40C_D3A1));
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: DurableConfig {
            segment_size: 4096,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::tiny(),
        inline_value_threshold: 48,
        write_set_spill_bytes: 128,
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (table, _) = engine.create_table(table_def()).unwrap();
    let (_bm, _) = engine
        .create_index("ix_cat_bm", table, ColumnId::new(1))
        .unwrap();
    let (_fts, _) = engine
        .create_fulltext_index("ix_note_fts", table, vec![ColumnId::new(2)])
        .unwrap();
    engine.checkpoint().unwrap();

    // Commit a chunked transaction whose rows carry blobs and exceed `write_set_spill_bytes`,
    // then flush only the table (leaving derived index segments behind the table's `replay_from`).
    {
        let mut tx = engine.begin();
        for k in 0..4i64 {
            tx.insert(
                table,
                Row::new(vec![
                    Value::Int64(k),
                    Value::Int64(k % 3),
                    Value::text(&format!("bravo chunked-{k}-{}", "x".repeat(140))),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.maintain_storage();

    // Trigger a backup (seals WAL), then an aborted chunked write conflict on the new empty WAL
    // segment, then a second backup (must sync untracked frames in place without overwriting the
    // active segment or violating `CheckedVfs`).
    let backup1 = Arc::new(SimVfs::new(0xBACC_0011));
    engine
        .backup(backup1.clone(), rizzdb_txn::BackupOptions {})
        .unwrap();

    let mut conflicting = engine.begin();
    let mut winner = engine.begin();
    winner
        .insert(
            table,
            Row::new(vec![
                Value::Int64(99),
                Value::Int64(1),
                Value::text(&format!("alpha winner-{}", "w".repeat(100))),
            ]),
        )
        .unwrap();
    winner.commit().unwrap();
    for k in 50..54i64 {
        conflicting
            .insert(
                table,
                Row::new(vec![
                    Value::Int64(k),
                    Value::Int64(2),
                    Value::text(&format!("delta conflict-{k}-{}", "c".repeat(100))),
                ]),
            )
            .unwrap();
    }
    assert!(conflicting.commit().is_err());

    let backup2 = Arc::new(SimVfs::new(0xBACC_0022));
    engine
        .backup(backup2.clone(), rizzdb_txn::BackupOptions {})
        .unwrap();
    engine.abort_without_shutdown();
    drop(engine);

    // Both crash recovery (Kill9 + sparse power loss) and backup restores must recover all bitmap
    // and FTS index entries.
    for (label, open_vfs) in [
        (
            "kill9",
            Arc::new(vfs.crash_with(0xC0A5_0001, rizzdb_log::CrashMode::Kill9)),
        ),
        (
            "crash",
            Arc::new(vfs.crash_with(0xC0A5_0001, rizzdb_log::CrashMode::PowerLossSparseSectors)),
        ),
        ("backup1", backup1),
        ("backup2", backup2),
    ] {
        let reopened = Engine::open(open_vfs, cfg.clone())
            .unwrap_or_else(|e| panic!("{label}: open failed: {e}"));
        let stats = rizzdb_txn::testing::check_engine_indexes_vs_scan(&reopened, 7);
        assert!(stats.bitmap_checked >= 1, "{label}: {stats:?}");
        assert!(stats.fulltext_checked >= 1, "{label}: {stats:?}");
    }
}

/// Regression test (`docs/internals/storage-and-wal.md`, `ADR-0081`): when a chunked transaction writes `KIND_TXN_CHUNK`
/// into an earlier WAL segment and its `KIND_TXN_COMMIT` rolls over into the next segment,
/// checkpoint WAL cleanup must retain the chunk-bearing segment until the chunked commit's own
/// `commit_ts` is covered by the manifest.
#[test]
fn chunked_commit_spanning_wal_rollover_survives_checkpoint_cleanup_and_reopen() {
    let ops = [
        TxnOp::Upsert {
            key: 0,
            cat: 0,
            payload: PayloadKind::Short(0),
        },
        TxnOp::Upsert {
            key: 0,
            cat: 0,
            payload: PayloadKind::Short(0),
        },
        TxnOp::Upsert {
            key: 0,
            cat: 0,
            payload: PayloadKind::Short(0),
        },
        TxnOp::MultiRowBatch {
            start_key: 7,
            count: 4,
            tag: 0,
        },
        TxnOp::Upsert {
            key: 0,
            cat: 0,
            payload: PayloadKind::Short(0),
        },
        TxnOp::Checkpoint,
        TxnOp::MultiRowBatch {
            start_key: 7,
            count: 2,
            tag: 0,
        },
        TxnOp::Checkpoint,
        TxnOp::CleanReopen,
    ];
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        run_txn_sequence(storage, &ops);
    }
}
