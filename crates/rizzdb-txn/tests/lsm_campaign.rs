//! Phase 13b item 7, the test campaign: crash at every operation of compactions (merge,
//! trivial move, GC rewrite), of a checkpoint with frozen memtables beside a clean table, of a
//! compaction whose output allocation extends the id lease, and of a checkpoint that writes
//! both component kinds in a mixed database; the model differential suite on a mixed database
//! (and the reference engine on the same histories); read errors from a run block corrupted
//! on disk.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, TableStorage, Value,
};
use rizzdb_log::manifest::{LsmEntry, TableComponent};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_model::history::{HistoryConfig, execute, generate};
use rizzdb_model::{Model, seed};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, TestHooks};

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

fn row(k: i64, v: &str) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(v)])
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            level_base_bytes: 4_096,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(1 << 20),
        test: TestHooks {
            work_batch: 3,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: impl IntoIterator<Item = i64>, v: &str) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k, v)).unwrap();
    }
    tx.commit().unwrap();
}

/// Updates (`Some`) or deletes (`None`) the rows of `keys`.
fn change(e: &EngineInner, t: TableId, keys: impl IntoIterator<Item = i64>, v: Option<&str>) {
    let mut tx = e.begin();
    for k in keys {
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
        match v {
            Some(v) => tx.update(t, id, row(k, v)).unwrap(),
            None => tx.delete(t, id).unwrap(),
        }
    }
    tx.commit().unwrap();
}

/// Every row of `t` as `(k, v)`.
fn rows_of(e: &EngineInner, t: TableId) -> Vec<(i64, Value)> {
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

fn lsm_entry(e: &EngineInner, t: TableId) -> LsmEntry {
    match &e.current_manifest().tables[&t] {
        TableComponent::Lsm(entry) => entry.clone(),
        TableComponent::FullState(_) => panic!("an LSM entry expected"),
    }
}

/// Exactly the id-named files the manifest references remain (13a's directory check), and
/// every table still reads.
fn assert_exact_directory(vfs: &SimVfs, e: &EngineInner, what: &str) {
    let referenced: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .collect();
    for name in vfs.list().unwrap() {
        if rizzdb_log::files::parse_file_name(&name).is_some() {
            assert!(
                referenced.contains(&name),
                "{what}: unreferenced file {name}"
            );
        }
    }
}

type Expected = Vec<(TableId, Vec<(i64, Value)>)>;

/// The second recovery of a crash test: one more commit per table, a reopen, the same rows,
/// and exactly the referenced files.
fn settle(vfs: &SimVfs, e: Engine, tables: &[TableId], cfg: &EngineConfig, what: &str) {
    for t in tables {
        insert(&e, *t, [1_000_000], "settle");
    }
    let expected: Vec<_> = tables.iter().map(|t| rows_of(&e, *t)).collect();
    drop(e);
    let e = Engine::open(shared(vfs), cfg.clone()).unwrap();
    for (t, rows) in tables.iter().zip(&expected) {
        assert_eq!(&rows_of(&e, *t), rows, "{what}: settled");
    }
    e.checkpoint().unwrap();
    assert_exact_directory(vfs, &e, what);
}

/// Runs `op` on a fresh `fixture()` with a halt after every operation index (and once
/// without), crashes, recovers (open config `cfg`), and checks every table's rows (the model
/// at the recovered state: `op` changes no rows, so it is the fixture's) and the second
/// recovery. Returns the operation count.
fn crash_at_every_operation(
    what: &str,
    cfg: &EngineConfig,
    fixture: &dyn Fn() -> (SimVfs, Engine, Expected),
    op: &dyn Fn(&Engine),
    check: &dyn Fn(&Engine),
) -> u64 {
    let (vfs, e, _) = fixture();
    let start = vfs.ops();
    op(&e);
    let total = vfs.ops() - start;
    check(&e);
    drop(e);
    // Phase 26: an install alone is two operations (an edit frame's append and its sync).
    assert!(total >= 2, "{what}: {total} operations");
    for k in 0..=total {
        let (vfs, e, expected) = fixture();
        vfs.halt_after(k);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&e)));
        assert!(r.is_ok(), "{what}: op {k} panicked");
        drop(e);
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        for (t, rows) in &expected {
            assert_eq!(&rows_of(&e, *t), rows, "{what}: op {k}");
        }
        let tables: Vec<TableId> = expected.iter().map(|(t, _)| *t).collect();
        settle(&crashed, e, &tables, cfg, &format!("{what}: op {k}"));
    }
    eprintln!("{what}: {total} crash points");
    total
}

