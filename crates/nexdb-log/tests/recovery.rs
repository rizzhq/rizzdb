//! Recovery and corruption tests (Phase 1 spec, exit criteria 2, 4, 5).

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, PartitionId, Row, RowId, TableDef,
    TableId, Timestamp, TxnId, Value,
};
use nexdb_log::checkpoint::{checkpoint_name, manifest_name};
use nexdb_log::codec::encode_record;
use nexdb_log::wal::{HEADER_LEN, SegmentHeader, list_segments, parse_segment_name};
use nexdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, Durable, DurableConfig, DurableState,
    MirroredDurable, MutationOp, Record, RowMutation, SimVfs, StateSource, Vfs,
};

fn config(segment_size: u64) -> DurableConfig {
    DurableConfig {
        segment_size,
        phase_probe: None,
    }
}

fn create_table() -> Record {
    Record::Catalog(CatalogRecord {
        commit_ts: Timestamp::new(1),
        catalog_version: CatalogVersion::new(1),
        change: CatalogChange::CreateTable(TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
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
            primary_key: ColumnId::ZERO,
        }),
    })
}

/// Commit at `ts` inserting row `ts` with key `ts`.
fn insert(ts: u64) -> Record {
    let key = i64::try_from(ts).unwrap();
    Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(ts),
        txn_id: TxnId::new(ts),
        catalog_version: CatalogVersion::new(1),
        mutations: vec![RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(PartitionId::ZERO, ts),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(key),
                Value::text(&"x".repeat(40)),
            ])),
        }],
    })
}

/// A database with the table and inserts at timestamps 2..=last.
fn database(vfs: &SimVfs, segment_size: u64, last: u64) -> MirroredDurable {
    let mut db = MirroredDurable::create(Arc::new(vfs.clone()), config(segment_size)).unwrap();
    db.commit(create_table()).unwrap();
    for ts in 2..=last {
        db.commit(insert(ts)).unwrap();
    }
    db
}

fn open(vfs: &SimVfs) -> Result<MirroredDurable, Error> {
    MirroredDurable::open(Arc::new(vfs.clone()), config(256))
}

/// File names and contents. Recovery recreates the empty segment after the recovered state
/// with a fresh salt (Phase 9), so a header-only segment is compared without its salt and CRC.
fn snapshot(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
    vfs.list()
        .unwrap()
        .into_iter()
        .map(|n| {
            let mut data = vfs.open(&n).unwrap().read_all().unwrap();
            if parse_segment_name(&n).is_some() && data.len() == HEADER_LEN {
                data[16..].fill(0);
            }
            (n, data)
        })
        .collect()
}

#[test]
fn empty_directory_is_not_a_database() {
    assert!(matches!(open(&SimVfs::new(1)), Err(Error::NotADatabase)));
}

#[test]
fn restart_recovers_everything_and_is_idempotent() {
    let vfs = SimVfs::new(1);
    let expected = database(&vfs, 256, 10).state().clone();
    let db = open(&vfs).unwrap();
    assert_eq!(db.state(), &expected);
    assert_eq!(db.recovery_report().replayed, 10);
    assert!(db.recovery_report().checkpointed);
    let files = snapshot(&vfs);
    let again = open(&vfs).unwrap();
    assert_eq!(again.state(), &expected);
    assert!(!again.recovery_report().checkpointed);
    assert_eq!(snapshot(&vfs), files, "second open changes nothing");
}

#[test]
fn crash_after_acknowledged_commits_loses_nothing() {
    let vfs = SimVfs::new(1);
    let expected = database(&vfs, 256, 10).state().clone();
    for seed in 0..20 {
        assert_eq!(open(&vfs.crash(seed)).unwrap().state(), &expected);
    }
}

#[test]
fn commits_after_recovery_and_checkpoints_survive() {
    let vfs = SimVfs::new(1);
    let mut db = database(&vfs, 256, 6);
    db.checkpoint().unwrap();
    db.commit(insert(7)).unwrap();
    drop(db);
    let mut db = open(&vfs).unwrap();
    db.commit(insert(8)).unwrap();
    db.checkpoint().unwrap();
    db.commit(insert(9)).unwrap();
    let expected = db.state().clone();
    for seed in 0..20 {
        assert_eq!(open(&vfs.crash(seed)).unwrap().state(), &expected);
    }
}

