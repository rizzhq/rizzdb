//! Shrinking stateful operation-sequence `proptest` for WAL/manifest durability and crash recovery
//! (`MirroredDurable` over `SimVfs` with segment rolls, checkpoints, torn unsynced tails, clean
//! reopens, and simulated power loss).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Row, RowId, TableDef, TableId, Timestamp, TxnId,
    Value,
};
use rizzdb_log::testing::MirroredDurable;
use rizzdb_log::wal::list_segments;
use rizzdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableConfig, MutationOp, Record, RowMutation,
    SimVfs, Vfs,
};

const KEY_SPACE: i64 = 10;

#[derive(Clone, Debug)]
enum LogOp {
    Put { key: i64, tag: u16 },
    Delete { key: i64 },
    Checkpoint,
    CleanReopen,
    CrashRecover { crash_seed: u64, torn_tail: u8 },
}

fn log_op_strategy() -> impl Strategy<Value = LogOp> {
    prop_oneof![
        6 => (0..KEY_SPACE, 0u16..200).prop_map(|(key, tag)| LogOp::Put { key, tag }),
        3 => (0..KEY_SPACE).prop_map(|key| LogOp::Delete { key }),
        3 => Just(LogOp::Checkpoint),
        2 => Just(LogOp::CleanReopen),
        3 => (any::<u64>(), 0u8..19).prop_map(|(crash_seed, torn_tail)| LogOp::CrashRecover { crash_seed, torn_tail }),
    ]
}

fn durable_cfg() -> DurableConfig {
    DurableConfig {
        segment_size: 512,
        preallocate: false,
        phase_probe: None,
        ..DurableConfig::default()
    }
}

