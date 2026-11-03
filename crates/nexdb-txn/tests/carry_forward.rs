//! Phase 13a item 5a: the engine checkpoint v2. Per-table components with carry-forward
//! (exit criterion 2), new tables written at the next checkpoint, carried files whose
//! `written_at` stays below the raised `replay_from`, the columnar test authority as a
//! full-state component, a failed checkpoint leaving the previous manifest in force, and the
//! system file from the incremental catalog history.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Row, RowId, TableDef, TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::components::{TableFileReader, read_system_file};
use nexdb_log::files::FileId;
use nexdb_log::manifest::{FullStateEntry, ManifestV2, TableComponent};
use nexdb_log::testing::manifest_state;
use nexdb_log::{DurableConfig, DurableState, SimVfs, Vfs};
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, EngineInner};

fn table(name: &str) -> TableDefInput {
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

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn config(columnar: &[&str]) -> EngineConfig {
    EngineConfig {
        work_batch: 3,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        columnar_tables: columnar.iter().map(|s| (*s).to_owned()).collect(),
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn full_state(m: &ManifestV2, t: TableId) -> FullStateEntry {
    match &m.tables[&t] {
        TableComponent::FullState(e) => *e,
        TableComponent::Lsm(_) => panic!("full-state entry expected"),
    }
}

fn file_id(m: &ManifestV2, t: TableId) -> FileId {
    full_state(m, t).file.unwrap().id
}

/// Inserts `n` rows starting at key `from` into `t` in one commit.
fn insert(e: &EngineInner, t: TableId, from: i64, n: i64) {
    let mut tx = e.begin();
    for k in from..from + n {
        tx.insert(t, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
}

/// The `written_at` of a table's file (its body header).
fn written_at(vfs: &SimVfs, m: &ManifestV2, def: &TableDef, created_at: Timestamp) -> Timestamp {
    let names = vfs.list().unwrap();
    TableFileReader::open(vfs, &names, &full_state(m, def.id), def, created_at)
        .unwrap()
        .header()
        .written_at
}

/// Exit criterion 2: two tables, one idle across 10 checkpoints: its file id never changes,
/// its `replay_from` follows the checkpoints, and the bytes written per checkpoint are those
/// of the changed table and the system file only; content equality holds at every checkpoint
/// and a reopen loads the carried file.
#[test]
fn an_idle_table_is_carried_forward() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let mut validator = ShadowValidator::attach(&e).unwrap();
    let (busy, _) = e.create_table(table("busy")).unwrap();
    let (idle, idle_created) = e.create_table(table("idle")).unwrap();
    insert(&e, busy, 0, 5);
    insert(&e, idle, 0, 7);
    e.checkpoint().unwrap();
    let first = e.current_manifest();
    let idle_file = file_id(&first, idle);
    let idle_def = TableDef {
        id: idle,
        name: "idle".to_owned(),
        columns: table("idle").columns,
        primary_key: ColumnId::ZERO,
    };
    let first_written = written_at(&vfs, &first, &idle_def, idle_created);
    assert_eq!(first_written, first.checkpoint_ts);
    let mut busy_file = file_id(&first, busy);
    for i in 0..10 {
        insert(&e, busy, 100 + 10 * i, 3);
        let before = e.checkpoint_stats();
        e.checkpoint().unwrap();
        let after = e.checkpoint_stats();
        let m = e.current_manifest();
        assert_eq!(m.checkpoint_ts, e.visible_ts());
        assert_eq!(
            file_id(&m, idle),
            idle_file,
            "checkpoint {i}: idle file kept"
        );
        assert_eq!(full_state(&m, idle).replay_from, m.checkpoint_ts, "raised");
        assert_eq!(full_state(&m, busy).replay_from, m.checkpoint_ts);
        assert_ne!(
            file_id(&m, busy),
            busy_file,
            "checkpoint {i}: busy table rewritten"
        );
        busy_file = file_id(&m, busy);
        // Bytes: the busy table's new file and the system file only.
        let busy_len = full_state(&m, busy).file.unwrap().len;
        let system_len = m.system.file.unwrap().len;
        assert_eq!(
            after.table_bytes - before.table_bytes,
            busy_len,
            "checkpoint {i}"
        );
        assert_eq!(after.system_bytes - before.system_bytes, system_len);
        assert_eq!(after.installs - before.installs, 1);
        // The carried file is older than its entry's point and still accepted.
        assert_eq!(written_at(&vfs, &m, &idle_def, idle_created), first_written);
        assert!(first_written < full_state(&m, idle).replay_from);
        validator.drain();
        let (_, state) = manifest_state(&shared(&vfs)).unwrap();
        assert_eq!(
            &state,
            validator.state(),
            "content equality at checkpoint {i}"
        );
    }
    // A clean engine at the current manifest's point: no-op.
    let before = e.checkpoint_stats();
    e.checkpoint().unwrap();
    assert_eq!(e.checkpoint_stats(), before, "no-op");
    validator.drain();
    let state = validator.state().clone();
    drop(validator);
    drop(e);
    let e = Engine::open(shared(&vfs.crash(2)), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &state);
    assert_eq!(file_id(&e.current_manifest(), idle), idle_file);
}

/// A table created after the last checkpoint (dirty by construction: no entry) is written at
/// the next one, also when it is empty; a carried table's entry keeps its `next_sequence`.
#[test]
fn a_new_table_is_written_at_the_next_checkpoint() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (a, _) = e.create_table(table("a")).unwrap();
    insert(&e, a, 0, 4);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    let (empty, _) = e.create_table(table("empty")).unwrap();
    let (late, _) = e.create_table(table("late")).unwrap();
    insert(&e, late, 0, 2);
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert_eq!(file_id(&m1, a), file_id(&m0, a), "carried");
    assert_eq!(full_state(&m1, a).next_sequence, 4);
    assert_eq!(full_state(&m1, empty).replay_from, m1.checkpoint_ts);
    assert_eq!(full_state(&m1, late).next_sequence, 2);
    let (_, state) = manifest_state(&shared(&vfs)).unwrap();
    assert!(state.tables[&empty].rows.is_empty());
    assert_eq!(state.tables[&late].rows.len(), 2);
    assert_eq!(state.tables[&a].rows.len(), 4);
}

/// Updates and deletes only (no new `RowId`) make a table dirty too; the system file holds the
/// catalog history and `next_txn_id` at the checkpoint (incremental history, review 13a-10).
#[test]
fn updates_and_deletes_dirty_a_table_and_the_system_file_holds_the_history() {
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0, 3);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &Value::Int64(1)).unwrap().unwrap();
    tx.update(t, rid, row(1, 50)).unwrap();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert_ne!(
        file_id(&m1, t),
        file_id(&m0, t),
        "an update dirties the table"
    );
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &Value::Int64(2)).unwrap().unwrap();
    tx.delete(t, rid).unwrap();
    tx.commit().unwrap();
    e.create_projection("p", t, vec![ColumnId::new(1)]).unwrap();
    e.checkpoint().unwrap();
    let m2 = e.current_manifest();
    assert_ne!(
        file_id(&m2, t),
        file_id(&m1, t),
        "a delete dirties the table"
    );
    assert_eq!(m2.derived.len(), 2, "rebuild-required entries");
    let names = vfs.list().unwrap();
    let sys = read_system_file(&vfs, &names, &m2.system.file.unwrap(), m2.checkpoint_ts).unwrap();
    assert_eq!(sys.history.records().len(), 3, "table, index, projection");
    let (_, state) = manifest_state(&shared(&vfs)).unwrap();
    assert_eq!(sys.next_txn_id, state.next_txn_id);
    let rows: BTreeMap<RowId, (Timestamp, Row)> = e
        .latest_versions(t)
        .into_iter()
        .map(|(id, ts, r)| (id, (ts, r)))
        .collect();
    assert_eq!(state.tables[&t].rows, rows);
}

