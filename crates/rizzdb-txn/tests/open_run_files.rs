//! Bounded open run files (ADR-0043): an engine keeps at most `LsmConfig::max_open_runs` run files
//! open; reads of the runs it closed reopen them, and every row stays readable, also after a
//! reopen of the database.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig};

const BOUND: usize = 3;

fn config() -> EngineConfig {
    EngineConfig {
        lsm: LsmConfig {
            max_open_runs: BOUND,
            ..LsmConfig::tiny()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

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
        primary_key: vec![ColumnId::ZERO],
    }
}

fn rows(e: &Engine, t: TableId) -> Vec<Row> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| r)
        .collect()
}

fn point_reads(e: &Engine, tables: &[TableId]) {
    let tx = e.begin_read_only();
    for &t in tables {
        for k in (0..400).step_by(37) {
            let (_, row) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
            assert_eq!(row.values()[0], Value::Int64(k));
        }
    }
}

#[test]
fn reads_stay_correct_within_the_open_run_bound() {
    let vfs = SimVfs::new(7);
    let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let e = Engine::create(shared.clone(), config()).unwrap();
    let tables: Vec<TableId> = (0..4)
        .map(|i| e.create_table(table(&format!("t{i}"))).unwrap().0)
        .collect();
    for round in 0..3 {
        for &t in &tables {
            let mut tx = e.begin();
            for k in 0..400 {
                let row = Row::new(vec![Value::Int64(k), Value::text(&format!("r{round}-{k}"))]);
                match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                    Some((id, _)) => tx.update(t, id, row).unwrap(),
                    None => drop(tx.insert(t, row).unwrap()),
                }
            }
            tx.commit().unwrap();
        }
        e.maintain_storage();
    }
    e.checkpoint().unwrap();
    let runs = vfs
        .list()
        .unwrap()
        .iter()
        .filter(|n| n.ends_with(".run"))
        .count();
    assert!(runs > 2 * BOUND, "{runs} run files for a bound of {BOUND}");
    let expected: Vec<Vec<Row>> = tables.iter().map(|&t| rows(&e, t)).collect();
    point_reads(&e, &tables);
    let s = e.lsm_stats();
    assert!(s.open_run_files <= BOUND, "{s:?}");
    assert!(s.run_file_reopens > 0 && s.run_file_evictions > 0, "{s:?}");
    drop(e);

    let e = Engine::open(shared, config()).unwrap();
    for (&t, want) in tables.iter().zip(&expected) {
        assert_eq!(&rows(&e, t), want);
        assert_eq!(want.len(), 400);
    }
    point_reads(&e, &tables);
    assert!(e.lsm_stats().open_run_files <= BOUND);
}
