//! Phase 13a item 5b: engine recovery v2 (exit criteria 3–6 through the engine). The authorities
//! are opened from the manifest's components and the WAL is replayed into them: the recovery
//! matrix on `FixtureBuilder` fixtures (components at different points, a table created after the
//! manifest, a carried table, torn and empty tails) recovers to the model, with a crash at every
//! operation of the recovery; replay validation reads the authorities at `ts − 1` (row-level
//! rules, commit context, skipped tables, the insert-only rule of the columnar test authority);
//! `StopBefore` through `EngineConfig`; the format check (Phase 29a: a manifest, segment or
//! payload of another format, and manifest-less directories that hold data, refused by `open`
//! and `create` with nothing changed); reopen equivalence against a shadow model of a random
//! workload with checkpoints and crashes.
//!
//! Item 6 (the crash and upgrade campaign): every matrix case crashed at every operation of
//! its recovery, the `StopBefore` recovery crashed at every operation under both policies, a
//! lease-extending checkpoint crashed at every operation (the P0 upgrade cases were removed with
//! the upgrade in Phase 19); after each, the next recovery that
//! writes a manifest leaves exactly the needed files (exit criterion 7) and its components
//! decode to the engine's state (content equality).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, FormatKind, IndexDef, IndexId, Row,
    RowId, TableDef, TableDefInput, TableId, TableStorage, Timestamp, TxnId, Value,
};
use rizzdb_log::checkpoint::{manifest_name, newest_valid_manifest};
use rizzdb_log::files::{file_name, parse_file_name};
use rizzdb_log::recovery::{lost_segment_name, report_name};
use rizzdb_log::testing::{FixtureBuilder, manifest_state, model_at, write_wal};
use rizzdb_log::wal::{HEADER_LEN, SegmentHeader, segment_name};
use rizzdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableConfig, DurableState, MutationOp, Record,
    RowMutation, SimVfs, Vfs,
};
use rizzdb_txn::testing::ShadowValidator;
use rizzdb_txn::{Engine, EngineConfig, InvalidRecordPolicy, TestHooks, Truncation};

// ---------------------------------------------------------------------------------------------
// Record lists (as `rizzdb-log`'s recovery tests)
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
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    }
}

fn t(id: u32) -> TableId {
    TableId::new(id)
}

fn rid(seq: u64) -> RowId {
    RowId::new(seq)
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

/// 18 records: t0 at 1, t1 at 4, an index on t0 at 7, an index on t1 at 11, t2 at 13 (Phase
/// 25b: the second index in place of the projection on t1).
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
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
                },
            }),
        ),
        commit(8, 3, vec![put(0, 0, 0, 9)]),
        commit(9, 3, vec![put(1, 2, 2, 0)]),
        commit(10, 3, vec![del(0, 1)]),
        catalog(
            11,
            4,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(1),
                name: "i1".to_owned(),
                table: t(1),
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
                },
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
        durable: DurableConfig {
            segment_size: 512,
            invalid_record: policy,
            ..DurableConfig::default()
        },
        test: TestHooks {
            work_batch: 2,
            columnar_tables: columnar.iter().map(|s| (*s).to_owned()).collect(),
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn open(vfs: &SimVfs) -> Result<Engine, Error> {
    Engine::open(shared(vfs), config(InvalidRecordPolicy::Fail, &[]))
}

/// [`open`] with `RowStorage::Reference` (tests counting manifests and versions of the
/// reference authority; Phase 13b item 7).
fn open_reference(vfs: &SimVfs) -> Result<Engine, Error> {
    Engine::open(
        shared(vfs),
        reference(config(InvalidRecordPolicy::Fail, &[])),
    )
}

fn reference(config: EngineConfig) -> EngineConfig {
    EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        ..config
    }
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

fn wal_corrupted(result: Result<Engine, Error>) -> String {
    match result {
        Err(Error::WalCorrupted { reason, .. }) => reason,
        Err(e) => panic!("expected WalCorrupted, got {e:?}"),
        Ok(e) => panic!("expected WalCorrupted, opened at {}", e.visible_ts()),
    }
}

/// Crashes the first engine recovery of `make()` at every operation and checks that the crashed
/// directory recovers to `expected` and that a second recovery writes nothing; `check` runs on
/// both of those engines (the derived matrix: loaded representations, code review of item 6,
/// M2).
fn crash_every_operation(
    make: impl Fn() -> SimVfs,
    open_first: impl Fn(&SimVfs) -> Result<Engine, Error>,
    expected: &DurableState,
    check: impl Fn(&Engine, &str),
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
        check(&e, &format!("op {k}"));
        drop(e);
        let crashed = crashed.crash(k + 1);
        let again = open_first(&crashed).unwrap();
        assert_eq!(&state(&again), expected, "op {k}: second recovery");
        assert!(!again.recovery_report().checkpointed, "op {k}: idempotent");
        check(&again, &format!("op {k}: second recovery"));
        settle(&crashed, again, &open_first, &format!("op {k}"));
    }
    total
}

/// Exit criterion 7 after a crashed recovery: one more commit, then a recovery that writes a
/// manifest (Implementation notes, item 4, note 8: orphans are deleted by a recovery that
/// writes one) leaves exactly the files its manifest references, that manifest and the fresh
/// WAL segment (and the listed-only `lost-*` files of a truncation); its components decode to
/// the engine's state (content equality).
fn settle(vfs: &SimVfs, e: Engine, reopen: &impl Fn(&SimVfs) -> Result<Engine, Error>, what: &str) {
    let mut tx = e.begin();
    tx.insert(t(0), Row::new(vec![Value::Int64(10_000), Value::Int64(1)]))
        .unwrap();
    tx.commit().unwrap();
    let expected = state(&e);
    drop(e);
    let e = reopen(vfs).unwrap();
    assert_eq!(state(&e), expected, "{what}: settled");
    let r = e.recovery_report().clone();
    assert!(r.checkpointed && r.orphans_kept.is_empty(), "{what}: {r:?}");
    assert_exact_directory(vfs, &e, what);
    assert_eq!(manifest_state(&shared(vfs)).unwrap().1, expected, "{what}");
}

