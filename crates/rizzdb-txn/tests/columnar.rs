//! Phase 8 exit criterion 3: the append-only columnar test authority passes the model
//! differential suite on insert-only histories, the same histories the reference authority
//! passes; updates and deletes on it fail with `Error::Unsupported` at operation time.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, SnapshotInterval, TableDefInput, TableId, Value,
};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_model::history::{HistoryConfig, ITEMS, OpResult, execute, generate};
use rizzdb_model::{Model, seed};
use rizzdb_txn::{Engine, EngineConfig, TestHooks};

fn config(columnar: &[&str]) -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        stream_capacity: 8,
        test: TestHooks {
            columnar_tables: columnar.iter().map(|s| (*s).to_owned()).collect(),
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

/// Every engine result equals the model's.
fn check(s: u64, ops: &[rizzdb_model::history::Op], expected: &[OpResult], cfg: EngineConfig) {
    let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg).unwrap();
    let actual = execute(&mut common::EngineTarget::new(&engine), ops);
    for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(a, b, "op {i}: {:?}", ops[i]);
    }
}

#[test]
fn columnar_and_reference_authorities_match_the_model_on_insert_only_histories() {
    let cfg = HistoryConfig {
        insert_only: true,
        gc_ratio: 0.05,
        range_ratio: 0.2,
        index_ratio: 0.15,
        ..HistoryConfig::default()
    };
    let mut committed = 0;
    seed::for_each_seed(3_000, |s| {
        let ops = generate(s, &cfg);
        let expected = execute(&mut Model::new(), &ops);
        committed += expected
            .iter()
            .filter(|r| matches!(r, OpResult::Committed(Some(_))))
            .count();
        check(s, &ops, &expected, config(&[ITEMS]));
        check(s, &ops, &expected, config(&[]));
    });
    if seed::env_seed().is_none() {
        assert!(committed > 30_000, "committed transactions: {committed}");
    }
}

fn kv() -> TableDefInput {
    TableDefInput {
        name: "kv".to_owned(),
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
    }
}

fn row(k: i64, v: &str) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(v)])
}

/// Update and delete fail with `Unsupported` at operation time; nothing reaches the WAL, the
/// commit or the poison flag.
#[test]
fn update_and_delete_are_unsupported_on_the_columnar_authority() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(Arc::new(vfs.clone()), config(&["kv"])).unwrap();
    let (t, _) = e.create_table(kv()).unwrap();
    let mut tx = e.begin();
    let id = tx.insert(t, row(1, "a")).unwrap();
    // Even the transaction's own insert cannot be rewritten.
    assert!(matches!(
        tx.update(t, id, row(1, "b")),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(tx.delete(t, id), Err(Error::Unsupported { .. })));
    tx.commit().unwrap();
    let visible = e.visible_ts();
    let wal = vfs.appended_bytes("wal-");
    let mut tx = e.begin();
    assert!(matches!(
        tx.update(t, id, row(1, "b")),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(tx.delete(t, id), Err(Error::Unsupported { .. })));
    assert!(!tx.has_writes());
    assert_eq!(tx.commit(), Ok(None));
    assert_eq!(e.visible_ts(), visible);
    assert_eq!(vfs.appended_bytes("wal-"), wal, "nothing reached the WAL");
    assert!(!e.poisoned());
    assert_eq!(e.begin().get(t, id).unwrap(), Some(row(1, "a")));
}

/// Recovery rebuilds the columnar authority with the same configuration.
#[test]
fn columnar_authority_recovers() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(Arc::new(vfs.clone()), config(&["kv"])).unwrap();
    let (t, _) = e.create_table(kv()).unwrap();
    for k in 0..5 {
        let mut tx = e.begin();
        tx.insert(t, row(k, &format!("v{}", k % 2))).unwrap();
        tx.commit().unwrap();
    }
    let before = e.latest_versions(t).unwrap();
    let visible = e.visible_ts();
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), config(&["kv"])).unwrap();
    assert_eq!(e.latest_versions(t).unwrap(), before);
    assert_eq!(
        e.coverage(t),
        Some(SnapshotInterval {
            lower: visible,
            upper: visible
        })
    );
    let mut tx = e.begin();
    let (id, _) = tx.get_by_pk(t, &[Value::Int64(3)]).unwrap().unwrap();
    assert!(matches!(tx.delete(t, id), Err(Error::Unsupported { .. })));
    let new = tx.insert(t, row(9, "x")).unwrap();
    assert!(new > before.last().unwrap().0, "sequences are never reused");
    assert!(tx.commit().unwrap().is_some());
    assert_eq!(e.key_index_len(t), 6);
    assert_eq!(e.version_count(TableId::ZERO), 6);
}