/// A table with an entry and two flushed level-0 runs from `first` and `second` (each a
/// closure run on the engine, then frozen and flushed).
fn two_runs(
    seed: u64,
    first: &dyn Fn(&EngineInner, TableId),
    second: &dyn Fn(&EngineInner, TableId),
) -> (SimVfs, Engine, TableId) {
    two_runs_in(&config(RowStorage::Lsm), seed, first, second)
}

/// [`two_runs`] with `cfg` (Phase 15: a column-primary table).
fn two_runs_in(
    cfg: &EngineConfig,
    seed: u64,
    first: &dyn Fn(&EngineInner, TableId),
    second: &dyn Fn(&EngineInner, TableId),
) -> (SimVfs, Engine, TableId) {
    let vfs = SimVfs::new(seed);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    for f in [first, second] {
        f(&e, t);
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 2);
    (vfs, e, t)
}

// ---------------------------------------------------------------------------------------------
// Compactions crashed at every operation (exit criterion 4)
// ---------------------------------------------------------------------------------------------

/// A merge compaction of two overlapping level-0 runs (inserts; then updates, deletes and new
/// keys), with tombstones dropped at the base level.
#[test]
fn a_merge_compaction_crashed_at_every_operation() {
    let cfg = config(RowStorage::Lsm);
    let fixture = || {
        let (vfs, e, t) = two_runs(31, &|e, t| insert(e, t, 0..40, "a"), &|e, t| {
            change(e, t, 0..10, Some("b"));
            change(e, t, 10..20, None);
            insert(e, t, 40..45, "c");
        });
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "merge compaction",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            let s = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!(s.row_runs[0], 0, "merged into level 1: {s:?}");
            assert!(s.row_runs[1] >= 1);
        },
    );
}

/// Phase 15 exit criterion 3: the same merge compaction of a column-primary table (column
/// blocks of at most 16 entries or 256 bytes, so its runs have several blocks).
#[test]
fn a_column_merge_compaction_crashed_at_every_operation() {
    let mut cfg = config(RowStorage::Column);
    common::small_column_blocks(&mut cfg);
    let fixture = || {
        let (vfs, e, t) = two_runs_in(&cfg, 31, &|e, t| insert(e, t, 0..40, "a"), &|e, t| {
            change(e, t, 0..10, Some("b"));
            change(e, t, 10..20, None);
            insert(e, t, 40..45, "c");
        });
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "column merge compaction",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            let s = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!(s.row_runs[0], 0, "merged into level 1: {s:?}");
            assert!(s.row_runs[1] >= 1);
        },
    );
}

/// Phase 25a (review of A3–A4, L7): the column merge compaction of a level-0 run in which a
/// row's 40 versions (kept by a reader pinned through both flushes) continue across groups at
/// `max_group_entries` = 16, crashed at every operation. The pin is released before the
/// compaction, which reads the continuation through its cursor and drops the old versions.
#[test]
fn a_column_compaction_of_a_continued_sequence_crashed_at_every_operation() {
    let mut cfg = config(RowStorage::Column);
    common::small_column_blocks(&mut cfg);
    let fixture = || {
        let vfs = SimVfs::new(35);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        let pin = e.begin_read_only();
        insert(&e, t, 0..40, "a");
        assert!(e.lsm_freeze(t).unwrap() && e.lsm_flush(t).unwrap());
        for v in 0..40 {
            change(&e, t, [3], Some(&format!("v{v}")));
        }
        change(&e, t, 10..20, None);
        assert!(e.lsm_freeze(t).unwrap() && e.lsm_flush(t).unwrap());
        drop(pin);
        let continued = e
            .lsm_row_runs(t)
            .unwrap()
            .iter()
            .flat_map(|r| r.groups().to_vec())
            .filter(|m| m.continued)
            .count();
        assert!(continued >= 2, "the hot row continues: {continued}");
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "column compaction of a continued sequence",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            let s = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!(s.row_runs[0], 0, "merged into level 1: {s:?}");
            assert!(s.row_runs[1] >= 1);
        },
    );
}

