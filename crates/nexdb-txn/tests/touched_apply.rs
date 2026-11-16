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
        primary_key: vec![ColumnId::ZERO],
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

/// Phase 21 exit 3 and P1a: with 200 tables, 20 of them indexed (two with a projection too),
/// a commit touching tables {3, 7} calls exactly their representation writers; the other
/// writers' `applied` does not change, and lookups on them at the new `visible_ts` are covered
/// at once (no `NotCovered`, no wait).
#[test]
fn a_commit_calls_only_the_writers_of_its_tables() {
    let e = Engine::create(
        Arc::new(SimVfs::new(2)),
        EngineConfig {
            row_storage: RowStorage::Reference,
            lock_stats: true,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let tables: Vec<TableId> = (0..200)
        .map(|i| e.create_table(input(&format!("t{i}"))).unwrap().0)
        .collect();
    let indexes: Vec<(TableId, nexdb_core::IndexId)> = tables[..20]
        .iter()
        .map(|t| {
            let (i, _) = e
                .create_index(&format!("i{}", t.get()), *t, ColumnId::new(1))
                .unwrap();
            (*t, i)
        })
        .collect();
    let projections: Vec<(TableId, nexdb_core::ProjectionId)> = [3, 11]
        .iter()
        .map(|&k| {
            let t = tables[k];
            let (p, _) = e
                .create_projection(&format!("p{k}"), t, vec![ColumnId::new(1)])
                .unwrap();
            (t, p)
        })
        .collect();
    let wait = std::time::Duration::from_secs(5);
    for (_, i) in &indexes {
        assert!(e.wait_for_index(*i, e.visible_ts(), wait));
    }
    for (_, p) in &projections {
        assert!(e.wait_for_coverage(*p, e.visible_ts(), wait));
    }
    let reps: Vec<(TableId, nexdb_txn::RepId)> = indexes
        .iter()
        .map(|(t, i)| (*t, nexdb_txn::RepId::Index(*i)))
        .chain(
            projections
                .iter()
                .map(|(t, p)| (*t, nexdb_txn::RepId::Projection(*p))),
        )
        .collect();
    let applied = |e: &Engine| -> Vec<Timestamp> {
        reps.iter()
            .map(|(_, r)| e.rep_applied(*r).unwrap())
            .collect()
    };
    let count = |e: &Engine| -> [u64; 2] {
        let s = e.sync_stats();
        [0, 1].map(|k| s.applies[k].load(std::sync::atomic::Ordering::Relaxed))
    };
    let touched = [tables[3], tables[7]];
    let (before, calls_before) = (applied(&e), count(&e));
    let mut tx = e.begin();
    for t in touched {
        tx.insert(t, Row::new(vec![Value::Int64(1), Value::Int64(5)]))
            .unwrap();
    }
    tx.commit().unwrap();
    let ts = e.visible_ts();
    let (after, calls_after) = (applied(&e), count(&e));
    for (k, (t, rep)) in reps.iter().enumerate() {
        let expected = if touched.contains(t) { ts } else { before[k] };
        assert_eq!(after[k], expected, "{rep:?} of table {t}");
    }
    assert_eq!(
        [
            calls_after[0] - calls_before[0],
            calls_after[1] - calls_before[1]
        ],
        [1, 2],
        "projection and index writer calls: exactly the touched tables'"
    );
    let tx = e.begin();
    assert_eq!(tx.snapshot().read_ts, ts);
    for (t, i) in &indexes {
        let rows = tx.index_lookup(*i, &Value::Int64(5)).unwrap();
        assert_eq!(rows.len(), usize::from(touched.contains(t)), "index of {t}");
        assert_eq!(e.index_coverage(*i).unwrap().upper, ts);
    }
    for (t, p) in &projections {
        let batch = tx
            .scan_projection_columns(*p, &[ColumnId::new(1)], None)
            .unwrap();
        assert_eq!(batch.row_ids.len(), usize::from(touched.contains(t)));
    }
}

/// Phase 21 (ADR 0024 consequences): a table written once, while another is written and the
/// engine checkpoints 10 times with WAL rollovers in between, does not hold the WAL back: its
/// `replay_from` is raised to every checkpoint's `C` (`RaiseReplayFrom`), and the segments
/// below its write are deleted. Reference storage with plain checkpoints, LSM storage with
/// `checkpoint_flushing`.
#[test]
fn a_cold_table_does_not_hold_the_wal_back() {
    for storage in [RowStorage::Reference, RowStorage::Lsm] {
        let vfs = SimVfs::new(4);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut config = config(storage);
        config.durable.segment_size = 4 << 10;
        let text = |name: &str| TableDefInput {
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
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        };
        let e = Engine::create(shared.clone(), config).unwrap();
        let (a, _) = e.create_table(text("a")).unwrap();
        let (b, _) = e.create_table(text("b")).unwrap();
        let mut tx = e.begin();
        tx.insert(a, Row::new(vec![Value::Int64(0), Value::text("cold")]))
            .unwrap();
        let written = tx.commit().unwrap().unwrap();
        let mut k = 0;
        for _ in 0..10 {
            // About 12 KiB of WAL per round: the 4 KiB segments roll.
            for _ in 0..12 {
                let mut tx = e.begin();
                tx.insert(
                    b,
                    Row::new(vec![Value::Int64(k), Value::text(&"x".repeat(1000))]),
                )
                .unwrap();
                tx.commit().unwrap();
                k += 1;
            }
            if storage.is_lsm() {
                e.checkpoint_flushing().unwrap();
            } else {
                e.checkpoint().unwrap();
            }
        }
        let (manifest, _, tables) = nexdb_txn::testing::manifest_contents(&shared).unwrap();
        assert_eq!(
            tables[&a].0, manifest.checkpoint_ts,
            "{storage:?}: the cold table's replay_from is the last checkpoint's C"
        );
        let first_segment = vfs
            .list()
            .unwrap()
            .iter()
            .filter_map(|n| {
                n.strip_prefix("wal-")?
                    .strip_suffix(".log")?
                    .parse::<u64>()
                    .ok()
            })
            .min()
            .expect("a WAL segment");
        assert!(
            first_segment > written.get(),
            "{storage:?}: the segments below the cold table's write ({written}) are deleted \
             (first segment {first_segment})"
        );
        drop(e);
        let e = Engine::open(shared.clone(), self::config(storage)).unwrap();
        assert_eq!(e.recovery_report().replayed, 0, "{storage:?}");
        assert_eq!(e.begin().scan(a).unwrap().len(), 1);
    }
}
