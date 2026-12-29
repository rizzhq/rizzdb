//! Recovery v2 at log level: the recovery matrix on `FixtureBuilder` fixtures (components at
//! different points), replay contiguity and history checks, row-level and commit-context
//! validation, the operator option (`StopBefore`) with a crash at every operation of its
//! recovery, the pre-replay lease, orphans with a newer manifest, and the format check (a
//! manifest, segment or payload of
//! another format, and manifest-less directories that hold data) at `open` and `create`, which
//! remove no file.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, FormatKind, IndexDef, IndexId, Row,
    RowId, TableDef, TableId, Timestamp, TxnId, Value,
};
use rizzdb_log::checkpoint::{manifest_name, newest_valid_manifest, parse_manifest_name};
use rizzdb_log::files::{FILE_ID_LEASE, FileId, FileKind, SmallFileWriter, file_name};
use rizzdb_log::manifest::{DerivedState, ManifestV2, RepKey};
use rizzdb_log::recovery::{
    self, FullStateTarget, ReplayTarget, ResolvedRows, lost_segment_name, report_name,
};
use rizzdb_log::testing::MirroredDurable;
use rizzdb_log::testing::{FixtureBuilder, manifest_state, model_at, write_wal};
use rizzdb_log::wal::{list_segments, segment_name};
use rizzdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableConfig, DurableState, InvalidRecordPolicy,
    MutationOp, Record, RowMutation, SimVfs, Truncation, Vfs,
};

// ---------------------------------------------------------------------------------------------
// Record lists
// ---------------------------------------------------------------------------------------------

