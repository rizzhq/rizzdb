//! Phase 13a item 5b: engine recovery v2 (exit criteria 3–6 through the engine). The authorities
//! are opened from the manifest's components and the WAL is replayed into them: the recovery
//! matrix on `FixtureBuilder` fixtures (components at different points, a table created after the
//! manifest, a carried table, torn and empty tails) recovers to the model, with a crash at every
//! operation of the recovery; replay validation reads the authorities at `ts − 1` (row-level
//! rules, commit context, skipped tables, the insert-only rule of the columnar test authority);
//! `StopBefore` through `EngineConfig`; mixed databases (a P0 database upgraded, then new tables
//! beside the upgraded ones, the columnar test authority beside the reference); reopen
//! equivalence against a shadow model of a random workload with checkpoints and crashes.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, IndexDef, IndexId, PartitionId,
    ProjectionDef, ProjectionId, Row, RowId, TableDef, TableDefInput, TableId, Timestamp, TxnId,
    Value,
};
use nexdb_log::checkpoint::{manifest_name, newest_valid_manifest, parse_manifest_name};
use nexdb_log::codec::FORMAT_1;
use nexdb_log::files::file_name;
use nexdb_log::manifest::AnyManifest;
use nexdb_log::recovery::{lost_segment_name, report_name};
use nexdb_log::testing::{
    FixtureBuilder, manifest_state, model_at, write_manifest_v1, write_p0_checkpoint, write_wal,
};
use nexdb_log::wal::{SEGMENT_FORMAT, segment_name};
use nexdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableConfig, DurableState, MutationOp, Record,
    RowMutation, SimVfs, Vfs,
};
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, InvalidRecordPolicy, Truncation};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

// ---------------------------------------------------------------------------------------------
// Record lists (as `nexdb-log`'s recovery tests)
// ---------------------------------------------------------------------------------------------

fn def(id: u32) -> TableDef {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDef {
        id: TableId::new(id),
        name: format!("t{id}"),
        columns: vec![col("k"), col("v")],
        primary_key: ColumnId::ZERO,
    }
}

fn t(id: u32) -> TableId {
    TableId::new(id)
}

fn rid(seq: u64) -> RowId {
    RowId::new(PartitionId::ZERO, seq)
}

fn put(table: u32, seq: u64, k: i64, v: i64) -> RowMutation {
    RowMutation {
        table: t(table),
        row_id: rid(seq),
        op: MutationOp::Put(Row::new(vec![Value::Int64(k), Value::Int64(v)])),
    }
}

fn del(table: u32, seq: u64) -> RowMutation {
    RowMutation {
        table: t(table),
        row_id: rid(seq),
        op: MutationOp::Delete,
    }
}

fn commit(ts: u64, version: u64, mutations: Vec<RowMutation>) -> Record {
    Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(ts),
        txn_id: TxnId::new(100 + ts),
        catalog_version: CatalogVersion::new(version),
        mutations,
    })
}

fn catalog(ts: u64, version: u64, change: CatalogChange) -> Record {
    Record::Catalog(CatalogRecord {
        commit_ts: Timestamp::new(ts),
        catalog_version: CatalogVersion::new(version),
        change,
    })
}