/// The directory holds exactly what the engine's current manifest needs: its files, the
/// manifest itself and the WAL segment after `visible_ts` (every component is at
/// `visible_ts` after a re-persist), plus `lost-*` files (listed, never deleted).
fn assert_exact_directory(vfs: &SimVfs, e: &Engine, what: &str) {
    let m = e.current_manifest();
    assert_eq!(m.min_replay_from(), e.visible_ts(), "{what}");
    let names = vfs.list().unwrap();
    let mut left: Vec<String> = m.files().map(|(k, f)| file_name(f.id, k)).collect();
    left.push(manifest_name(m.n));
    left.push(segment_name(e.visible_ts().next()));
    left.extend(names.iter().filter(|n| n.starts_with("lost-")).cloned());
    left.sort();
    assert_eq!(names, left, "{what}: exact directory");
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
    /// `RecoveryReport::min_replay_from` and `components` (system and table entries).
    min_replay_from: u64,
    components: usize,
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
            min_replay_from: 6,
            components: 3,
        },
        Case {
            name: "two tables at different points",
            builder: b().system_at(10).table_at(t(0), 3).table_at(t(1), 8),
            visible: 18,
            replayed: 15,
            torn: false,
            min_replay_from: 3,
            components: 3,
        },
        Case {
            name: "table created after the manifest",
            builder: b().system_at(10).records_per_segment(3),
            visible: 18,
            replayed: 8,
            torn: false,
            min_replay_from: 10,
            components: 3,
        },
        Case {
            name: "idle carried table",
            builder: b().system_at(16).table_carried(t(2), 14, 16),
            visible: 18,
            replayed: 2,
            torn: false,
            min_replay_from: 16,
            components: 4,
        },
        Case {
            name: "table ahead of the system",
            builder: b().system_at(9).table_at(t(1), 15),
            visible: 18,
            replayed: 9,
            torn: false,
            min_replay_from: 9,
            components: 3,
        },
        Case {
            name: "torn tail",
            builder: b().system_at(10).torn_tail(5),
            visible: 17,
            replayed: 7,
            torn: true,
            min_replay_from: 10,
            components: 3,
        },
        Case {
            name: "system ahead, WAL ending at the system point",
            builder: b().system_at(18).table_at(t(0), 12).table_at(t(1), 15),
            visible: 18,
            replayed: 6,
            torn: false,
            min_replay_from: 12,
            components: 4,
        },
        Case {
            name: "empty tail",
            builder: b().system_at(18),
            visible: 18,
            replayed: 0,
            torn: false,
            min_replay_from: 18,
            components: 4,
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
        assert!(r.truncated.is_none(), "{}", case.name);
        assert_eq!(
            (r.min_replay_from.get(), r.components),
            (case.min_replay_from, case.components),
            "{}",
            case.name
        );
        assert!(
            r.newer_files.is_empty() && r.orphans_kept.is_empty(),
            "{r:?}"
        );
        // Every component at `visible_ts`; the directory holds exactly what it names.
        let m = e.current_manifest();
        assert_eq!(m.min_replay_from().get(), case.visible, "{}", case.name);
        if r.checkpointed {
            assert_exact_directory(&vfs, &e, case.name);
            assert_eq!(
                manifest_state(&shared(&vfs)).unwrap().1,
                expected,
                "{}",
                case.name
            );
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

/// The whole matrix with a crash at every operation of the engine's recovery (pre-replay
/// lease, re-persist, finish): the crashed directory recovers to the model, a second recovery
/// writes nothing, and the next recovery that writes a manifest leaves exactly the needed
/// files (exit criteria 3 and 7).
#[test]
fn engine_recovery_crash_at_every_operation() {
    let records = history();
    let mut ops = 0;
    for case in matrix() {
        let expected = model(&records, case.visible);
        ops += crash_every_operation(|| fixture(&case.builder, 3), open, &expected, |_, _| {});
    }
    eprintln!("{ops} crash points over {} cases", matrix().len());
}

/// A two-table database closed after a checkpoint: a reopen replays nothing and writes no
/// manifest, so its checkpointer's first id is the chosen `next_file_id` and the first
/// checkpoint after it extends the lease (one manifest) before writing any file.
fn lease_fixture() -> SimVfs {
    let vfs = SimVfs::new(11);
    let e = Engine::create(
        shared(&vfs),
        reference(config(InvalidRecordPolicy::Fail, &[])),
    )
    .unwrap();
    let input = |name: &str| TableDefInput {
        name: name.to_owned(),
        columns: def(0).columns,
        primary_key: vec![ColumnId::ZERO],
    };
    let (a, _) = e.create_table(input("a")).unwrap();
    let (b, _) = e.create_table(input("b")).unwrap();
    let mut tx = e.begin();
    for k in 0..6 {
        tx.insert(a, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
        tx.insert(b, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    drop(e);
    vfs
}

/// Exit criterion 7 (lease extension at runtime): a checkpoint whose first allocation extends
/// the id lease, crashed at every operation (extension manifest, table and system files,
/// install, cleanup). No id-named file has an id at or above the newest valid manifest's
/// `next_file_id` (no file of an unleased id exists); recovery yields every acknowledged
/// commit; the next recovery that writes a manifest leaves exactly the needed files.
#[test]
fn a_lease_extending_checkpoint_crashed_at_every_operation() {
    let reopen = |vfs: &SimVfs| {
        let e = open_reference(vfs).unwrap();
        assert!(
            !e.recovery_report().checkpointed,
            "a clean reopen writes nothing"
        );
        let mut tx = e.begin();
        tx.insert(t(0), Row::new(vec![Value::Int64(50), Value::Int64(0)]))
            .unwrap();
        tx.commit().unwrap();
        let expected = state(&e);
        (e, expected)
    };
    let vfs = lease_fixture();
    let (e, _) = reopen(&vfs);
    let start = vfs.ops();
    e.checkpoint().unwrap();
    let total = vfs.ops() - start;
    assert_eq!(e.checkpoint_stats().lease_extensions, 1);
    assert_eq!(
        e.checkpoint_stats().installs,
        2,
        "the extension and the checkpoint"
    );
    drop(e);
    let mut failures = 0;
    for k in 0..total {
        let vfs = lease_fixture();
        let (e, expected) = reopen(&vfs);
        vfs.halt_after(k);
        // Fails, unless the halt lands in the cleanup after the install (errors ignored).
        let failed = e.checkpoint().is_err();
        failures += usize::from(failed);
        drop(e);
        let crashed = vfs.crash(k);
        let names = crashed.list().unwrap();
        let m = newest_valid_manifest(&crashed, &names).unwrap().unwrap();
        for (id, _) in names.iter().filter_map(|n| parse_file_name(n)) {
            assert!(
                id < m.next_file_id,
                "op {k}: {id:?} beyond the durable lease"
            );
        }
        let e = open_reference(&crashed).unwrap();
        assert_eq!(state(&e), expected, "op {k}");
        settle(&crashed, e, &open, &format!("op {k}"));
    }
    eprintln!("{total} crash points of a lease-extending checkpoint, {failures} failed it");
    assert!(failures > 10);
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
            "RowId(99), key unknown: delete of a missing row",
        ),
        (
            put(0, 0, 77, 0),
            "key Int64(77): primary key changed (was 0)",
        ),
        (
            put(0, 50, 2, 0),
            "RowId(50), key Int64(2): duplicate primary key",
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
        write_wal(&vfs, &records[18..], 4, 0).unwrap();
        let e = open(&vfs).unwrap();
        assert_eq!(state(&e), model(&valid, 19), "{expected}: skipped");
    }
}

/// Phase 22 items 8a–8b1: a replayed patch of a live row resolves to the after-image the log's
/// state computes, and the engine applies it (the table's storage and its index); a patch of a
/// missing row or of another version is a row-level violation with the state's verdict.
#[test]
fn engine_replay_applies_patches() {
    let patch = |base_ts| RowMutation {
        table: t(0),
        row_id: rid(0),
        op: MutationOp::Patch {
            base_ts: Timestamp::new(base_ts),
            slots: vec![(ColumnId::new(1), Value::Int64(5))],
        },
    };
    let (base, row) = model(&history(), 18).tables[&t(0)].rows[&rid(0)].clone();
    let records = with_record_19(vec![patch(base.get())]);
    let mut m = model(&records, 18);
    m.validate_and_apply(&records[18]).unwrap();
    assert_eq!(
        m.tables[&t(0)].rows[&rid(0)].1,
        Row::new(vec![row.values()[0].clone(), Value::Int64(5)])
    );
    let e = open(&bad_fixture(&records)).unwrap();
    assert_eq!(state(&e), model(&records, 19));
    drop(e);
    for (bad, expected) in [
        (patch(base.get() - 1), "patch of another version"),
        (
            RowMutation {
                row_id: rid(99),
                ..patch(base.get())
            },
            "patch of a missing row",
        ),
    ] {
        let records = with_record_19(vec![bad]);
        let reason = wal_corrupted(open(&bad_fixture(&records)));
        let rule = model(&records, 18).validate(&records[18]).unwrap_err();
        assert!(
            reason.contains(expected) && reason.ends_with(&rule),
            "{reason}"
        );
    }
}

/// Review of items 8–9 (gap b): on LSM and column-primary tables (created by the WAL, every
/// record replayed), a patch whose `base_ts` names another version and a patch of a missing
/// row are row-level violations: `Fail` gives `WalCorrupted` with the log state's rule,
/// `StopBefore` stops before the record and loses exactly it; a valid patch replays.
#[test]
fn lsm_replay_checks_patch_bases_under_both_policies() {
    for storage in [TableStorage::Lsm, TableStorage::Column] {
        let lsm = TableDef { storage, ..def(0) };
        let base = vec![
            catalog(1, 1, CatalogChange::CreateTable(lsm)),
            commit(2, 1, vec![put(0, 0, 0, 0), put(0, 1, 1, 0)]),
            commit(3, 1, vec![put(0, 0, 0, 5)]),
        ];
        let patch = |seq, base_ts| RowMutation {
            table: t(0),
            row_id: rid(seq),
            op: MutationOp::Patch {
                base_ts: Timestamp::new(base_ts),
                slots: vec![(ColumnId::new(1), Value::Int64(9))],
            },
        };
        let config = |policy| EngineConfig {
            row_storage: if storage == TableStorage::Lsm {
                rizzdb_txn::RowStorage::Lsm
            } else {
                rizzdb_txn::RowStorage::Column
            },
            ..config(policy, &[])
        };
        let with = |m: RowMutation| {
            let mut records = base.clone();
            records.push(commit(4, 1, vec![m]));
            records
        };
        // Valid: row 0's live version is at 3, row 1's at 2.
        let records = with(patch(0, 3));
        let vfs = fixture(&FixtureBuilder::new(records.clone()), 1);
        let e = Engine::open(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap();
        assert_eq!(state(&e), model(&records, 4), "{storage:?}");
        drop(e);
        for (bad, expected) in [
            (
                patch(0, 2),
                "patch of another version (base_ts 2, live version at 3)",
            ),
            (patch(7, 2), "patch of a missing row"),
        ] {
            let records = with(bad);
            let rule = model(&records, 3).validate(&records[3]).unwrap_err();
            assert!(rule.ends_with(expected), "{rule}");
            let vfs = fixture(&FixtureBuilder::new(records.clone()), 1);
            let reason = wal_corrupted(Engine::open(
                shared(&vfs),
                config(InvalidRecordPolicy::Fail),
            ));
            assert!(reason.ends_with(&rule), "{storage:?}: {reason}");
            let vfs = fixture(&FixtureBuilder::new(records.clone()), 1);
            let e = Engine::open(shared(&vfs), config(InvalidRecordPolicy::StopBefore)).unwrap();
            assert_eq!(state(&e), model(&records, 3), "{storage:?}: {expected}");
            let truncated = e.recovery_report().truncated.clone().unwrap();
            assert_eq!(truncated.first_lost, Timestamp::new(4));
            assert_eq!(truncated.rule, rule);
        }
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
        reason.contains("RowId(61)") && reason.ends_with(&rule),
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
    write_wal(&vfs, &records[18..], 4, 0).unwrap();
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

/// Code review of item 5b (finding 3): `StopBefore` stopping at an insert-only violation (the
/// engine's storage-kind rule, which `MirroredDurable` and the model do not have): record 8
/// updates a row of the columnar test authority's table, so recovery stops before it with the
/// exact loss.
#[test]
fn stop_before_at_an_insert_only_violation() {
    let records = history();
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(6)
            .table_at(t(0), 6)
            .records_per_segment(3),
        2,
    );
    let e = Engine::open(
        shared(&vfs),
        config(InvalidRecordPolicy::StopBefore, &["t0"]),
    )
    .unwrap();
    assert_eq!(state(&e), model(&records, 7));
    assert_eq!(
        e.recovery_report().truncated,
        Some(Truncation {
            first_lost: Timestamp::new(8),
            last_lost: Timestamp::new(18),
            records_lost: 11,
            record: "commit record at commit_ts 8 (txn 108, 1 mutations)".to_owned(),
            rule: "table 0 \"t0\", RowId(0), key Int64(0): update or delete of a row of an \
                   insert-only table"
                .to_owned(),
        })
    );
    assert_eq!(
        records[7].describe(),
        e.recovery_report().truncated.clone().unwrap().record
    );
    drop(e);
    let e = Engine::open(shared(&vfs), config(InvalidRecordPolicy::Fail, &["t0"])).unwrap();
    assert_eq!(state(&e), model(&records, 7));
    assert_eq!(e.recovery_report().truncated, None);
}

/// Code review of item 5b (finding 1): replay keeps no superseded version past `end_replay`:
/// after reopening an update and delete tail, every table holds one version per live row, and
/// key index, live bytes and retained bytes equal those of a checkpoint-then-reopen of the
/// same state (whose authorities were loaded from files).
#[test]
fn replay_leaves_no_superseded_versions() {
    let cfg = || reference(config(InvalidRecordPolicy::Fail, &[]));
    let vfs = SimVfs::new(21);
    let e = Engine::create(shared(&vfs), cfg()).unwrap();
    let input = TableDefInput {
        name: "a".to_owned(),
        columns: def(0).columns,
        primary_key: vec![ColumnId::ZERO],
    };
    let (a, _) = e.create_table(input).unwrap();
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..20)
        .map(|k| {
            tx.insert(a, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                .unwrap()
        })
        .collect();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    for round in 1..=3 {
        for (k, id) in ids.iter().enumerate() {
            let mut tx = e.begin();
            let k = i64::try_from(k).unwrap();
            tx.update(a, *id, Row::new(vec![Value::Int64(k), Value::Int64(round)]))
                .unwrap();
            tx.commit().unwrap();
        }
    }
    let mut tx = e.begin();
    for id in &ids[..5] {
        tx.delete(a, *id).unwrap();
    }
    tx.commit().unwrap();
    drop(e);
    let stats = |e: &Engine| {
        let r = e.retention();
        (
            e.version_count(a),
            e.key_index_len(a),
            r.live_bytes,
            r.retained_bytes,
        )
    };
    let e = open(&vfs).unwrap();
    assert!(e.recovery_report().replayed > 60);
    let replayed = stats(&e);
    assert_eq!(
        replayed.0,
        e.latest_versions(a).unwrap().len(),
        "one version per live row"
    );
    assert_eq!(replayed.0, 15);
    e.checkpoint().unwrap();
    drop(e);
    let e = open(&vfs).unwrap();
    assert!(!e.recovery_report().checkpointed);
    assert_eq!(replayed, stats(&e), "as loaded from files");
}

/// Code review of item 5b (finding 2), release-safe: replay raises an authority's sequence
/// counter above every replayed `RowId` although its component's `next_sequence` lags (t0's
/// entry at 2 has `next_sequence` 1; the tail inserts sequence 40), for both authorities.
#[test]
fn replay_raises_the_sequence_above_every_replayed_row() {
    let mut records = history();
    records.truncate(6); // t0, t1 and inserts only
    records.push(commit(7, 2, vec![put(0, 40, 40, 0)]));
    for columnar in [&[][..], &["t0"][..]] {
        let vfs = fixture(
            &FixtureBuilder::new(records.clone())
                .system_at(4)
                .table_at(t(0), 2),
            1,
        );
        let e = Engine::open(shared(&vfs), config(InvalidRecordPolicy::Fail, columnar)).unwrap();
        assert_eq!(state(&e), model(&records, 7), "{columnar:?}");
        let mut tx = e.begin();
        let id = tx
            .insert(t(0), Row::new(vec![Value::Int64(41), Value::Int64(0)]))
            .unwrap();
        tx.commit().unwrap();
        assert!(id.sequence >= 41, "{columnar:?}: {id:?}");
        drop(e);
        let e = Engine::open(shared(&vfs), config(InvalidRecordPolicy::Fail, columnar)).unwrap();
        let mut tx = e.begin();
        let next = tx
            .insert(t(0), Row::new(vec![Value::Int64(42), Value::Int64(0)]))
            .unwrap();
        tx.commit().unwrap();
        assert!(next.sequence > id.sequence, "{columnar:?}: {next:?}");
    }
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
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        }
        .durable
        .invalid_record,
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
            rule: "table 0 \"t0\", RowId(99), key unknown: delete of a missing row".to_owned(),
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

/// Exit criterion 5 through the engine: a crash at every operation of the stop-before
/// recovery (the lease, the re-persist, the side file, each newest-first rename, the
/// acknowledgement, the fresh segment, cleanup), two crash seeds each. Reopening with
/// `StopBefore` yields the same truncated state and reports the loss until it is acknowledged;
/// with `Fail` either the same `WalCorrupted` (the bad record's segment not yet moved aside) or
/// the truncated state, reported from the pending side file once that is durable; afterwards
/// the loss is acknowledged and the next recovery that writes a manifest leaves exactly the
/// needed files and the `lost-*` files.
#[test]
fn stop_before_crash_at_every_operation_through_the_engine() {
    let records = stop_records();
    let expected = model(&records, 18);
    let vfs = stop_fixture();
    let start = vfs.ops();
    let truncation = open_stop(&vfs)
        .unwrap()
        .recovery_report()
        .truncated
        .clone()
        .unwrap();
    let total = vfs.ops() - start;
    let (mut failed, mut opened, mut pending_seen) = (0, 0, 0);
    for k in 0..total {
        for seed in [k, k + 4_099] {
            let vfs = stop_fixture();
            vfs.halt_after(k);
            assert!(open_stop(&vfs).is_err(), "op {k} of {total} halts");
            let crashed = vfs.crash(seed);
            let names = crashed.list().unwrap();
            let pending = names.iter().any(|n| n.ends_with(".report"));
            let done = names.iter().any(|n| n.ends_with(".done"));
            pending_seen += usize::from(pending);
            // `Fail` on one copy of the crashed directory.
            match open(&crashed.crash(seed)) {
                Err(Error::WalCorrupted { reason, .. }) => {
                    assert!(
                        reason.contains("delete of a missing row"),
                        "op {k}: {reason}"
                    );
                    failed += 1;
                }
                Ok(e) => {
                    assert_eq!(
                        state(&e),
                        expected,
                        "op {k}: Fail opens the truncated state"
                    );
                    let reported = e.recovery_report().truncated.clone();
                    assert_eq!(reported, pending.then(|| truncation.clone()), "op {k}");
                    opened += 1;
                }
                Err(e) => panic!("op {k}: {e:?}"),
            }
            // `StopBefore` on another.
            let e = open_stop(&crashed).unwrap();
            assert_eq!(state(&e), expected, "op {k}, seed {seed}");
            let reported = e.recovery_report().truncated.clone();
            assert_eq!(reported, (!done).then(|| truncation.clone()), "op {k}");
            drop(e);
            let e = open(&crashed).unwrap();
            assert_eq!(state(&e), expected, "op {k}: settled");
            assert_eq!(e.recovery_report().truncated, None, "op {k}: acknowledged");
            settle(&crashed, e, &open, &format!("op {k}, seed {seed}"));
        }
    }
    eprintln!(
        "{total} crash points: Fail failed {failed}, opened {opened}; pending {pending_seen}"
    );
    assert!(
        failed > 0 && opened > 0 && pending_seen > 0,
        "{failed} {opened} {pending_seen}"
    );
}

// ---------------------------------------------------------------------------------------------
// Planted frames and rewritten files
// ---------------------------------------------------------------------------------------------

/// Every file of the directory with its content.
fn snapshot(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
    vfs.list()
        .unwrap()
        .into_iter()
        .map(|n| {
            let data = vfs.open(&n).unwrap().read_all().unwrap();
            (n, data)
        })
        .collect()
}

/// Puts one frame of `payload` (its first record at `ts`, the next of the log) in WAL segment
/// `ts`: after the header of the empty segment the writer opened there, or in a new segment.
/// Returns the segment's name.
fn plant_frame(vfs: &SimVfs, ts: Timestamp, payload: &[u8]) -> String {
    let name = segment_name(ts);
    if vfs.list().unwrap().contains(&name) {
        rewrite(vfs, &name, |data| {
            let header = SegmentHeader::parse(data).unwrap();
            assert!(
                data[HEADER_LEN..].iter().all(|b| *b == 0),
                "an empty segment"
            );
            data.truncate(HEADER_LEN);
            data.extend_from_slice(&header.frame(payload, Timestamp::ZERO));
        });
    } else {
        let header = SegmentHeader::new(ts, 0x25b);
        let mut data = header.encode();
        data.extend_from_slice(&header.frame(payload, Timestamp::ZERO));
        let mut f = vfs.create(&name).unwrap();
        f.append(&data).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
    }
    name
}

/// Phase 25b exit 11: a column projection's creation (change tag 1) or drop (tag 7) in payload
/// format 6, planted in a WAL segment above the checkpoint, is the WAL's corruption (a
/// CRC-valid frame that does not decode); a payload format 5 record there is
/// `UnsupportedFormat` (Phase 29a). Nothing is deleted or rewritten.
#[test]
fn a_planted_projection_change_is_corruption_and_an_older_payload_unsupported() {
    for (what, format, tag) in [
        ("payload 5", 5, None),
        ("tag 1", rizzdb_log::codec::FORMAT_VERSION, Some(1u8)),
        ("tag 7", rizzdb_log::codec::FORMAT_VERSION, Some(7u8)),
    ] {
        // `current_database`: the table at 1, four commits at 2..=5.
        let vfs = current_database(7);
        let visible = Timestamp::new(5);
        let ts = visible.next();
        let mut w = rizzdb_log::codec::Writer::new();
        w.u8(format);
        match tag {
            None => {
                // An empty commit record.
                w.u8(rizzdb_log::codec::KIND_COMMIT);
                w.u8(rizzdb_log::codec::KIND_VERSION);
                w.u64(ts.get());
                w.u64(999);
                w.u64(1);
                w.len(0);
            }
            Some(tag) => {
                w.u8(rizzdb_log::codec::KIND_CATALOG);
                w.u8(rizzdb_log::codec::KIND_VERSION);
                w.u64(ts.get());
                w.u64(2);
                w.u8(tag);
                w.u32(0);
                if tag == 1 {
                    w.str("p0");
                    w.u32(0);
                    w.len(1);
                    w.u16(1);
                }
            }
        }
        let segment = plant_frame(&vfs, ts, &w.into_bytes());
        let files = snapshot(&vfs);
        match open(&vfs) {
            // Phase 29a: a payload of another format is `UnsupportedFormat`.
            Err(e) if tag.is_none() => assert!(
                unsupported(&e, &segment, FormatKind::RecordPayload, 5),
                "{what}: {e:?}"
            ),
            Err(Error::WalCorrupted { file, reason, .. }) => {
                assert_eq!(file, segment, "{what}");
                let expected = format!("invalid catalog change tag {}", tag.unwrap());
                assert!(reason.contains(&expected), "{what}: {reason}");
            }
            Err(e) => panic!("{what}: expected WalCorrupted, got {e:?}"),
            Ok(_) => panic!("{what}: expected WalCorrupted, got an engine"),
        }
        // Nothing is deleted or rewritten (the open may extend the id lease first).
        let after = snapshot(&vfs);
        for f in &files {
            assert!(after.contains(f), "{what}: {} deleted or changed", f.0);
        }
    }
}

/// Phase 25b exit 11: a `.seg` file (a column projection's segment file before Phase 25b) in
/// the directory of a v7 database is no longer an id-named file: recovery neither reads nor
/// deletes it (not an orphan, not referenced), and the database opens and checkpoints with it
/// in place, unchanged.
#[test]
fn a_leftover_segment_file_is_left_alone() {
    let vfs = current_database(7);
    let e = open(&vfs).unwrap();
    e.checkpoint().unwrap();
    drop(e);
    let next_id = newest_valid_manifest(&vfs, &vfs.list().unwrap())
        .unwrap()
        .unwrap()
        .next_file_id
        .get();
    // Below `next_file_id`: as an `.idx` of that id would be, an orphan.
    let names = [
        format!("{:020}.seg", next_id - 1),
        format!("{:020}.seg", next_id + 5),
    ];
    for name in &names {
        let mut f = vfs.create(name).unwrap();
        f.append(b"NXSEG\0\0\x01 a projection's segment file")
            .unwrap();
        f.sync().unwrap();
        assert_eq!(parse_file_name(name), None, "{name}");
    }
    vfs.sync_dir().unwrap();
    let before: Vec<_> = snapshot(&vfs)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".seg"))
        .collect();
    for k in 100..102 {
        let e = open(&vfs).unwrap();
        assert!(
            e.recovery_report()
                .orphans_kept
                .iter()
                .all(|n| !n.ends_with(".seg"))
        );
        let mut tx = e.begin();
        tx.insert(t(0), Row::new(vec![Value::Int64(k), Value::Int64(1)]))
            .unwrap();
        tx.commit().unwrap();
        e.checkpoint().unwrap();
        drop(e);
    }
    let after: Vec<_> = snapshot(&vfs)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".seg"))
        .collect();
    assert_eq!(
        after, before,
        "the .seg files are neither deleted nor changed"
    );
}

// ---------------------------------------------------------------------------------------------
// A database whose WAL is replayed; manifest edits through the engine (Phase 26 exit 2)
// ---------------------------------------------------------------------------------------------

/// A database of this binary whose WAL must be replayed: one table, a few commits after the
/// bootstrap's manifest (no checkpoint), the engine dropped.
fn current_database(seed: u64) -> SimVfs {
    let vfs = SimVfs::new(seed);
    let e = Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])).unwrap();
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: def(0).columns,
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    for k in 0..4 {
        let mut tx = e.begin();
        tx.insert(t(0), Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
        tx.commit().unwrap();
    }
    drop(e);
    vfs
}