fn def(id: u32, pk_index: IndexId) -> TableDef {
    TableDef {
        id: TableId::new(id),
        name: format!("t{id}"),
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
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(pk_index),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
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

/// A record list built in commit order (`records[i].commit_ts == i + 1`).
#[derive(Clone, Default)]
struct Log {
    records: Vec<Record>,
    version: u64,
    tables: u32,
    indexes: u32,
}

impl Log {
    fn ts(&self) -> Timestamp {
        Timestamp::new(self.records.len() as u64 + 1)
    }

    fn catalog(&mut self, change: CatalogChange) {
        self.version += 1;
        let r = CatalogRecord {
            commit_ts: self.ts(),
            catalog_version: CatalogVersion::new(self.version),
            change,
        };
        self.records.push(Record::Catalog(r));
    }

    fn table(&mut self) {
        let id = self.tables;
        self.tables += 1;
        let pk_id = IndexId::new(self.indexes);
        self.indexes += 1;
        let table = def(id, pk_id);
        let pk_index = IndexDef {
            id: pk_id,
            name: format!("t{id}_pkey"),
            table: TableId::new(id),
            kind: rizzdb_core::IndexKind::Ordered {
                columns: vec![ColumnId::ZERO],
                desc: vec![false],
                unique: true,
            },
        };
        self.catalog(CatalogChange::CreateTableWithIndexes {
            table,
            indexes: vec![pk_index],
        });
    }

    fn index(&mut self, table: u32) {
        let id = self.indexes;
        self.indexes += 1;
        self.catalog(CatalogChange::CreateIndex(IndexDef {
            id: IndexId::new(id),
            name: format!("i{id}"),
            table: t(table),
            kind: rizzdb_core::IndexKind::Bitmap {
                columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
            },
        }));
    }

    fn commit(&mut self, mutations: Vec<RowMutation>) {
        self.records
            .push(commit(self.ts().get(), self.version, mutations));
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

/// 18 records over three tables and two indexes (the matrix history): t0 at 1, t1 at 4, index
/// 0 on t0 at 7, index 1 on t1 at 11, t2 at 13.
fn history() -> Log {
    let mut log = Log::default();
    log.table(); // 1
    log.commit(vec![put(0, 0, 0, 0)]); // 2
    log.commit(vec![put(0, 1, 1, 0)]); // 3
    log.table(); // 4
    log.commit(vec![put(1, 0, 0, 0)]); // 5
    log.commit(vec![put(0, 2, 2, 0), put(1, 1, 1, 0)]); // 6
    log.index(0); // 7
    log.commit(vec![put(0, 0, 0, 9)]); // 8
    log.commit(vec![put(1, 2, 2, 0)]); // 9
    log.commit(vec![del(0, 1)]); // 10
    log.index(1); // 11
    log.commit(vec![put(0, 3, 3, 0), del(1, 0)]); // 12
    log.table(); // 13
    log.commit(vec![put(2, 0, 0, 0)]); // 14
    log.commit(vec![put(1, 3, 3, 0)]); // 15
    log.commit(vec![put(0, 4, 4, 0)]); // 16
    log.commit(vec![put(0, 5, 5, 0)]); // 17
    log.commit(vec![put(1, 4, 4, 0)]); // 18
    log
}

// ---------------------------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------------------------

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn config(policy: InvalidRecordPolicy) -> DurableConfig {
    DurableConfig {
        segment_size: 512,
        invalid_record: policy,
        ..DurableConfig::default()
    }
}

fn open(vfs: &SimVfs) -> Result<MirroredDurable, Error> {
    MirroredDurable::open(shared(vfs), config(InvalidRecordPolicy::Fail))
}

fn open_stop(vfs: &SimVfs) -> Result<MirroredDurable, Error> {
    MirroredDurable::open(shared(vfs), config(InvalidRecordPolicy::StopBefore))
}

fn model(records: &[Record], ts: u64) -> DurableState {
    model_at(records, Timestamp::new(ts)).unwrap()
}

fn fixture(builder: &FixtureBuilder, seed: u64) -> SimVfs {
    let vfs = SimVfs::new(seed);
    builder.write(&vfs).unwrap();
    vfs
}

fn newest(vfs: &SimVfs) -> ManifestV2 {
    newest_valid_manifest(vfs, &vfs.list().unwrap())
        .unwrap()
        .unwrap()
}

/// Every manifest number in the directory.
fn manifest_numbers(vfs: &SimVfs) -> Vec<u64> {
    vfs.list()
        .unwrap()
        .iter()
        .filter_map(|n| parse_manifest_name(n))
        .collect()
}

/// Crashes the first recovery of `make()` at every operation (two crash seeds each) and
/// checks that the crashed directory then recovers to `expected` and is idempotent.
fn crash_every_operation(
    make: impl Fn() -> SimVfs,
    open_first: impl Fn(&SimVfs) -> Result<MirroredDurable, Error>,
    expected: &DurableState,
) -> u64 {
    let vfs = make();
    let start = vfs.ops();
    drop(open_first(&vfs).unwrap());
    let total = vfs.ops() - start;
    assert!(total > 5);
    for k in 0..total {
        for seed in [k, k + 7_919] {
            let vfs = make();
            vfs.halt_after(k);
            assert!(open_first(&vfs).is_err(), "op {k} of {total} halts");
            let crashed = vfs.crash(seed);
            let db = open_first(&crashed).unwrap();
            assert_eq!(db.state(), expected, "op {k}, seed {seed}");
            let again = open_first(&crashed.crash(seed)).unwrap();
            assert_eq!(again.state(), expected, "op {k}: second recovery");
            assert!(!again.recovery_report().checkpointed, "op {k}: idempotent");
        }
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Create
// ---------------------------------------------------------------------------------------------

#[test]
fn create_writes_a_manifest_and_an_empty_system_file() {
    let vfs = SimVfs::new(1);
    drop(MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap());
    assert_eq!(
        vfs.list().unwrap(),
        vec![
            file_name(FileId(1), FileKind::System),
            manifest_name(1),
            segment_name(Timestamp::new(1)),
        ]
    );
    let m = newest(&vfs);
    assert_eq!(m.n, 1);
    assert_eq!(m.next_file_id, FileId(1 + FILE_ID_LEASE));
    assert!(m.tables.is_empty());
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &DurableState::default());
    let r = db.recovery_report();
    assert!(!r.checkpointed);
    assert_eq!(r.components, 1);
    assert_eq!(
        manifest_numbers(&vfs),
        vec![1],
        "a clean open writes nothing"
    );
}

// ---------------------------------------------------------------------------------------------
// The recovery matrix
// ---------------------------------------------------------------------------------------------

/// A matrix case: the fixture, the expected `visible_ts`, records replayed, torn tail.
struct Case {
    name: &'static str,
    builder: FixtureBuilder,
    visible: u64,
    replayed: usize,
    torn: bool,
}

fn matrix() -> Vec<Case> {
    let r = history().records;
    let b = || FixtureBuilder::new(r.clone());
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
        // Code review of item 4: with the system at the WAL's end, the re-persist must still
        // write the lagging tables (the no-op test compares every component's point).
        Case {
            name: "system ahead, WAL ending at the system point",
            builder: b().system_at(18).table_at(t(0), 12).table_at(t(1), 15),
            visible: 18,
            replayed: 6,
            torn: false,
        },
        Case {
            name: "lagging table, torn tail at the system point",
            builder: b().system_at(17).table_at(t(0), 12).torn_tail(5),
            visible: 17,
            replayed: 5,
            torn: true,
        },
        Case {
            name: "empty tail",
            builder: b().system_at(18),
            visible: 18,
            replayed: 0,
            torn: false,
        },
        // Persisted derived entries hold the WAL; a `MirroredDurable` (no derived
        // components) replays from their point, skips every record its tables hold, and its
        // re-persist turns them `rebuild-required` and deletes their files.
        Case {
            name: "derived behind its table",
            builder: b().system_at(14).derived_at(I0, 9),
            visible: 18,
            replayed: 9,
            torn: false,
        },
        Case {
            name: "derived at checkpoint_ts",
            builder: b().system_at(12).derived_at(I1, 12),
            visible: 18,
            replayed: 6,
            torn: false,
        },
        Case {
            name: "derived ahead of its table",
            builder: b().system_at(14).table_at(t(0), 8).derived_at(I0, 12),
            visible: 18,
            replayed: 10,
            torn: false,
        },
        Case {
            name: "two derived at different points, torn tail",
            builder: b()
                .system_at(14)
                .derived_at(I0, 9)
                .derived_carried(I1, 12, 14)
                .torn_tail(5),
            visible: 17,
            replayed: 8,
            torn: true,
        },
    ]
}

const I0: RepKey = RepKey::Index(IndexId::new(2));
const I1: RepKey = RepKey::Index(IndexId::new(3));

/// Exit criterion 3 (log level): components at every mix of points recover to the model at
/// the recovered `visible_ts`, with the report's fields, and a second open changes nothing.
#[test]
fn recovery_matrix_matches_the_model() {
    let records = history().records;
    for case in matrix() {
        let vfs = fixture(&case.builder, 1);
        let chosen = newest(&vfs);
        let db = open(&vfs).unwrap();
        let expected = model(&records, case.visible);
        assert_eq!(db.state(), &expected, "{}", case.name);
        let r = db.recovery_report();
        assert_eq!(r.replayed, case.replayed, "{}", case.name);
        assert_eq!(r.torn_tail, case.torn, "{}", case.name);
        assert_eq!(
            r.checkpointed,
            case.replayed > 0 || case.torn,
            "{}",
            case.name
        );
        assert_eq!(r.min_replay_from, chosen.min_replay_from(), "{}", case.name);
        assert_eq!(
            r.components,
            1 + chosen.tables.len() + chosen.persisted_derived().count(),
            "{}",
            case.name
        );
        assert!(r.truncated.is_none(), "{}", case.name);
        drop(db);
        // The re-persisted manifest holds exactly the recovered state; nothing else remains.
        let (m, state) = manifest_state(&shared(&vfs)).unwrap();
        assert_eq!(m.checkpoint_ts.get(), case.visible, "{}", case.name);
        assert_eq!(state, expected, "{}", case.name);
        if case.replayed > 0 || case.torn {
            let mut left: Vec<String> = m.files().map(|(k, f)| file_name(f.id, k)).collect();
            left.push(manifest_name(m.n));
            left.push(segment_name(Timestamp::new(case.visible + 1)));
            left.sort();
            assert_eq!(vfs.list().unwrap(), left, "{}: exact directory", case.name);
        }
        let files = vfs.list().unwrap();
        let again = open(&vfs).unwrap();
        assert_eq!(again.state(), &expected, "{}", case.name);
        assert!(!again.recovery_report().checkpointed);
        assert_eq!(vfs.list().unwrap(), files, "{}: second open", case.name);
    }
}

/// The matrix cases with a crash at every operation of their recovery.
#[test]
fn slow_recovery_matrix_crash_at_every_operation() {
    let records = history().records;
    for case in matrix() {
        let expected = model(&records, case.visible);
        crash_every_operation(|| fixture(&case.builder, 3), open, &expected);
    }
}

// ---------------------------------------------------------------------------------------------
// Replay contiguity and history checks
// ---------------------------------------------------------------------------------------------

fn wal_corrupted(result: Result<MirroredDurable, Error>) -> String {
    match result {
        Err(Error::WalCorrupted { reason, .. }) => reason,
        Err(e) => panic!("expected WalCorrupted, got {e:?}"),
        Ok(db) => panic!("expected WalCorrupted, opened at {}", db.state().visible_ts),
    }
}

#[test]
fn replay_rejects_gaps_short_wals_and_history_mismatches() {
    let records = history().records;
    let b = || FixtureBuilder::new(records.clone());
    // A gap after min_replay_from.
    let vfs = fixture(&b().system_at(10).wal_from(12), 1);
    assert!(wal_corrupted(open(&vfs)).contains("expected <= 11"));
    // The WAL ends before a component's replay point.
    let vfs = fixture(&b().system_at(12).table_at(t(0), 6).wal_through(9), 1);
    let reason = wal_corrupted(open(&vfs));
    assert!(
        reason.contains("the WAL ends at 9 before component system's replay point 12"),
        "{reason}"
    );
    // A catalog record at or below the system component's point that differs from it.
    let vfs = fixture(&b().system_at(12).table_at(t(0), 6).wal_through(0), 1);
    let mut changed = records[6..].to_vec();
    if let Record::Catalog(c) = &mut changed[0]
        && let CatalogChange::CreateIndex(d) = &mut c.change
    {
        d.name = "renamed".to_owned();
    }
    write_wal(&vfs, &changed, 4, 0).unwrap();
    let reason = wal_corrupted(open(&vfs));
    assert!(
        reason.contains("catalog record at commit_ts 7")
            && reason.contains("catalog record differs from the system component"),
        "{reason}"
    );
    // A commit with a wrong catalog_version (a meta rule).
    let vfs = fixture(&b().system_at(10).wal_through(0), 1);
    let mut changed = records[10..].to_vec();
    if let Record::Commit(c) = &mut changed[1] {
        c.catalog_version = CatalogVersion::new(9);
    }
    write_wal(&vfs, &changed, 4, 0).unwrap();
    let reason = wal_corrupted(open(&vfs));
    assert!(
        reason.contains("commit record at commit_ts 12") && reason.contains("catalog version 9"),
        "{reason}"
    );
}

// ---------------------------------------------------------------------------------------------
// Row-level and commit-context validation
// ---------------------------------------------------------------------------------------------

/// `history()` with `extra` appended at 19 (the catalog version stays 5).
fn with_record_19(mutations: Vec<RowMutation>) -> Vec<Record> {
    let mut records = history().records;
    records.push(commit(19, 5, mutations));
    records
}

/// A fixture at 18 whose WAL holds record 19 only.
fn bad_fixture(records: &[Record]) -> SimVfs {
    fixture(&FixtureBuilder::new(records.to_vec()).system_at(18), 1)
}

/// Exit criterion 4 (log level): a delete of a missing row, a changed key and a duplicate key
/// fail recovery naming the record, the table, the `RowId`, the key and the rule; the same
/// record is skipped (recovery succeeds) for a table whose component is above it.
#[test]
fn row_level_violations_fail_naming_the_mutation() {
    let cases = [
        (
            del(0, 99),
            "RowId(99), key unknown: delete of a missing row",
        ),
        (
            put(0, 0, 77, 0),
            "RowId(0), key Int64(77): primary key changed (was 0)",
        ),
        (
            put(0, 50, 2, 0),
            "RowId(50), key Int64(2): duplicate primary key",
        ),
    ];
    for (bad, expected) in cases {
        let records = with_record_19(vec![bad.clone()]);
        let reason = wal_corrupted(open(&bad_fixture(&records)));
        for part in [
            "commit record at commit_ts 19 (txn 119, 1 mutations)",
            "table 0 \"t0\"",
            expected,
        ] {
            assert!(reason.contains(part), "{reason:?} lacks {part:?}");
        }
        // The same record against the full state gives the same verdict.
        let rule = model(&records, 18)
            .validate(&records[18])
            .unwrap_err()
            .to_string();
        assert!(reason.ends_with(&rule), "{reason:?} vs {rule:?}");

        // Table 0's component is above 19 (its file holds a valid record 19): skipped.
        let valid = with_record_19(vec![put(0, 0, 0, 1)]);
        let vfs = fixture(
            &FixtureBuilder::new(valid.clone())
                .system_at(18)
                .table_at(t(0), 19)
                .wal_through(18),
            1,
        );
        write_wal(&vfs, &records[18..], 4, 0).unwrap();
        let db = open(&vfs).unwrap();
        assert_eq!(db.state(), &model(&valid, 19), "{expected}: skipped");
    }
}

/// Review 13a-3: validation uses the record's own context.
#[test]
fn commit_context_validation_matches_the_full_state() {
    // A delete frees key 0 for an insert of another row in the same record.
    let records = with_record_19(vec![del(0, 0), put(0, 60, 0, 1)]);
    assert_eq!(model(&records, 18).validate(&records[18]), Ok(()));
    let db = open(&bad_fixture(&records)).unwrap();
    assert_eq!(db.state(), &model(&records, 19));
    // Two inserts of one new key: a duplicate, naming the second.
    let records = with_record_19(vec![put(0, 60, 100, 0), put(0, 61, 100, 0)]);
    let rule = model(&records, 18)
        .validate(&records[18])
        .unwrap_err()
        .to_string();
    assert!(rule.contains("RowId(61)") && rule.contains("duplicate primary key"));
    let reason = wal_corrupted(open(&bad_fixture(&records)));
    assert!(reason.ends_with(&rule), "{reason:?} vs {rule:?}");
}

/// Code review of item 4: one record whose mutations reach an applied table (with its own
/// context: a delete freeing a key for an insert) and a skipped one (its component is above the
/// record) validates and applies only the applied table's part; a duplicate in the applied
/// part still fails.
#[test]
fn commit_context_with_a_skipped_table() {
    let records = with_record_19(vec![del(0, 0), put(0, 60, 0, 1), put(1, 9, 9, 0)]);
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(18)
            .table_at(t(1), 19)
            .wal_through(18),
        1,
    );
    write_wal(&vfs, &records[18..], 4, 0).unwrap();
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 19));

    let valid = with_record_19(vec![put(0, 60, 100, 0), put(1, 9, 9, 0)]);
    let bad = with_record_19(vec![
        put(0, 60, 100, 0),
        put(0, 61, 100, 0),
        put(1, 9, 9, 0),
    ]);
    let vfs = fixture(
        &FixtureBuilder::new(valid)
            .system_at(18)
            .table_at(t(1), 19)
            .wal_through(18),
        1,
    );
    write_wal(&vfs, &bad[18..], 4, 0).unwrap();
    let reason = wal_corrupted(open(&vfs));
    assert!(
        reason.contains("RowId(61)") && reason.contains("duplicate primary key"),
        "{reason:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The operator option
// ---------------------------------------------------------------------------------------------

/// `history()` plus a bad record at 19 (a delete of a missing row) and two more at 20, 21; the
/// fixture at 16 has segments [17, 18], [19, 20], [21].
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
            .records_per_segment(2),
        5,
    )
}

fn expected_truncation() -> Truncation {
    Truncation {
        first_lost: Timestamp::new(19),
        last_lost: Timestamp::new(21),
        records_lost: 3,
        record: stop_records()[18].describe(),
        rule: "table 0 \"t0\", RowId(99), key unknown: delete of a missing row".to_owned(),
    }
}

/// Exit criterion 5 (log level): `StopBefore` recovers the state at `ts − 1`, reports the exact
/// loss, re-persists, keeps the report and moves the suffix aside; `Fail` then opens it; the
/// default is `Fail`.
#[test]
fn stop_before_truncates_reports_and_quarantines() {
    assert_eq!(
        DurableConfig::default().invalid_record,
        InvalidRecordPolicy::Fail
    );
    let records = stop_records();
    let vfs = stop_fixture();
    assert!(wal_corrupted(open(&vfs)).contains("delete of a missing row"));
    let db = open_stop(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
    let r = db.recovery_report().clone();
    assert_eq!(r.truncated, Some(expected_truncation()));
    assert!(r.checkpointed);
    let first = Timestamp::new(19);
    let lost = vec![
        report_name(first, 0, "done"),
        lost_segment_name(first, Timestamp::new(19), 0),
        lost_segment_name(first, Timestamp::new(21), 0),
    ];
    assert_eq!(r.lost_files, lost);
    let names = vfs.list().unwrap();
    assert!(lost.iter().all(|n| names.contains(n)));
    let segments: Vec<String> = list_segments(&vfs)
        .unwrap()
        .into_iter()
        .map(|(_, n)| n)
        .collect();
    assert_eq!(segments, vec![segment_name(first)], "fresh segment only");
    drop(db);
    // Reopen with `Fail`: the truncated state; the acknowledged loss is listed, not reported.
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
    assert_eq!(db.recovery_report().truncated, None);
    assert_eq!(db.recovery_report().lost_files, lost);
}

/// Code review of item 4: `StopBefore` with the system component at the recovered state and a
/// lagging table whose acknowledged records share the bad record's segment: the re-persist
/// writes the table before the quarantine, so the next open succeeds.
#[test]
fn stop_before_repersists_a_lagging_table_before_the_quarantine() {
    let records = stop_records();
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(18)
            .table_at(t(0), 16)
            .records_per_segment(3),
        5,
    );
    let db = open_stop(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
    assert!(db.recovery_report().checkpointed);
    assert_eq!(
        db.recovery_report()
            .truncated
            .as_ref()
            .map(|t| t.first_lost),
        Some(Timestamp::new(19))
    );
    drop(db);
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
}

/// A torn tail driven through `plan` → `replay` → `finish` without the
/// re-persist is refused (`Unsupported`) before `finish` creates the next segment. Without the
/// check, `finish` returned `Ok` and the next open failed with `WalCorrupted`: the torn
/// segment the replay still needs was then followed by the fresh one.
#[test]
fn finish_refuses_a_torn_tail_its_manifest_does_not_cover() {
    let b = FixtureBuilder::new(history().records)
        .system_at(10)
        .torn_tail(5);
    let vfs = fixture(&b, 1);
    let fs = shared(&vfs);
    let segments = list_segments(&vfs).unwrap();
    let mut plan = recovery::plan(&fs).unwrap();
    let mut checkpointer = plan.checkpointer(fs.clone());
    let mut target = FullStateTarget::open(&mut plan, &vfs).unwrap();
    let leased = recovery::extend_lease_before_replay(&plan, &mut checkpointer, None).unwrap();
    let replayed =
        recovery::replay(&vfs, &mut plan, &mut target, InvalidRecordPolicy::Fail).unwrap();
    assert!(replayed.torn_tail && replayed.replayed > 0, "{replayed:?}");
    match recovery::finish(&fs, plan, &replayed, &mut checkpointer, 512, false, leased) {
        Err(Error::Unsupported { message }) => assert!(message.contains("torn"), "{message}"),
        Err(e) => panic!("expected Unsupported, got {e:?}"),
        Ok(_) => {
            let next = open(&vfs).map(|_| ());
            panic!("finish returned Ok; the next open: {next:?}");
        }
    }
    assert_eq!(list_segments(&vfs).unwrap(), segments, "no segment created");
}

/// A torn tail with nothing replayed, where the full-state driver's write is
/// a no-op (every component already at the recovered point): the recovery succeeds and leaves
/// a manifest this process made durable (a loaded one is not known durable).
#[test]
fn a_full_state_recovery_of_a_torn_tail_with_nothing_replayed_makes_its_manifest_durable() {
    let fixture_case = fixture(
        &FixtureBuilder::new(history().records)
            .system_at(17)
            .torn_tail(5),
        1,
    );
    let empty = empty_database();
    let first = list_segments(&empty).unwrap()[0].1.clone();
    rewrite(&empty, &first, |data| {
        rizzdb_log::testing::patch_segment_format(data, 0);
    });
    for (case, vfs) in [("fixture at 17", fixture_case), ("empty database", empty)] {
        let before = manifest_state(&shared(&vfs)).unwrap().1;
        let r = rizzdb_log::testing::recover_full_state(
            &shared(&vfs),
            512,
            InvalidRecordPolicy::Fail,
            None,
        )
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert!(
            r.report.torn_tail && r.report.replayed == 0,
            "{case}: {:?}",
            r.report
        );
        assert!(
            r.checkpointer.is_durable(),
            "{case}: the manifest is not durable"
        );
        assert_eq!(r.state, before, "{case}: the same state");
        assert_eq!(
            manifest_state(&shared(&vfs)).unwrap().1,
            before,
            "{case}: the newest manifest's state"
        );
        drop(r);
        open(&vfs).unwrap_or_else(|e| panic!("{case}: reopen: {e:?}"));
    }
}

/// Batch A review, finding 4: a torn tail with nothing replayed and every component at the
/// recovered point, with no install by this process: `finish` must refuse, as the loaded
/// manifest is not known durable (decision-log row 108), although it covers the replay.
#[test]
fn finish_refuses_a_torn_tail_covered_only_by_the_loaded_manifest() {
    let b = FixtureBuilder::new(history().records)
        .system_at(17)
        .torn_tail(5);
    let vfs = fixture(&b, 1);
    let fs = shared(&vfs);
    let mut plan = recovery::plan(&fs).unwrap();
    let mut checkpointer = plan.checkpointer(fs.clone());
    let mut target = FullStateTarget::open(&mut plan, &vfs).unwrap();
    let replayed =
        recovery::replay(&vfs, &mut plan, &mut target, InvalidRecordPolicy::Fail).unwrap();
    assert!(replayed.torn_tail && replayed.replayed == 0, "{replayed:?}");
    assert!(!checkpointer.is_durable());
    assert!(checkpointer.current().min_replay_from() >= replayed.visible_ts);
    let r = recovery::finish(&fs, plan, &replayed, &mut checkpointer, 512, false, false);
    assert!(
        matches!(r, Err(Error::Unsupported { .. })),
        "{:?}",
        r.map(|_| ())
    );
}

/// A failing record older than a durable component's replay point cannot be dropped: `StopBefore`
/// fails as `Fail` does.
#[test]
fn stop_before_cannot_drop_a_record_a_component_holds() {
    let valid = with_record_19(vec![put(1, 9, 9, 0)]);
    let vfs = fixture(
        &FixtureBuilder::new(valid)
            .system_at(18)
            .table_at(t(1), 19)
            .wal_through(18),
        1,
    );
    let bad = with_record_19(vec![del(0, 99)]);
    write_wal(&vfs, &bad[18..], 4, 0).unwrap();
    assert!(wal_corrupted(open_stop(&vfs)).contains("delete of a missing row"));
}

/// A crash at every operation of the stop-before recovery (the re-persist, the side file, each
/// rename, the acknowledgement, the fresh segment, cleanup): `StopBefore` then yields the same
/// truncated state; `Fail` either the same `WalCorrupted` (the bad segment not yet moved) or
/// the truncated state; the loss is reported from the side file once it is durable.
#[test]
fn slow_stop_before_crash_at_every_operation() {
    let records = stop_records();
    let expected = model(&records, 18);
    let truncation = expected_truncation();
    let vfs = stop_fixture();
    let start = vfs.ops();
    drop(open_stop(&vfs).unwrap());
    let total = vfs.ops() - start;
    let (mut failed, mut opened, mut pending_seen) = (0, 0, 0);
    for k in 0..total {
        for seed in [k, k + 4_099] {
            let vfs = stop_fixture();
            vfs.halt_after(k);
            assert!(open_stop(&vfs).is_err(), "op {k} halts");
            let crashed = vfs.crash(seed);
            let names = crashed.list().unwrap();
            let pending = names.iter().any(|n| n.ends_with(".report"));
            let done = names.iter().any(|n| n.ends_with(".done"));
            pending_seen += usize::from(pending);
            // `Fail` on one copy.
            match open(&crashed.crash(seed)) {
                Err(Error::WalCorrupted { reason, .. }) => {
                    assert!(reason.contains("delete of a missing row"), "op {k}");
                    failed += 1;
                }
                Ok(db) => {
                    assert_eq!(
                        db.state(),
                        &expected,
                        "op {k}: Fail opens the truncated state"
                    );
                    let reported = db.recovery_report().truncated.clone();
                    assert_eq!(reported, pending.then(|| truncation.clone()), "op {k}");
                    opened += 1;
                }
                Err(e) => panic!("op {k}: {e:?}"),
            }
            // `StopBefore` on another.
            let db = open_stop(&crashed).unwrap();
            assert_eq!(db.state(), &expected, "op {k}");
            let reported = db.recovery_report().truncated.clone();
            assert_eq!(reported, (!done).then(|| truncation.clone()), "op {k}");
            drop(db);
            let db = open(&crashed).unwrap();
            assert_eq!(db.state(), &expected, "op {k}: settled");
            assert_eq!(db.recovery_report().truncated, None, "op {k}: acknowledged");
        }
    }
    assert!(
        failed > 0 && opened > 0 && pending_seen > 0,
        "{failed} {opened} {pending_seen}"
    );
}

/// Two truncations at the same `first_lost` (the second after new commits reached the WAL
/// again) produce distinct report and quarantine names.
#[test]
fn successive_truncations_use_distinct_names() {
    let vfs = stop_fixture();
    drop(open_stop(&vfs).unwrap());
    // The row-free durable layer checks only meta rules: the bad record is acknowledged again.
    let opened = MirroredDurable::open(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap();
    let (mut durable, _, _) = opened.into_parts();
    durable.commit(&commit(19, 5, vec![del(0, 98)])).unwrap();
    durable
        .commit(&commit(20, 5, vec![put(0, 80, 80, 0)]))
        .unwrap();
    drop(durable);
    let db = open_stop(&vfs).unwrap();
    let t = db.recovery_report().truncated.clone().unwrap();
    assert_eq!(
        (t.first_lost.get(), t.last_lost.get(), t.records_lost),
        (19, 20, 2)
    );
    let first = Timestamp::new(19);
    let names = vfs.list().unwrap();
    for n in [
        report_name(first, 0, "done"),
        report_name(first, 1, "done"),
        lost_segment_name(first, first, 0),
        lost_segment_name(first, first, 1),
    ] {
        assert!(names.contains(&n), "{n} in {names:?}");
    }
    assert_eq!(db.state(), &model(&stop_records(), 18));
}

// ---------------------------------------------------------------------------------------------
// Lease, newer manifests and orphans
// ---------------------------------------------------------------------------------------------

/// Review 13a-2.4: the pre-replay lease extension is written once, before replay, and sized
/// for the spills; recovery's ids are above every id on disk; no record bytes, no extension.
#[test]
fn the_pre_replay_lease_is_written_once_before_replay() {
    let builder = FixtureBuilder::new(history().records).system_at(10);
    let vfs = fixture(&builder, 1);
    // A file of an earlier, uninstalled checkpoint with a high id inside the lease.
    let orphan = FileId(700);
    let mut w = SmallFileWriter::create(&vfs, FileKind::Table, orphan).unwrap();
    w.append(b"x").unwrap();
    w.finish(0).unwrap();
    vfs.sync_dir().unwrap();
    let plan = recovery::plan(&shared(&vfs)).unwrap();
    let bytes = plan.replay_bytes();
    assert!(bytes > 0);
    assert_eq!(plan.pre_replay_lease(None), Some(FILE_ID_LEASE));
    assert_eq!(
        plan.pre_replay_lease(Some(64)),
        Some(FILE_ID_LEASE + 4 * bytes.div_ceil(64))
    );
    let db = open(&vfs).unwrap();
    // MANIFEST-1 (chosen), MANIFEST-2 (the extension), MANIFEST-3 (the re-persist).
    let m = newest(&vfs);
    assert_eq!(m.n, 3);
    assert!(
        m.files().all(|(_, f)| f.id > orphan),
        "allocations above the disk"
    );
    assert!(m.next_file_id.0 >= 701 + FILE_ID_LEASE);
    assert_eq!(
        db.recovery_report().orphans_deleted,
        vec![file_name(orphan, FileKind::Table)]
    );
    drop(db);
    // Nothing to replay: no manifest at all.
    drop(open(&vfs).unwrap());
    assert_eq!(manifest_numbers(&vfs), vec![3]);
}

/// Exit criterion 7 (recovery part): with a manifest numbered above the chosen one, recovery
/// deletes no orphan (reported as kept) and the process keeps that manifest; a later recovery
/// that writes a manifest deletes them. Files at or above `next_file_id` are reported and
/// left by that process (one restart of inspection, ADR-0012).
#[test]
fn orphans_are_kept_while_a_newer_manifest_exists() {
    let records = history().records;
    let vfs = fixture(
        &FixtureBuilder::new(records[..16].to_vec()).system_at(10),
        1,
    );
    let write = |id: u64| {
        let mut w = SmallFileWriter::create(&vfs, FileKind::Table, FileId(id)).unwrap();
        w.append(b"x").unwrap();
        w.finish(0).unwrap();
    };
    write(600); // an orphan
    write(5_000); // at or above next_file_id: not from this protocol
    vfs.create(&manifest_name(9))
        .unwrap()
        .append(b"torn")
        .unwrap();
    vfs.sync_dir().unwrap();
    let orphan = file_name(FileId(600), FileKind::Table);
    let newer = file_name(FileId(5_000), FileKind::Table);
    let mut db = open(&vfs).unwrap();
    let r = db.recovery_report().clone();
    assert_eq!(r.newer_files, vec![newer.clone(), manifest_name(9)]);
    assert!(r.orphans_deleted.is_empty());
    assert!(r.orphans_kept.contains(&orphan));
    assert!(vfs.list().unwrap().contains(&manifest_name(9)));
    db.commit(records[16].clone()).unwrap();
    db.checkpoint().unwrap();
    assert!(
        vfs.list().unwrap().contains(&manifest_name(9)),
        "kept by this process"
    );
    db.commit(records[17].clone()).unwrap();
    drop(db);
    assert!(
        vfs.list().unwrap().contains(&newer),
        "left by the first process"
    );
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
    // The first recovery's lease started above every id on disk, so the next recovery that
    // writes a manifest treats the formerly newer file as an orphan too.
    assert_eq!(db.recovery_report().orphans_deleted, vec![orphan, newer]);
    assert!(!vfs.list().unwrap().contains(&manifest_name(9)));
}

/// Code review of item 4: without a newer manifest, a file at or above the chosen manifest's
/// `next_file_id` is reported and left by the recovery that finds it (although its lease
/// extension raised `next_file_id` above it), and deleted by the next one that writes a
/// manifest.
#[test]
fn a_file_above_the_lease_is_left_by_the_recovery_that_finds_it() {
    let records = history().records;
    let vfs = fixture(
        &FixtureBuilder::new(records[..16].to_vec()).system_at(10),
        1,
    );
    let mut w = SmallFileWriter::create(&vfs, FileKind::Table, FileId(5_000)).unwrap();
    w.append(b"x").unwrap();
    w.finish(0).unwrap();
    vfs.sync_dir().unwrap();
    let newer = file_name(FileId(5_000), FileKind::Table);
    let mut db = open(&vfs).unwrap();
    let r = db.recovery_report().clone();
    assert!(r.checkpointed);
    assert_eq!(r.newer_files, vec![newer.clone()]);
    assert!(!r.orphans_deleted.contains(&newer), "{r:?}");
    assert!(vfs.list().unwrap().contains(&newer), "left");
    db.commit(records[16].clone()).unwrap();
    drop(db);
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 17));
    assert_eq!(db.recovery_report().orphans_deleted, vec![newer.clone()]);
    assert!(!vfs.list().unwrap().contains(&newer));
}

// ---------------------------------------------------------------------------------------------
// The format check: one check per kind, no refusal weakened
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

/// Replaces `name`'s content by `f` of it (synced).
fn rewrite(vfs: &SimVfs, name: &str, f: impl FnOnce(&mut Vec<u8>)) {
    let mut data = vfs.open(name).unwrap().read_all().unwrap();
    f(&mut data);
    vfs.remove(name).unwrap();
    let mut file = vfs.create(name).unwrap();
    file.append(&data).unwrap();
    file.sync().unwrap();
    vfs.sync_dir().unwrap();
}

/// Writes `bytes` as file `name` (synced).
fn put_file(vfs: &SimVfs, name: &str, bytes: &[u8]) {
    let mut file = vfs.create(name).unwrap();
    file.append(bytes).unwrap();
    file.sync().unwrap();
    vfs.sync_dir().unwrap();
}

/// A current database of `history()`: the fixture's manifest 1 (the system at 0) and its WAL.
fn current_fixture() -> SimVfs {
    fixture(&FixtureBuilder::new(history().records), 1)
}

/// Writes a snapshot-only copy of the newest valid manifest one number above it (the same
/// state, valid) and returns its name.
fn copy_newest_manifest_above(vfs: &SimVfs) -> String {
    let mut m = newest(vfs);
    m.n += 1;
    let name = manifest_name(m.n);
    put_file(vfs, &name, &m.encode(0x29a).unwrap());
    name
}

/// `open` fails with an error `open_err` accepts, `create` with one `create_err` accepts, and,
/// with `unchanged`, neither changes the directory listing or any file's bytes (with
/// `unchanged` false, open may extend the lease but changes no WAL segment).
fn assert_refused_by_both(
    vfs: &SimVfs,
    case: &str,
    open_err: impl Fn(&Error) -> bool,
    create_err: impl Fn(&Error) -> bool,
    unchanged: bool,
) {
    let files = snapshot(vfs);
    let segments = |s: &[(String, Vec<u8>)]| {
        s.iter()
            .filter(|(n, _)| n.starts_with("wal-"))
            .cloned()
            .collect::<Vec<_>>()
    };
    match open(vfs) {
        Err(e) => assert!(open_err(&e), "{case}: open: {e:?}"),
        Ok(_) => panic!("{case}: open succeeded"),
    }
    if unchanged {
        assert_eq!(snapshot(vfs), files, "{case}: open changed the directory");
    } else {
        assert_eq!(
            segments(&snapshot(vfs)),
            segments(&files),
            "{case}: open changed a segment"
        );
    }
    let files = snapshot(vfs);
    match MirroredDurable::create(shared(vfs), config(InvalidRecordPolicy::Fail)) {
        Err(e) => assert!(create_err(&e), "{case}: create: {e:?}"),
        Ok(_) => panic!("{case}: create succeeded"),
    }
    assert_eq!(snapshot(vfs), files, "{case}: create changed the directory");
}

/// The manifest format bytes of the table test: every older one, and newer ones.
const OTHER_MANIFEST_FORMATS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 255];

