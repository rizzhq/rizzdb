//! Phase 10: transaction kinds, the two horizons, the read-write age limit and the read-only
//! guarantee (Phase 10 spec, exit criteria 1–4).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, RowId, TableDefInput, TableId, Value};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, Horizons, SimClock};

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
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: ColumnId::ZERO,
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn engine_with(config: EngineConfig) -> (Engine, TableId) {
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    let (t, _) = e.create_table(kv()).unwrap();
    (e, t)
}

/// An engine on a simulated clock, with `n` rows `k = 0..n, v = 0`.
fn sim_engine(n: i64, config: EngineConfig) -> (Engine, TableId, Arc<SimClock>, Vec<RowId>) {
    let clock = SimClock::new();
    let (e, t) = engine_with(EngineConfig {
        clock: clock.clone(),
        ..config
    });
    let mut tx = e.begin();
    let ids = (0..n).map(|k| tx.insert(t, row(k, 0)).unwrap()).collect();
    tx.commit().unwrap();
    (e, t, clock, ids)
}

fn update(e: &Engine, t: TableId, id: RowId, k: i64, v: i64) {
    let mut tx = e.begin();
    tx.update(t, id, row(k, v)).unwrap();
    tx.commit().unwrap();
}

/// Exit criterion 2: a long read-only snapshot holds the version horizon only. While
/// read-write transactions churn and GC runs, the recent-change table stays bounded by the
/// writes after the oldest read-write `read_ts`, and the snapshot's reads stay exact.
#[test]
fn long_read_only_snapshot_does_not_hold_the_conflict_table() {
    let (e, t, _clock, ids) = sim_engine(50, EngineConfig::default());
    e.gc(); // publishes the bulk load's timestamp as the conflict horizon
    let ro = e.begin_read_only();
    let ro_ts = ro.snapshot().read_ts;
    let before = ro.scan(t).unwrap();
    for round in 0..200i64 {
        let i = usize::try_from(round).unwrap() % ids.len();
        update(&e, t, ids[i], i64::try_from(i).unwrap(), round + 1);
        e.gc();
        // Only the last commit's row and key remain: the read-only pin does not hold them.
        let (rows, keys) = e.conflict_table_len().unwrap();
        assert!(
            rows <= 1 && keys <= 1,
            "round {round}: {rows} rows, {keys} keys"
        );
        assert_eq!(
            e.horizons(),
            Horizons {
                version: ro_ts,
                conflict: e.visible_ts()
            }
        );
    }
    assert_eq!(
        ro.scan(t).unwrap(),
        before,
        "the read-only snapshot is exact"
    );
    assert!(e.version_count(t) > ids.len(), "versions it needs are kept");

    // A read-write transaction holds the conflict horizon: the table grows by the rows
    // written after its read_ts, and shrinks again once it is gone.
    let rw = e.begin();
    let rw_ts = rw.snapshot().read_ts;
    for (i, id) in ids.iter().enumerate().take(20) {
        update(&e, t, *id, i64::try_from(i).unwrap(), -1);
        e.gc();
        assert_eq!(e.horizons().conflict, rw_ts);
        assert_eq!(e.conflict_table_len().unwrap().0, i + 1);
    }
    drop(rw);
    e.gc();
    update(&e, t, ids[0], 0, -2);
    assert!(e.conflict_table_len().unwrap().0 <= 1);
    assert_eq!(ro.scan(t).unwrap(), before, "still exact");
    drop(ro);
    e.gc();
    assert_eq!(e.version_count(t), ids.len(), "one version per row");
}