/// Replaces `name`'s content by `f` of it.
fn rewrite(vfs: &SimVfs, name: &str, f: impl FnOnce(&mut Vec<u8>)) {
    let mut data = vfs.open(name).unwrap().read_all().unwrap();
    f(&mut data);
    vfs.remove(name).unwrap();
    let mut file = vfs.create(name).unwrap();
    file.append(&data).unwrap();
    file.sync().unwrap();
    vfs.sync_dir().unwrap();
}

/// The newest manifest of `vfs`.
fn newest_manifest_name(vfs: &SimVfs) -> String {
    vfs.list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("MANIFEST-"))
        .max()
        .unwrap()
}

/// Phase 26 exit 2 through the engine: the edits appended to the newest manifest are part of
/// it at open (here a lease raised to 5 000, which every later manifest keeps), and a torn last
/// edit is dropped.
#[test]
fn appended_edits_are_recovered() {
    use rizzdb_log::files::FileId;
    use rizzdb_log::manifest::{EditOp, ManifestEdit};
    let vfs = current_database(7);
    let manifest = newest_manifest_name(&vfs);
    let lease = |next| ManifestEdit::new(vec![EditOp::NextFileId { next: FileId(next) }]);
    rizzdb_log::testing::append_manifest_edit(&vfs, &manifest, 1, &lease(5_000)).unwrap();
    rizzdb_log::testing::append_manifest_edit(&vfs, &manifest, 2, &lease(6_000)).unwrap();
    // The second frame torn: its last byte missing.
    rewrite(&vfs, &manifest, |data| {
        data.pop();
    });
    let before = state(&open(&current_database(7)).unwrap());
    let plan = rizzdb_log::recovery::plan(&shared(&vfs)).unwrap();
    assert_eq!(
        plan.manifest.next_file_id,
        FileId(5_000),
        "the first edit only"
    );
    assert_eq!(state(&open(&vfs).unwrap()), before);
    // Every later manifest keeps the lease.
    let names = vfs.list().unwrap();
    let m = newest_valid_manifest(&vfs, &names).unwrap().unwrap();
    assert!(m.next_file_id.0 >= 5_000, "{}", m.next_file_id.0);
    assert_eq!(state(&open(&vfs).unwrap()), before);
}