/// Format check (manifest): the newest manifest's format byte patched to 1–9, 11 or
/// 255 (CRC left invalid), or to 0 with a valid CRC over the whole file, alone or above an
/// older valid manifest, is `UnsupportedFormat` at `open` (never a fallback to the older
/// manifest, never a torn file); `create` says `DatabaseExists` for an older format and returns
/// the error for a newer one; nothing changes. Pre-rename `NXMAN\0\0` manifests (formats 1–8)
/// follow the same refusal rule (ADR-0053).
#[test]
fn a_manifest_of_another_format_is_refused_on_its_format_byte() {
    // The fixture with its copy above opens: the refusals below are the format byte's.
    let vfs = current_fixture();
    copy_newest_manifest_above(&vfs);
    drop(open(&vfs).unwrap());
    for above_older in [false, true] {
        for found in OTHER_MANIFEST_FORMATS {
            let vfs = current_fixture();
            let name = copy_newest_manifest_above(&vfs);
            if !above_older {
                vfs.remove(&manifest_name(1)).unwrap();
                vfs.sync_dir().unwrap();
            }
            rewrite(&vfs, &name, |data| {
                rizzdb_log::testing::rewrite_manifest_format(data, found);
                if found == 0 {
                    rizzdb_log::testing::seal_manifest_crc(data);
                }
            });
            let refused = |e: &Error| {
                matches!(e, Error::UnsupportedFormat { file, kind: FormatKind::Manifest, found: f, expected: 10 }
                    if *file == name && *f == u32::from(found))
            };
            assert_refused_by_both(
                &vfs,
                &format!("format {found}, above an older one {above_older}"),
                refused,
                |e| {
                    if found < 10 {
                        matches!(e, Error::DatabaseExists)
                    } else {
                        refused(e)
                    }
                },
                true,
            );
        }
        for found in [1u8, 8] {
            let vfs = current_fixture();
            let name = copy_newest_manifest_above(&vfs);
            if !above_older {
                vfs.remove(&manifest_name(1)).unwrap();
                vfs.sync_dir().unwrap();
            }
            rewrite(&vfs, &name, |data| {
                rizzdb_log::testing::rewrite_manifest_legacy_nx(data, found);
            });
            let refused = |e: &Error| {
                matches!(e, Error::UnsupportedFormat { file, kind: FormatKind::Manifest, found: f, expected: 10 }
                    if *file == name && *f == u32::from(found))
            };
            assert_refused_by_both(
                &vfs,
                &format!("legacy NXMAN format {found}, above an older one {above_older}"),
                refused,
                |e| matches!(e, Error::DatabaseExists),
                true,
            );
        }
    }
}