fn corrupt(vfs: &SimVfs, name: &str, at: impl Fn(usize) -> usize) {
    let mut data = vfs.open(name).unwrap().read_all().unwrap();
    let i = at(data.len());
    data[i] ^= 0x55;
    vfs.overwrite(name, data);
}

#[test]
fn corrupt_frame_in_non_last_segment_is_detected() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 10));
    let segments = list_segments(&vfs).unwrap();
    assert!(segments.len() >= 3);
    corrupt(&vfs, &segments[1].1, |len| len - 5);
    assert!(matches!(open(&vfs), Err(Error::WalCorrupted { .. })));
}

#[test]
fn corrupt_frame_before_a_valid_frame_in_last_segment_is_detected() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 1 << 20, 4));
    let (_, last) = list_segments(&vfs).unwrap().pop().unwrap();
    corrupt(&vfs, &last, |_| 16 + 12);
    assert!(matches!(open(&vfs), Err(Error::WalCorrupted { .. })));
}

#[test]
fn torn_and_zero_filled_tails_recover() {
    for tail in ["cut", "zeros"] {
        let vfs = SimVfs::new(1);
        drop(database(&vfs, 1 << 20, 5));
        let (_, last) = list_segments(&vfs).unwrap().pop().unwrap();
        let mut data = vfs.open(&last).unwrap().read_all().unwrap();
        match tail {
            "cut" => data.truncate(data.len() - 7),
            _ => {
                let n = data.len();
                data[n - 30..].fill(0);
            }
        }
        vfs.overwrite(&last, data);
        let db = open(&vfs).unwrap();
        assert_eq!(db.state().visible_ts, Timestamp::new(4), "{tail}");
        assert!(db.recovery_report().torn_tail);
        assert_eq!(open(&vfs).unwrap().state().visible_ts, Timestamp::new(4));
    }
}

#[test]
fn missing_middle_segment_is_detected() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 10));
    let segments = list_segments(&vfs).unwrap();
    vfs.remove(&segments[1].1).unwrap();
    assert!(matches!(open(&vfs), Err(Error::WalCorrupted { .. })));
}

#[test]
fn corrupt_checkpoint_is_detected() {
    let vfs = SimVfs::new(1);
    let mut db = database(&vfs, 256, 5);
    db.checkpoint().unwrap();
    drop(db);
    corrupt(&vfs, &checkpoint_name(Timestamp::new(5)), |len| len / 2);
    assert!(matches!(open(&vfs), Err(Error::CheckpointCorrupted { .. })));
}

#[test]
fn record_violating_state_rules_is_wal_corruption() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 1 << 20, 3));
    let mut bad = insert(4);
    if let Record::Commit(c) = &mut bad {
        c.catalog_version = CatalogVersion::new(7);
    }
    let (_, last) = list_segments(&vfs).unwrap().pop().unwrap();
    let mut f = vfs.open(&last).unwrap();
    let header = SegmentHeader::parse(&f.read_all().unwrap()).unwrap();
    f.append(&header.frame(&encode_record(&bad))).unwrap();
    f.sync().unwrap();
    assert!(
        matches!(open(&vfs), Err(Error::WalCorrupted { reason, .. }) if reason.contains("catalog version"))
    );
}

#[test]
fn torn_newer_manifest_is_reported_and_does_not_block_checkpoints() {
    let vfs = SimVfs::new(1);
    let mut db = database(&vfs, 256, 4);
    db.checkpoint().unwrap();
    drop(db);
    let torn = manifest_name(9);
    vfs.create(&torn).unwrap().append(b"NXMAN").unwrap();
    let mut db = open(&vfs).unwrap();
    assert_eq!(db.recovery_report().newer_files, vec![torn.clone()]);
    db.commit(insert(5)).unwrap();
    db.checkpoint().unwrap();
    assert!(vfs.list().unwrap().contains(&manifest_name(10)));
    assert_eq!(open(&vfs).unwrap().state().visible_ts, Timestamp::new(5));
}

#[test]
fn wal_without_manifest_is_manifest_missing() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 4));
    for name in vfs.list().unwrap() {
        if name.starts_with("MANIFEST-") {
            vfs.remove(&name).unwrap();
        }
    }
    assert!(matches!(open(&vfs), Err(Error::ManifestMissing)));
}