/// Phase 26 exit 2 through the engine (ADR 0036 decision 4): a CRC-valid edit that does not
/// apply is `CheckpointCorrupted` naming the manifest, on every storage, every time, with no
/// fallback to the previous manifest and nothing added, removed or changed; `create` says
/// `DatabaseExists`.
#[test]
fn invalid_edit_refuses_open_and_deletes_nothing() {
    use rizzdb_log::manifest::{EditOp, ManifestEdit};
    let vfs = current_database(7);
    let manifest = newest_manifest_name(&vfs);
    assert!(
        vfs.list()
            .unwrap()
            .iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .count()
            >= 1
    );
    let missing = ManifestEdit::new(vec![EditOp::RemoveTable {
        table: TableId::new(77),
    }]);
    rizzdb_log::testing::append_manifest_edit(&vfs, &manifest, 1, &missing).unwrap();
    let files = snapshot(&vfs);
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        for _ in 0..2 {
            let config = EngineConfig {
                row_storage: storage,
                ..config(InvalidRecordPolicy::Fail, &[])
            };
            match Engine::open(shared(&vfs), config) {
                Err(Error::CheckpointCorrupted { file, reason }) => {
                    assert_eq!(file, manifest);
                    assert!(
                        reason.contains("edit 1 does not apply")
                            && reason.contains("RemoveTable of table 77"),
                        "{reason}"
                    );
                }
                Err(e) => panic!("{storage:?}: expected CheckpointCorrupted, got {e:?}"),
                Ok(_) => panic!("{storage:?}: expected CheckpointCorrupted, got an engine"),
            }
            assert!(snapshot(&vfs) == files, "{storage:?}: a file changed");
        }
    }
    assert!(matches!(
        Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])),
        Err(Error::DatabaseExists)
    ));
    assert!(snapshot(&vfs) == files, "create changed a file");
}