fn create_table_record() -> Record {
    let pk = rizzdb_core::IndexId::ZERO;
    let table = TableDef {
        id: TableId::ZERO,
        name: "t".to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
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
        primary_key_index: Some(pk),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let pk_index = rizzdb_core::IndexDef {
        id: pk,
        name: "t_pkey".to_owned(),
        table: TableId::ZERO,
        kind: rizzdb_core::IndexKind::Ordered {
            columns: vec![ColumnId::ZERO],
            desc: vec![false],
            unique: true,
        },
    };
    Record::Catalog(CatalogRecord {
        commit_ts: Timestamp::new(1),
        catalog_version: CatalogVersion::new(1),
        change: CatalogChange::CreateTableWithIndexes {
            table,
            indexes: vec![pk_index],
        },
    })
}

fn extract_rows(db: &MirroredDurable) -> BTreeMap<i64, String> {
    let mut out = BTreeMap::new();
    let Some(t) = db.state().tables.get(&TableId::ZERO) else {
        return out;
    };
    for (_, row) in t.rows.values() {
        let [Value::Int64(k), Value::Text(v)] = row.values() else {
            panic!("unexpected row shape: {row:?}");
        };
        out.insert(*k, v.to_string());
    }
    out
}

fn run_log_sequence(ops: &[LogOp]) {
    let mut vfs = SimVfs::new(0x1065_0001);
    let mut db = MirroredDurable::create(Arc::new(vfs.clone()), durable_cfg()).unwrap();
    db.commit(create_table_record()).unwrap();

    // Model tracks key -> (row_id, value_text) for committed durable state.
    let mut model: BTreeMap<i64, (RowId, String)> = BTreeMap::new();
    let mut next_ts = 2u64;
    let mut next_row_id = 1u64;

    for op in ops {
        match *op {
            LogOp::Put { key, tag } => {
                let ts = next_ts;
                next_ts += 1;
                let val = format!("v-{key}-{tag:03}-{}", "p".repeat(usize::from(tag % 32)));
                let (row_id, mut_op) = if let Some(&(existing_id, _)) = model.get(&key) {
                    (
                        existing_id,
                        MutationOp::Put(Row::new(vec![Value::Int64(key), Value::text(&val)])),
                    )
                } else {
                    let id = RowId::new(next_row_id);
                    next_row_id += 1;
                    (
                        id,
                        MutationOp::Put(Row::new(vec![Value::Int64(key), Value::text(&val)])),
                    )
                };
                db.commit(Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(ts),
                    txn_id: TxnId::new(ts),
                    catalog_version: CatalogVersion::new(1),
                    mutations: vec![RowMutation {
                        table: TableId::ZERO,
                        row_id,
                        op: mut_op,
                    }],
                }))
                .unwrap();
                model.insert(key, (row_id, val));
            }
            LogOp::Delete { key } => {
                let Some((row_id, _)) = model.remove(&key) else {
                    continue;
                };
                let ts = next_ts;
                next_ts += 1;
                db.commit(Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(ts),
                    txn_id: TxnId::new(ts),
                    catalog_version: CatalogVersion::new(1),
                    mutations: vec![RowMutation {
                        table: TableId::ZERO,
                        row_id,
                        op: MutationOp::Delete,
                    }],
                }))
                .unwrap();
            }
            LogOp::Checkpoint => {
                db.checkpoint().unwrap();
            }
            LogOp::CleanReopen => {
                drop(db);
                db = MirroredDurable::open(Arc::new(vfs.clone()), durable_cfg()).unwrap();
                let expected: BTreeMap<i64, String> =
                    model.iter().map(|(&k, (_, v))| (k, v.clone())).collect();
                assert_eq!(
                    extract_rows(&db),
                    expected,
                    "clean reopen diverged from committed model"
                );
                assert_eq!(db.state().visible_ts, Timestamp::new(next_ts - 1));
            }
            LogOp::CrashRecover {
                crash_seed,
                torn_tail,
            } => {
                drop(db);
                // Optionally append unsynced torn garbage bytes to the active WAL tail before power
                // loss to verify recovery discards torn/partial frames while preserving every
                // synced commit.
                if torn_tail > 0 {
                    let segs = list_segments(&vfs).unwrap();
                    if let Some((_, last_name)) = segs.last() {
                        let mut f = vfs.open(last_name).unwrap();
                        let garbage = vec![0xA5u8; usize::from(torn_tail)];
                        let _ = f.append(&garbage);
                    }
                }
                vfs = vfs.crash(crash_seed);
                db = MirroredDurable::open(Arc::new(vfs.clone()), durable_cfg()).unwrap();
                let expected: BTreeMap<i64, String> =
                    model.iter().map(|(&k, (_, v))| (k, v.clone())).collect();
                assert_eq!(
                    extract_rows(&db),
                    expected,
                    "crash recovery diverged from committed model (crash_seed={crash_seed}, torn_tail={torn_tail})"
                );
                assert_eq!(db.state().visible_ts, Timestamp::new(next_ts - 1));
            }
        }
    }
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    #[test]
    fn stateful_wal_and_manifest_recovery_matches_model(
        ops in proptest::collection::vec(log_op_strategy(), 1..36),
    ) {
        run_log_sequence(&ops);
    }
}

