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
use nexdb_log::wal::{frame, list_segments};
use nexdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, Durable, DurableConfig, MutationOp, Record,
    RowMutation, SimVfs, Vfs,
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
fn database(vfs: &SimVfs, segment_size: u64, last: u64) -> Durable {
    let mut db = Durable::create(Arc::new(vfs.clone()), config(segment_size)).unwrap();
    db.commit(create_table()).unwrap();
    for ts in 2..=last {
        db.commit(insert(ts)).unwrap();
    }
    db
}

fn open(vfs: &SimVfs) -> Result<Durable, Error> {
    Durable::open(Arc::new(vfs.clone()), config(256))
}

fn snapshot(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
    vfs.list()
        .unwrap()
        .into_iter()
        .map(|n| (n.clone(), vfs.open(&n).unwrap().read_all().unwrap()))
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
    f.append(&frame(&encode_record(&bad))).unwrap();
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
fn bootstrap_leftovers_are_not_a_database_and_can_be_recreated() {
    let vfs = SimVfs::new(1);
    vfs.halt_after(5);
    assert!(Durable::create(Arc::new(vfs.clone()), config(256)).is_err());
    let after = vfs.crash(3);
    match open(&after) {
        Err(Error::NotADatabase) => {
            Durable::create(Arc::new(after.clone()), config(256)).unwrap();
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