/// The torn manifests of the byte-7-0 row, from a real manifest's bytes: the magic's first five
/// bytes followed by zeros (bytes 5 and 6 of the magic are zero, so the 7-byte prefix matches
/// with byte 7 = 0) at lengths 8, 512 and the real manifest's, and the real manifest with byte
/// 7 = 0 and its CRC left invalid.
fn torn_byte_7_0_manifests(real: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut cases = Vec::new();
    for len in [8, 512, real.len()] {
        let mut bytes = rizzdb_log::manifest::MANIFEST_V10_MAGIC[..5].to_vec();
        bytes.resize(len, 0);
        cases.push((format!("magic's first five bytes, zeros to {len}"), bytes));
    }
    let mut bytes = real.to_vec();
    rizzdb_log::testing::rewrite_manifest_format(&mut bytes, 0);
    cases.push(("byte 7 = 0, CRC invalid".to_owned(), bytes));
    cases
}

/// Format check (manifest byte 7 = 0): a manifest whose byte 7 is 0 keeps the CRC-first
/// rule of formats 0–7, so a torn one is a torn file. Above a valid manifest it is skipped:
/// `open` recovers the state it recovers without it, twice, and `create` says `DatabaseExists`.
/// Alone, the directory gets the manifest-less outcome: with the WAL's data, `ManifestMissing`
/// at `open` and `DatabaseExists` at `create`, nothing changed; with no data (a header-only
/// segment and `<1>.sys`), `NotADatabase` at `open`, nothing changed, and `create` removes the
/// leftovers (the torn manifest among them) and bootstraps.
#[test]
fn a_torn_manifest_whose_format_byte_is_0_is_a_torn_file() {
    let real = {
        let vfs = current_fixture();
        vfs.open(&manifest_name(1)).unwrap().read_all().unwrap()
    };
    let expected = model(&history().records, 18);
    for (case, bytes) in torn_byte_7_0_manifests(&real) {
        // Above the fixture's valid manifest 1.
        let vfs = current_fixture();
        put_file(&vfs, &manifest_name(2), &bytes);
        for _ in 0..2 {
            let db = open(&vfs).unwrap_or_else(|e| panic!("{case}: open: {e:?}"));
            assert_eq!(db.state(), &expected, "{case}");
        }
        assert!(
            matches!(
                MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)),
                Err(Error::DatabaseExists)
            ),
            "{case}"
        );

        // Alone, with the WAL's data.
        let vfs = current_fixture();
        vfs.remove(&manifest_name(1)).unwrap();
        put_file(&vfs, &manifest_name(2), &bytes);
        assert_refused_by_both(
            &vfs,
            &format!("{case}, alone"),
            |e| matches!(e, Error::ManifestMissing),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );

        // Alone, without data.
        let vfs = empty_database();
        vfs.remove(&manifest_name(1)).unwrap();
        put_file(&vfs, &manifest_name(2), &bytes);
        let files = snapshot(&vfs);
        assert!(
            matches!(open(&vfs), Err(Error::NotADatabase)),
            "{case}, alone, no data"
        );
        assert_eq!(snapshot(&vfs), files, "{case}: open changed the directory");
        drop(MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap());
        assert_eq!(
            vfs.list().unwrap(),
            vec![
                file_name(FileId(1), FileKind::System),
                manifest_name(1),
                segment_name(Timestamp::new(1)),
            ],
            "{case}: the leftovers removed, a new database"
        );
        assert_eq!(open(&vfs).unwrap().state(), &DurableState::default());
    }
}