/// A trivial move: key-disjoint insert-only level-0 runs move to level 1 by a manifest edit
/// only (no run is written).
#[test]
fn a_trivial_move_crashed_at_every_operation() {
    let cfg = config(RowStorage::Lsm);
    let fixture = || {
        let (vfs, e, t) = two_runs(32, &|e, t| insert(e, t, 0..20, "a"), &|e, t| {
            insert(e, t, 20..40, "b")
        });
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    let runs = std::cell::RefCell::new(Vec::new());
    crash_at_every_operation(
        "trivial move",
        &cfg,
        &fixture,
        &|e| {
            runs.borrow_mut().clone_from(&e.lsm_run_ids(TableId::ZERO));
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            let s = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!((s.row_runs[0], s.row_runs[1]), (0, 2), "{s:?}");
            assert!(
                e.lsm_run_ids(TableId::ZERO)
                    .iter()
                    .all(|id| runs.borrow().contains(id)),
                "moved, not rewritten"
            );
        },
    );
}

/// A GC rewrite: one level-0 run whose shadowed versions were kept for a pin (the flush's
/// horizon was below them) and are droppable once the pin is gone and GC raised the horizon.
#[test]
fn a_gc_compaction_crashed_at_every_operation() {
    let cfg = config(RowStorage::Lsm);
    let fixture = || {
        let vfs = SimVfs::new(33);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        insert(&e, t, 0..20, "v0");
        // Phase 26 (ADR-0037 rule 1): a level 1 under the level-0 run, so level 0 is not
        // merged into level 1 (`O = 0`) but rewritten in place.
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
        assert!(e.lsm_compact(t).unwrap());
        {
            let pin = e.begin_read_only();
            for round in 1..4 {
                change(&e, t, 0..20, Some(&format!("v{round}")));
            }
            assert!(e.lsm_freeze(t).unwrap());
            assert!(e.lsm_flush(t).unwrap());
            drop(pin);
        }
        e.gc();
        let s = e.lsm_status(t).unwrap();
        assert_eq!((s.row_runs[0], s.row_runs[1]), (1, 1), "{s:?}");
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "GC compaction",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            let entry = lsm_entry(e, TableId::ZERO);
            let run = &entry.rows.levels[0][0];
            assert_eq!(
                run.entries, 20,
                "rewritten in place without the shadowed versions"
            );
        },
    );
}

/// Phase 26 (review of 26a/4): an intra-L0 merge (ADR-0037 rule 2) crashed at every operation.
/// Three similar level-0 runs (updates and deletes) over a large level 1, below the byte rule:
/// `lsm_compact` merges them into one level-0 run; every crash recovers the table's rows.
#[test]
fn an_intra_l0_merge_crashed_at_every_operation() {
    let mut cfg = config(RowStorage::Lsm);
    cfg.lsm.l0_trigger = 3;
    cfg.lsm.level_base_bytes = 1 << 30;
    let fixture = || {
        let vfs = SimVfs::new(34);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        insert(&e, t, 0..600, "v0");
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
        assert!(e.lsm_compact(t).unwrap(), "into level 1");
        for round in 0..3i64 {
            change(
                &e,
                t,
                round * 10..round * 10 + 6,
                Some(&format!("v{}", round + 1)),
            );
            change(&e, t, round * 10 + 6..round * 10 + 9, None);
            assert!(e.lsm_freeze(t).unwrap());
            assert!(e.lsm_flush(t).unwrap());
        }
        let s = e.lsm_status(t).unwrap();
        assert_eq!(s.row_runs[0], 3, "{s:?}");
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    let total = crash_at_every_operation(
        "intra-L0 merge",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.lsm_compact(TableId::ZERO);
        },
        &|e| {
            assert_eq!(
                e.lsm_stats().compactions_by_kind[4],
                1,
                "an intra-L0 merge: {:?}",
                e.lsm_stats()
            );
            let s = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!(s.row_runs[0], 1, "three runs merged into one: {s:?}");
        },
    );
    assert!(total >= 4, "{total}");
}

/// A checkpoint with frozen memtables (flushed by its `write_checkpoint`, each with its own
/// install) beside a clean table (carried forward) and an LSM table without changes.
#[test]
fn a_checkpoint_with_frozen_memtables_and_a_clean_table_crashed_at_every_operation() {
    checkpoint_with_frozen_memtables(RowStorage::Lsm);
}