#[test]
fn wal_with_invalid_header_without_manifest_is_manifest_missing() {
    // A corrupted salt, header CRC or format byte with frames after it: the frames cannot be
    // checked, so the directory holds data and is neither "not a database" nor recreatable.
    for at in [7, 20, 25] {
        let vfs = SimVfs::new(1);
        drop(database(&vfs, 1 << 20, 4));
        for name in vfs.list().unwrap() {
            if name.starts_with("MANIFEST-") {
                vfs.remove(&name).unwrap();
            }
        }
        let segments = list_segments(&vfs).unwrap();
        assert_eq!(segments.len(), 1);
        let mut data = vfs.open(&segments[0].1).unwrap().read_all().unwrap();
        data[at] = if at == 7 { 1 } else { data[at] ^ 0x10 };
        vfs.overwrite(&segments[0].1, data);
        assert!(
            matches!(open(&vfs), Err(Error::ManifestMissing)),
            "byte {at}"
        );
        let files = snapshot(&vfs);
        assert!(matches!(
            MirroredDurable::create(Arc::new(vfs.clone()), config(256)),
            Err(Error::DatabaseExists)
        ));
        assert_eq!(snapshot(&vfs), files, "nothing was deleted");
    }
}

#[test]
fn bootstrap_leftovers_are_not_a_database_and_can_be_recreated() {
    let vfs = SimVfs::new(1);
    vfs.halt_after(5);
    assert!(MirroredDurable::create(Arc::new(vfs.clone()), config(256)).is_err());
    let after = vfs.crash(3);
    match open(&after) {
        Err(Error::NotADatabase) => {
            MirroredDurable::create(Arc::new(after.clone()), config(256)).unwrap();
        }
        Ok(db) => assert_eq!(db.state().visible_ts, Timestamp::ZERO),
        Err(e) => panic!("unexpected {e:?}"),
    }
}

#[test]
fn failed_commit_poisons_and_restart_recovers() {
    let vfs = SimVfs::new(7);
    let mut db = database(&vfs, 256, 3);
    vfs.fail_syncs(1.0);
    assert_eq!(db.commit(insert(4)), Err(Error::CommitOutcomeUnknown));
    vfs.fail_syncs(0.0);
    assert_eq!(db.commit(insert(4)), Err(Error::Poisoned));
    assert_eq!(db.checkpoint(), Err(Error::Poisoned));
    drop(db);
    // Restart without a crash: the lost-but-readable frame is replayed, then re-persisted.
    let mut db = open(&vfs).unwrap();
    assert_eq!(db.state().visible_ts, Timestamp::new(4));
    db.commit(insert(5)).unwrap();
    let expected = db.state().clone();
    for seed in 0..20 {
        assert_eq!(open(&vfs.crash(seed)).unwrap().state(), &expected);
    }
}

#[test]
fn invalid_record_writes_nothing() {
    let vfs = SimVfs::new(1);
    let mut db = database(&vfs, 256, 2);
    let files = snapshot(&vfs);
    assert!(matches!(
        db.commit(insert(7)),
        Err(Error::InvalidRecord { .. })
    ));
    assert_eq!(snapshot(&vfs), files);
    db.commit(insert(3)).unwrap();
}

#[test]
fn recovery_does_not_clean_up_after_an_unsynced_manifest() {
    // Directory A: commits up to 8, no checkpoint (MANIFEST-1, checkpoint 0, wal-1).
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 1 << 20, 8));
    // A twin database provides a valid checkpoint at 8 and a manifest naming it.
    let twin = SimVfs::new(2);
    let mut db = database(&twin, 1 << 20, 8);
    db.checkpoint().unwrap();
    drop(db);
    let checkpoint = checkpoint_name(Timestamp::new(8));
    let mut f = vfs.create(&checkpoint).unwrap();
    f.append(&twin.open(&checkpoint).unwrap().read_all().unwrap())
        .unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    // MANIFEST-2 is readable and valid but neither synced nor in a synced directory.
    let manifest = twin.open(&manifest_name(2)).unwrap().read_all().unwrap();
    vfs.create(&manifest_name(2))
        .unwrap()
        .append(&manifest)
        .unwrap();
    let db = open(&vfs).unwrap();
    assert_eq!(db.state().visible_ts, Timestamp::new(8));
    assert!(
        !db.recovery_report().checkpointed,
        "nothing replayed: no-op checkpoint"
    );
    drop(db);
    // The fallback (MANIFEST-1, checkpoint 0, wal-1) must still exist after any crash.
    for seed in 0..30 {
        assert_eq!(
            open(&vfs.crash(seed)).unwrap().state().visible_ts,
            Timestamp::new(8)
        );
    }
}