/// Format check (manifest-less directories): without a valid manifest, a directory that
/// holds data is `ManifestMissing` at `open` (no per-format error any more) and
/// `DatabaseExists` at `create`, and neither changes anything: a P0 checkpoint name above
/// timestamp 0, a `.seg` leftover, a P0 segment (format byte 1) with frames or a torn first
/// frame, an older (2–5) or newer (7, 255) segment with data or header only, and a current
/// segment whose frames are all of payload format 0–5, 7 or 255.
#[test]
fn a_manifestless_directory_that_holds_data_is_refused() {
    // The WAL of `history()` without its manifest; `f` makes the case of it.
    let wal_case = |f: &dyn Fn(&SimVfs)| {
        let vfs = current_fixture();
        for name in vfs.list().unwrap() {
            if !name.starts_with("wal-") {
                vfs.remove(&name).unwrap();
            }
        }
        for (_, name) in list_segments(&vfs).unwrap().into_iter().skip(1) {
            vfs.remove(&name).unwrap();
        }
        vfs.sync_dir().unwrap();
        f(&vfs);
        vfs
    };
    let first = segment_name(Timestamp::new(1));
    let segment_format = |format: u8, header_only: bool| {
        let first = first.clone();
        move |vfs: &SimVfs| {
            rewrite(vfs, &first, |data| {
                if header_only {
                    data.truncate(rizzdb_log::wal::HEADER_LEN);
                }
                rizzdb_log::testing::patch_segment_format(data, format);
            });
        }
    };
    let mut cases: Vec<(String, SimVfs)> = Vec::new();
    let only = |name: &str, bytes: &[u8]| {
        let vfs = SimVfs::new(1);
        put_file(&vfs, name, bytes);
        vfs
    };
    cases.push((
        "a P0 checkpoint name".to_owned(),
        only(
            &rizzdb_log::testing::checkpoint_name(Timestamp::new(8)),
            b"a P0 checkpoint",
        ),
    ));
    cases.push((
        "a .seg leftover".to_owned(),
        only("00000000000000000005.seg", b"an older projection file"),
    ));
    cases.push((
        "a P0 segment with frames".to_owned(),
        wal_case(&segment_format(1, false)),
    ));
    cases.push((
        "a P0 segment, its first frame torn".to_owned(),
        wal_case(&|vfs| {
            segment_format(1, false)(vfs);
            rewrite(vfs, &first, |data| data.truncate(16 + 5));
        }),
    ));
    for format in [2u8, 3, 4, 5, 6, 7, 8, 10, 255] {
        cases.push((
            format!("a segment of format {format} with data"),
            wal_case(&segment_format(format, false)),
        ));
        cases.push((
            format!("a header-only segment of format {format}"),
            wal_case(&segment_format(format, true)),
        ));
    }
    cases.push((
        "a legacy NXWAL format 6 segment with data".to_owned(),
        wal_case(&|vfs| {
            rewrite(vfs, &first, |data| {
                rizzdb_log::testing::patch_segment_legacy_nx(data, 6);
            });
        }),
    ));
    for payload in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 255] {
        cases.push((
            format!("a current segment of payload format {payload}"),
            wal_case(&|vfs| {
                rewrite(vfs, &first, |data| {
                    rizzdb_log::testing::patch_payload_format(data, None, payload);
                });
            }),
        ));
    }
    for (case, vfs) in &cases {
        assert_refused_by_both(
            vfs,
            case,
            |e| matches!(e, Error::ManifestMissing),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );
    }
}

/// A database of this binary with no commit: its only WAL segment is header-only (frameless).
fn empty_database() -> SimVfs {
    let vfs = SimVfs::new(1);
    drop(MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap());
    vfs
}

/// `e` is `UnsupportedFormat` of `kind` naming `file`, with format byte `found`.
fn unsupported(e: &Error, file: &str, kind: FormatKind, found: u8) -> bool {
    let exp = match kind {
        FormatKind::WalSegment => u32::from(rizzdb_log::wal::SEGMENT_FORMAT),
        FormatKind::RecordPayload => u32::from(rizzdb_log::codec::FORMAT_VERSION),
        FormatKind::Manifest => u32::from(rizzdb_log::manifest::MANIFEST_V10_MAGIC[7]),
    };
    matches!(e, Error::UnsupportedFormat { file: f, kind: k, found: n, expected }
        if f == file && *k == kind && *n == u32::from(found) && *expected == exp)
}

/// Format check (WAL segments under a current manifest): the only (frameless) segment,
/// header-only or with a zero tail to the segment size (a preallocated one), or a later one
/// whose header is patched to format 2–6, 8 or 255 (CRC recomputed), legacy `NXWAL` format 6,
/// and a segment whose byte 7 is 1 (header-only, with a zero tail, or with frames), are
/// `UnsupportedFormat` at `plan` and `open` before anything is written, `DatabaseExists` at
/// `create`, nothing changed; the last, frameless segment with byte 7 = 0 (invalid, zeros
/// after the header) is a torn tail.
#[test]
fn a_segment_of_another_format_is_refused_under_a_manifest() {
    let first = segment_name(Timestamp::new(1));
    let later = segment_name(Timestamp::new(5));
    let mut cases: Vec<(String, SimVfs, String, u8)> = Vec::new();
    for found in [2u8, 3, 4, 5, 6, 7, 8, 10, 255] {
        let vfs = empty_database();
        rewrite(&vfs, &first, |data| {
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("the only segment, format {found}"),
            vfs,
            first.clone(),
            found,
        ));
        // The same with a zero tail to the segment size (a preallocated segment).
        let vfs = empty_database();
        rewrite(&vfs, &first, |data| {
            data.resize(512, 0);
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("the only segment, zero tail, format {found}"),
            vfs,
            first.clone(),
            found,
        ));
        let vfs = current_fixture();
        rewrite(&vfs, &later, |data| {
            rizzdb_log::testing::patch_segment_format(data, found);
        });
        cases.push((
            format!("a later segment, format {found}"),
            vfs,
            later.clone(),
            found,
        ));
    }
    let vfs = current_fixture();
    rewrite(&vfs, &later, |data| {
        rizzdb_log::testing::patch_segment_legacy_nx(data, 6);
    });
    cases.push((
        "a later legacy NXWAL format 6 segment".to_owned(),
        vfs,
        later.clone(),
        6,
    ));
    let vfs = empty_database();
    rewrite(&vfs, &first, |data| data[7] = 1);
    cases.push(("a header-only P0 segment".to_owned(), vfs, first.clone(), 1));
    let vfs = empty_database();
    rewrite(&vfs, &first, |data| {
        data.resize(512, 0);
        data[7] = 1;
    });
    cases.push((
        "a header-only P0 segment, zero tail".to_owned(),
        vfs,
        first.clone(),
        1,
    ));
    for name in [&first, &later] {
        let vfs = current_fixture();
        rewrite(&vfs, name, |data| data[7] = 1);
        cases.push((
            format!("{name} with frames, byte 7 = 1"),
            vfs,
            name.clone(),
            1,
        ));
    }
    for (case, vfs, file, found) in &cases {
        // `plan` classifies every segment the replay will read, before anything is written.
        let files = snapshot(vfs);
        match recovery::plan(&shared(vfs)) {
            Err(e) => assert!(
                unsupported(&e, file, FormatKind::WalSegment, *found),
                "{case}: plan: {e:?}"
            ),
            Ok(_) => panic!("{case}: plan succeeded"),
        }
        assert_eq!(snapshot(vfs), files, "{case}: plan changed the directory");
        assert_refused_by_both(
            vfs,
            case,
            |e| unsupported(e, file, FormatKind::WalSegment, *found),
            |e| matches!(e, Error::DatabaseExists),
            true,
        );
    }
    // The last, frameless segment with byte 7 = 0: a torn tail, as before.
    let vfs = empty_database();
    rewrite(&vfs, &first, |data| {
        rizzdb_log::testing::patch_segment_format(data, 0);
    });
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &DurableState::default());
    drop(db);
    assert!(matches!(
        MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)),
        Err(Error::DatabaseExists)
    ));
}

/// The format bytes of the covered-segment tests: older (2–8) and newer (10), CRC recomputed,
/// and P0 (1).
const COVERED_FORMATS: [u8; 9] = [2, 3, 4, 5, 6, 7, 8, 10, 1];

/// Sets a segment's format byte to `found` (for 2 to 255 with the header CRC recomputed).
fn patch_format(data: &mut [u8], found: u8) {
    if found == 1 {
        data[7] = 1;
    } else {
        rizzdb_log::testing::patch_segment_format(data, found);
    }
}