/// Phase 15 exit criterion 3: the same checkpoint with a column-primary table.
#[test]
fn a_column_checkpoint_with_frozen_memtables_crashed_at_every_operation() {
    checkpoint_with_frozen_memtables(RowStorage::Column);
}

fn checkpoint_with_frozen_memtables(storage: RowStorage) {
    let mut cfg = config(storage);
    if storage == RowStorage::Column {
        common::small_column_blocks(&mut cfg);
    }
    // Column tables: memtables of 40 rows, so each flush writes several column blocks.
    let per_round = if storage == RowStorage::Column {
        40
    } else {
        10
    };
    cfg.lsm.max_frozen = 10; // no stall help flushes the frozen memtables first
    let fixture = || {
        let vfs = SimVfs::new(34);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        insert(&e, u, 0..10, "u");
        e.checkpoint().unwrap();
        for round in 0..2 {
            insert(&e, t, round * per_round..(round + 1) * per_round, "t");
            assert!(e.lsm_freeze(t).unwrap());
        }
        insert(&e, t, 2 * per_round..2 * per_round + 5, "active");
        assert_eq!(e.lsm_status(t).unwrap().frozen, 2);
        let expected = vec![(t, rows_of(&e, t)), (u, rows_of(&e, u))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "checkpoint with frozen memtables",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.checkpoint();
        },
        &|e| {
            let status = e.lsm_status(TableId::ZERO).unwrap();
            assert_eq!(status.frozen, 0);
            // Work item 9: the small active memtable (one commit after the second freeze)
            // stays in the WAL; the entry stands at the second freeze point.
            assert!(status.active_since.is_some());
            assert_eq!(
                lsm_entry(e, TableId::ZERO).replay_from.get(),
                e.visible_ts().get() - 1
            );
        },
    );
}

/// A compaction whose first output allocation needs a new id lease: the lease extension (a
/// manifest install) happens inside the compaction, crashed at every operation.
#[test]
fn a_lease_extension_under_compaction_crashed_at_every_operation() {
    let cfg = config(RowStorage::Lsm);
    let fixture = || {
        let (vfs, e, t) = two_runs(35, &|e, t| insert(e, t, 0..20, "a"), &|e, t| {
            change(e, t, 5..15, Some("b"))
        });
        assert!(e.use_up_file_id_lease().unwrap() > 0);
        let expected = vec![(t, rows_of(&e, t))];
        (vfs, e, expected)
    };
    let manifests = std::cell::Cell::new(0);
    crash_at_every_operation(
        "lease extension under compaction",
        &cfg,
        &fixture,
        &|e| {
            let before = e.current_manifest();
            let installs = e.checkpoint_stats().installs;
            let _ = e.lsm_compact(TableId::ZERO);
            let after = e.current_manifest();
            // Phase 26: installs are counted (an appended edit keeps the number).
            manifests.set(e.checkpoint_stats().installs - installs);
            if after.next_file_id > before.next_file_id {
                manifests.set(manifests.get() + 100);
            }
        },
        &|_| {
            assert!(
                manifests.get() >= 102,
                "the compaction extended the lease and installed: {}",
                manifests.get()
            );
        },
    );
}

// ---------------------------------------------------------------------------------------------
// Mixed databases (exit criterion 10)
// ---------------------------------------------------------------------------------------------

/// A 13a-style database (a full-state table written by a reference engine), reopened with
/// `RowStorage::Lsm`, with a new LSM table; a checkpoint that writes both kinds (the full-state
/// file, the LSM flush and its entry) crashed at every operation.
#[test]
fn a_mixed_checkpoint_crashed_at_every_operation() {
    let cfg = config(RowStorage::Lsm);
    let fixture = || {
        let vfs = SimVfs::new(36);
        let e = Engine::create(shared(&vfs), config(RowStorage::Reference)).unwrap();
        let (a, _) = e.create_table(table("a")).unwrap();
        insert(&e, a, 0..20, "old");
        e.checkpoint().unwrap();
        drop(e);
        let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
        let (b, _) = e.create_table(table("b")).unwrap();
        e.checkpoint().unwrap();
        change(&e, a, 0..5, Some("new"));
        insert(&e, b, 0..20, "lsm");
        assert!(e.lsm_freeze(b).unwrap());
        insert(&e, b, 20..25, "active");
        assert!(
            e.lsm_status(a).is_none(),
            "a stays on the reference authority"
        );
        let expected = vec![(a, rows_of(&e, a)), (b, rows_of(&e, b))];
        (vfs, e, expected)
    };
    crash_at_every_operation(
        "mixed checkpoint",
        &cfg,
        &fixture,
        &|e| {
            let _ = e.checkpoint();
        },
        &|e| {
            let m = e.current_manifest();
            assert!(matches!(
                m.tables[&TableId::ZERO],
                TableComponent::FullState(_)
            ));
            assert!(matches!(m.tables[&TableId::new(1)], TableComponent::Lsm(_)));
        },
    );
}