/// 18 records: t0 at 1, t1 at 4, an index on t0 at 7, a projection on t1 at 11, t2 at 13.
fn history() -> Vec<Record> {
    vec![
        catalog(1, 1, CatalogChange::CreateTable(def(0))),
        commit(2, 1, vec![put(0, 0, 0, 0)]),
        commit(3, 1, vec![put(0, 1, 1, 0)]),
        catalog(4, 2, CatalogChange::CreateTable(def(1))),
        commit(5, 2, vec![put(1, 0, 0, 0)]),
        commit(6, 2, vec![put(0, 2, 2, 0), put(1, 1, 1, 0)]),
        catalog(
            7,
            3,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(0),
                name: "i0".to_owned(),
                table: t(0),
                column: ColumnId::new(1),
            }),
        ),
        commit(8, 3, vec![put(0, 0, 0, 9)]),
        commit(9, 3, vec![put(1, 2, 2, 0)]),
        commit(10, 3, vec![del(0, 1)]),
        catalog(
            11,
            4,
            CatalogChange::CreateProjection(ProjectionDef {
                id: ProjectionId::new(0),
                name: "p0".to_owned(),
                table: t(1),
                columns: vec![ColumnId::new(1)],
            }),
        ),
        commit(12, 4, vec![put(0, 3, 3, 0), del(1, 0)]),
        catalog(13, 5, CatalogChange::CreateTable(def(2))),
        commit(14, 5, vec![put(2, 0, 0, 0)]),
        commit(15, 5, vec![put(1, 3, 3, 0)]),
        commit(16, 5, vec![put(0, 4, 4, 0)]),
        commit(17, 5, vec![put(0, 5, 5, 0)]),
        commit(18, 5, vec![put(1, 4, 4, 0)]),
    ]
}

fn with_record_19(mutations: Vec<RowMutation>) -> Vec<Record> {
    let mut records = history();
    records.push(commit(19, 5, mutations));
    records
}