/// Regression test for chunked WAL rollover durability (`ADR-0081`): when a synced segment receives
/// an untracked `KIND_TXN_CHUNK` frame and the following `KIND_TXN_COMMIT` rolls over to a new
/// segment, the old segment must be fsynced before rollover even though `durable >= appended_through`.
#[test]
fn chunked_commit_rollover_syncs_preceding_chunk_segment_before_crash() {
    use rizzdb_log::{TxnChunkRecord, TxnCommitRecord};

    let vfs = SimVfs::new(0xC40C_0001);
    let mut db = MirroredDurable::create(
        Arc::new(vfs.clone()),
        DurableConfig {
            segment_size: 256,
            preallocate: false,
            phase_probe: None,
            ..DurableConfig::default()
        },
    )
    .unwrap();
    // Commit ts=1 and ts=2 synced, filling most of the first segment (`durable == 2`).
    db.commit(create_table_record()).unwrap();
    db.commit(Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(2),
        txn_id: TxnId::new(2),
        catalog_version: CatalogVersion::new(1),
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(1),
            op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::text("seed")])),
        }],
    }))
    .unwrap();

    // Append a chunk on the already-synced segment (`untracked_dirty = true`), then append
    // `KIND_TXN_COMMIT` (ts=3) large enough to force rollover into a fresh segment.
    let (mut durable, _cp, _state) = db.into_parts();
    let chunk_writer = durable.wal_appender();
    let chunk = TxnChunkRecord {
        txn_id: TxnId::new(3),
        chunk_no: 0,
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(2),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(2),
                Value::text(&"a".repeat(120)),
            ])),
        }],
    };
    let (chunk_crc, _) = chunk_writer.append_chunk(&chunk).unwrap();
    let commit = TxnCommitRecord {
        commit_ts: Timestamp::new(3),
        txn_id: TxnId::new(3),
        catalog_version: CatalogVersion::new(1),
        chunk_count: 1,
        chunks_crc: rizzdb_log::codec::accumulate_chunks_crc(0, chunk_crc),
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(3),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(3),
                Value::text(&"b".repeat(120)),
            ])),
        }],
    };
    durable.append_txn_commit(&commit, &[]).unwrap();
    durable.sync_point().unwrap().sync().unwrap();
    drop(chunk_writer);
    drop(durable);

    // Simulate power loss across multiple crash seeds: every synced segment (including the chunk
    // in the rolled-over segment) must survive and recover cleanly.
    for crash_seed in 0..8u64 {
        let crashed = vfs.crash(crash_seed);
        let recovered = MirroredDurable::open(Arc::new(crashed), durable_cfg()).unwrap();
        let rows = extract_rows(&recovered);
        assert_eq!(
            rows.len(),
            3,
            "crash_seed={crash_seed}: expected all 3 committed rows"
        );
        assert_eq!(
            rows.get(&2).map(String::as_str),
            Some("a".repeat(120).as_str())
        );
        assert_eq!(
            rows.get(&3).map(String::as_str),
            Some("b".repeat(120).as_str())
        );
    }
}

/// Regression test (`ADR-0081`, `ADR-0038`): sealing a WAL segment whose tail holds untracked
/// `KIND_TXN_CHUNK` + `KIND_TXN_ABORT` frames (with `durable == appended_through`) must still
/// `sync_data()` the segment so `Vfs::export` during online backup never reads unsynced bytes.
#[test]
fn seal_syncs_untracked_chunked_abort_for_backup_export() {
    use rizzdb_log::{TxnChunkRecord, wal};

    let vfs = SimVfs::new(0x5EA1_C40C);
    let mut db = MirroredDurable::create(Arc::new(vfs.clone()), durable_cfg()).unwrap();
    db.commit(create_table_record()).unwrap();
    db.commit(Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(2),
        txn_id: TxnId::new(2),
        catalog_version: CatalogVersion::new(1),
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(1),
            op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::text("seed")])),
        }],
    }))
    .unwrap();

    // Append an aborted chunked txn (`write_untracked`, leaving `appended_through == durable == 2`),
    // then seal the WAL as online backup does before exporting the sealed segment.
    let (mut durable, _cp, _state) = db.into_parts();
    let appender = durable.wal_appender();
    let chunk = TxnChunkRecord {
        txn_id: TxnId::new(3),
        chunk_no: 0,
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(2),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(2),
                Value::text(&"x".repeat(200)),
            ])),
        }],
    };
    appender.append_chunk(&chunk).unwrap();
    appender.append_abort(TxnId::new(3)).unwrap();
    drop(appender);

    durable.seal_wal().unwrap();
    drop(durable);

    let seg = wal::segment_name(Timestamp::new(1));
    let verified_len = wal::verified_frames_end(&vfs, &seg).unwrap();
    let dest = SimVfs::new(0xBACC_0001);
    let exported = vfs.export(&seg, verified_len, &dest, &seg).unwrap();
    assert_eq!(exported, verified_len);
}
