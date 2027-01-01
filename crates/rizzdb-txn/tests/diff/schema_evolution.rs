//! Schema evolution (ADR-0020): `add_column`,
//! `rename_column` and `drop_column` commit `AlterTable` records; every snapshot resolves the
//! definition of its catalog version; `SchemaChanged` and `ColumnInUse`; the definitions
//! survive a reopen (from the WAL tail and from a checkpoint).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

fn table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![
            col("k", DataType::Int64, false),
            col("v", DataType::Text, false),
            col("w", DataType::Int64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn reference() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Reference,
        maintenance: rizzdb_txn::Maintenance::Manual,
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
    assert_eq!(
        e.begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("t"))
            .unwrap(),
        t
    );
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
    other.name = rizzdb_core::ObjectName::in_public("u");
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

/// ADR-0020: a writer whose snapshot predates an `ADD` or `DROP` of a table it wrote fails with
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

/// The sequence step checks the write set against the
/// commit section's catalog snapshot, not the transaction's own: an `ADD COLUMN` committed
/// after `begin`, then a put to that table, fails with `SchemaChanged` on every storage.
#[test]
fn a_put_after_an_add_after_begin_fails_on_every_storage() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let config = EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(2)), config).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let mut tx = e.begin();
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
        tx.insert(
            t,
            Row::new(vec![Value::Int64(1), Value::text("x"), Value::Null]),
        )
        .unwrap();
        assert_eq!(
            tx.commit(),
            Err(Error::SchemaChanged { table: t }),
            "{storage:?}"
        );
        // A transaction that began after the ADD writes the new shape.
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(1),
                Value::text("x"),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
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

/// `ColumnInUse` for a column an index references (a bitmap and an ordered index);
/// the other rules return `InvalidSchema` and change nothing.
#[test]
fn rejected_ddl_changes_nothing() {
    let e = Engine::create(Arc::new(SimVfs::new(3)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    // An ordered index on the nullable `w` (bitmap indexes need NOT NULL columns).
    e.create_ordered_index("p", t, vec![ColumnId::new(2)], false)
        .unwrap();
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
            Value::text("wrong"),
        ),
        Err(Error::InvalidSchema { .. })
    ));
    assert_eq!(e.visible_ts(), ts, "nothing committed");

    // Once the table has a row, adding a NOT NULL column with a NULL default fails with
    // NullViolation (23502) and commits nothing.
    let mut tx = e.begin();
    tx.insert(
        t,
        Row::new(vec![Value::Int64(1), Value::text("a"), Value::Int64(10)]),
    )
    .unwrap();
    tx.commit().unwrap();
    let ts_after_row = e.visible_ts();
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
        Err(Error::NullViolation { .. })
    ));
    assert_eq!(e.visible_ts(), ts_after_row, "nothing committed");
}