// ---------------------------------------------------------------------------------------------
// The format check through the engine (Phase 29a): one check per kind, no refusal weakened
// ---------------------------------------------------------------------------------------------

/// Every storage `open` is checked on.
const STORAGES: [rizzdb_txn::RowStorage; 3] = [
    rizzdb_txn::RowStorage::Reference,
    rizzdb_txn::RowStorage::Lsm,
    rizzdb_txn::RowStorage::Column,
];

/// `Engine::open` fails, on every storage and every time, with an error `open_err` accepts,
/// `Engine::create` with one `create_err` accepts, and neither changes the directory listing or
/// any file's bytes (with `unchanged` false, open may extend the lease but changes no WAL
/// segment).
fn assert_refused_through_the_engine(
    vfs: &SimVfs,
    case: &str,
    open_err: impl Fn(&Error) -> bool,
    create_err: impl Fn(&Error) -> bool,
    unchanged: bool,
) {
    let segments = |s: &[(String, Vec<u8>)]| {
        s.iter()
            .filter(|(n, _)| n.starts_with("wal-"))
            .cloned()
            .collect::<Vec<_>>()
    };
    for storage in STORAGES {
        for _ in 0..2 {
            let files = snapshot(vfs);
            let config = EngineConfig {
                row_storage: storage,
                ..config(InvalidRecordPolicy::Fail, &[])
            };
            match Engine::open(shared(vfs), config) {
                Err(e) => assert!(open_err(&e), "{case}, {storage:?}: open: {e:?}"),
                Ok(_) => panic!("{case}, {storage:?}: open succeeded"),
            }
            if unchanged {
                assert!(
                    snapshot(vfs) == files,
                    "{case}, {storage:?}: open changed a file"
                );
            } else {
                assert!(
                    segments(&snapshot(vfs)) == segments(&files),
                    "{case}, {storage:?}: open changed a segment"
                );
            }
        }
    }
    let files = snapshot(vfs);
    match Engine::create(shared(vfs), config(InvalidRecordPolicy::Fail, &[])) {
        Err(e) => assert!(create_err(&e), "{case}: create: {e:?}"),
        Ok(_) => panic!("{case}: create succeeded"),
    }
    assert!(snapshot(vfs) == files, "{case}: create changed a file");
}

/// Writes `bytes` as file `name` (synced).
fn put_file(vfs: &SimVfs, name: &str, bytes: &[u8]) {
    let mut file = vfs.create(name).unwrap();
    file.append(bytes).unwrap();
    file.sync().unwrap();
    vfs.sync_dir().unwrap();
}

/// Writes a snapshot-only copy of the newest valid manifest one number above it (the same
/// state, valid) and returns its name.
fn copy_newest_manifest_above(vfs: &SimVfs) -> String {
    let mut m = newest_valid_manifest(vfs, &vfs.list().unwrap())
        .unwrap()
        .unwrap();
    m.n += 1;
    let name = manifest_name(m.n);
    put_file(vfs, &name, &m.encode(0x29a).unwrap());
    name
}

/// Phase 29a, table row 1 through the engine: the newest manifest's format byte patched to 1–7,
/// 9 or 255 (CRC left invalid), or to 0 with a valid CRC over the whole file, alone or above an
/// older valid manifest, is `UnsupportedFormat` naming it at `open` on every storage (never a
/// fallback); `create` says `DatabaseExists` for an older format and returns the error for a
/// newer one; nothing changes. (Replaces the per-version tests of manifest formats 1 to 7 and
/// 9.)
#[test]
fn a_manifest_of_another_format_is_refused_through_the_engine() {
    // The fixture with its copy above opens: the refusals below are the format byte's.
    let vfs = current_database(7);
    copy_newest_manifest_above(&vfs);
    drop(open(&vfs).unwrap());
    for above_older in [false, true] {
        for found in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 255] {
            let vfs = current_database(7);
            let older = newest_manifest_name(&vfs);
            let name = copy_newest_manifest_above(&vfs);
            if !above_older {
                vfs.remove(&older).unwrap();
                vfs.sync_dir().unwrap();
            }
            rewrite(&vfs, &name, |data| {
                rizzdb_log::testing::rewrite_manifest_format(data, found);
                if found == 0 {
                    rizzdb_log::testing::seal_manifest_crc(data);
                }
            });
            let refused = |e: &Error| {
                matches!(e, Error::UnsupportedFormat { file, kind: FormatKind::Manifest, found: f, expected: 8 }
                    if *file == name && *f == u32::from(found))
            };
            assert_refused_through_the_engine(
                &vfs,
                &format!("format {found}, above an older one {above_older}"),
                refused,
                |e| {
                    if found < 8 {
                        matches!(e, Error::DatabaseExists)
                    } else {
                        refused(e)
                    }
                },
                true,
            );
        }
    }
}

/// Phase 29a, table row 2 through the engine (the contract change of 2026-11-26): a manifest
/// whose byte 7 is 0 keeps the CRC-first rule, so a torn one is a torn file as before the
/// phase: the magic's first five bytes followed by zeros (lengths 8, 512 and a real
/// manifest's) or a real manifest with byte 7 = 0 and an invalid CRC. Above a valid manifest,
/// `open` recovers the state it recovers without it, twice, and `create` says
/// `DatabaseExists`. Alone: with the WAL's data, `ManifestMissing` and `DatabaseExists`,
/// nothing changed; without data, `NotADatabase`, nothing changed, and `create` removes the
/// leftovers (the torn manifest among them) and bootstraps.
#[test]
fn a_torn_manifest_whose_format_byte_is_0_is_a_torn_file_through_the_engine() {
    let real = {
        let vfs = current_database(7);
        let name = newest_manifest_name(&vfs);
        vfs.open(&name).unwrap().read_all().unwrap()
    };
    let expected = state(&open(&current_database(7)).unwrap());
    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    for len in [8, 512, real.len()] {
        let mut bytes = rizzdb_log::manifest::MANIFEST_V8_MAGIC[..5].to_vec();
        bytes.resize(len, 0);
        cases.push((format!("magic's first five bytes, zeros to {len}"), bytes));
    }
    let mut bytes = real.clone();
    rizzdb_log::testing::rewrite_manifest_format(&mut bytes, 0);
    cases.push(("byte 7 = 0, CRC invalid".to_owned(), bytes));
    let above = |vfs: &SimVfs| {
        let n = rizzdb_log::checkpoint::parse_manifest_name(&newest_manifest_name(vfs)).unwrap();
        manifest_name(n + 1)
    };
    for (case, bytes) in &cases {
        // Above the newest valid manifest.
        let vfs = current_database(7);
        put_file(&vfs, &above(&vfs), bytes);
        for _ in 0..2 {
            let e = open(&vfs).unwrap_or_else(|e| panic!("{case}: open: {e:?}"));
            assert!(state(&e) == expected, "{case}: the state");
        }
        assert!(
            matches!(
                Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])),
                Err(Error::DatabaseExists)
            ),
            "{case}"
        );

        // Alone, with the WAL's data.
        let vfs = current_database(7);
        let name = above(&vfs);
        for m in vfs.list().unwrap() {
            if m.starts_with("MANIFEST-") {
                vfs.remove(&m).unwrap();
            }
        }
        vfs.sync_dir().unwrap();
        put_file(&vfs, &name, bytes);
        assert_refused_through_the_engine(
            &vfs,
            &format!("{case}, alone"),
            |e| matches!(e, Error::ManifestMissing),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );

        // Alone, without data.
        let vfs = empty_database(7);
        let name = above(&vfs);
        vfs.remove(&newest_manifest_name(&vfs)).unwrap();
        vfs.sync_dir().unwrap();
        put_file(&vfs, &name, bytes);
        let files = snapshot(&vfs);
        assert!(
            matches!(open(&vfs), Err(Error::NotADatabase)),
            "{case}, alone, no data"
        );
        assert!(snapshot(&vfs) == files, "{case}: open changed a file");
        drop(Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])).unwrap());
        let manifests: Vec<String> = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .collect();
        assert_eq!(
            manifests,
            [manifest_name(1)],
            "{case}: the leftovers removed"
        );
        assert!(state(&open(&vfs).unwrap()) == state(&open(&empty_database(7)).unwrap()));
    }
}