/// The model differential suite on a mixed database: a reference engine's database (a
/// full-state table with rows) reopened with tiny LSM settings, where the history's table is
/// an LSM table; the same with `RowStorage::Column`, where it is a column-primary table (Phase
/// 15); and the same base reopened with `RowStorage::Reference` fed the same history: all three
/// equal the model for every operation, each stores the history's table as configured, and the
/// full-state table is untouched.
#[test]
fn mixed_databases_match_the_model_and_the_reference_engine() {
    let history = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let lsm_config = EngineConfig {
        lsm: LsmConfig::tiny(),
        ..config(RowStorage::Lsm)
    };
    let column_config = EngineConfig {
        row_storage: RowStorage::Column,
        ..lsm_config.clone()
    };
    // Storage steps of each LSM storage: each must do work on its own.
    let mut storage_steps = [0usize; 2];
    seed::for_each_seed(200, |s| {
        let base = || {
            let vfs = SimVfs::new(s);
            let e = Engine::create(shared(&vfs), config(RowStorage::Reference)).unwrap();
            let (legacy, _) = e.create_table(table("legacy")).unwrap();
            insert(&e, legacy, 0..30, "legacy");
            e.checkpoint().unwrap();
            drop(e);
            vfs.crash(s)
        };
        let ops = generate(s, &history);
        // The model with the same prefix: the legacy table and its one commit.
        let mut model = Model::new();
        model.create_table(table("legacy")).unwrap();
        let mut mtx = model.begin();
        for k in 0..30 {
            mtx.insert(&mut model, TableId::ZERO, row(k, "legacy"))
                .unwrap();
        }
        model.commit(mtx).unwrap();
        let expected = execute(&mut model, &ops);
        for cfg in [
            lsm_config.clone(),
            column_config.clone(),
            config(RowStorage::Reference),
        ] {
            let e = Engine::open(Arc::new(base()), cfg.clone()).unwrap();
            let legacy = rows_of(&e, TableId::ZERO);
            let mut target = common::EngineTarget::new(&e);
            let actual = execute(&mut target, &ops);
            if cfg.row_storage.is_lsm() {
                storage_steps[usize::from(cfg.row_storage == RowStorage::Column)] +=
                    target.storage_steps;
            }
            drop(target);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} op {i}: {:?}", cfg.row_storage, ops[i]);
            }
            assert_eq!(rows_of(&e, TableId::ZERO), legacy);
            let items = TableId::new(1);
            assert_eq!(e.lsm_status(items).is_some(), cfg.row_storage.is_lsm());
            let want = match cfg.row_storage {
                RowStorage::Column => TableStorage::Column,
                RowStorage::Lsm => TableStorage::Lsm,
                RowStorage::Reference => TableStorage::Reference,
            };
            assert_eq!(e.begin_read_only().table_def(items).unwrap().storage, want);
        }
    });
    if seed::env_seed().is_none() {
        assert!(
            storage_steps.iter().all(|s| *s > 100),
            "storage work ran on both LSM storages: {storage_steps:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Read errors (exit criterion 4)
// ---------------------------------------------------------------------------------------------

/// A run block corrupted on disk: reads of its rows return `StorageCorrupted` (not poisoned,
/// nothing else fails), another table answers, the tree's compaction stops (`corrupt_trees`),
/// and an index build reading it fails and backs off; a key whose newest version is in another
/// run still reads.
#[test]
fn a_corrupt_run_block_fails_reads_compactions_and_builds() {
    let mut cfg = config(RowStorage::Lsm);
    cfg.lsm.l0_trigger = 100;
    let vfs = SimVfs::new(37);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..20, "a");
    insert(&e, u, 0..5, "u");
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    change(&e, t, 0..20, Some("b"));
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let newest = lsm_entry(&e, t).rows.levels[0][0].clone();
    // A key whose newest (only) version is in a later, uncorrupted run.
    insert(&e, t, 100..101, "c");
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    assert_eq!(lsm_entry(&e, t).rows.levels[0][1], newest);
    drop(e);
    let name = rizzdb_log::files::file_name(newest.file.id, rizzdb_log::files::FileKind::Run);
    let mut bytes = vfs.open(&name).unwrap().read_all().unwrap();
    bytes[40] ^= 0xff; // inside the first data block
    vfs.remove(&name).unwrap();
    let mut f = vfs.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    cfg.lsm.l0_trigger = 2;
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let read = e.begin_read_only().get_by_pk(t, &[Value::Int64(0)]);
    assert!(
        matches!(read, Err(Error::StorageCorrupted { ref file, .. }) if file.contains(&name)),
        "{read:?}"
    );
    assert!(!e.poisoned());
    let fresh = e
        .begin_read_only()
        .get_by_pk(t, &[Value::Int64(100)])
        .unwrap();
    assert!(fresh.is_some(), "a key in another run reads");
    assert!(matches!(
        e.begin_read_only().scan(t),
        Err(Error::StorageCorrupted { .. })
    ));
    assert_eq!(rows_of(&e, u).len(), 5, "the other table answers");
    insert(&e, u, 5..6, "u");
    e.maintain_storage();
    assert_eq!(e.lsm_stats().corrupt_trees, 1, "the compaction stopped");
    assert!(e.lsm_status(t).unwrap().corrupt[0]);
    // An index build scans the table: it fails and backs off (no attach, counted).
    let (i, _) = e.create_index("t_k", t, ColumnId::ZERO).unwrap();
    for _ in 0..20 {
        e.maintain();
    }
    assert_ne!(e.index_lifecycle(i), Some(rizzdb_txn::Lifecycle::Attached));
    assert!(e.sync_stats().build_failures.load(Relaxed) >= 1);
    assert!(!e.poisoned());
}

/// A run value corrupt under a valid block CRC (Phase 21 item 6: values decode lazily, so the
/// value's own checks run at access): point reads and `get_many` of its row return
/// `StorageCorrupted` naming the run, every time, without poisoning the engine; other rows of
/// the same block read; the compaction meeting it marks the tree corrupt, and a commit to the
/// tree then fails fast.
#[test]
fn a_corrupt_value_under_a_valid_crc_fails_at_access() {
    let mut cfg = config(RowStorage::Lsm);
    cfg.lsm.l0_trigger = 100;
    let vfs = SimVfs::new(41);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..20, "a");
    insert(&e, u, 0..5, "u");
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    // Give key 0 a unique marker ("ZZZZ") distinct from keys 1..20 ("QQQQ") so LZ4 compression
    // stores key 0's literal independently of the neighboring rows in the same block.
    change(&e, t, 0..1, Some("ZZZZ"));
    change(&e, t, 1..20, Some("QQQQ"));
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let ids: Vec<rizzdb_core::RowId> = e
        .begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let newest = lsm_entry(&e, t).rows.levels[0][0].clone();
    drop(e);
    let name = rizzdb_log::files::file_name(newest.file.id, rizzdb_log::files::FileKind::Run);
    let mut bytes = vfs.open(&name).unwrap().read_all().unwrap();
    // "ZZZZ" is key 0's value (row-tree order is RowId order): make it invalid UTF-8 of the same
    // length, then recompute the CRC of its block.
    let at = bytes.windows(4).position(|w| w == b"ZZZZ").unwrap();
    bytes[at] = 0xFF;
    let h = rizzdb_lsm::RunHandle::open(&vfs, &newest, rizzdb_lsm::Tree::Rows, t).unwrap();
    let (mut start, mut found) = (rizzdb_lsm::run::RUN_HEADER_LEN, None);
    for b in 0..h.block_count() {
        let len = h.read_block(b).unwrap().encoded_len();
        if (start..start + len).contains(&at) {
            found = Some((start, len));
            break;
        }
        start += len;
    }
    let (start, len) = found.unwrap();
    let body = start + len - 4;
    let crc = crc32c::crc32c(&bytes[start..body]);
    bytes[body..body + 4].copy_from_slice(&crc.to_le_bytes());
    vfs.remove(&name).unwrap();
    let mut f = vfs.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    cfg.lsm.l0_trigger = 2;
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    fn corrupt<T>(r: &Result<T, Error>, name: &str) -> bool {
        matches!(r, Err(Error::StorageCorrupted { file, .. }) if file.contains(name))
    }
    for _ in 0..2 {
        let read = e.begin_read_only().get_by_pk(t, &[Value::Int64(0)]);
        assert!(corrupt(&read, &name), "{read:?}");
    }
    let many = e.begin_read_only().get_many(t, &ids[..3]);
    assert!(corrupt(&many, &name), "{many:?}");
    assert!(!e.poisoned());
    let other = e
        .begin_read_only()
        .get_by_pk(t, &[Value::Int64(1)])
        .unwrap();
    assert_eq!(other.unwrap().1.values()[1], Value::text("QQQQ"));
    assert_eq!(
        e.begin_read_only().get_many(t, &ids[1..4]).unwrap().len(),
        3,
        "rows around it in the same block read"
    );
    assert_eq!(rows_of(&e, u).len(), 5, "the other table answers");
    // The compaction merging the run decodes every value: it meets the corrupt one.
    insert(&e, u, 5..6, "u");
    e.maintain_storage();
    assert_eq!(e.lsm_stats().corrupt_trees, 1, "the compaction stopped");
    assert!(e.lsm_status(t).unwrap().corrupt[0]);
    let mut tx = e.begin();
    tx.insert(t, row(-5, "x")).unwrap();
    assert!(matches!(tx.commit(), Err(Error::StorageCorrupted { .. })));
    assert!(!e.poisoned());
    // No other run holds the value (it was never re-encoded under a fresh CRC).
    for f in vfs.list().unwrap() {
        if f != name && f.ends_with(".run") {
            let data = vfs.open(&f).unwrap().read_all().unwrap();
            assert!(!data.windows(4).any(|w| w == b"\xFFZZZ"), "{f}");
        }
    }
}