/// `replay_bytes` runs the classifier on every segment it will read: a segment wholly below
/// the manifest's replay start is not read, so a header of
/// another format there (older 2–5, newer 7, P0 1) does not prevent `plan` or `open`. The
/// fixture's components are at 16 and its WAL holds every record from 1 in segments 1, 5, 9,
/// 13 and 17; the first four are covered (13's successor starts at 17, the first record
/// replayed). The patched segment is the first, a middle and the last covered one.
#[test]
fn a_covered_segment_of_another_format_is_not_read() {
    let builder = FixtureBuilder::new(history().records)
        .system_at(16)
        .wal_from(1);
    let starts = |vfs: &SimVfs| -> Vec<u64> {
        list_segments(vfs)
            .unwrap()
            .into_iter()
            .map(|(ts, _)| ts.get())
            .collect()
    };
    let vfs = fixture(&builder, 1);
    assert_eq!(starts(&vfs), [1, 5, 9, 13, 17]);
    assert_eq!(
        recovery::plan(&shared(&vfs))
            .unwrap()
            .report
            .min_replay_from,
        Timestamp::new(16)
    );
    let expected = model(&history().records, 18);
    assert_eq!(open(&vfs).unwrap().state(), &expected);
    for covered in [1u64, 9, 13] {
        for found in COVERED_FORMATS {
            let case = format!("segment {covered}, format {found}");
            let vfs = fixture(&builder, 1);
            rewrite(&vfs, &segment_name(Timestamp::new(covered)), |data| {
                patch_format(data, found);
            });
            let p = recovery::plan(&shared(&vfs)).unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert_eq!(p.report.min_replay_from, Timestamp::new(16), "{case}");
            let db = open(&vfs).unwrap_or_else(|e| panic!("{case}: open: {e:?}"));
            assert_eq!(db.state(), &expected, "{case}");
            assert_eq!(db.recovery_report().replayed, 2, "{case}");
        }
    }
    // The first segment read (17) of another format is refused: the skip is the coverage's.
    for found in COVERED_FORMATS {
        let vfs = fixture(&builder, 1);
        let name = segment_name(Timestamp::new(17));
        rewrite(&vfs, &name, |data| patch_format(data, found));
        match recovery::plan(&shared(&vfs)) {
            Err(e) => assert!(
                unsupported(&e, &name, FormatKind::WalSegment, found),
                "format {found}: {e:?}"
            ),
            Ok(_) => panic!("format {found}: plan succeeded"),
        }
    }
}

/// Format check (payload under a current manifest): one frame's payload format
/// byte patched to 0–5, 7 or 255 (frame CRC recomputed), the first frame of a segment or the
/// last frame of the last one, is `UnsupportedFormat` at `open` and `DatabaseExists` at
/// `create`; no segment changes (the open may extend the lease first).
#[test]
fn a_record_payload_of_another_format_is_refused_under_a_manifest() {
    let segments = list_segments(&current_fixture()).unwrap();
    let last = segments.last().unwrap().1.clone();
    for found in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 255] {
        for (name, frame) in [(segment_name(Timestamp::new(5)), 0), (last.clone(), 1)] {
            let vfs = current_fixture();
            rewrite(&vfs, &name, |data| {
                rizzdb_log::testing::patch_payload_format(data, Some(frame), found);
            });
            assert_refused_by_both(
                &vfs,
                &format!("{name} frame {frame}, payload format {found}"),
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
fn a_manifestless_header_followed_by_zeros_is_no_database() {
    let vfs = empty_database();
    let first = segment_name(Timestamp::new(1));
    for name in vfs.list().unwrap() {
        if name != first {
            vfs.remove(&name).unwrap();
        }
    }
    rewrite(&vfs, &first, |data| {
        data.truncate(rizzdb_log::wal::HEADER_LEN);
        data.resize(4096, 0);
    });
    assert!(matches!(open(&vfs), Err(Error::NotADatabase)));
    drop(MirroredDurable::create(shared(&vfs), config(InvalidRecordPolicy::Fail)).unwrap());
    assert_eq!(
        list_segments(&vfs).unwrap().len(),
        1,
        "a new segment replaced it"
    );
}

// ---------------------------------------------------------------------------------------------
// Persisted derived entries
// ---------------------------------------------------------------------------------------------

/// The fixture of the routing tests: the system and every table at 14, the index on t0
/// persisted at 9, index 1 on t1 persisted at 12.
fn derived_fixture() -> FixtureBuilder {
    FixtureBuilder::new(history().records)
        .system_at(14)
        .derived_at(I0, 9)
        .derived_at(I1, 12)
}

#[test]
fn fixture_builder_writes_persisted_derived_entries_and_files() {
    let vfs = fixture(&derived_fixture(), 1);
    let m = newest(&vfs);
    let points: Vec<(RepKey, Option<u64>)> = m
        .derived
        .iter()
        .map(|(k, s)| (*k, s.replay_from().map(Timestamp::get)))
        .collect();
    assert_eq!(points, [(I0, Some(9)), (I1, Some(12))]);
    assert_eq!(m.min_replay_from(), Timestamp::new(9));
    let names = vfs.list().unwrap();
    for (key, e) in m.persisted_derived() {
        let name = file_name(e.file.id, key.file_kind());
        assert!(names.contains(&name), "{name}");
        assert_eq!(vfs.open(&name).unwrap().len().unwrap(), e.file.len);
    }
    // The WAL starts after the lowest point, the index's.
    assert_eq!(list_segments(&vfs).unwrap()[0].0, Timestamp::new(10));

    // Invalid derived points are refused.
    let refused = |b: FixtureBuilder| match b.write(&SimVfs::new(1)) {
        Err(Error::InvalidRecord { reason }) => reason,
        other => panic!("expected InvalidRecord, got {other:?}"),
    };
    let b = || FixtureBuilder::new(history().records).system_at(14);
    assert!(refused(b().derived_carried(I1, 11, 13)).contains("changes between 11 and 13"));
    assert!(refused(b().derived_at(I1, 10)).contains("does not exist at 10"));
    assert!(refused(b().derived_at(I0, 15)).contains("system at 14"));
    assert!(refused(b().derived_carried(I0, 9, 8)).contains("written at 9, replay_from 8"));
}

/// Plan (recovery step 1): the catalog checks of kind 5 entries, `components` and the
/// pre-replay lease's derived term.
#[test]
fn plan_checks_and_counts_persisted_entries() {
    let vfs = fixture(&derived_fixture(), 1);
    let p = recovery::plan(&shared(&vfs)).unwrap();
    assert_eq!(p.report.components, 1 + 3 + 2);
    assert_eq!(p.report.min_replay_from, Timestamp::new(9));
    assert_eq!(p.pre_replay_lease(None), Some(FILE_ID_LEASE + 2));
    assert_eq!(
        p.pre_replay_lease(Some(1 << 40)),
        Some(FILE_ID_LEASE + 4 + 2)
    );

    // A manifest whose kind 5 entry predates its representation, or that lacks an entry for
    // a representation of the catalog, is a corrupted manifest (P3: a structure violation,
    // not a derived content failure).
    let chosen = newest(&vfs);
    let install = |m: &rizzdb_log::manifest::ManifestV2| {
        let vfs = fixture(&derived_fixture(), 1);
        let mut f = vfs.create(&manifest_name(m.n)).unwrap();
        f.append(&m.encode(vfs.random_u64()).unwrap()).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
        match recovery::plan(&shared(&vfs)) {
            Err(Error::CheckpointCorrupted { file, reason }) => {
                assert_eq!(file, manifest_name(m.n));
                reason
            }
            other => panic!("expected CheckpointCorrupted, got {:?}", other.map(|_| ())),
        }
    };
    let mut early = chosen.clone();
    early.n = 2;
    let Some(DerivedState::Persisted(e)) = early.derived.get_mut(&I0) else {
        panic!()
    };
    e.replay_from = Timestamp::new(6);
    assert_eq!(
        install(&early),
        "derived entry Index(IndexId(2)): replay_from 6 before its creation at 7"
    );
    let mut stranger = chosen.clone();
    stranger.n = 2;
    let entry = stranger.derived.remove(&I0).unwrap();
    stranger
        .derived
        .insert(RepKey::Index(IndexId::new(6)), entry);
    assert!(install(&stranger).contains("of the catalog has no derived entry"));
    // At its creation exactly is valid.
    let mut at_creation = chosen;
    at_creation.n = 2;
    let Some(DerivedState::Persisted(e)) = at_creation.derived.get_mut(&I0) else {
        panic!()
    };
    e.replay_from = Timestamp::new(7);
    let vfs = fixture(&derived_fixture(), 1);
    let mut f = vfs.create(&manifest_name(2)).unwrap();
    f.append(&at_creation.encode(vfs.random_u64()).unwrap())
        .unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    assert_eq!(
        recovery::plan(&shared(&vfs))
            .unwrap()
            .manifest
            .min_replay_from(),
        Timestamp::new(7)
    );
}

/// A [`FullStateTarget`] with persisted derived components at given points per table,
/// recording what replay validated and applied.
struct Routing {
    inner: FullStateTarget,
    derived: Vec<(TableId, Timestamp)>,
    validated: Vec<u64>,
    /// `(ts, prevs all None)`.
    applied: Vec<(u64, bool)>,
}

impl ReplayTarget for Routing {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.inner.replay_from(table)
    }

    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.derived
            .iter()
            .filter(|(t, _)| *t == table)
            .map(|(_, r)| *r)
            .min()
    }

    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<(), Error> {
        self.inner.create_table(def, ts)
    }

    fn alter_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<(), Error> {
        self.inner.alter_table(def, ts)
    }

    fn validate(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
    ) -> Result<Result<ResolvedRows, rizzdb_log::ReplayValidationError>, Error> {
        self.validated.push(ts.get());
        self.inner.validate(ts, record)
    }

    fn apply(&mut self, record: &CommitRecord, rows: &ResolvedRows) -> Result<(), Error> {
        assert_eq!(rows.prevs.len(), record.mutations.len());
        assert_eq!(rows.images.len(), record.mutations.len());
        self.applied.push((
            record.commit_ts.get(),
            rows.prevs.iter().all(Option::is_none),
        ));
        self.inner.apply(record, rows)
    }
}

fn route(vfs: &SimVfs, derived: Vec<(TableId, Timestamp)>) -> (Routing, recovery::Replayed) {
    let mut p = recovery::plan(&shared(vfs)).unwrap();
    let inner = FullStateTarget::open(&mut p, vfs).unwrap();
    let mut target = Routing {
        inner,
        derived,
        validated: Vec::new(),
        applied: Vec::new(),
    };
    let replayed = recovery::replay(vfs, &mut p, &mut target, InvalidRecordPolicy::Fail).unwrap();
    (target, replayed)
}

/// Replay routing: a record is validated only when one of its tables applies
/// it, and applied when a table or a persisted derived component over one of its tables
/// needs it; a derived-only record carries `prevs` that are all `None`; the WAL is read from
/// the lowest derived point; the meta state (`next_sequence` rises only for table-applied
/// mutations) equals the model's.
#[test]
fn replay_routes_records_to_derived_components() {
    let records = history().records;
    let expected = model(&records, 18);
    let vfs = fixture(&derived_fixture(), 1);
    let (target, replayed) = route(
        &vfs,
        vec![(t(0), Timestamp::new(9)), (t(1), Timestamp::new(12))],
    );
    // 10 (t0) and 12 (t0, t1) only for the index on t0 (index 1 on t1 is at 12); 14
    // (t2, its table at 14) nowhere; 15–18 for their tables.
    assert_eq!(target.validated, [15, 16, 17, 18]);
    let derived_only: Vec<u64> = target
        .applied
        .iter()
        .filter(|a| !target.validated.contains(&a.0))
        .map(|a| a.0)
        .collect();
    assert_eq!(derived_only, [10, 12]);
    assert_eq!(
        target.applied.iter().map(|a| a.0).collect::<Vec<_>>(),
        [10, 12, 15, 16, 17, 18]
    );
    // 10 and 12 delete rows (validated, their `prevs` would name them): not validated, all
    // `None`.
    assert!(target.applied[..2].iter().all(|a| a.1), "prevs all None");
    assert_eq!(replayed.replayed, 9, "records 10..=18");
    assert_eq!(replayed.visible_ts, Timestamp::new(18));
    assert_eq!(replayed.meta, expected.meta());
    assert_eq!(target.inner.into_state(&replayed), expected);

    // The default `derived_replay_from` (no derived components): the same WAL is read, the
    // tables apply what they need, nothing else is applied.
    let (target, replayed) = route(&vfs, Vec::new());
    assert_eq!(target.validated, [15, 16, 17, 18]);
    assert_eq!(
        target.applied.iter().map(|a| a.0).collect::<Vec<_>>(),
        [15, 16, 17, 18]
    );
    assert_eq!(replayed.meta, expected.meta());

    // A derived component ahead of its table: records the table applies are validated once,
    // whatever the derived point.
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(14)
            .table_at(t(0), 8)
            .derived_at(I0, 12),
        1,
    );
    let (target, replayed) = route(&vfs, vec![(t(0), Timestamp::new(12))]);
    assert_eq!(target.validated, [10, 12, 15, 16, 17, 18]);
    assert_eq!(
        target.applied.iter().map(|a| a.0).collect::<Vec<_>>(),
        [10, 12, 15, 16, 17, 18]
    );
    assert_eq!(replayed.meta, expected.meta());
    // A mixed record (item 3 review L3): t1 at 8, t0 at 14, the index on t0 at 9. Record 12
    // (a put into t0 and a delete from t1) is validated and applied for t1 (its `prevs` name
    // the deleted row) and reaches the index on t0 in the same apply (the engine side,
    // `engine_recovery_loads_derived_components_at_every_point`, checks the index's content);
    // 10 (t0 only) is derived-only and unvalidated.
    let vfs = fixture(
        &FixtureBuilder::new(records.clone())
            .system_at(14)
            .table_at(t(1), 8)
            .derived_at(I0, 9),
        1,
    );
    let (target, replayed) = route(&vfs, vec![(t(0), Timestamp::new(9))]);
    assert_eq!(target.validated, [9, 12, 15, 16, 17, 18]);
    // (`prevs` are `None` for inserts too: only 12's delete names a previous version.)
    assert_eq!(
        target.applied,
        [
            (9, true),
            (10, true),
            (12, false),
            (15, true),
            (16, true),
            (17, true),
            (18, true)
        ]
    );
    let derived_only: Vec<u64> = target
        .applied
        .iter()
        .filter(|a| !target.validated.contains(&a.0))
        .map(|a| a.0)
        .collect();
    assert_eq!(derived_only, [10]);
    assert_eq!(replayed.meta, expected.meta());
    assert_eq!(target.inner.into_state(&replayed), expected);
}