/// Phase 29a, the manifest-less rows through the engine: without a valid manifest, a directory
/// that holds data is `ManifestMissing` at `open` and `DatabaseExists` at `create`, and neither
/// changes anything: a P0 checkpoint name above timestamp 0, a `.seg` leftover, a P0 segment
/// (format byte 1) with frames, an older (2–5) or newer (7, 255) segment with data or header
/// only, and a current segment whose frames are all of payload format 0–5, 7 or 255.
/// (Replaces `p0_databases_are_refused_through_the_engine` and the manifest-less half of the
/// per-generation segment tests.)
#[test]
fn a_manifestless_directory_that_holds_data_is_refused_through_the_engine() {
    // The first WAL segment of `current_database` without a manifest; `f` makes the case.
    let first = segment_name(Timestamp::new(1));
    let wal_case = |f: &dyn Fn(&mut Vec<u8>)| {
        let vfs = current_database(7);
        for name in vfs.list().unwrap() {
            if name != first {
                vfs.remove(&name).unwrap();
            }
        }
        vfs.sync_dir().unwrap();
        rewrite(&vfs, &first, f);
        vfs
    };
    let only = |name: &str, bytes: &[u8]| {
        let vfs = SimVfs::new(7);
        put_file(&vfs, name, bytes);
        vfs
    };
    let mut cases: Vec<(String, SimVfs)> = vec![
        (
            "a P0 checkpoint name".to_owned(),
            only(
                &rizzdb_log::testing::checkpoint_name(Timestamp::new(8)),
                b"a P0 checkpoint",
            ),
        ),
        (
            "a .seg leftover".to_owned(),
            only("00000000000000000005.seg", b"an older projection file"),
        ),
        (
            "a P0 segment with frames".to_owned(),
            wal_case(&|data| rizzdb_log::testing::patch_segment_format(data, 1)),
        ),
    ];
    for format in [2u8, 3, 4, 5, 7, 255] {
        cases.push((
            format!("a segment of format {format} with data"),
            wal_case(&|data| rizzdb_log::testing::patch_segment_format(data, format)),
        ));
        cases.push((
            format!("a header-only segment of format {format}"),
            wal_case(&|data| {
                data.truncate(HEADER_LEN);
                rizzdb_log::testing::patch_segment_format(data, format);
            }),
        ));
    }
    for payload in [0u8, 1, 2, 3, 4, 5, 7, 255] {
        cases.push((
            format!("a current segment of payload format {payload}"),
            wal_case(&|data| rizzdb_log::testing::patch_payload_format(data, None, payload)),
        ));
    }
    for (case, vfs) in &cases {
        assert_refused_through_the_engine(
            vfs,
            case,
            |e| matches!(e, Error::ManifestMissing),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );
    }
}

/// `e` is `UnsupportedFormat` of `kind` naming `file`, with format byte `found`.
fn unsupported(e: &Error, file: &str, kind: FormatKind, found: u8) -> bool {
    matches!(e, Error::UnsupportedFormat { file: f, kind: k, found: n, expected: 6 }
        if f == file && *k == kind && *n == u32::from(found))
}

/// A database of this binary with no commit: its only WAL segment is header-only (frameless;
/// `SimVfs` does not prefer preallocation, so the segment is not preallocated).
fn empty_database(seed: u64) -> SimVfs {
    let vfs = SimVfs::new(seed);
    drop(Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])).unwrap());
    vfs
}

/// The WAL segments of `vfs`, in order.
fn segment_names(vfs: &SimVfs) -> Vec<String> {
    rizzdb_log::wal::list_segments(vfs)
        .unwrap()
        .into_iter()
        .map(|(_, n)| n)
        .collect()
}

/// Phase 29a, the WAL rows under a current manifest through the engine: the only (frameless)
/// segment, header-only or with a zero tail to the segment size (a preallocated one), or a
/// later one whose header is patched to format 2–5, 7 or 255 (CRC recomputed), and a segment
/// whose byte 7 is 1 (header-only, with a zero tail, or with frames), are `UnsupportedFormat` at
/// `open` on every storage before anything is written, `DatabaseExists` at `create`, nothing
/// changed; the last, frameless segment with byte 7 = 0 is a torn tail. (Replaces the
/// per-generation segment tests of Phases 22, 23 and 24b.)
#[test]
fn a_segment_of_another_format_is_refused_through_the_engine() {
    // `current_database` with a small segment size: several segments, every one read.
    let several = || {
        let vfs = current_database(7);
        assert!(segment_names(&vfs).len() >= 2, "{:?}", segment_names(&vfs));
        vfs
    };
    let mut cases: Vec<(String, SimVfs, String, u8)> = Vec::new();
    for found in [2u8, 3, 4, 5, 7, 255] {
        let vfs = empty_database(7);
        let only = segment_names(&vfs)[0].clone();
        rewrite(&vfs, &only, |data| {
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("the only segment, format {found}"),
            vfs,
            only,
            found,
        ));
        // The same with a zero tail to the segment size (a preallocated segment).
        let vfs = empty_database(7);
        let only = segment_names(&vfs)[0].clone();
        rewrite(&vfs, &only, |data| {
            data.resize(512, 0);
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("the only segment, zero tail, format {found}"),
            vfs,
            only,
            found,
        ));
        let vfs = several();
        let later = segment_names(&vfs)[1].clone();
        rewrite(&vfs, &later, |data| {
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("a later segment, format {found}"),
            vfs,
            later,
            found,
        ));
    }
    let vfs = empty_database(7);
    let only = segment_names(&vfs)[0].clone();
    rewrite(&vfs, &only, |data| data[7] = 1);
    cases.push(("a frameless P0 segment".to_owned(), vfs, only, 1));
    let vfs = empty_database(7);
    let only = segment_names(&vfs)[0].clone();
    rewrite(&vfs, &only, |data| {
        data.resize(512, 0);
        data[7] = 1;
    });
    cases.push(("a frameless P0 segment, zero tail".to_owned(), vfs, only, 1));
    for i in [0, 1] {
        let vfs = several();
        let name = segment_names(&vfs)[i].clone();
        rewrite(&vfs, &name, |data| data[7] = 1);
        cases.push((format!("{name} with frames, byte 7 = 1"), vfs, name, 1));
    }
    for (case, vfs, file, found) in &cases {
        assert_refused_through_the_engine(
            vfs,
            case,
            |e| unsupported(e, file, FormatKind::WalSegment, *found),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );
    }
    // The last, frameless segment with byte 7 = 0: a torn tail, as before.
    let vfs = empty_database(7);
    let only = segment_names(&vfs)[0].clone();
    rewrite(&vfs, &only, |data| {
        rizzdb_log::testing::patch_segment_format(data, 0);
    });
    drop(open(&vfs).unwrap());
    assert!(matches!(
        Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])),
        Err(Error::DatabaseExists)
    ));
}

/// Phase 29a through the engine (review finding 6): a segment wholly below the manifest's
/// replay start is not read, so a header of another format there (older 2–5, newer 7, P0 1)
/// does not prevent `open`, on every storage. The components are at 16 and the WAL holds every
/// record from 1 in segments 1, 5, 9, 13 and 17; the first four are covered. The first segment
/// read (17) of another format is refused.
#[test]
fn a_covered_segment_of_another_format_is_not_read_through_the_engine() {
    let builder = FixtureBuilder::new(history()).system_at(16).wal_from(1);
    let vfs = fixture(&builder, 1);
    let starts: Vec<u64> = rizzdb_log::wal::list_segments(&vfs)
        .unwrap()
        .into_iter()
        .map(|(ts, _)| ts.get())
        .collect();
    assert_eq!(starts, [1, 5, 9, 13, 17]);
    let expected = model(&history(), 18);
    assert_eq!(state(&open(&vfs).unwrap()), expected);
    let patch = |data: &mut Vec<u8>, found: u8| {
        if found == 1 {
            data[7] = 1;
        } else {
            rizzdb_log::testing::patch_segment_format(data, found);
        }
    };
    for covered in [1u64, 9, 13] {
        for found in [2u8, 3, 4, 5, 7, 1] {
            let case = format!("segment {covered}, format {found}");
            for storage in STORAGES {
                let vfs = fixture(&builder, 1);
                rewrite(&vfs, &segment_name(Timestamp::new(covered)), |data| {
                    patch(data, found);
                });
                let config = EngineConfig {
                    row_storage: storage,
                    ..config(InvalidRecordPolicy::Fail, &[])
                };
                let e = Engine::open(shared(&vfs), config)
                    .unwrap_or_else(|e| panic!("{case}, {storage:?}: open: {e:?}"));
                assert_eq!(state(&e), expected, "{case}, {storage:?}");
                assert_eq!(e.recovery_report().replayed, 2, "{case}, {storage:?}");
            }
        }
    }
    for found in [2u8, 3, 4, 5, 7, 1] {
        let vfs = fixture(&builder, 1);
        let name = segment_name(Timestamp::new(17));
        rewrite(&vfs, &name, |data| patch(data, found));
        assert_refused_through_the_engine(
            &vfs,
            &format!("segment 17, format {found}"),
            |e| unsupported(e, &name, FormatKind::WalSegment, found),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );
    }
}