/// Reference storage schema evolution: rows stored before an `ADD` read the
/// default on every read path at or after it, and have the old slot count before it; a dropped
/// slot reads `Null` from the drop on and its values before; an index created on the added
/// column builds over the old rows.
#[test]
fn every_read_path_conforms_rows_to_the_snapshot() {
    use rizzdb_core::ValueRange;
    use std::ops::Bound;
    let e = Engine::create(Arc::new(SimVfs::new(6)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut tx = e.begin();
    for k in 0..4 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(k),
                Value::text("a"),
                Value::Int64(10 + k),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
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
    let after_add = e.begin_read_only();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    let after_drop = e.begin_read_only();
    // A row written at the new schema.
    let mut tx = e.begin();
    tx.insert(
        t,
        Row::new(vec![
            Value::Int64(9),
            Value::text("b"),
            Value::Null,
            Value::Int64(1),
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    let expect = |tx: &rizzdb_txn::Txn<'_>, k: i64| -> Vec<Value> {
        let base = vec![Value::Int64(k), Value::text("a"), Value::Int64(10 + k)];
        let n = tx.table_def(t).unwrap().columns.len();
        let dropped = tx.table_def(t).unwrap().is_dropped(ColumnId::new(2));
        let mut v = base;
        if n == 4 {
            v.push(Value::Int64(7));
        }
        if dropped {
            v[2] = Value::Null;
        }
        v
    };
    for tx in [&before, &after_add, &after_drop] {
        let (id, row) = tx.get_by_pk(t, &[Value::Int64(2)]).unwrap().unwrap();
        assert_eq!(row.values(), expect(tx, 2));
        assert_eq!(tx.get(t, id).unwrap().unwrap().values(), expect(tx, 2));
        let all = tx.scan(t).unwrap();
        assert_eq!(all.len(), 4);
        for (_, r) in &all {
            let Value::Int64(k) = r.values()[0] else {
                panic!()
            };
            assert_eq!(r.values(), expect(tx, k));
        }
        let range = rizzdb_model::history::value_range(
            &tx.table_def(t).unwrap(),
            Bound::Included(Value::Int64(1)),
            Bound::Unbounded,
        );
        assert_eq!(tx.scan_range(t, &range).unwrap().len(), 3);
        let chunk = tx.scan_chunk(t, None, 10).unwrap();
        for (_, _, r) in &chunk.rows {
            let Value::Int64(k) = r.values()[0] else {
                panic!()
            };
            assert_eq!(r.values(), expect(tx, k));
        }
    }
    // The table-columns scan reads the default and the dropped slot's Null.
    let filter = ValueRange {
        column: n,
        lower: Bound::Included(Value::Int64(7)),
        upper: Bound::Included(Value::Int64(7)),
    };
    let tx = e.begin_read_only();
    let batch = tx
        .scan_table_columns(
            t,
            &[ColumnId::ZERO, ColumnId::new(2), n],
            std::slice::from_ref(&filter),
        )
        .unwrap();
    assert_eq!(batch.len(), 4, "the four old rows read the default 7");
    for (_, values) in batch.rows() {
        assert_eq!(values[1], Value::Null);
        assert_eq!(values[2], Value::Int64(7));
    }
    // An index on the added column builds over the old rows, and the table-columns scan
    // reads the added column.
    let (i, _) = e.create_index("i", t, n).unwrap();
    let ts = e.visible_ts();
    let wait = std::time::Duration::from_secs(60);
    assert!(e.wait_for_index(i, ts, wait));
    let tx = e.begin_read_only();
    assert_eq!(tx.index_lookup(i, &Value::Int64(7)).unwrap().len(), 4);
    assert_eq!(
        tx.facet_counts(i).unwrap(),
        vec![(Value::Int64(1), 1), (Value::Int64(7), 4)]
    );
    let projected = tx.scan_table_columns(t, &[ColumnId::ZERO, n], &[]).unwrap();
    assert_eq!(projected.len(), 5);
    assert_eq!(
        projected
            .rows()
            .iter()
            .filter(|(_, v)| v[1] == Value::Int64(7))
            .count(),
        4
    );
}

/// Code review of item 2a (finding 7): `DROP COLUMN` on an LSM table (entries runs and the
/// memtable): the table-columns scan, with the filter column appended to the requested ones,
/// reads `Null` in the dropped slot from the drop on and the stored values before it.
#[test]
fn an_lsm_table_reads_a_dropped_slot_as_null() {
    use rizzdb_core::ValueRange;
    use std::ops::Bound;
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: rizzdb_txn::LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(7)), cfg).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    for k in 0..40 {
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(k),
                Value::text("a"),
                Value::Int64(100 + k),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        if k == 30 {
            e.maintain_storage();
            e.checkpoint().unwrap();
        }
    }
    assert!(
        e.lsm_status(t).unwrap().row_runs.iter().sum::<usize>() > 0,
        "rows in runs"
    );
    let before = e.begin_read_only();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    let after = e.begin_read_only();
    let filter = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Included(Value::text("a")),
        upper: Bound::Included(Value::text("a")),
    };
    let read = |tx: &rizzdb_txn::Txn<'_>| {
        tx.scan_table_columns(
            t,
            &[ColumnId::ZERO, ColumnId::new(2)],
            std::slice::from_ref(&filter),
        )
        .unwrap()
        .rows()
    };
    let old = read(&before);
    assert_eq!(old.len(), 40);
    assert!(
        old.iter().all(|(_, v)| v[1] != Value::Null),
        "values before the drop"
    );
    let new = read(&after);
    assert_eq!(new.len(), 40);
    assert!(
        new.iter().all(|(_, v)| v[1] == Value::Null),
        "Null from the drop on"
    );
    let (_, row) = after.get_by_pk(t, &[Value::Int64(5)]).unwrap().unwrap();
    assert_eq!(row.values()[2], Value::Null);
}

