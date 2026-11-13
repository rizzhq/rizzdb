//! Phase 15 work item 2a: column-primary tables through the engine (storage selection, exit
//! criterion 9): `RowStorage::Column` and `column_primary_tables` create `TableStorage::Column`
//! tables whose row runs are column-format; the catalog persists the storage (tag 3), so a
//! reopen under any LSM configuration keeps it; a reference engine refuses column tables;
//! databases mix the three storages.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, TableStorage, Value,
};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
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
        primary_key: ColumnId::ZERO,
    }
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        lsm: LsmConfig::tiny(),
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn put(e: &Engine, t: TableId, keys: std::ops::Range<i64>, v: &str) {
    let mut tx = e.begin();
    for k in keys {
        let row = Row::new(vec![Value::Int64(k), Value::text(v)]);
        match tx.get_by_pk(t, &Value::Int64(k)).unwrap() {
            Some((id, _)) => tx.update(t, id, row).unwrap(),
            None => drop(tx.insert(t, row).unwrap()),
        }
    }
    tx.commit().unwrap();
}

fn storage_of(e: &Engine, t: TableId) -> TableStorage {
    e.begin().table_def(t).unwrap().storage
}

/// The format byte (header byte 17) of every run file in the directory: 1 for a column-format
/// row run, 0 for entries runs.
fn run_formats(vfs: &SimVfs) -> Vec<u8> {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|n| n.ends_with(".run"))
        .map(|n| vfs.open(n).unwrap().read_all().unwrap()[17])
        .collect()
}

fn rows(e: &Engine, t: TableId) -> Vec<(i64, Value)> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values() {
            [Value::Int64(k), v] => (*k, v.clone()),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn row_storage_column_writes_column_runs_and_reopens() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(RowStorage::Column)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Column);
    for round in 0..6 {
        put(&e, t, 0..200, &format!("r{round}"));
        put(&e, t, 1_000 + round * 10..1_010 + round * 10, "new");
    }
    e.maintain_storage();
    e.checkpoint().unwrap();
    let formats = run_formats(&vfs);
    assert!(formats.contains(&1), "a column-format row run: {formats:?}");
    assert!(
        formats.contains(&0),
        "the key tree's entries runs: {formats:?}"
    );
    let before = rows(&e, t);
    drop(e);
    // The catalog keeps the storage: a reopen under the default `Lsm` keeps the table
    // column-primary and reads its column runs.
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm)).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Column);
    assert_eq!(rows(&e, t), before);
    // A reference engine refuses it, like an LSM table.
    drop(e);
    let r = Engine::open(shared(&vfs), config(RowStorage::Reference));
    assert!(matches!(r, Err(Error::Unsupported { .. })), "{:?}", r.err());
}

#[test]
fn column_primary_tables_mix_with_lsm_and_reference_tables() {
    let vfs = SimVfs::new(2);
    let cfg = EngineConfig {
        column_primary_tables: vec!["col".to_owned()],
        columnar_tables: vec!["test_authority".to_owned()],
        ..config(RowStorage::Lsm)
    };
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (c, _) = e.create_table(table("col")).unwrap();
    let (l, _) = e.create_table(table("lsm")).unwrap();
    let (r, _) = e.create_table(table("test_authority")).unwrap();
    assert_eq!(storage_of(&e, c), TableStorage::Column);
    assert_eq!(storage_of(&e, l), TableStorage::Lsm);
    assert_eq!(storage_of(&e, r), TableStorage::Reference);
    for t in [c, l] {
        put(&e, t, 0..300, "a");
        put(&e, t, 100..200, "b");
    }
    put(&e, r, 0..50, "x");
    e.maintain_storage();
    e.checkpoint().unwrap();
    let expected: Vec<_> = [c, l, r].iter().map(|t| rows(&e, *t)).collect();
    assert_eq!(
        expected[0], expected[1],
        "column and LSM tables hold the same rows"
    );
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    for (t, want) in [c, l, r].iter().zip(&expected) {
        assert_eq!(&rows(&e, *t), want);
    }
}

#[test]
fn a_reference_engine_refuses_column_primary_tables() {
    let vfs = SimVfs::new(3);
    let cfg = EngineConfig {
        column_primary_tables: vec!["col".to_owned()],
        ..config(RowStorage::Reference)
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let r = e.create_table(table("col"));
    assert!(matches!(r, Err(Error::Unsupported { .. })), "{r:?}");
    let (t, _) = e.create_table(table("other")).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Reference);
}