/// Phase 29a, the payload row through the engine: one frame's payload format byte patched to
/// 0–5, 7 or 255 (frame CRC recomputed), in the first or the last segment with frames, is
/// `UnsupportedFormat` at `open` on every storage and `DatabaseExists` at `create`; no segment
/// changes (the open may extend the lease first).
#[test]
fn a_record_payload_of_another_format_is_refused_through_the_engine() {
    for found in [0u8, 1, 2, 3, 4, 5, 7, 255] {
        for last in [false, true] {
            let vfs = current_database(7);
            // The first segment, or the last one that holds a frame.
            let mut names = segment_names(&vfs);
            names.retain(|n| {
                let data = vfs.open(n).unwrap().read_all().unwrap();
                data.get(HEADER_LEN..HEADER_LEN + 4)
                    .is_some_and(|l| l != [0; 4])
            });
            let name = if last { names.last() } else { names.first() };
            let name = name.unwrap().clone();
            rewrite(&vfs, &name, |data| {
                rizzdb_log::testing::patch_payload_format(data, Some(0), found);
            });
            assert_refused_through_the_engine(
                &vfs,
                &format!("{name}, payload format {found}"),
                |e| unsupported(e, &name, FormatKind::RecordPayload, found),
                |e| matches!(e, Error::DatabaseExists),
                false,
            );
        }
    }
}

/// Without a manifest, a current header followed by zeros only holds no data, as before:
/// `open` says `NotADatabase` and `create` deletes it.
#[test]
fn a_manifestless_header_followed_by_zeros_is_no_database_through_the_engine() {
    let vfs = empty_database(7);
    let only = segment_names(&vfs)[0].clone();
    for name in vfs.list().unwrap() {
        if name != only {
            vfs.remove(&name).unwrap();
        }
    }
    rewrite(&vfs, &only, |data| {
        data.truncate(HEADER_LEN);
        data.resize(4096, 0);
    });
    assert!(matches!(open(&vfs), Err(Error::NotADatabase)));
    drop(Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])).unwrap());
}

/// Phase 30a item 2 through the engine: `create` in a directory with a file no interrupted
/// `create` writes, beside an interrupted create's leftovers, fails with `DirectoryNotEmpty`
/// naming it, and every file remains byte for byte.
#[test]
fn create_refuses_a_foreign_file_and_deletes_nothing() {
    let vfs = empty_database(7);
    // An interrupted create: no manifest, the system file and the frameless segment remain.
    for name in vfs.list().unwrap() {
        if name.starts_with("MANIFEST-") {
            vfs.remove(&name).unwrap();
        }
    }
    put_file(&vfs, "notes.txt", b"the user's notes");
    assert!(matches!(open(&vfs), Err(Error::NotADatabase)));
    let files = snapshot(&vfs);
    match Engine::create(shared(&vfs), config(InvalidRecordPolicy::Fail, &[])) {
        Err(Error::DirectoryNotEmpty { name }) => assert_eq!(name, "notes.txt"),
        Err(e) => panic!("expected DirectoryNotEmpty, got {e:?}"),
        Ok(_) => panic!("create succeeded"),
    }
    assert!(snapshot(&vfs) == files, "create changed a file");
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
            primary_key: vec![ColumnId::ZERO],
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
                    let rows = engine.latest_versions(table).unwrap();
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

// ---------------------------------------------------------------------------------------------
// Persisted representations through the engine (Phase 14 work item 6)
// ---------------------------------------------------------------------------------------------

const I0: rizzdb_log::manifest::RepKey = rizzdb_log::manifest::RepKey::Index(IndexId::new(0));
const I1: rizzdb_log::manifest::RepKey = rizzdb_log::manifest::RepKey::Index(IndexId::new(1));

/// A builder writing real index files (the model's representation at each
/// entry's `written_at`).
fn derived_builder(records: Vec<Record>) -> FixtureBuilder {
    FixtureBuilder::new(records).derived_files(Arc::new(rizzdb_txn::testing::write_derived_file))
}

/// The reasons criterion 5 never allows (a fallback that could hide a crash bug; "file read
/// error" and "replay error" since the code review of item 6, L2 and L3).
fn assert_no_content_fallback(e: &Engine, what: &str) {
    let fallbacks = rizzdb_txn::testing::content_fallbacks(e.recovery_report());
    assert!(fallbacks.is_empty(), "{what}: rebuilt: {fallbacks:?}");
}

/// Every representation of the catalog answers like the row store: the `loaded` ones at once
/// (attached when `open` returned, no wait), the others after the handover rebuilt them.
fn check_loaded_representations(e: &Engine, loaded: &[rizzdb_log::manifest::RepKey], what: &str) {
    use rizzdb_log::manifest::RepKey;
    let ts = e.visible_ts();
    for key in loaded {
        let RepKey::Index(i) = key;
        let (lifecycle, coverage) = (e.index_lifecycle(*i), e.index_coverage(*i));
        assert_eq!(
            lifecycle,
            Some(rizzdb_txn::Lifecycle::Attached),
            "{what}: {key:?}"
        );
        assert_eq!(coverage.map(|c| c.upper), Some(ts), "{what}: {key:?}");
    }
    let wait = std::time::Duration::from_secs(10);
    let tx = e.begin_read_only();
    for i in ["i0", "i1"].into_iter().filter_map(|name| tx.index(name)) {
        if !loaded.contains(&RepKey::Index(i)) {
            assert!(e.wait_for_index(i, ts, wait), "{what}: {i:?} rebuilt");
        }
        for v in 0..10 {
            let v = Value::Int64(v);
            assert_eq!(
                tx.index_lookup(i, &v).unwrap(),
                tx.lookup_by_scan(i, &v).unwrap(),
                "{what}: {i:?} lookup of {v:?}"
            );
        }
    }
}

struct DerivedCase {
    name: &'static str,
    builder: FixtureBuilder,
    loaded: Vec<rizzdb_log::manifest::RepKey>,
    rebuilt: Vec<(rizzdb_log::manifest::RepKey, &'static str)>,
}

/// The recovery matrix with derived entries and real files (Phase 14 test plan), each with an
/// empty and a torn tail: a derived component behind its table and the system (records only
/// it applies; the mixed record 12 is validated and applied to t1 and only derived-applied to
/// the index on t0: item 3 review L3), ahead of its table (rule A holding the table), at
/// `checkpoint_ts`, raised (`written_at < replay_from`), kind 4, and created after the
/// manifest.
fn derived_matrix() -> Vec<DerivedCase> {
    let b = || derived_builder(history());
    let mut cases = vec![
        DerivedCase {
            name: "derived behind its table and the system, mixed record 12",
            builder: b()
                .system_at(14)
                .table_at(t(1), 8)
                .derived_at(I0, 9)
                .derived_at(I1, 12),
            loaded: vec![I0, I1],
            rebuilt: vec![],
        },
        DerivedCase {
            name: "derived ahead of its table (rule A)",
            builder: b()
                .system_at(14)
                .table_at(t(0), 8)
                .derived_at(I0, 12)
                .derived_at(I1, 14),
            loaded: vec![I0, I1],
            rebuilt: vec![],
        },
        DerivedCase {
            name: "derived at checkpoint_ts, raised entries",
            builder: b()
                .system_at(16)
                .derived_carried(I0, 13, 15)
                .derived_carried(I1, 16, 16),
            loaded: vec![I0, I1],
            rebuilt: vec![],
        },
        DerivedCase {
            name: "kind 4 beside a persisted entry",
            builder: b().system_at(14).derived_at(I0, 10),
            loaded: vec![I0],
            rebuilt: vec![(I1, "rebuild-required")],
        },
        DerivedCase {
            name: "representation created after the manifest",
            builder: b().system_at(10).derived_at(I0, 8),
            loaded: vec![I0],
            rebuilt: vec![(I1, "created in the tail")],
        },
    ];
    let torn: Vec<DerivedCase> = cases
        .iter()
        .map(|c| DerivedCase {
            name: c.name,
            builder: c.builder.clone().torn_tail(5),
            loaded: c.loaded.clone(),
            rebuilt: c.rebuilt.clone(),
        })
        .collect();
    cases.extend(torn);
    cases
}

/// Exit criterion 3 on the matrix: the model state, the persisted representations loaded and
/// attached at open, the others rebuilt with their reasons; the re-persist leaves every
/// component at `visible_ts` and exactly the needed files; a second open loads them again and
/// writes nothing.
#[test]
fn engine_recovery_loads_derived_components_at_every_point() {
    let records = history();
    for (n, case) in derived_matrix().into_iter().enumerate() {
        let what = format!("{} ({})", case.name, if n >= 5 { "torn" } else { "whole" });
        let vfs = fixture(&case.builder, 1);
        let e = open(&vfs).unwrap();
        let visible = e.visible_ts().get();
        assert_eq!(state(&e), model(&records, visible), "{what}");
        let r = e.recovery_report().clone();
        assert_eq!(
            r.derived_loaded, case.loaded,
            "{what}: {:?}",
            r.derived_rebuilt
        );
        let rebuilt: Vec<_> = r
            .derived_rebuilt
            .iter()
            .map(|(k, why)| (*k, why.as_str()))
            .collect();
        assert_eq!(rebuilt, case.rebuilt, "{what}");
        assert!(r.derived_bytes_read > 0, "{what}");
        check_loaded_representations(&e, &case.loaded, &what);
        assert_eq!(
            e.current_manifest().min_replay_from(),
            e.visible_ts(),
            "{what}"
        );
        assert_exact_directory(&vfs, &e, &what);
        drop(e);
        let again = open(&vfs).unwrap();
        let r = again.recovery_report().clone();
        assert!(!r.checkpointed, "{what}: second open");
        assert_eq!(r.derived_loaded, case.loaded, "{what}: second open");
        check_loaded_representations(&again, &case.loaded, &what);
    }
}

/// The derived matrix with a crash at every operation of the first recovery (loads, replay,
/// settle, re-persist, finish): the crashed directory recovers to the model, never falls back
/// for a file check, a replay panic or a settle read error (files are synced before a manifest
/// names them), loads the case's representations again and answers like the model through
/// them (both after the crash and in the second recovery; code review of item 6, M2), a second
/// recovery writes nothing, and the next recovery that writes a manifest leaves exactly the
/// needed files.
#[test]
fn engine_recovery_with_derived_components_crashed_at_every_operation() {
    let records = history();
    let mut ops = 0;
    for case in derived_matrix() {
        let opened = |vfs: &SimVfs| open(vfs).inspect(|e| assert_no_content_fallback(e, case.name));
        let e = open(&fixture(&case.builder, 3)).unwrap();
        let expected = model(&records, e.visible_ts().get());
        drop(e);
        // Code review of item 6, M2: after every crash the case's representations are
        // loaded again (a crash before the re-persist's manifest leaves the chosen entries,
        // one after it entries at `visible_ts`) and answer like the row store, which equals
        // the model.
        let check = |e: &Engine, what: &str| {
            let what = format!("{}: {what}", case.name);
            let r = e.recovery_report();
            assert_eq!(
                r.derived_loaded, case.loaded,
                "{what}: {:?}",
                r.derived_rebuilt
            );
            check_loaded_representations(e, &case.loaded, &what);
        };
        ops += crash_every_operation(|| fixture(&case.builder, 3), opened, &expected, check);
    }
    eprintln!(
        "{ops} crash points over {} derived cases",
        derived_matrix().len()
    );
}

/// 10 records: t0 at 1, an index on t0's `v` at 3 and one on its `k` at 4 (two representations
/// on one table; Phase 25b: the second index in place of the projection), then updates and
/// deletes.
fn two_rep_history() -> Vec<Record> {
    vec![
        catalog(1, 1, CatalogChange::CreateTable(def(0))),
        commit(2, 1, vec![put(0, 0, 0, 0)]),
        catalog(
            3,
            2,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(0),
                name: "i0".to_owned(),
                table: t(0),
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
                },
            }),
        ),
        catalog(
            4,
            3,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(1),
                name: "i1".to_owned(),
                table: t(0),
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::ZERO)],
                },
            }),
        ),
        commit(5, 3, vec![put(0, 1, 1, 1)]),
        commit(6, 3, vec![put(0, 0, 0, 2)]),
        commit(7, 3, vec![del(0, 1)]),
        commit(8, 3, vec![put(0, 2, 2, 3)]),
        commit(9, 3, vec![put(0, 3, 3, 1)]),
        commit(10, 3, vec![put(0, 2, 2, 0)]),
    ]
}