/// LSM and column tables: an `ADD` with rows in runs, in a
/// frozen memtable and in the active memtable; commits right after it (a new memtable
/// generation); flushes and compactions across it (column runs with blocks of both slot
/// counts); a `DROP` of a NOT NULL column (blocks holding `Null` there); every read equals the
/// reference table fed the same history, across a reopen and a crash without a checkpoint
/// after the DDL (the durability rule).
#[test]
fn lsm_and_column_tables_evolve_like_the_reference() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        for crash in [false, true] {
            evolve_like_the_reference(storage, crash);
        }
    }
}

fn evolve_like_the_reference(storage: RowStorage, crash: bool) {
    let mut lsm = rizzdb_txn::LsmConfig::tiny();
    lsm.group_entries = [16, 16];
    lsm.group_bytes = [256, 256];
    let cfg = EngineConfig {
        row_storage: storage,
        lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let vfs = SimVfs::new(8);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let r = Engine::create(Arc::new(SimVfs::new(9)), reference()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    r.create_table(table()).unwrap();
    let both = |f: &dyn Fn(&Engine)| {
        f(&e);
        f(&r);
    };
    let put = |k: i64, n: Option<i64>, w: Value| {
        move |e: &Engine| {
            let mut tx = e.begin();
            let mut values = vec![Value::Int64(k), Value::text(&format!("v{k}")), w.clone()];
            if let Some(n) = n {
                values.push(Value::Int64(n));
            }
            let row = Row::new(values);
            match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                Some((id, _)) => tx.update(t, id, row).unwrap(),
                None => drop(tx.insert(t, row).unwrap()),
            }
            tx.commit().unwrap();
        }
    };
    for k in 0..60 {
        both(&put(k, None, Value::Int64(k)));
    }
    e.maintain_storage();
    e.checkpoint().unwrap();
    for k in 60..70 {
        both(&put(k, None, Value::Int64(k)));
    }
    assert!(e.lsm_freeze(t).unwrap(), "a frozen memtable of old rows");
    for k in 70..75 {
        both(&put(k, None, Value::Int64(k)));
    }
    let add = |e: &Engine| {
        e.add_column(
            t,
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            Value::Int64(-1),
        )
        .unwrap();
    };
    both(&add);
    // Commits right after the ADD write the new generation; some update old keys.
    for k in (0..80).step_by(3) {
        both(&put(k, Some(k * 10), Value::Int64(k)));
    }
    e.maintain_storage();
    // DROP of the NOT NULL column `v` after the ADD (rows written later hold Null there).
    both(&|e: &Engine| {
        e.drop_column(t, ColumnId::new(1)).unwrap();
    });
    for k in (1..90).step_by(4) {
        both(&|e: &Engine| {
            let mut tx = e.begin();
            let row = Row::new(vec![
                Value::Int64(k),
                Value::Null,
                Value::Int64(k + 1),
                Value::Int64(k),
            ]);
            match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                Some((id, _)) => tx.update(t, id, row).unwrap(),
                None => drop(tx.insert(t, row).unwrap()),
            }
            tx.commit().unwrap();
        });
    }
    e.maintain_storage();
    let rows = |e: &Engine| e.begin_read_only().scan(t).unwrap();
    let expected: Vec<Vec<Value>> = rows(&r)
        .into_iter()
        .map(|(_, r)| r.values().to_vec())
        .collect();
    let actual = |e: &Engine| -> Vec<Vec<Value>> {
        rows(e)
            .into_iter()
            .map(|(_, r)| r.values().to_vec())
            .collect()
    };
    assert_eq!(actual(&e), expected, "{storage:?} before reopen");
    let filter = rizzdb_core::ValueRange {
        column: ColumnId::new(3),
        lower: std::ops::Bound::Included(Value::Int64(-1)),
        upper: std::ops::Bound::Included(Value::Int64(-1)),
    };
    let defaults = |e: &Engine| {
        e.begin_read_only()
            .scan_table_columns(
                t,
                &[ColumnId::ZERO, ColumnId::new(1)],
                std::slice::from_ref(&filter),
            )
            .unwrap()
            .rows()
    };
    assert_eq!(defaults(&e), defaults(&r), "{storage:?} table-columns scan");
    drop(e);
    let vfs = if crash { vfs.crash(3) } else { vfs };
    let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
    assert_eq!(
        actual(&e),
        expected,
        "{storage:?} after reopen (crash {crash})"
    );
    assert_eq!(defaults(&e), defaults(&r));
    e.maintain_storage();
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(
        actual(&e),
        expected,
        "{storage:?} after a checkpoint and reopen"
    );
}

