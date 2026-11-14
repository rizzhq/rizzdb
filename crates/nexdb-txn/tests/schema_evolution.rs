//! Phase 16 work item 1: the catalog part of schema evolution (ADR 0020). `add_column`,
//! `rename_column` and `drop_column` commit `AlterTable` records; every snapshot resolves the
//! definition of its catalog version; `SchemaChanged` and `ColumnInUse`; the definitions
//! survive a reopen (from the WAL tail and from a checkpoint).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, RowStorage};

fn table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("k", DataType::Int64, false),
            col("v", DataType::Text, false),
            col("w", DataType::Int64, true),
        ],
        primary_key: ColumnId::ZERO,
    }
}

fn reference() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Reference,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn names(e: &Engine, t: TableId) -> Vec<String> {
    e.begin_read_only()
        .table_def(t)
        .unwrap()
        .live_columns()
        .map(|(_, d)| d.name.clone())
        .collect()
}

#[test]
fn ddl_versions_the_definition_per_snapshot_and_survives_reopen() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let before = e.begin_read_only();
    let (n, _) = e
        .add_column(
            t,
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            Value::Int64(7),
        )
        .unwrap();
    assert_eq!(n, ColumnId::new(3));
    let after_add = e.begin_read_only();
    e.rename_column(t, ColumnId::new(1), "v2").unwrap();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    assert_eq!(before.table_def(t).unwrap().columns.len(), 3);
    assert_eq!(after_add.table_def(t).unwrap().columns.len(), 4);
    assert_eq!(after_add.table_def(t).unwrap().columns[1].name, "v");
    assert_eq!(names(&e, t), ["k", "v2", "n"]);
    assert_eq!(e.begin_read_only().table("t").unwrap(), t);
    // A write at the new schema: the dropped slot holds Null.
    let mut tx = e.begin();
    tx.insert(
        t,
        Row::new(vec![
            Value::Int64(1),
            Value::text("a"),
            Value::Null,
            Value::Int64(2),
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    // A second table gets the next id although `t` has four catalog entries.
    let mut other = table();
    other.name = "u".to_owned();
    let (u, _) = e.create_table(other).unwrap();
    assert_eq!(u, TableId::new(1));
    drop((before, after_add));
    let expected = names(&e, t);
    drop(e);
    // Reopen from the WAL tail, then from a checkpoint.
    let e = Engine::open(shared(&vfs), reference()).unwrap();
    assert_eq!(names(&e, t), expected);
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), reference()).unwrap();
    assert_eq!(names(&e, t), expected);
    let def = e.begin_read_only().table_def(t).unwrap();
    assert!(def.is_dropped(ColumnId::new(2)));
    assert_eq!(def.default_of(ColumnId::new(3)), &Value::Int64(7));
}

/// ADR 0020: a writer whose snapshot predates an `ADD` or `DROP` of a table it wrote fails with
/// `SchemaChanged`; a rename and DDL of other objects do not invalidate it.
#[test]
fn schema_changed_fails_straddling_writers_only() {
    let e = Engine::create(Arc::new(SimVfs::new(2)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let row = |k: i64| Row::new(vec![Value::Int64(k), Value::text("x"), Value::Null]);
    let mut renamed = e.begin();
    renamed.insert(t, row(1)).unwrap();
    e.rename_column(t, ColumnId::new(1), "vv").unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    renamed.commit().unwrap();
    let mut dropped = e.begin();
    dropped.insert(t, row(2)).unwrap();
    let reader = e.begin();
    let _ = reader.scan(t).unwrap();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    assert_eq!(
        dropped.commit(),
        Err(Error::SchemaChanged { table: t }),
        "a writer straddling a DROP"
    );
    assert_eq!(reader.commit(), Ok(None), "a reader commits");
    let mut added = e.begin();
    added.insert(t, row(3)).unwrap();
    e.add_column(
        t,
        ColumnDef {
            name: "n".to_owned(),
            data_type: DataType::Bool,
            nullable: true,
        },
        Value::Null,
    )
    .unwrap();
    assert_eq!(added.commit(), Err(Error::SchemaChanged { table: t }));
}

/// Code review of item 1 (finding 1): rows stored before an `ADD` (short) and before a `DROP`
/// (a value in the dropped slot) load from a checkpoint's table file.
#[test]
fn old_rows_load_from_a_checkpoint_after_ddl() {
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut tx = e.begin();
    for k in 0..5 {
        tx.insert(
            t,
            Row::new(vec![Value::Int64(k), Value::text("a"), Value::Int64(k)]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    e.add_column(
        t,
        ColumnDef {
            name: "n".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        },
        Value::Int64(7),
    )
    .unwrap();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), reference()).unwrap();
    assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 5);
}

/// Code review of item 1 (finding 5): a delete-only writer straddling an `ADD` commits.
#[test]
fn a_delete_only_writer_survives_an_add() {
    let e = Engine::create(Arc::new(SimVfs::new(5)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut tx = e.begin();
    let id = tx
        .insert(
            t,
            Row::new(vec![Value::Int64(1), Value::text("a"), Value::Null]),
        )
        .unwrap();
    tx.commit().unwrap();
    let mut deleter = e.begin();
    deleter.delete(t, id).unwrap();
    e.add_column(
        t,
        ColumnDef {
            name: "n".to_owned(),
            data_type: DataType::Bool,
            nullable: true,
        },
        Value::Null,
    )
    .unwrap();
    assert!(deleter.commit().unwrap().is_some());
    assert!(e.begin_read_only().scan(t).unwrap().is_empty());
}

/// `ColumnInUse` for a column a projection or an index references; the other rules return
/// `InvalidSchema` and change nothing.
#[test]
fn rejected_ddl_changes_nothing() {
    let e = Engine::create(Arc::new(SimVfs::new(3)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    e.create_projection("p", t, vec![ColumnId::new(2)]).unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    let ts = e.visible_ts();
    for c in [1, 2] {
        assert_eq!(
            e.drop_column(t, ColumnId::new(c)),
            Err(Error::ColumnInUse {
                table: t,
                column: ColumnId::new(c)
            })
        );
    }
    assert!(matches!(
        e.drop_column(t, ColumnId::ZERO),
        Err(Error::InvalidSchema { .. })
    ));
    assert!(matches!(
        e.rename_column(t, ColumnId::new(2), "k"),
        Err(Error::InvalidSchema { .. })
    ));
    assert!(matches!(
        e.add_column(
            t,
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            Value::Null,
        ),
        Err(Error::InvalidSchema { .. })
    ));
    assert_eq!(e.visible_ts(), ts, "nothing committed");
}