fn model(records: &[Record], ts: u64) -> DurableState {
    model_at(records, Timestamp::new(ts)).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------------------------

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn config(policy: InvalidRecordPolicy, columnar: &[&str]) -> EngineConfig {
    EngineConfig {
        work_batch: 2,
        durable: DurableConfig {
            segment_size: 512,
            invalid_record: policy,
            ..DurableConfig::default()
        },
        columnar_tables: columnar.iter().map(|s| (*s).to_owned()).collect(),
        ..EngineConfig::default()
    }
}

fn open(vfs: &SimVfs) -> Result<Engine, Error> {
    Engine::open(shared(vfs), config(InvalidRecordPolicy::Fail, &[]))
}

fn open_stop(vfs: &SimVfs) -> Result<Engine, Error> {
    Engine::open(shared(vfs), config(InvalidRecordPolicy::StopBefore, &[]))
}

/// The engine's state as a `DurableState` (catalog, counters and every table's latest rows),
/// read through the authorities.
fn state(e: &Engine) -> DurableState {
    ShadowValidator::attach(e).unwrap().state().clone()
}

fn fixture(builder: &FixtureBuilder, seed: u64) -> SimVfs {
    let vfs = SimVfs::new(seed);
    builder.write(&vfs).unwrap();
    vfs
}

fn manifest_numbers(vfs: &SimVfs) -> Vec<u64> {
    vfs.list()
        .unwrap()
        .iter()
        .filter_map(|n| parse_manifest_name(n))
        .collect()
}

fn wal_corrupted(result: Result<Engine, Error>) -> String {
    match result {
        Err(Error::WalCorrupted { reason, .. }) => reason,
        Err(e) => panic!("expected WalCorrupted, got {e:?}"),
        Ok(e) => panic!("expected WalCorrupted, opened at {}", e.visible_ts()),
    }
}

/// Crashes the first engine recovery of `make()` at every operation and checks that the crashed
/// directory recovers to `expected` and that a second recovery writes nothing.
fn crash_every_operation(
    make: impl Fn() -> SimVfs,
    open_first: impl Fn(&SimVfs) -> Result<Engine, Error>,
    expected: &DurableState,
) -> u64 {
    let vfs = make();
    let start = vfs.ops();
    drop(open_first(&vfs).unwrap());
    let total = vfs.ops() - start;
    assert!(total > 5);
    for k in 0..total {
        let vfs = make();
        vfs.halt_after(k);
        assert!(open_first(&vfs).is_err(), "op {k} of {total} halts");
        let crashed = vfs.crash(k);
        let e = open_first(&crashed).unwrap();
        assert_eq!(&state(&e), expected, "op {k}");
        drop(e);
        let again = open_first(&crashed.crash(k + 1)).unwrap();
        assert_eq!(&state(&again), expected, "op {k}: second recovery");
        assert!(!again.recovery_report().checkpointed, "op {k}: idempotent");
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Recovery from components
// ---------------------------------------------------------------------------------------------

struct Case {
    name: &'static str,
    builder: FixtureBuilder,
    visible: u64,
    replayed: usize,
    torn: bool,
}

fn matrix() -> Vec<Case> {
    let b = || FixtureBuilder::new(history());
    vec![
        Case {
            name: "system ahead of every table",
            builder: b().system_at(12).table_at(t(0), 6).table_at(t(1), 9),
            visible: 18,
            replayed: 12,
            torn: false,
        },
        Case {
            name: "two tables at different points",
            builder: b().system_at(10).table_at(t(0), 3).table_at(t(1), 8),
            visible: 18,
            replayed: 15,
            torn: false,
        },
        Case {
            name: "table created after the manifest",
            builder: b().system_at(10).records_per_segment(3),
            visible: 18,
            replayed: 8,
            torn: false,
        },
        Case {
            name: "idle carried table",
            builder: b().system_at(16).table_carried(t(2), 14, 16),
            visible: 18,
            replayed: 2,
            torn: false,
        },
        Case {
            name: "table ahead of the system",
            builder: b().system_at(9).table_at(t(1), 15),
            visible: 18,
            replayed: 9,
            torn: false,
        },
        Case {
            name: "torn tail",
            builder: b().system_at(10).torn_tail(5),
            visible: 17,
            replayed: 7,
            torn: true,
        },
        Case {
            name: "system ahead, WAL ending at the system point",
            builder: b().system_at(18).table_at(t(0), 12).table_at(t(1), 15),
            visible: 18,
            replayed: 6,
            torn: false,
        },
        Case {
            name: "empty tail",
            builder: b().system_at(18),
            visible: 18,
            replayed: 0,
            torn: false,
        },
    ]
}

/// Exit criterion 3 through the engine: the authorities opened from components at every mix of
/// points and replayed into recover the model state; the re-persist leaves every component at
/// `visible_ts` (only the needed files remain); reads, commits and a checkpoint work afterwards;
/// a second open writes nothing.
#[test]
fn engine_recovery_matrix_matches_the_model() {
    let records = history();
    for case in matrix() {
        let vfs = fixture(&case.builder, 1);
        let e = open(&vfs).unwrap();
        let expected = model(&records, case.visible);
        assert_eq!(state(&e), expected, "{}", case.name);
        assert_eq!(e.visible_ts().get(), case.visible, "{}", case.name);
        let r = e.recovery_report().clone();
        assert_eq!(r.replayed, case.replayed, "{}", case.name);
        assert_eq!(r.torn_tail, case.torn, "{}", case.name);
        assert_eq!(
            r.checkpointed,
            case.replayed > 0 || case.torn,
            "{}",
            case.name
        );
        assert!(!r.upgraded && r.truncated.is_none(), "{}", case.name);
        // Every component at `visible_ts`; the directory holds exactly what it names.
        let m = e.current_manifest();
        assert_eq!(m.min_replay_from().get(), case.visible, "{}", case.name);
        if r.checkpointed {
            let mut left: Vec<String> = m.files().map(|(k, f)| file_name(f.id, k)).collect();
            left.push(manifest_name(m.n));
            left.push(segment_name(Timestamp::new(case.visible + 1)));
            left.sort();
            assert_eq!(vfs.list().unwrap(), left, "{}: exact directory", case.name);
        }
        // Representations are rebuilt; the engine accepts commits and checkpoints.
        let mut tx = e.begin();
        let id = tx.insert(t(0), Row::new(vec![Value::Int64(1_000), Value::Int64(1)]));
        id.unwrap();
        tx.commit().unwrap();
        e.checkpoint().unwrap();
        let after = state(&e);
        drop(e);
        assert_eq!(
            manifest_state(&shared(&vfs)).unwrap().1,
            after,
            "{}",
            case.name
        );
        let again = open(&vfs).unwrap();
        assert_eq!(state(&again), after, "{}", case.name);
        assert!(!again.recovery_report().checkpointed, "{}", case.name);
    }
}

/// The matrix with a crash at every operation of the engine's recovery (a subset of cases: the
/// carried table, a table created after the manifest, the torn tail).
#[test]
fn engine_recovery_crash_at_every_operation() {
    let records = history();
    for case in matrix().into_iter().filter(|c| {
        [
            "idle carried table",
            "table created after the manifest",
            "torn tail",
        ]
        .contains(&c.name)
    }) {
        let expected = model(&records, case.visible);
        crash_every_operation(|| fixture(&case.builder, 3), open, &expected);
    }
}

// ---------------------------------------------------------------------------------------------
// Replay validation through the authorities
// ---------------------------------------------------------------------------------------------

fn bad_fixture(records: &[Record]) -> SimVfs {
    fixture(&FixtureBuilder::new(records.to_vec()).system_at(18), 1)
}

/// Exit criterion 4 through the engine: row-level violations read from the authorities at
/// `ts − 1` fail naming the record, table, `RowId`, key and rule, with `DurableState::validate`'s
/// verdict; the same record is skipped for a table whose component is above it.
#[test]
fn engine_replay_validates_against_the_authorities() {
    let cases = [
        (
            del(0, 99),
            "RowId(0:99), key unknown: delete of a missing row",
        ),
        (
            put(0, 0, 77, 0),
            "key Int64(77): primary key changed (was Int64(0))",
        ),
        (
            put(0, 50, 2, 0),
            "RowId(0:50), key Int64(2): duplicate primary key",
        ),
    ];
    for (bad, expected) in cases {
        let records = with_record_19(vec![bad]);
        let reason = wal_corrupted(open(&bad_fixture(&records)));
        assert!(reason.contains("commit record at commit_ts 19"), "{reason}");
        assert!(reason.contains(expected), "{reason:?} lacks {expected:?}");
        let rule = model(&records, 18).validate(&records[18]).unwrap_err();
        assert!(reason.ends_with(&rule), "{reason:?} vs {rule:?}");

        // Table 0's component is above 19: the record is skipped.
        let valid = with_record_19(vec![put(0, 0, 0, 1)]);
        let vfs = fixture(
            &FixtureBuilder::new(valid.clone())
                .system_at(18)
                .table_at(t(0), 19)
                .wal_through(18),
            1,
        );
        write_wal(&vfs, &records[18..], 4, SEGMENT_FORMAT, 0).unwrap();
        let e = open(&vfs).unwrap();
        assert_eq!(state(&e), model(&valid, 19), "{expected}: skipped");
    }
}

/// Review 13a-3 through the engine: a delete frees a key for an insert in the same record; two
/// inserts of one new key fail naming the second; a skipped table's mutation in the same record.
#[test]
fn engine_replay_uses_the_records_context() {
    let records = with_record_19(vec![del(0, 0), put(0, 60, 0, 1)]);
    let e = open(&bad_fixture(&records)).unwrap();
    assert_eq!(state(&e), model(&records, 19));
    drop(e);

    let records = with_record_19(vec![put(0, 60, 100, 0), put(0, 61, 100, 0)]);
    let rule = model(&records, 18).validate(&records[18]).unwrap_err();
    let reason = wal_corrupted(open(&bad_fixture(&records)));
    assert!(
        reason.contains("RowId(0:61)") && reason.ends_with(&rule),
        "{reason}"
    );

    let records = with_record_19(vec![del(0, 0), put(0, 60, 0, 1), put(1, 9, 9, 0)]);
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(18)
            .table_at(t(1), 19)
            .wal_through(18),
        1,
    );
    write_wal(&vfs, &records[18..], 4, SEGMENT_FORMAT, 0).unwrap();
    assert_eq!(state(&open(&vfs).unwrap()), model(&records, 19));
}

/// The storage kind rules at replay: a table of the columnar test authority (insert-only)
/// opens from its component and replays inserts; an update of it in the WAL violates a
/// row-level rule (`Fail`: `WalCorrupted`; the reference authority accepts the same record).
#[test]
fn insert_only_tables_reject_replayed_updates() {
    let columnar = |policy| config(policy, &["t0"]);
    let builder = FixtureBuilder::new(history())
        .system_at(12)
        .table_at(t(0), 6);
    // Record 8 updates t0 row 0 and record 10 deletes a t0 row; both are above t0's point 6.
    let vfs = fixture(&builder, 1);
    let reason = match Engine::open(shared(&vfs), columnar(InvalidRecordPolicy::Fail)) {
        Err(Error::WalCorrupted { reason, .. }) => reason,
        other => panic!(
            "expected WalCorrupted, got {:?}",
            other.map(|e| e.visible_ts())
        ),
    };
    assert!(
        reason.contains("commit record at commit_ts 8")
            && reason.contains("update or delete of a row of an insert-only table"),
        "{reason}"
    );
    // Inserts only: the columnar table opens from its component and replays.
    let mut records = history();
    records.truncate(6); // t0, t1 and inserts only
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(4)
            .table_at(t(0), 2),
        1,
    );
    let e = Engine::open(shared(&vfs), columnar(InvalidRecordPolicy::Fail)).unwrap();
    assert_eq!(state(&e), model(&records, 6));
}

// ---------------------------------------------------------------------------------------------
// The operator option through the engine
// ---------------------------------------------------------------------------------------------

fn stop_records() -> Vec<Record> {
    let mut records = with_record_19(vec![del(0, 99)]);
    records.push(commit(20, 5, vec![put(0, 70, 70, 0)]));
    records.push(commit(21, 5, vec![put(0, 71, 71, 0)]));
    records
}

fn stop_fixture() -> SimVfs {
    fixture(
        &FixtureBuilder::new(stop_records())
            .system_at(16)
            .table_at(t(0), 12)
            .records_per_segment(2),
        5,
    )
}

/// Exit criterion 5 through the engine: `EngineConfig::durable.invalid_record = StopBefore`
/// recovers the state at `ts − 1`, reports the exact loss in `Engine::recovery_report`,
/// re-persists (the lagging table included) and quarantines; a reopen with `Fail` opens the
/// truncated state and lists the loss.
#[test]
fn stop_before_through_the_engine() {
    assert_eq!(
        EngineConfig::default().durable.invalid_record,
        InvalidRecordPolicy::Fail
    );
    let records = stop_records();
    let vfs = stop_fixture();
    assert!(wal_corrupted(open(&vfs)).contains("delete of a missing row"));
    let e = open_stop(&vfs).unwrap();
    assert_eq!(state(&e), model(&records, 18));
    let r = e.recovery_report().clone();
    assert_eq!(
        r.truncated,
        Some(Truncation {
            first_lost: Timestamp::new(19),
            last_lost: Timestamp::new(21),
            records_lost: 3,
            record: records[18].describe(),
            rule: "table 0 \"t0\", RowId(0:99), key unknown: delete of a missing row".to_owned(),
        })
    );
    assert!(r.checkpointed);
    let first = Timestamp::new(19);
    assert_eq!(
        r.lost_files,
        vec![
            report_name(first, 0, "done"),
            lost_segment_name(first, Timestamp::new(19), 0),
            lost_segment_name(first, Timestamp::new(21), 0),
        ]
    );
    // The engine continues at 19.
    let mut tx = e.begin();
    tx.insert(t(1), Row::new(vec![Value::Int64(50), Value::Int64(0)]))
        .unwrap();
    assert_eq!(tx.commit().unwrap(), Some(Timestamp::new(19)));
    let after = state(&e);
    drop(e);
    let e = open(&vfs).unwrap();
    assert_eq!(state(&e), after);
    assert_eq!(e.recovery_report().truncated, None);
}

/// A crash at every operation of the stop-before engine recovery: reopening with `StopBefore`
/// yields the same truncated state.
#[test]
fn stop_before_crash_at_every_operation_through_the_engine() {
    let expected = model(&stop_records(), 18);
    crash_every_operation(stop_fixture, open_stop, &expected);
}

// ---------------------------------------------------------------------------------------------
// Mixed old and new databases
// ---------------------------------------------------------------------------------------------

/// A P0 database: a format 1 manifest naming a P0 checkpoint at 8, WAL format 1 then 2.
fn p0_fixture(seed: u64) -> SimVfs {
    let records = history();
    let vfs = SimVfs::new(seed);
    let empty = write_p0_checkpoint(&vfs, 1, &DurableState::default()).unwrap();
    write_manifest_v1(&vfs, &empty).unwrap();
    let m = write_p0_checkpoint(&vfs, 2, &model(&records, 8)).unwrap();
    write_manifest_v1(&vfs, &m).unwrap();
    write_wal(&vfs, &records[..12], 3, FORMAT_1, 0).unwrap();
    write_wal(&vfs, &records[12..], 3, SEGMENT_FORMAT, 0).unwrap();
    vfs
}

/// Exit criterion 6 through the engine, and a mixed database: a P0 database opens with the
/// model state (the upgraded tables' rows from the P0 checkpoint, the rest replayed), is
/// re-persisted in format 2 by one manifest with every table written, its P0 files are gone;
/// then tables created by the new engine (one on the columnar test authority) live beside the
/// upgraded ones, an idle upgraded table is carried forward, and a reopen equals the engine.
#[test]
fn p0_database_upgrades_and_mixes_with_new_tables() {
    let records = history();
    let vfs = p0_fixture(1);
    let e = open(&vfs).unwrap();
    assert_eq!(state(&e), model(&records, 18));
    let r = e.recovery_report().clone();
    assert!(r.upgraded && r.checkpointed);
    assert_eq!(r.replayed, 10);
    let m = e.current_manifest();
    assert_eq!(m.n, 3, "exactly one manifest written by the upgrade");
    assert!(
        m.tables
            .values()
            .all(|c| c.replay_from() == Timestamp::new(18))
    );
    let names = vfs.list().unwrap();
    assert!(
        !names.iter().any(|n| n.starts_with("checkpoint-")),
        "{names:?}"
    );
    assert_eq!(manifest_numbers(&vfs), vec![3]);
    drop(e);

    let cfg = || config(InvalidRecordPolicy::Fail, &["c"]);
    let e = Engine::open(shared(&vfs), cfg()).unwrap();
    let input = |name: &str| TableDefInput {
        name: name.to_owned(),
        columns: def(0).columns,
        primary_key: ColumnId::ZERO,
    };
    let (c, _) = e.create_table(input("c")).unwrap();
    let (n, _) = e.create_table(input("n")).unwrap();
    let mut tx = e.begin();
    for k in 0..5 {
        tx.insert(c, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
        tx.insert(n, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
    }
    tx.insert(t(1), Row::new(vec![Value::Int64(90), Value::Int64(0)]))
        .unwrap();
    tx.commit().unwrap();
    let idle = e.current_manifest().tables[&t(2)].clone();
    e.checkpoint().unwrap();
    let m = e.current_manifest();
    assert_eq!(
        m.tables[&t(2)].files().next(),
        idle.files().next(),
        "the idle upgraded table is carried forward"
    );
    // A tail after the checkpoint (both kinds of authority), then a crash and a reopen.
    let mut tx = e.begin();
    tx.insert(c, Row::new(vec![Value::Int64(9), Value::Int64(9)]))
        .unwrap();
    tx.insert(t(0), Row::new(vec![Value::Int64(90), Value::Int64(0)]))
        .unwrap();
    tx.commit().unwrap();
    let expected = state(&e);
    drop(e);
    let crashed = vfs.crash(7);
    let e = Engine::open(shared(&crashed), cfg()).unwrap();
    assert_eq!(state(&e), expected);
    assert_eq!(e.recovery_report().replayed, 1);
}

/// A crash at every operation of the engine's upgrading recovery reopens to the model state.
#[test]
fn upgrade_crash_at_every_operation_through_the_engine() {
    let expected = model(&history(), 18);
    crash_every_operation(|| p0_fixture(9), open, &expected);
    // The crashed directories are format 1 or the re-persist's format 2 manifest.
    let vfs = p0_fixture(9);
    vfs.halt_after(3);
    let _ = open(&vfs);
    let crashed = vfs.crash(3);
    let m = newest_valid_manifest(&crashed, &crashed.list().unwrap())
        .unwrap()
        .unwrap();
    assert!(matches!(m, AnyManifest::V1(_)));
}

// ---------------------------------------------------------------------------------------------
// Reopen equivalence against the model
// ---------------------------------------------------------------------------------------------

/// A random workload on two reference tables and one columnar table with checkpoints at random
/// points and crashes after random commits: every reopen recovers exactly the shadow
/// validator's state (every acknowledged commit present: each commit is synced), and the
/// recovered engine continues the workload.
#[test]
fn reopen_equals_the_model_across_checkpoints_and_crashes() {
    for seed in 0..4u64 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let cfg = || config(InvalidRecordPolicy::Fail, &["c"]);
        let mut vfs = SimVfs::new(seed);
        let e = Engine::create(shared(&vfs), cfg()).unwrap();
        let input = |name: &str| TableDefInput {
            name: name.to_owned(),
            columns: def(0).columns,
            primary_key: ColumnId::ZERO,
        };
        for name in ["a", "b", "c"] {
            e.create_table(input(name)).unwrap();
        }
        let mut e = Some(e);
        let mut next_key = 0i64;
        for round in 0..6 {
            let engine = e.take().unwrap();
            let mut validator = ShadowValidator::attach(&engine).unwrap();
            for _ in 0..rng.random_range(5..20) {
                let mut tx = engine.begin();
                for _ in 0..rng.random_range(1..4) {
                    let table = t(rng.random_range(0..3));
                    let rows = engine.latest_versions(table);
                    let existing = (!rows.is_empty() && rng.random_bool(0.5))
                        .then(|| rows[rng.random_range(0..rows.len())].clone());
                    match existing {
                        Some((id, _, row)) if table != t(2) => {
                            if rng.random_bool(0.5) {
                                let k = row.values()[0].clone();
                                let v = Value::Int64(rng.random_range(0..100));
                                let _ = tx.update(table, id, Row::new(vec![k, v]));
                            } else {
                                let _ = tx.delete(table, id);
                            }
                        }
                        _ => {
                            next_key += 1;
                            let row = Row::new(vec![Value::Int64(next_key), Value::Int64(0)]);
                            let _ = tx.insert(table, row);
                        }
                    }
                }
                let _ = tx.commit();
                if rng.random_bool(0.15) {
                    engine.checkpoint().unwrap();
                }
            }
            validator.drain();
            let expected = validator.state().clone();
            assert!(validator.records() > 0, "the workload committed");
            drop(validator);
            drop(engine);
            vfs = vfs.crash(seed * 100 + round);
            let reopened = Engine::open(shared(&vfs), cfg()).unwrap();
            assert_eq!(state(&reopened), expected, "seed {seed}, round {round}");
            e = Some(reopened);
        }
    }
}