/// Per-writer filtering (item 3 review L3): two derived components on one table at different
/// points (the index `i0` at 5, `i1` at 8; the table at 9). A record is applied to a
/// component only above its own `replay_from`: an injected panic at 7 for `i1` never
/// fires (`i1` loads), at 9 it does ("replay panic"); at 7 for `i0` it does.
/// Records 6–9 are derived-only (the table holds them).
#[test]
fn two_components_on_one_table_skip_what_their_files_hold() {
    use rizzdb_txn::RepId;
    let records = two_rep_history();
    let builder = derived_builder(records.clone())
        .system_at(9)
        .derived_at(I0, 5)
        .derived_at(I1, 8);
    for (inject, loaded, panicked) in [
        (None, vec![I0, I1], None),
        (Some((RepId::Index(IndexId::new(1)), 7)), vec![I0, I1], None),
        (Some((RepId::Index(IndexId::new(1)), 9)), vec![I0], Some(I1)),
        (Some((RepId::Index(IndexId::new(0)), 7)), vec![I1], Some(I0)),
        (
            Some((RepId::Index(IndexId::new(0)), 10)),
            vec![I1],
            Some(I0),
        ),
    ] {
        let what = format!("inject {inject:?}");
        let vfs = fixture(&builder, 1);
        let mut cfg = config(InvalidRecordPolicy::Fail, &[]);
        cfg.test.inject_rep_panic = inject.map(|(rep, ts)| (rep, Timestamp::new(ts)));
        let e = Engine::open(shared(&vfs), cfg).unwrap();
        assert_eq!(state(&e), model(&records, 10), "{what}");
        let r = e.recovery_report().clone();
        assert_eq!(r.replayed, 5, "{what}: records 6..=10");
        assert_eq!(r.derived_loaded, loaded, "{what}");
        let rebuilt: Vec<_> = r.derived_rebuilt.iter().map(|(k, _)| *k).collect();
        assert_eq!(rebuilt, panicked.into_iter().collect::<Vec<_>>(), "{what}");
        assert!(
            r.derived_rebuilt
                .iter()
                .all(|(_, why)| why.starts_with("replay panic")),
            "{what}"
        );
        check_loaded_representations(&e, &loaded, &what);
    }
}

/// A `StopBefore` (truncated) recovery with kind 5 entries (item 3 review L3): the derived
/// components, at or below `checkpoint_ts`, are loaded and replayed up to `ts − 1`, re-persisted
/// with the truncated state, and answer like the row store; a reopen loads them again.
#[test]
fn stop_before_with_persisted_derived_entries() {
    let records = stop_records();
    let vfs = fixture(
        &derived_builder(records.clone())
            .system_at(16)
            .table_at(t(0), 12)
            .derived_at(I0, 9)
            .derived_at(I1, 14)
            .records_per_segment(2),
        5,
    );
    assert!(wal_corrupted(open(&vfs)).contains("delete of a missing row"));
    let e = open_stop(&vfs).unwrap();
    assert_eq!(state(&e), model(&records, 18));
    let r = e.recovery_report().clone();
    assert_eq!(
        r.truncated.as_ref().map(|t| t.first_lost),
        Some(Timestamp::new(19))
    );
    assert_eq!(r.derived_loaded, [I0, I1]);
    assert!(r.derived_rebuilt.is_empty(), "{:?}", r.derived_rebuilt);
    check_loaded_representations(&e, &[I0, I1], "truncated");
    let m = e.current_manifest();
    assert_eq!(m.min_replay_from(), Timestamp::new(18));
    drop(e);
    let e = open(&vfs).unwrap();
    assert_eq!(e.recovery_report().derived_loaded, [I0, I1]);
    check_loaded_representations(&e, &[I0, I1], "reopened");
}

/// X8 after replay: a file whose `next_sequence` is above the recovered table's (a
/// crafted file: its rows are valid, its header names 100 more sequences than the table ever
/// had) is dropped to rebuild ("file check"), the other loads, the open succeeds.
#[test]
fn a_file_sequence_above_the_recovered_table_rebuilds() {
    for key in [I0, I1] {
        let crafted = move |vfs: &dyn Vfs,
                            id: rizzdb_log::files::FileId,
                            k: rizzdb_log::manifest::RepKey,
                            state: &DurableState| {
            let mut state = state.clone();
            if k == key {
                for t in state.tables.values_mut() {
                    t.next_sequence += 100;
                }
            }
            rizzdb_txn::testing::write_derived_file(vfs, id, k, &state)
        };
        let builder = FixtureBuilder::new(history())
            .derived_files(Arc::new(crafted))
            .system_at(14)
            .derived_at(I0, 12)
            .derived_at(I1, 12);
        let e = open(&fixture(&builder, 1)).unwrap();
        let r = e.recovery_report().clone();
        assert_eq!(
            r.derived_rebuilt.len(),
            1,
            "{key:?}: {:?}",
            r.derived_rebuilt
        );
        let (k, why) = &r.derived_rebuilt[0];
        assert!(
            *k == key && why.starts_with("file check: X8: "),
            "{key:?}: {why}"
        );
        assert_eq!(r.derived_loaded.len(), 1);
        check_loaded_representations(&e, &r.derived_loaded, &format!("{key:?}"));
    }
}
