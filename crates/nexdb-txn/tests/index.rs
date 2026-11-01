//! Bitmap index tests (Phase 5 spec, work items 1–2).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId,
    Timestamp, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig};

const T: TableId = TableId::ZERO;
const I: IndexId = IndexId::ZERO;
const CAT: ColumnId = ColumnId::new(1);

fn table() -> TableDefInput {
    TableDefInput {
        name: "t".to_owned(),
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
                name: "v".to_owned(),
                data_type: DataType::Float64,
                nullable: true,
            },
        ],
        primary_key: ColumnId::ZERO,
    }
}

fn row(id: i64, cat: &str) -> Row {
    Row::new(vec![Value::Int64(id), Value::text(cat), Value::Null])
}

fn insert(e: &Engine, rows: &[(i64, &str)]) -> Timestamp {
    let mut tx = e.begin();
    for (id, cat) in rows {
        tx.insert(T, row(*id, cat)).unwrap();
    }
    tx.commit().unwrap().unwrap()
}

#[test]
fn index_ddl_is_validated() {
    let e = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).unwrap();
    assert!(matches!(
        e.create_index("i", T, CAT),
        Err(Error::UnknownTable { .. })
    ));
    e.create_table(table()).unwrap();
    for (name, column, needle) in [
        ("", CAT, "empty"),
        ("i", ColumnId::new(2), "NOT NULL"),
        ("i", ColumnId::new(9), "out of range"),
    ] {
        match e.create_index(name, T, column) {
            Err(Error::InvalidSchema { message }) => assert!(message.contains(needle), "{message}"),
            other => panic!("{other:?}"),
        }
    }
    let (id, _) = e.create_index("i", T, CAT).unwrap();
    assert_eq!(id, I);
    assert!(matches!(
        e.create_index("i", T, ColumnId::ZERO),
        Err(Error::TableExists { .. })
    ));
    assert_eq!(
        e.create_index("j", T, ColumnId::ZERO).unwrap().0,
        IndexId::new(1)
    );
}

#[test]
fn index_ddl_counts_in_catalog_versions_and_survives_recovery() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(Arc::new(vfs.clone()), EngineConfig::default()).unwrap();
    e.create_table(table()).unwrap();
    let before = e.begin();
    insert(&e, &[(1, "a")]);
    e.create_index("i", T, CAT).unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO]).unwrap();
    let tx = e.begin();
    assert_eq!(tx.snapshot().catalog_version, CatalogVersion::new(3));
    assert_eq!(tx.index("i"), Some(I));
    assert_eq!(before.index("i"), None);
    drop((before, tx));
    // A write after the DDL carries the new catalog version; the durable layer validates it.
    insert(&e, &[(2, "b")]);
    e.checkpoint().unwrap();
    e.create_index("j", T, ColumnId::ZERO).unwrap();
    insert(&e, &[(3, "c")]);
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), EngineConfig::default()).unwrap();
    let tx = e.begin();
    assert_eq!(tx.snapshot().catalog_version, CatalogVersion::new(4));
    assert_eq!(tx.index("i"), Some(I));
    assert_eq!(tx.index("j"), Some(IndexId::new(1)));
    drop(tx);
    insert(&e, &[(4, "d")]);
    assert_eq!(e.create_index("k", T, CAT).unwrap().0, IndexId::new(2));
}