#[test]
fn checkpoint_crc_catches_corruption_that_decodes() {
    for damage in ["flip text byte", "truncate"] {
        let vfs = SimVfs::new(1);
        let mut db = database(&vfs, 256, 5);
        db.checkpoint().unwrap();
        drop(db);
        let name = checkpoint_name(Timestamp::new(5));
        let mut data = vfs.open(&name).unwrap().read_all().unwrap();
        match damage {
            "flip text byte" => {
                let i = data.iter().rposition(|b| *b == b'x').unwrap();
                data[i] = b'y';
            }
            _ => data.truncate(data.len() - 3),
        }
        vfs.overwrite(&name, data);
        assert!(
            matches!(open(&vfs), Err(Error::CheckpointCorrupted { .. })),
            "{damage}"
        );
    }
}

#[test]
fn create_refuses_a_directory_with_data() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 4));
    assert!(matches!(
        MirroredDurable::create(Arc::new(vfs.clone()), config(256)),
        Err(Error::DatabaseExists)
    ));
    // Without manifests, WAL frames still mark the directory as a database.
    for name in vfs.list().unwrap() {
        if name.starts_with("MANIFEST-") {
            vfs.remove(&name).unwrap();
        }
    }
    let files = snapshot(&vfs);
    assert!(matches!(
        MirroredDurable::create(Arc::new(vfs.clone()), config(256)),
        Err(Error::DatabaseExists)
    ));
    assert_eq!(snapshot(&vfs), files, "nothing was deleted");
}

#[test]
fn checkpoint_above_zero_without_manifest_is_manifest_missing() {
    let vfs = SimVfs::new(1);
    let mut db = database(&vfs, 1 << 20, 4);
    db.checkpoint().unwrap();
    drop(db);
    // Recovery re-persists into a header-only segment; remove manifests and the WAL frames.
    for name in vfs.list().unwrap() {
        if name.starts_with("MANIFEST-") || name.starts_with("wal-") {
            vfs.remove(&name).unwrap();
        }
    }
    assert!(matches!(open(&vfs), Err(Error::ManifestMissing)));
    assert!(matches!(
        MirroredDurable::create(Arc::new(vfs.clone()), config(256)),
        Err(Error::DatabaseExists)
    ));
}

#[test]
fn missing_first_segment_is_detected() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 10));
    let segments = list_segments(&vfs).unwrap();
    vfs.remove(&segments[0].1).unwrap();
    assert!(matches!(open(&vfs), Err(Error::WalCorrupted { .. })));
}

#[test]
fn recovery_cleanup_removes_temporary_files() {
    let vfs = SimVfs::new(1);
    drop(database(&vfs, 256, 4));
    vfs.create("checkpoint-00000000000000000099.ckpt.tmp")
        .unwrap();
    let db = open(&vfs).unwrap();
    assert!(db.recovery_report().checkpointed);
    assert!(!vfs.list().unwrap().iter().any(|n| n.ends_with(".tmp")));
}

/// `insert(ts)` with its single mutation replaced by `op` on row `seq`.
fn mutate(ts: u64, seq: u64, op: MutationOp) -> Record {
    let mut record = insert(ts);
    if let Record::Commit(c) = &mut record {
        c.mutations[0].row_id = RowId::new(PartitionId::ZERO, seq);
        c.mutations[0].op = op;
    }
    record
}

fn row(key: i64, text: &str) -> Row {
    Row::new(vec![Value::Int64(key), Value::text(text)])
}