/// A `MirroredDurable` over a database with persisted derived entries recovers the model,
/// re-persists them as `rebuild-required` and deletes their files; a crash at every operation
/// of that recovery recovers the same state.
#[test]
fn a_full_state_recovery_releases_persisted_derived_entries() {
    let records = history().records;
    let vfs = fixture(&derived_fixture(), 1);
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &model(&records, 18));
    let r = db.recovery_report().clone();
    assert!(r.checkpointed);
    // The kind 5 entries are components of the chosen manifest (system, three tables, two
    // derived) and hold the WAL: replay starts after the lowest derived point (the index's 9),
    // so records 10..=18 are read although every table is at 14.
    assert_eq!(r.components, 1 + 3 + 2);
    assert_eq!(r.min_replay_from, Timestamp::new(9));
    assert_eq!(r.replayed, 9);
    // The full-state wrapper never loads derived files (only the engine does),
    // so its derived report fields stay empty.
    assert!(r.derived_loaded.is_empty() && r.derived_rebuilt.is_empty());
    assert_eq!(
        (r.derived_bytes_read, r.derived_bytes_written, r.settle_rows),
        (0, 0, 0)
    );
    drop(db);
    let m = newest(&vfs);
    assert!(
        m.derived
            .values()
            .all(|s| *s == DerivedState::RebuildRequired)
    );
    assert!(
        vfs.list()
            .unwrap()
            .iter()
            .all(|n| !n.ends_with(".seg") && !n.ends_with(".idx")),
        "derived files deleted"
    );
}

#[test]
fn slow_a_full_state_recovery_releases_persisted_derived_entries_crash_sweep() {
    let records = history().records;
    crash_every_operation(
        || fixture(&derived_fixture(), 5),
        open,
        &model(&records, 18),
    );
}

/// A settled database (one recovery re-persisted the history) with two
/// orphan table files below the lease, reopened by a recovery that writes no manifest.
fn quiet_reopen_with_orphans() -> (SimVfs, Vec<String>) {
    let records = history().records;
    let vfs = fixture(
        &FixtureBuilder::new(records[..16].to_vec()).system_at(10),
        3,
    );
    drop(open(&vfs).unwrap()); // re-persists and writes a manifest
    let orphans: Vec<String> = [600, 601]
        .iter()
        .map(|id| {
            let mut w = SmallFileWriter::create(&vfs, FileKind::Table, FileId(*id)).unwrap();
            w.append(b"x").unwrap();
            w.finish(0).unwrap();
            file_name(FileId(*id), FileKind::Table)
        })
        .collect();
    vfs.sync_dir().unwrap();
    (vfs, orphans)
}

/// A recovery that writes no manifest and sees no
/// newer one reports its orphans as kept and freezes them; this process's first checkpoint
/// deletes them.
#[test]
fn quiet_reopen_defers_its_orphans_to_the_first_install() {
    let records = history().records;
    let (vfs, orphans) = quiet_reopen_with_orphans();
    let mut db = open(&vfs).unwrap();
    let r = db.recovery_report().clone();
    assert!(!r.checkpointed, "a quiet reopen");
    assert_eq!(r.orphans_kept, orphans);
    assert_eq!(
        db.checkpointer()
            .deferred_orphans()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        orphans
    );
    db.commit(records[16].clone()).unwrap();
    db.checkpoint().unwrap();
    let names = vfs.list().unwrap();
    assert!(orphans.iter().all(|o| !names.contains(o)));
    assert_eq!(db.checkpointer().stats().runtime_orphans_deleted, 2);
    drop(db);
    assert_eq!(open(&vfs).unwrap().state(), &model(&records, 17));
}

/// With a manifest numbered above the chosen one (ADR-0018 amendment 2), the
/// recovery freezes nothing, and the process's installs delete no orphan.
#[test]
fn deferred_scan_waits_when_a_newer_manifest_was_seen() {
    let records = history().records;
    let (vfs, orphans) = quiet_reopen_with_orphans();
    vfs.create(&manifest_name(9))
        .unwrap()
        .append(b"torn")
        .unwrap();
    vfs.sync_dir().unwrap();
    let mut db = open(&vfs).unwrap();
    assert_eq!(db.recovery_report().orphans_kept, orphans);
    assert!(db.checkpointer().deferred_orphans().is_empty());
    db.commit(records[16].clone()).unwrap();
    db.checkpoint().unwrap();
    let names = vfs.list().unwrap();
    assert!(
        orphans.iter().all(|o| names.contains(o)),
        "kept by this process"
    );
    assert_eq!(db.checkpointer().stats().runtime_orphans_deleted, 0);
}

/// A crash at every operation of the first checkpoint after a quiet reopen
/// (so before the first remove, between the removes and before the `sync_dir` of the runtime
/// orphan scan, among the others) leaves a legal directory: the next recovery opens it with
/// the committed state, every referenced file verified, and at most the frozen names left.
#[test]
fn slow_crash_during_the_runtime_orphan_scan() {
    let records = history().records;
    let run = |vfs: &SimVfs| -> Result<(), Error> {
        let mut db = open(vfs)?;
        db.commit(records[16].clone())?;
        db.checkpoint()
    };
    let (vfs, orphans) = quiet_reopen_with_orphans();
    let start = vfs.ops();
    run(&vfs).unwrap();
    let total = vfs.ops() - start;
    assert!(orphans.iter().all(|o| !vfs.list().unwrap().contains(o)));
    let mut crashes = 0;
    for k in 0..total {
        for seed in [k, k + 7_919] {
            let (vfs, _) = quiet_reopen_with_orphans();
            vfs.halt_after(k);
            if run(&vfs).is_ok() {
                continue;
            }
            crashes += 1;
            let crashed = vfs.crash(seed);
            let survivors: Vec<String> = crashed
                .list()
                .unwrap()
                .into_iter()
                .filter(|n| orphans.contains(n))
                .collect();
            let db = open(&crashed).unwrap();
            let state = db.state().clone();
            assert!(
                state == model(&records, 17) || state == model(&records, 16),
                "op {k}, seed {seed}"
            );
            // Every frozen name the crash left is the reopen's again: deleted or kept.
            let r = db.recovery_report();
            for s in &survivors {
                assert!(
                    r.orphans_kept.contains(s) || r.orphans_deleted.contains(s),
                    "op {k}, seed {seed}: {s} unreported: {r:?}"
                );
            }
        }
    }
    assert!(crashes > 0);
}

/// `open` removes only the engine's own leftovers. A P0 checkpoint's
/// temporary name (`checkpoint-<ts>.ckpt.tmp`, the only `.tmp` name an engine wrote) and a
/// spare (`wal-spare-<n:020>.spare`) are removed; a foreign `notes.tmp`, `wal-spare-mine.txt`
/// and near misses of both shapes survive the open byte for byte.
#[test]
fn open_removes_only_the_engine_s_own_leftovers() {
    let vfs = fixture(&FixtureBuilder::new(history().records).system_at(10), 1);
    let engine = [
        "checkpoint-00000000000000000003.ckpt.tmp",
        "wal-spare-00000000000000000007.spare",
    ];
    let foreign = [
        "notes.tmp",
        "wal-spare-mine.txt",
        "checkpoint-3.ckpt.tmp",
        "00000000000000000001.sys.tmp",
        "wal-spare-7.spare",
        "wal-spare-00000000000000000007.spare.tmp",
    ];
    for name in engine.iter().chain(&foreign) {
        let mut file = vfs.create(name).unwrap();
        file.append(name.as_bytes()).unwrap();
        file.sync().unwrap();
    }
    vfs.sync_dir().unwrap();
    let db = open(&vfs).unwrap();
    assert!(db.recovery_report().checkpointed, "the recovery installs");
    drop(db);
    let names = vfs.list().unwrap();
    for name in engine {
        assert!(!names.iter().any(|n| n == name), "{name} is removed");
    }
    for name in foreign {
        let kept = vfs.open(name).map(|f| f.read_all().unwrap());
        assert_eq!(
            kept.ok().as_deref(),
            Some(name.as_bytes()),
            "{name} survives"
        );
    }
}