/// Phase 21 item 7 (exit 5's deterministic counters, at the standard block size): rows loaded
/// in key order and flushed; on a cold cache a key range of 100 touches at most 10 blocks (its
/// ≈ 100 rows lie in a few consecutive row blocks, read by one batched point read), and
/// `get_many` of 100 sorted ids touches each needed block once, where 100 `get`s touch at
/// least one block each.
#[test]
fn batched_reads_touch_each_needed_block_once() {
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig::standard(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let vfs = SimVfs::new(43);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for c in 0..20 {
        insert(&e, t, c * 1_000..(c + 1) * 1_000, "some text of a row");
    }
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let ids: Vec<rizzdb_core::RowId> = {
        let tx = e.begin_read_only();
        (5_000..5_100)
            .map(|k| tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap().0)
            .collect()
    };
    drop(e);
    let touched = |f: &dyn Fn(&EngineInner)| {
        let e = Engine::open(shared(&vfs), cfg.clone()).unwrap(); // a cold cache
        let before = e.lsm_cache_stats();
        f(&e);
        let after = e.lsm_cache_stats();
        (after.hits + after.misses) - (before.hits + before.misses)
    };
    let range = touched(&|e| {
        let r = rizzdb_model::history::value_range(
            &e.begin_read_only().table_def(t).unwrap(),
            std::ops::Bound::Included(Value::Int64(7_000)),
            std::ops::Bound::Excluded(Value::Int64(7_100)),
        );
        assert_eq!(e.begin_read_only().scan_range(t, &r).unwrap().len(), 100);
    });
    assert!(range <= 10, "a key range of 100 touched {range} blocks");
    let many = touched(&|e| {
        assert_eq!(e.begin_read_only().get_many(t, &ids).unwrap().len(), 100);
    });
    let each = touched(&|e| {
        let tx = e.begin_read_only();
        for id in &ids {
            assert!(tx.get(t, *id).unwrap().is_some());
        }
    });
    eprintln!("blocks touched: key range {range}, get_many {many}, 100 gets {each}");
    assert!(each >= 100, "100 gets touched {each} blocks");
    assert!(
        many <= 6,
        "get_many of 100 consecutive ids touched {many} blocks"
    );
}