/// After a `DROP COLUMN`, `checkpoint_flushing` and
/// `lsm_compact_all`, no put of the row-tree runs holds a value in the dropped slot; while a
/// snapshot older than the drop is held, the rewrite keeps the values (the horizon rule;
/// must-fail: nulling below the horizon would break that reader) and the reader still reads
/// them.
#[test]
fn compaction_removes_dropped_data_past_the_horizon() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let cfg = EngineConfig {
            row_storage: storage,
            lsm: rizzdb_txn::LsmConfig::tiny(),
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let vfs = SimVfs::new(10);
        let shared_vfs = shared(&vfs);
        let e = Engine::create(shared_vfs.clone(), cfg).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        for k in 0..50 {
            let mut tx = e.begin();
            tx.insert(
                t,
                Row::new(vec![Value::Int64(k), Value::text("a"), Value::Int64(k)]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        e.checkpoint_flushing().unwrap();
        let held = e.begin_read_only();
        e.drop_column(t, ColumnId::new(2)).unwrap();
        e.checkpoint_flushing().unwrap();
        e.gc();
        e.lsm_compact_all(t).unwrap();
        e.checkpoint().unwrap();
        let w = |rows: Vec<Row>| {
            rows.iter()
                .filter(|r| r.values().get(2).is_some_and(|v| *v != Value::Null))
                .count()
        };
        assert_eq!(
            w(rizzdb_txn::testing::lsm_run_rows(&shared_vfs, t).unwrap()),
            50,
            "{storage:?}: a held snapshot keeps the values"
        );
        let (_, row) = held.get_by_pk(t, &[Value::Int64(7)]).unwrap().unwrap();
        assert_eq!(row.values()[2], Value::Int64(7));
        drop(held);
        e.gc();
        e.lsm_compact_all(t).unwrap();
        e.checkpoint().unwrap();
        let rows = rizzdb_txn::testing::lsm_run_rows(&shared_vfs, t).unwrap();
        assert!(!rows.is_empty());
        assert_eq!(w(rows), 0, "{storage:?}: no value left in the dropped slot");
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 50);
    }
}

/// Code review of items 2b and 3 (finding 3): a drop made durable before a reopen is removed
/// by a rewrite after it (the opening definition's drops are durable).
#[test]
fn a_drop_before_a_reopen_is_removed_after_it() {
    let cfg = EngineConfig {
        row_storage: RowStorage::Column,
        lsm: rizzdb_txn::LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let vfs = SimVfs::new(11);
    let shared_vfs = shared(&vfs);
    let e = Engine::create(shared_vfs.clone(), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    for k in 0..30 {
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![Value::Int64(k), Value::text("a"), Value::Int64(k)]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();
    e.drop_column(t, ColumnId::new(2)).unwrap();
    e.checkpoint_flushing().unwrap();
    drop(e);
    let e = Engine::open(shared_vfs.clone(), cfg).unwrap();
    e.gc();
    e.lsm_compact_all(t).unwrap();
    e.checkpoint().unwrap();
    let rows = rizzdb_txn::testing::lsm_run_rows(&shared_vfs, t).unwrap();
    assert!(!rows.is_empty());
    assert!(
        rows.iter().all(|r| r.values()[2] == Value::Null),
        "no value left in the dropped slot"
    );
}

/// Crash recovery over DDL (`SimVfs`): `ADD COLUMN`, commits at the new schema, a flush, a
/// `DROP COLUMN` and a checkpoint, crashed at every operation, on LSM and column tables: every
/// recovery opens (no C13 or invariant failure: the durability rule), holds every row of the
/// fixture plus a prefix of the new ones, reads rows of its recovered definition's slot count,
/// and a second recovery after a write at that definition and a checkpoint reads the same.
#[test]
fn ddl_crashed_at_every_operation() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let mut lsm = rizzdb_txn::LsmConfig::tiny();
        lsm.group_entries = [16, 16];
        lsm.group_bytes = [256, 256];
        let cfg = EngineConfig {
            row_storage: storage,
            lsm,
            durable: rizzdb_log::DurableConfig {
                segment_size: 2_048,
                ..rizzdb_log::DurableConfig::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let fixture = || {
            let vfs = SimVfs::new(12);
            let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            for k in 0..30 {
                let mut tx = e.begin();
                tx.insert(
                    t,
                    Row::new(vec![Value::Int64(k), Value::text("a"), Value::Int64(k)]),
                )
                .unwrap();
                tx.commit().unwrap();
            }
            e.checkpoint().unwrap();
            for k in 30..40 {
                let mut tx = e.begin();
                tx.insert(
                    t,
                    Row::new(vec![Value::Int64(k), Value::text("b"), Value::Null]),
                )
                .unwrap();
                tx.commit().unwrap();
            }
            (vfs, e, t)
        };
        let op = |e: &Engine, t: TableId| -> Result<(), Error> {
            e.add_column(
                t,
                ColumnDef {
                    name: "n".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                Value::Int64(5),
            )?;
            for k in 100..110 {
                let mut tx = e.begin();
                tx.insert(
                    t,
                    Row::new(vec![
                        Value::Int64(k),
                        Value::text("c"),
                        Value::Null,
                        Value::Int64(k),
                    ]),
                )?;
                tx.commit()?;
            }
            e.maintain_storage();
            e.drop_column(t, ColumnId::new(2))?;
            e.checkpoint()?;
            Ok(())
        };
        let (vfs, e, t) = fixture();
        let start = vfs.ops();
        op(&e, t).unwrap();
        let total = vfs.ops() - start;
        drop(e);
        assert!(total > 10, "{total} operations");
        for k in 0..=total {
            let (vfs, e, t) = fixture();
            vfs.halt_after(k);
            let _ = op(&e, t);
            drop(e);
            let crashed = vfs.crash(k);
            let e = Engine::open(shared(&crashed), cfg.clone())
                .unwrap_or_else(|err| panic!("{storage:?} op {k}: {err:?}"));
            let check = |e: &Engine| {
                let tx = e.begin_read_only();
                let n = tx.table_def(t).unwrap().columns.len();
                let rows = tx.scan(t).unwrap();
                let keys: Vec<i64> = rows
                    .iter()
                    .map(|(_, r)| {
                        assert_eq!(r.values().len(), n, "{storage:?} op {k}");
                        let Value::Int64(key) = r.values()[0] else {
                            panic!()
                        };
                        key
                    })
                    .collect();
                let new: Vec<i64> = keys
                    .iter()
                    .copied()
                    .filter(|x| (100..1_000).contains(x))
                    .collect();
                assert_eq!(&keys[..40], &(0..40).collect::<Vec<_>>()[..], "op {k}");
                assert_eq!(
                    new,
                    (100..100 + new.len() as i64).collect::<Vec<_>>(),
                    "op {k}"
                );
                (n, keys)
            };
            let (n, keys) = check(&e);
            // A write at the recovered definition, a checkpoint, a second recovery.
            let mut tx = e.begin();
            let mut values = vec![Value::Int64(1_000), Value::text("d"), Value::Null];
            if n == 4 {
                values.push(Value::Int64(0));
            }
            tx.insert(t, Row::new(values)).unwrap();
            tx.commit().unwrap();
            e.checkpoint().unwrap();
            drop(e);
            let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
            let (_, again) = check(&e);
            assert_eq!(again.len(), keys.len() + 1, "{storage:?} op {k}");
        }
    }
}