/// Tight-disk recovery (`preallocate = true` hitting an initial I/O failure during
/// `recovery::finish`) must apply `replayed.chunk_segment_pins` *before* running
/// `checkpointer.cleanup()`, so earlier chunk segments needed by a non-re-persisted chunked
/// commit are never deleted (`ADR-0081`).
#[test]
fn tight_disk_recovery_preserves_pinned_chunk_segments() {
    let vfs = SimVfs::new(8409);
    let mut c = rizzdb_log::checkpoint::bootstrap(shared(&vfs)).unwrap();

    // Segment 1 (first_ts = 1): commit 1 (CreateTable) + chunk 0 of chunked txn 50.
    // Segment 2 (first_ts = 2, forced by tiny segment_size): commit 2 + chunk 1 + TxnCommit at ts=3.
    let mut w = rizzdb_log::wal::WalWriter::create(shared(&vfs), Timestamp::new(1), 500).unwrap();
    let def = rizzdb_core::TableDef {
        id: TableId::new(0),
        name: "t".to_owned(),
        columns: vec![
            rizzdb_core::ColumnDef {
                name: "id".to_owned(),
                data_type: rizzdb_core::DataType::Int64,
                nullable: false,
            },
            rizzdb_core::ColumnDef {
                name: "v".to_owned(),
                data_type: rizzdb_core::DataType::Text,
                nullable: false,
            },
        ],
        primary_key: Vec::new(),
        primary_key_index: None,
        storage: rizzdb_core::TableStorage::default(),
        constraints: Default::default(),
        evolution: Default::default(),
    };
    w.append(&rizzdb_log::Record::Catalog(rizzdb_log::CatalogRecord {
        commit_ts: Timestamp::new(1),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        change: rizzdb_log::CatalogChange::CreateTable(def.clone()),
    }))
    .unwrap();
    let (crc0, seg0_ts) = w
        .append_chunk(&rizzdb_log::TxnChunkRecord {
            txn_id: rizzdb_core::TxnId::new(50),
            chunk_no: 0,
            mutations: vec![rizzdb_log::RowMutation {
                table: TableId::new(0),
                row_id: rizzdb_core::RowId::new(1),
                op: rizzdb_log::MutationOp::Put(rizzdb_core::Row::new(vec![
                    rizzdb_core::Value::Int64(1),
                    rizzdb_core::Value::text(&"a".repeat(250)),
                ])),
            }],
        })
        .unwrap();
    w.append(&rizzdb_log::Record::Commit(rizzdb_log::CommitRecord {
        commit_ts: Timestamp::new(2),
        txn_id: rizzdb_core::TxnId::new(2),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        mutations: vec![rizzdb_log::RowMutation {
            table: TableId::new(0),
            row_id: rizzdb_core::RowId::new(0),
            op: rizzdb_log::MutationOp::Put(rizzdb_core::Row::new(vec![
                rizzdb_core::Value::Int64(0),
                rizzdb_core::Value::text("seed"),
            ])),
        }],
    }))
    .unwrap();
    let (crc1, _seg1_ts) = w
        .append_chunk(&rizzdb_log::TxnChunkRecord {
            txn_id: rizzdb_core::TxnId::new(50),
            chunk_no: 1,
            mutations: vec![rizzdb_log::RowMutation {
                table: TableId::new(0),
                row_id: rizzdb_core::RowId::new(2),
                op: rizzdb_log::MutationOp::Put(rizzdb_core::Row::new(vec![
                    rizzdb_core::Value::Int64(2),
                    rizzdb_core::Value::text(&"b".repeat(250)),
                ])),
            }],
        })
        .unwrap();
    let chunks_crc = rizzdb_log::codec::accumulate_chunks_crc(
        rizzdb_log::codec::accumulate_chunks_crc(0, crc0),
        crc1,
    );
    w.append_txn_commit_unsynced(&rizzdb_log::TxnCommitRecord {
        commit_ts: Timestamp::new(3),
        txn_id: rizzdb_core::TxnId::new(50),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        chunk_count: 2,
        chunks_crc,
        mutations: Vec::new(),
    })
    .unwrap();
    w.sync_point().unwrap().sync().unwrap();
    drop(w);

    // Advance manifest to replay_from=2 with the CreateTable catalog record persisted in the
    // system file (so segment 1's successor starts at 2 <= replay_from+1 = 3, meaning ONLY
    // `pin_chunk_span(seg0_ts, 3)` protects segment 1 from deletion!).
    let mut history = rizzdb_log::CatalogHistory::default();
    history
        .push(&rizzdb_log::CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: rizzdb_core::CatalogVersion::new(1),
            change: rizzdb_log::CatalogChange::CreateTable(def.clone()),
        })
        .unwrap();
    let sys_id = c.allocate().unwrap();
    let sys_ref = rizzdb_log::components::write_system_file(
        &vfs,
        sys_id,
        Timestamp::new(2),
        rizzdb_core::TxnId::new(3),
        &history,
    )
    .unwrap();
    let tbl_id = c.allocate().unwrap();
    let mut tbl_writer = rizzdb_log::components::TableFileWriter::new(
        &vfs,
        tbl_id,
        rizzdb_log::components::TableFileHeader {
            table: TableId::new(0),
            created_at: Timestamp::new(1),
            written_at: Timestamp::new(2),
            next_sequence: 1,
        },
    )
    .unwrap();
    tbl_writer
        .push_chunk(&rizzdb_core::RowChunk {
            rows: vec![(
                rizzdb_core::RowId::new(0),
                Timestamp::new(2),
                rizzdb_core::Row::new(vec![
                    rizzdb_core::Value::Int64(0),
                    rizzdb_core::Value::text("seed"),
                ]),
            )],
            resume_after: None,
        })
        .unwrap();
    let tbl_ref = tbl_writer.finish().unwrap();
    vfs.sync_dir().unwrap();
    c.install_edit(&rizzdb_log::manifest::ManifestEdit::new(vec![
        rizzdb_log::manifest::EditOp::Checkpoint {
            checkpoint_ts: Timestamp::new(2),
            system: sys_ref,
        },
        rizzdb_log::manifest::EditOp::Table {
            table: TableId::new(0),
            edit: rizzdb_log::manifest::ComponentEdit::Replace(
                rizzdb_log::manifest::TableComponent::FullState(
                    rizzdb_log::manifest::FullStateEntry {
                        table: TableId::new(0),
                        replay_from: Timestamp::new(2),
                        next_sequence: 1,
                        file: Some(tbl_ref),
                    },
                ),
            ),
        },
    ]))
    .unwrap();
    drop(c);

    let segs_before = rizzdb_log::wal::list_segments(&vfs).unwrap();
    assert!(
        segs_before.len() >= 2,
        "chunked commit must span >= 2 WAL segments"
    );
    let first_seg = segs_before[0].1.clone();
    assert_eq!(segs_before[0].0, seg0_ts);

    // Run recovery::plan + recovery::replay, then install only a lease extension (so
    // `wrote_manifest = true` while `min_replay_from` remains 2 < 3).
    let mut plan = recovery::plan(&shared(&vfs)).unwrap();
    let mut target = FullStateTarget::open(&mut plan, &vfs).unwrap();
    let replayed =
        recovery::replay(&vfs, &mut plan, &mut target, InvalidRecordPolicy::Fail).unwrap();
    assert!(
        replayed
            .chunk_segment_pins
            .contains(&(seg0_ts, Timestamp::new(3))),
        "expected chunk_segment_pins to record ({seg0_ts}, 3): {:?}",
        replayed.chunk_segment_pins
    );
    let names_now = vfs.list().unwrap();
    let mut cp = rizzdb_log::checkpoint::Checkpointer::recovered(
        shared(&vfs),
        plan.manifest.clone(),
        &names_now,
    );
    cp.extend_lease(1).unwrap();

    // Wrapper that fails the very first `create` of `wal-00000000000000000004.log` with `Error::Io`
    // to deterministically enter the tight-disk recovery cleanup path in `recovery::finish`.
    struct FailFirstWalCreate {
        inner: SimVfs,
        target: String,
        failed: std::sync::atomic::AtomicBool,
    }
    impl Vfs for FailFirstWalCreate {
        fn create(&self, name: &str) -> Result<Box<dyn rizzdb_log::VfsFile>, Error> {
            if name == self.target && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Io {
                    file: name.to_owned(),
                    op: "create",
                    message: "simulated ENOSPC on preallocated WAL segment".to_owned(),
                });
            }
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn rizzdb_log::VfsFile>, Error> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn rizzdb_log::VfsReadFile>, Error> {
            self.inner.open_read(name)
        }
        fn remove(&self, name: &str) -> Result<(), Error> {
            self.inner.remove(name)
        }
        fn rename(&self, from: &str, to: &str) -> Result<(), Error> {
            self.inner.rename(from, to)
        }
        fn exists(&self, name: &str) -> Result<bool, Error> {
            self.inner.exists(name)
        }
        fn list(&self) -> Result<Vec<String>, Error> {
            self.inner.list()
        }
        fn sync_dir(&self) -> Result<(), Error> {
            self.inner.sync_dir()
        }
        fn lock(&self) -> Result<Box<dyn rizzdb_log::VfsLock>, Error> {
            self.inner.lock()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn export(
            &self,
            src: &str,
            len: u64,
            dest: &dyn Vfs,
            dest_name: &str,
        ) -> Result<u64, Error> {
            self.inner.export(src, len, dest, dest_name)
        }
    }

    let tight_vfs: Arc<dyn Vfs> = Arc::new(FailFirstWalCreate {
        inner: vfs.clone(),
        target: rizzdb_log::wal::segment_name(Timestamp::new(4)),
        failed: std::sync::atomic::AtomicBool::new(false),
    });
    let (_wal, _report) =
        recovery::finish(&tight_vfs, plan, &replayed, &mut cp, 4096, true, true).unwrap();

    // Segment 1 holding chunk 0 MUST still exist after tight-disk cleanup!
    assert!(
        vfs.exists(&first_seg).unwrap(),
        "tight-disk recovery cleanup deleted pinned chunk segment {first_seg}"
    );
    // And a subsequent recovery must still replay commit_ts=3 cleanly without missing chunk 0.
    let mut plan2 = recovery::plan(&shared(&vfs)).unwrap();
    let mut target2 = FullStateTarget::open(&mut plan2, &vfs).unwrap();
    let replayed2 =
        recovery::replay(&vfs, &mut plan2, &mut target2, InvalidRecordPolicy::Fail).unwrap();
    assert_eq!(replayed2.visible_ts, Timestamp::new(3));
}
