//! Phase 21 exit 3 and P7 (ADR 0024 decisions 3 and 4): a commit applies only to the tables it
//! mutates, DDL applies to none, and the points in time a freeze uses come from the caller's
//! drained `visible_ts`, not from a table's own `applied_through`.

use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Timestamp, Value};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, RowStorage, SinkCalls};

fn input(name: &str) -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: name.to_owned(),
        columns: vec![col("k"), col("v")],
        primary_key: ColumnId::ZERO,
    }
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        ..EngineConfig::default()
    }
}

fn calls(e: &Engine, tables: &[TableId]) -> Vec<SinkCalls> {
    tables
        .iter()
        .map(|t| {
            e.sink_calls(*t)
                .expect("the reference table counts its calls")
        })
        .collect()
}

/// With 1 and with 200 tables, a commit touching tables {3, 7} (table 0 with one table)
/// calls `apply` exactly once on each of them and never on another table; DDL calls none;
/// `ALTER TABLE` calls `schema_changed` once, on its own table.
#[test]
fn a_commit_applies_only_to_the_tables_it_touches() {
    for n in [1u32, 200] {
        let e = Engine::create(Arc::new(SimVfs::new(1)), config(RowStorage::Reference)).unwrap();
        let tables: Vec<TableId> = (0..n)
            .map(|i| e.create_table(input(&format!("t{i}"))).unwrap().0)
            .collect();
        let touched: Vec<TableId> = if n == 1 {
            vec![tables[0]]
        } else {
            vec![tables[3], tables[7]]
        };
        assert!(
            calls(&e, &tables)
                .iter()
                .all(|c| *c == SinkCalls::default()),
            "n = {n}: CREATE TABLE applies to no table"
        );
        let before = calls(&e, &tables);
        let mut tx = e.begin();
        for (i, t) in touched.iter().enumerate() {
            for k in 0..3 {
                tx.insert(*t, Row::new(vec![Value::Int64(k), Value::Int64(i as i64)]))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        let after = calls(&e, &tables);
        for (i, t) in tables.iter().enumerate() {
            let expected = u64::from(touched.contains(t));
            assert_eq!(
                after[i].applies - before[i].applies,
                expected,
                "n = {n}: applies of table {t}"
            );
        }
        // DDL applies to no table; ALTER calls `schema_changed` once, on its table.
        let before = calls(&e, &tables);
        e.create_index("i", tables[0], ColumnId::new(1)).unwrap();
        e.create_projection("p", tables[0], vec![ColumnId::new(1)])
            .unwrap();
        let altered = *touched.last().unwrap();
        e.add_column(
            altered,
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Bool,
                nullable: true,
            },
            Value::Null,
        )
        .unwrap();
        let after = calls(&e, &tables);
        for (i, t) in tables.iter().enumerate() {
            assert_eq!(
                after[i].applies, before[i].applies,
                "n = {n}: DDL applied {t}"
            );
            assert_eq!(
                after[i].schema_changes - before[i].schema_changes,
                u64::from(*t == altered),
                "n = {n}: schema_changed of table {t}"
            );
        }
        // Reads of untouched tables at the new `visible_ts` are covered and exact.
        let tx = e.begin();
        for t in &tables {
            let rows = tx.scan(*t).unwrap();
            assert_eq!(rows.len(), if touched.contains(t) { 3 } else { 0 });
        }
        assert_eq!(e.coverage(tables[0]).unwrap().upper, e.visible_ts());
    }
}

/// P7: a freeze in a drained section uses that section's `visible_ts`. Table A is written once,
/// then only B is written; freezing and flushing A installs `replay_from` = the drained
/// `visible_ts` (not A's last write), and so does `checkpoint_flushing` on the cold table.
#[test]
fn a_cold_lsm_table_freezes_at_the_drained_visible_ts() {
    let vfs = SimVfs::new(3);
    let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let e = Engine::create(shared.clone(), config(RowStorage::Lsm)).unwrap();
    let (a, _) = e.create_table(input("a")).unwrap();
    let (b, _) = e.create_table(input("b")).unwrap();
    e.checkpoint().unwrap(); // both tables have manifest entries
    let put = |t: TableId, k: i64| {
        let mut tx = e.begin();
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
            .unwrap();
        tx.commit().unwrap();
        e.visible_ts()
    };
    let written = put(a, 1);
    for k in 0..5 {
        put(b, k);
    }
    let visible = e.visible_ts();
    assert!(written < visible);
    assert!(e.lsm_freeze(a).unwrap());
    assert!(e.lsm_flush(a).unwrap());
    let replay_from = |t: TableId| -> Timestamp {
        nexdb_txn::testing::manifest_contents(&shared).unwrap().2[&t].0
    };
    assert_eq!(
        replay_from(a),
        visible,
        "the flush installs the freeze point, the drained visible_ts"
    );
    // Once more through `checkpoint_flushing`.
    put(a, 2);
    for k in 5..9 {
        put(b, k);
    }
    let visible = e.visible_ts();
    e.checkpoint_flushing().unwrap();
    assert_eq!(replay_from(a), visible);
    assert_eq!(e.lsm_status(a).unwrap().frozen, 0);
    let tx = e.begin();
    assert_eq!(tx.scan(a).unwrap().len(), 2);
}