/// The columnar test authority is a full-state component too (carried when idle) and its
/// file reloads.
#[test]
fn the_columnar_test_authority_writes_full_state_files() {
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), config(&["c"])).unwrap();
    let (c, _) = e.create_table(table("c")).unwrap();
    let (r, _) = e.create_table(table("r")).unwrap();
    insert(&e, c, 0, 8);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    insert(&e, r, 0, 1);
    e.checkpoint().unwrap();
    assert_eq!(
        file_id(&e.current_manifest(), c),
        file_id(&m0, c),
        "carried"
    );
    let expected = e.latest_versions(c);
    drop(e);
    let e = Engine::open(shared(&vfs.crash(1)), config(&["c"])).unwrap();
    assert_eq!(e.latest_versions(c), expected);
}

/// A checkpoint that fails while writing a table file returns the error, keeps the previous
/// manifest and leaves the engine usable; the next checkpoint succeeds, and the failed
/// attempt's files are deleted by its cleanup (retired).
#[test]
fn a_failed_checkpoint_keeps_the_previous_manifest() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0, 10);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    insert(&e, t, 10, 10);
    let fault = vfs.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |_: &EngineInner| {
        fault.fail_writes(1.0);
    })));
    assert!(e.checkpoint().is_err());
    vfs.clear_faults();
    e.set_checkpoint_hook(None);
    assert_eq!(e.current_manifest(), m0, "previous manifest in force");
    let failed: Vec<String> = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".tbl") || n.ends_with(".sys"))
        .filter(|n| {
            !m0.files()
                .any(|(k, f)| nexdb_log::files::file_name(f.id, k) == *n)
        })
        .collect();
    assert!(!failed.is_empty(), "the attempt created files");
    insert(&e, t, 20, 1);
    e.checkpoint().unwrap();
    let names = vfs.list().unwrap();
    assert!(
        failed.iter().all(|n| !names.contains(n)),
        "retired files deleted"
    );
    let (_, state): (_, DurableState) = manifest_state(&shared(&vfs)).unwrap();
    assert_eq!(state.tables[&t].rows.len(), 21);
}