/// Phase 10 (review finding 1): the row-free `Durable` checks only the meta rules, so a record
/// that breaks a row-level rule is appended and acknowledged; recovery then fails hard with
/// `WalCorrupted`, naming the record (commit timestamp, kind) and the offending mutation
/// (table, `RowId`, key) with the violated rule.
#[test]
fn replaying_a_row_level_violation_names_the_record() {
    let cases = [
        (
            mutate(3, 3, MutationOp::Put(row(2, "dup"))),
            ["RowId(0:3)", "key Int64(2)", "duplicate primary key"],
        ),
        (
            mutate(3, 2, MutationOp::Put(row(9, "moved"))),
            [
                "RowId(0:2)",
                "key Int64(9)",
                "primary key changed (was Int64(2))",
            ],
        ),
        (
            mutate(3, 7, MutationOp::Delete),
            ["RowId(0:7)", "key unknown", "delete of a missing row"],
        ),
    ];
    for (bad, expected) in cases {
        let vfs = SimVfs::new(1);
        let (mut db, _checkpointer) = Durable::create(Arc::new(vfs.clone()), config(256)).unwrap();
        db.commit(&create_table()).unwrap();
        db.commit(&insert(2)).unwrap();
        db.commit(&bad).unwrap();
        assert_eq!(db.meta().visible_ts, Timestamp::new(3), "acknowledged");
        drop(db);
        let Err(Error::WalCorrupted { reason, .. }) = Durable::open(Arc::new(vfs), config(256))
        else {
            panic!("recovery must fail on {bad:?}");
        };
        let named = [
            "commit record at commit_ts 3 (txn 3, 1 mutations)",
            "table 0 \"t\"",
        ];
        for part in named.into_iter().chain(expected) {
            assert!(reason.contains(part), "{reason:?} lacks {part:?}");
        }
    }
    // Meta rules are still checked before the append.
    let vfs = SimVfs::new(1);
    let (mut db, _checkpointer) = Durable::create(Arc::new(vfs), config(256)).unwrap();
    db.commit(&create_table()).unwrap();
    assert!(matches!(
        db.commit(&insert(3)),
        Err(Error::InvalidRecord { reason }) if reason.contains("commit_ts")
    ));
}

/// The split API (`Durable` + `Checkpointer::write_from` + a `CheckpointSource`) writes the
/// same files as the P0 facade, and `Durable::open` hands over the recovered state once.
#[test]
fn split_durable_writes_the_same_checkpoints_as_the_mirror() {
    let records: Vec<Record> = std::iter::once(create_table())
        .chain((2..=6).map(insert))
        .chain([
            mutate(7, 2, MutationOp::Put(row(2, "updated"))),
            mutate(8, 3, MutationOp::Delete),
            mutate(9, 5, MutationOp::Delete),
        ])
        .collect();
    let mirror_vfs = SimVfs::new(1);
    let split_vfs = SimVfs::new(1);
    let mut mirror = MirroredDurable::create(Arc::new(mirror_vfs.clone()), config(256)).unwrap();
    let (mut durable, mut checkpointer) =
        Durable::create(Arc::new(split_vfs.clone()), config(256)).unwrap();
    let mut shadow = DurableState::default();
    for (i, record) in records.iter().enumerate() {
        mirror.commit(record.clone()).unwrap();
        durable.commit(record).unwrap();
        shadow.validate_and_apply(record).unwrap();
        assert_eq!(durable.meta(), &shadow.meta());
        if i % 3 == 2 {
            mirror.checkpoint().unwrap();
            let mut source = StateSource::with_chunk_rows(&shadow, 2);
            assert!(
                checkpointer
                    .write_from(durable.meta(), &mut source)
                    .unwrap()
            );
            checkpointer.cleanup();
            assert_eq!(checkpointer.checkpoint_ts(), Some(shadow.visible_ts));
            let name = checkpoint_name(shadow.visible_ts);
            assert_eq!(
                split_vfs.durable_content(&name).unwrap(),
                mirror_vfs.durable_content(&name).unwrap(),
                "checkpoint at {}",
                shadow.visible_ts
            );
            let mut whole = shadow.clone();
            assert!(
                !checkpointer.write_from(durable.meta(), &mut whole).unwrap(),
                "no-op at the same visible_ts"
            );
        }
    }
    drop((durable, checkpointer));
    let opened = Durable::open(Arc::new(split_vfs), config(256)).unwrap();
    assert_eq!(&opened.state, mirror.state());
    assert_eq!(opened.durable.meta(), &mirror.state().meta());
    assert_eq!(opened.checkpointer.checkpoint_ts(), Some(Timestamp::new(9)));
    assert_eq!(
        opened.durable.recovery_report().replayed,
        0,
        "checkpoint at the last record"
    );
    assert!(!opened.durable.poisoned());
}
