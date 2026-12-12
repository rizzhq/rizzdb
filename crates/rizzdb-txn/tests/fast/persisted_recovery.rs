//! Recovery loads persisted representations (ADR-0035). Loaded
//! indexes are attached when `open` returns (no build, no `NotCovered`
//! window); every fallback (kind 4, created in the tail, a corrupt or missing file, a replay
//! panic, a settle read error) rebuilds through the handover with its reason and the open
//! succeeds; the re-persist writes what replayed a mutation and raises the rest; both LSM
//! rule-A orders; the tables' last-mutation timestamps after recovery; and a randomized
//! differential with reopen steps against a model and against an engine that rebuilt its
//! representations.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::files::{FileRef, file_name};
use rizzdb_log::manifest::{DerivedEntry, DerivedState, RepKey};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, EngineInner, Lifecycle, LsmConfig, RepId, RowStorage, TestHooks,
};

const WAIT: Duration = Duration::from_secs(10);
const P: IndexId = IndexId::ZERO;
const I: IndexId = IndexId::new(1);
const KP: RepKey = RepKey::Index(P);
const KI: RepKey = RepKey::Index(I);

fn table(name: &str) -> TableDefInput {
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

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

/// No executor (maintenance runs in the waits), 1 KiB WAL segments, plain checkpoints keep
/// representations (`checkpoint_wal_bytes` 64 MiB).
fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            checkpoint_wal_bytes: 64 << 20,
            ..LsmConfig::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

/// Upserts rows `keys` of `t` with value `v` in one commit; returns its timestamp.
fn put(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>, v: i64) -> Timestamp {
    let mut tx = e.begin();
    for k in keys {
        match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            Some((id, _)) => tx.update(t, id, row(k, v)).unwrap(),
            None => {
                tx.insert(t, row(k, v)).unwrap();
            }
        }
    }
    tx.commit().unwrap().unwrap()
}

/// Deletes rows `keys` of `t` (those present) in one commit.
fn delete(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) -> Timestamp {
    let mut tx = e.begin();
    for k in keys {
        if let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            tx.delete(t, id).unwrap();
        }
    }
    tx.commit().unwrap().unwrap()
}

fn derived(e: &EngineInner, key: RepKey) -> DerivedState {
    e.current_manifest().derived[&key]
}

fn persisted(e: &EngineInner, key: RepKey) -> DerivedEntry {
    match derived(e, key) {
        DerivedState::Persisted(entry) => entry,
        DerivedState::RebuildRequired => panic!("{key:?}: persisted entry expected"),
    }
}

fn name(key: RepKey, file: FileRef) -> String {
    file_name(file.id, key.file_kind())
}

/// Attaches every representation that exists (no executor: maintenance runs in the waits).
fn attach(e: &EngineInner) {
    let ts = e.visible_ts();
    for i in (0..4).map(IndexId::new) {
        if e.index_lifecycle(i).is_some() {
            assert!(e.wait_for_index(i, ts, WAIT), "{i:?} attaches");
        }
    }
}

/// A table `t` with rows 0..20 (values `k % 4`), the indexes `P (k)` and `I (v)` on it, and
/// an unrelated table `u` with three rows.
fn fixture(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let e = Engine::create(shared(vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    for k in 0..20 {
        put(&e, t, k..k + 1, k % 4);
    }
    put(&e, u, 0..3, 0);
    e.create_index("p", t, ColumnId::ZERO).unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    (e, t, u)
}

/// The rows of `t` by key, read through the row store.
fn rows(e: &EngineInner, t: TableId) -> BTreeMap<i64, i64> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match (&r.values()[0], &r.values()[1]) {
            (Value::Int64(k), Value::Int64(v)) => (*k, *v),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Forced queries of the index `p` on `k` and the index `i` on `v` (if given) at `visible_ts`
/// answer at once (no wait) and equal the row store; the row store equals `model`.
fn check(
    e: &EngineInner,
    t: TableId,
    p: Option<IndexId>,
    i: Option<IndexId>,
    model: &BTreeMap<i64, i64>,
    what: &str,
) {
    assert_eq!(&rows(e, t), model, "{what}: row store");
    let tx = e.begin_read_only();
    // Every key and value the table holds or held (the tests write keys below 40), and one
    // above: the whole index compared, as the projection's check compared the whole table.
    let keys = 0..=model.keys().copied().max().unwrap_or(0).max(40) + 1;
    let values = 0..=model.values().copied().max().unwrap_or(0).max(9) + 1;
    for (index, probes, column) in [(p, keys, "key"), (i, values, "value")] {
        let Some(index) = index else { continue };
        for x in probes {
            let x = Value::Int64(x);
            assert_eq!(
                tx.index_lookup(index, &x)
                    .unwrap_or_else(|err| panic!("{what}: {err:?}")),
                tx.lookup_by_scan(index, &x).unwrap(),
                "{what}: index lookup of {column} {x:?}"
            );
        }
    }
}

/// Index builds since open.
fn builds(e: &EngineInner) -> usize {
    e.index_stats()
        .builds
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// Exit criterion 3: persisted entries are loaded and `Attached` when `open` returns, with
/// `applied = visible_ts`; no build runs; forced queries answer at once and equal the row
/// store, also with a loaded dirty set (a snapshot held across updates before the checkpoint)
/// and a replayed tail of puts, updates and deletes. The re-persist writes both (they replayed
/// mutations), a second open replays nothing, loads them again and writes nothing.
#[test]
fn loaded_representations_are_attached_when_open_returns() {
    // Covers reference, LSM and column-primary tables.
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let what = format!("{storage:?}");
        let vfs = SimVfs::new(11);
        let (e, t, _u) = fixture(&vfs, config(storage));
        attach(&e);
        let held = e.begin_read_only(); // updates below it keep their rows in D
        put(&e, t, 0..8, 5);
        delete(&e, t, 8..10);
        e.checkpoint_flushing().unwrap();
        assert!(e.index_dirty_len(I).unwrap() > 0, "{what}: D in the file");
        drop(held);
        // The tail: inserts, updates (of rows in D and clean ones) and deletes.
        put(&e, t, 0..3, 6);
        put(&e, t, 15..25, 7);
        delete(&e, t, 4..6);
        let model = rows(&e, t);
        let (p1, i1) = (persisted(&e, KP), persisted(&e, KI));
        drop(e);

        let e = Engine::open(shared(&vfs), config(storage)).unwrap();
        let r = e.recovery_report().clone();
        assert_eq!(r.derived_loaded, [KP, KI], "{what}");
        assert!(
            r.derived_rebuilt.is_empty(),
            "{what}: {:?}",
            r.derived_rebuilt
        );
        assert_eq!(r.derived_bytes_read, p1.file.len + i1.file.len, "{what}");
        assert!(r.settle_rows > 0, "{what}: the loaded D was settled");
        assert!(r.checkpointed && r.replayed >= 3, "{what}");
        let ts = e.visible_ts();
        for (lifecycle, coverage) in [
            (e.index_lifecycle(P), e.index_coverage(P)),
            (e.index_lifecycle(I), e.index_coverage(I)),
        ] {
            assert_eq!(lifecycle, Some(Lifecycle::Attached), "{what}");
            assert_eq!(coverage.unwrap().upper, ts, "{what}: applied = visible_ts");
        }
        assert_eq!(e.index_dirty_len(I), Some(0), "{what}: D settled");
        check(&e, t, Some(P), Some(I), &model, &what);
        assert_eq!(builds(&e), 0, "{what}: nothing built");
        // The re-persist wrote both at `visible_ts` (they replayed mutations).
        let (p2, i2) = (persisted(&e, KP), persisted(&e, KI));
        assert_eq!((p2.replay_from, i2.replay_from), (ts, ts), "{what}");
        assert!(p2.file != p1.file && i2.file != i1.file, "{what}: written");
        assert_eq!(r.derived_bytes_written, p2.file.len + i2.file.len, "{what}");
        let names = vfs.list().unwrap();
        assert!(!names.contains(&name(KP, p1.file)) && !names.contains(&name(KI, i1.file)));
        // Commits apply synchronously to the attached writers.
        put(&e, t, 30..32, 1);
        let model = rows(&e, t);
        check(&e, t, Some(P), Some(I), &model, &what);
        drop(e);

        let e = Engine::open(shared(&vfs), config(storage)).unwrap();
        let r = e.recovery_report().clone();
        assert_eq!(r.derived_loaded, [KP, KI], "{what}: second open");
        check(&e, t, Some(P), Some(I), &model, &what);
        drop(e);
        let e = Engine::open(shared(&vfs), config(storage)).unwrap();
        let r = e.recovery_report().clone();
        assert!(
            !r.checkpointed && r.replayed == 0,
            "{what}: nothing replayed"
        );
        assert_eq!(r.derived_loaded, [KP, KI], "{what}: third open");
        assert_eq!(r.derived_bytes_written, 0, "{what}");
        check(&e, t, Some(P), Some(I), &model, &what);
        assert_eq!(builds(&e), 0, "{what}");
    }
}

/// Recovery step 5 (re-persist decisions): a loaded representation that replayed a mutation is
/// written, one that replayed none is raised (same file, `replay_from = visible_ts`), and a
/// representation without a loaded file (created in the tail) is `rebuild-required`.
#[test]
fn the_re_persist_writes_what_replayed_raises_the_rest() {
    let vfs = SimVfs::new(12);
    let (e, t, u) = fixture(&vfs, config(RowStorage::Reference));
    let (pu, _) = e.create_index("pu", u, ColumnId::ZERO).unwrap();
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let ku = RepKey::Index(pu);
    let (p1, i1, u1) = (persisted(&e, KP), persisted(&e, KI), persisted(&e, ku));
    put(&e, t, 0..2, 3); // only `t` changes in the tail
    let (created, _) = e.create_index("iu", u, ColumnId::new(1)).unwrap();
    let model = rows(&e, t);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
    let ts = e.visible_ts();
    let r = e.recovery_report().clone();
    assert_eq!(r.derived_loaded, [KP, KI, ku]);
    let kc = RepKey::Index(created);
    assert_eq!(r.derived_rebuilt, [(kc, "created in the tail".to_owned())]);
    let (p2, i2, u2) = (persisted(&e, KP), persisted(&e, KI), persisted(&e, ku));
    assert!(p2.replay_from == ts && p2.file != p1.file, "written");
    assert!(i2.replay_from == ts && i2.file != i1.file, "written");
    assert_eq!(
        u2,
        DerivedEntry {
            replay_from: ts,
            file: u1.file
        },
        "raised"
    );
    assert_eq!(derived(&e, kc), DerivedState::RebuildRequired);
    assert_eq!(r.derived_bytes_written, p2.file.len + i2.file.len);
    check(&e, t, Some(P), Some(I), &model, "re-persist");
    // The created index is rebuilt through the handover; the next checkpoint persists it.
    assert_eq!(e.index_lifecycle(created), Some(Lifecycle::Registered));
    attach(&e);
    e.checkpoint().unwrap();
    assert!(derived(&e, kc).persisted().is_some());
}

/// Value tags 6–8 in the index file reader: an unbanded
/// bitmap index on a `Date`, a `Decimal` and a `Timestamp` column, persisted with rows of D,
/// loads at open without a rebuild, and answers like the row store.
#[test]
fn date_decimal_and_timestamp_index_files_load_without_a_rebuild() {
    let money = DataType::decimal(9, 2).unwrap();
    for (ty, value) in [
        (
            DataType::Date,
            (|v: i64| Value::date_days(i32::try_from(v).unwrap()).unwrap()) as fn(i64) -> Value,
        ),
        (money, |v| Value::decimal(i128::from(v), 2).unwrap()),
        (DataType::Timestamp, |v| Value::timestamp_micros(v).unwrap()),
    ] {
        let vfs = SimVfs::new(21);
        let e = Engine::create(shared(&vfs), config(RowStorage::Reference)).unwrap();
        let (t, _) = e
            .create_table(TableDefInput {
                name: "d".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "k".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "v".to_owned(),
                        data_type: ty,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let upsert = |e: &Engine, k: i64, v: i64| {
            let mut tx = e.begin();
            let row = Row::new(vec![Value::Int64(k), value(v)]);
            match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                Some((rid, _)) => tx.update(t, rid, row).unwrap(),
                None => {
                    tx.insert(t, row).unwrap();
                }
            }
            tx.commit().unwrap();
        };
        for k in 0..12 {
            upsert(&e, k, k % 3);
        }
        let (i, _) = e.create_index("v", t, ColumnId::new(1)).unwrap();
        assert!(e.wait_for_index(i, e.visible_ts(), WAIT));
        let held = e.begin_read_only();
        upsert(&e, 1, 2); // a row of D in the file
        e.checkpoint_flushing().unwrap();
        drop(held);
        drop(e);
        let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
        let r = e.recovery_report();
        assert_eq!(r.derived_loaded, [RepKey::Index(i)], "{ty:?}");
        assert!(
            r.derived_rebuilt.is_empty(),
            "{ty:?}: {:?}",
            r.derived_rebuilt
        );
        let tx = e.begin_read_only();
        for v in 0..3 {
            let mut got: Vec<rizzdb_core::RowId> = tx
                .index_lookup(i, &value(v))
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            got.sort();
            let want: Vec<rizzdb_core::RowId> = tx
                .lookup_by_scan(i, &value(v))
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            assert_eq!(got, want, "{ty:?} value {v}");
        }
    }
}

/// The representations a case rebuilds, each with its reason's prefix.
type Expected = Vec<(RepKey, &'static str)>;

/// How a fallback case breaks the database before the reopen.
enum Break {
    /// No checkpoint after the representations attached: kind 4 entries.
    Kind4,
    /// The representation is created after the checkpoint.
    CreatedInTheTail,
    /// One byte of the representation's file flipped.
    Corrupt(RepKey),
    /// The representation's file removed.
    Missing(RepKey),
    /// The index file's magic set to version 1, an older format this binary cannot write.
    VersionOne(RepKey),
    /// `inject_rep_panic` at the tail commit (replayed).
    ReplayPanic(RepId),
    /// The table's reads fail during the open (the index settle reads it).
    SettleReadError,
}

/// Exit criterion 3, fallbacks: each case rebuilds exactly the broken representation, reports
/// it with its reason (and nothing else), loads the other, the open succeeds, and the rebuilt
/// representation re-attaches through the handover and answers like the row store.
#[test]
fn every_fallback_rebuilds_with_its_reason_and_the_open_succeeds() {
    let cases: Vec<(&str, Break, Expected)> = vec![
        (
            "kind 4",
            Break::Kind4,
            vec![(KP, "rebuild-required"), (KI, "rebuild-required")],
        ),
        (
            "created in the tail",
            Break::CreatedInTheTail,
            vec![(KI, "created in the tail")],
        ),
        (
            "corrupt .idx of P",
            Break::Corrupt(KP),
            vec![(KP, "file check: ")],
        ),
        (
            "corrupt .idx",
            Break::Corrupt(KI),
            vec![(KI, "file check: ")],
        ),
        (
            "missing .idx",
            Break::Missing(KI),
            vec![(KI, "file check: ")],
        ),
        (
            "version 1 .idx",
            Break::VersionOne(KI),
            vec![(KI, "file check: ")],
        ),
        (
            "replay panic of P",
            Break::ReplayPanic(RepId::Index(P)),
            vec![(KP, "replay panic")],
        ),
        (
            "index replay panic",
            Break::ReplayPanic(RepId::Index(I)),
            vec![(KI, "replay panic")],
        ),
        (
            "settle read error",
            Break::SettleReadError,
            vec![(KI, "settle read error: ")],
        ),
    ];
    for (what, case, expected) in cases {
        let vfs = SimVfs::new(13);
        let e = Engine::create(shared(&vfs), config(RowStorage::Reference)).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        for k in 0..20 {
            put(&e, t, k..k + 1, k % 4);
        }
        e.create_index("p", t, ColumnId::ZERO).unwrap();
        let tail_index = matches!(case, Break::CreatedInTheTail);
        if !tail_index {
            e.create_index("i", t, ColumnId::new(1)).unwrap();
        }
        let mut cfg = config(RowStorage::Reference);
        if matches!(case, Break::Kind4) {
            e.checkpoint().unwrap(); // not attached yet
        } else {
            attach(&e);
            let held = e.begin_read_only();
            put(&e, t, 0..6, 7); // rows of D in the index file
            e.checkpoint_flushing().unwrap();
            drop(held);
        }
        let tail = if matches!(case, Break::SettleReadError) {
            put(&e, u, 0..1, 1) // the tail must not read `t`: only the settle does
        } else {
            put(&e, t, 10..12, 6)
        };
        if tail_index {
            e.create_index("i", t, ColumnId::new(1)).unwrap();
        }
        let model = rows(&e, t);
        let manifest = e.current_manifest();
        drop(e);
        let entry = |key: RepKey| manifest.derived[&key].persisted().unwrap();
        match case {
            Break::Corrupt(key) => {
                let n = name(key, entry(key).file);
                let mut bytes = vfs.durable_content(&n).unwrap();
                let at = bytes.len() / 2;
                bytes[at] ^= 0x10;
                vfs.overwrite(&n, bytes);
            }
            Break::Missing(key) => vfs.remove(&name(key, entry(key).file)).unwrap(),
            Break::VersionOne(key) => {
                let n = name(key, entry(key).file);
                let mut bytes = vfs.durable_content(&n).unwrap();
                assert_eq!(
                    bytes[..8],
                    *b"RZIDX\0\0\x02",
                    "this binary writes version 2"
                );
                bytes[7] = 1;
                vfs.overwrite(&n, bytes);
            }
            Break::ReplayPanic(rep) => cfg.test.inject_rep_panic = Some((rep, tail)),
            _ => {}
        }
        let faults = rizzdb_txn::testing::ReadFaults::new("t");
        if matches!(case, Break::SettleReadError) {
            faults.fail_reads(true);
            cfg.test.read_faults = Some(faults.clone());
        }
        let e = Engine::open(shared(&vfs), cfg).unwrap();
        faults.fail_reads(false);
        let r = e.recovery_report().clone();
        assert_eq!(
            r.derived_rebuilt
                .iter()
                .map(|(k, _)| *k)
                .collect::<Vec<_>>(),
            expected.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            "{what}: {:?}",
            r.derived_rebuilt
        );
        for ((_, reason), (_, prefix)) in r.derived_rebuilt.iter().zip(&expected) {
            assert!(reason.starts_with(prefix), "{what}: {reason}");
        }
        // Review of items 2–3: the version 1 file fails the header magic (rule X1).
        if matches!(case, Break::VersionOne(_)) {
            let reason = &r.derived_rebuilt[0].1;
            assert!(
                reason.contains("X1") && reason.contains("magic"),
                "{what}: {reason}"
            );
        }
        let loaded: Vec<RepKey> = [KP, KI]
            .into_iter()
            .filter(|k| !expected.iter().any(|(e, _)| e == k))
            .collect();
        assert_eq!(r.derived_loaded, loaded, "{what}");
        for k in &loaded {
            let RepKey::Index(i) = k;
            let attached = e.index_lifecycle(*i);
            assert_eq!(attached, Some(Lifecycle::Attached), "{what}: {k:?} at open");
        }
        attach(&e); // the rebuilt ones through the handover
        check(&e, t, Some(P), Some(I), &model, what);
        // The next checkpoint persists every representation again.
        e.checkpoint_flushing().unwrap();
        for k in [KP, KI] {
            assert!(derived(&e, k).persisted().is_some(), "{what}: {k:?}");
        }
        drop(e);
        let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
        assert_eq!(
            e.recovery_report().derived_loaded,
            [KP, KI],
            "{what}: reopen"
        );
        assert!(e.recovery_report().derived_rebuilt.is_empty(), "{what}");
        check(&e, t, Some(P), Some(I), &model, what);
    }
}

/// A representation dropped by P3 on a clean reopen (nothing replayed, no re-persist: its
/// entry still names the corrupt file) starts with `RepPersist` empty, so its first attached
/// checkpoint writes a new file instead of raising the corrupt one.
#[test]
fn a_dropped_representation_writes_at_its_first_checkpoint_instead_of_raising() {
    let vfs = SimVfs::new(14);
    let (e, t, _u) = fixture(&vfs, config(RowStorage::Reference));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let model = rows(&e, t);
    let p1 = persisted(&e, KP);
    drop(e);
    let n = name(KP, p1.file);
    let mut bytes = vfs.durable_content(&n).unwrap();
    bytes[20] ^= 1;
    vfs.overwrite(&n, bytes);
    let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
    let r = e.recovery_report().clone();
    assert!(!r.checkpointed, "clean reopen");
    assert_eq!(r.derived_loaded, [KI]);
    assert_eq!(r.derived_rebuilt.len(), 1);
    assert!(r.derived_rebuilt[0].1.starts_with("file check: "));
    assert_eq!(
        persisted(&e, KP),
        p1,
        "the entry still names the corrupt file"
    );
    attach(&e);
    e.checkpoint().unwrap(); // no commit since the manifest: the derived decision installs
    let p2 = persisted(&e, KP);
    assert_ne!(p2.file, p1.file, "written, not raised");
    assert_eq!(persisted(&e, KI).replay_from, p2.replay_from);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
    assert_eq!(e.recovery_report().derived_loaded, [KP, KI]);
    check(&e, t, Some(P), Some(I), &model, "after the rewrite");
}

/// Loading takes its code limit from the
/// reopening engine's configuration. Reopened with `max_index_codes` 10, the file of `P` (20
/// distinct keys) fails rule X6 and is rebuilt with that reason; `I` (4 values) is loaded.
#[test]
fn a_lower_code_limit_at_reopen_rebuilds_with_x6() {
    let vfs = SimVfs::new(16);
    let (e, _t, _u) = fixture(&vfs, config(RowStorage::Reference));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    drop(e);
    let cfg = EngineConfig {
        test: TestHooks {
            max_index_codes: 10,
            ..config(RowStorage::Reference).test
        },
        ..config(RowStorage::Reference)
    };
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let r = e.recovery_report().clone();
    assert_eq!(r.derived_loaded, [KI]);
    assert_eq!(r.derived_rebuilt.len(), 1, "{:?}", r.derived_rebuilt);
    let (key, reason) = &r.derived_rebuilt[0];
    assert_eq!(*key, KP);
    assert!(
        reason.starts_with("file check: ")
            && reason.ends_with("X6: position 0: 20 values above the code limit 10"),
        "{reason}"
    );
}

/// `load_representations = false` (exit criterion 3's comparison): every persisted entry is
/// treated as `rebuild-required`; the representations rebuild and answer the same.
#[test]
fn load_representations_off_rebuilds_everything() {
    let vfs = SimVfs::new(15);
    let (e, t, _u) = fixture(&vfs, config(RowStorage::Lsm));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let model = rows(&e, t);
    drop(e);
    let cfg = EngineConfig {
        test: TestHooks {
            load_representations: false,
            ..config(RowStorage::Lsm).test
        },
        ..config(RowStorage::Lsm)
    };
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let r = e.recovery_report().clone();
    assert!(r.derived_loaded.is_empty());
    assert_eq!(r.derived_rebuilt.len(), 2);
    assert!(
        r.derived_rebuilt
            .iter()
            .all(|(_, why)| why.starts_with("rebuild-required"))
    );
    assert_eq!(e.index_lifecycle(P), Some(Lifecycle::Registered));
    attach(&e);
    assert_eq!(builds(&e), 2);
    check(&e, t, Some(P), Some(I), &model, "rebuilt");
}

/// Code review of item 5a, M1, and the 5a L3 test: after a recovery the tables' last-mutation
/// timestamps are the last replayed commits that mutated them (set when the store is built,
/// before any checkpoint can run); in both LSM rule-A orders (the table's `replay_from` below
/// the representations', and above) a mutation in the WAL tail is replayed into the loaded
/// writers, the re-persist **writes** them (never raises), a later commit to the table makes
/// the next checkpoint write again, and a commit to another table only raises them. The
/// retained WAL is exactly what lies after the minimum (exit criterion 4d).
#[test]
fn a_tail_mutation_is_written_in_both_rule_a_orders() {
    for table_below in [true, false] {
        let what = if table_below {
            "table held below the representations"
        } else {
            "representations held below the table"
        };
        let vfs = SimVfs::new(16);
        let (e, t, u) = fixture(&vfs, config(RowStorage::Lsm));
        attach(&e);
        if table_below {
            // After a flushing checkpoint, a commit leaves a small active memtable, which a
            // plain checkpoint keeps in the WAL (rule A); the representations, rebuilt since
            // their entries (new epoch), are written at that checkpoint's `C`.
            e.checkpoint_flushing().unwrap();
            put(&e, t, 0..2, 1);
            e.rebuild_index(P);
            e.rebuild_index(I);
            attach(&e);
            e.checkpoint().unwrap();
        } else {
            e.checkpoint_flushing().unwrap();
            put(&e, t, 0..2, 1); // changed, below the rewrite threshold: kept
            e.lsm_freeze(t).unwrap();
            e.lsm_freeze(u).unwrap();
            e.checkpoint().unwrap(); // the frozen memtables are flushed: the tables move
        }
        let m = e.current_manifest();
        let table_from = m.tables[&t].replay_from();
        let rep_from = persisted(&e, KP).replay_from;
        assert_eq!(persisted(&e, KI).replay_from, rep_from, "{what}");
        if table_below {
            assert!(table_from < rep_from, "{what}: {table_from} < {rep_from}");
        } else {
            assert!(rep_from < table_from, "{what}: {rep_from} < {table_from}");
        }
        assert_eq!(m.min_replay_from(), table_from.min(rep_from), "{what}");
        let (p1, i1) = (persisted(&e, KP), persisted(&e, KI));
        let last_t = put(&e, t, 5..7, 3); // the tail mutation
        let last_u = put(&e, u, 0..1, 4);
        let model = rows(&e, t);
        drop(e);
        let e = Engine::open(shared(&vfs), config(RowStorage::Lsm)).unwrap();
        let r = e.recovery_report().clone();
        assert_eq!(r.derived_loaded, [KP, KI], "{what}");
        assert!(
            r.derived_rebuilt.is_empty(),
            "{what}: {:?}",
            r.derived_rebuilt
        );
        assert_eq!(r.min_replay_from, table_from.min(rep_from), "{what}");
        check(&e, t, Some(P), Some(I), &model, what);
        assert_eq!(e.table_last_mutation(t), last_t, "{what}: M1");
        assert_eq!(e.table_last_mutation(u), last_u, "{what}: M1");
        let ts = e.visible_ts();
        let (p2, i2) = (persisted(&e, KP), persisted(&e, KI));
        assert!(
            p2.file != p1.file && i2.file != i1.file,
            "{what}: written, not raised"
        );
        assert_eq!((p2.replay_from, i2.replay_from), (ts, ts), "{what}");
        // A commit to another table only raises them; one to theirs writes them.
        put(&e, u, 1..2, 5);
        e.checkpoint_flushing().unwrap();
        assert_eq!(persisted(&e, KP).file, p2.file, "{what}: raised");
        put(&e, t, 7..8, 5);
        e.checkpoint_flushing().unwrap();
        assert_ne!(persisted(&e, KP).file, p2.file, "{what}: written");
        assert_ne!(persisted(&e, KI).file, i2.file, "{what}: written");
        let model = rows(&e, t);
        drop(e);
        let e = Engine::open(shared(&vfs), config(RowStorage::Lsm)).unwrap();
        assert_eq!(e.recovery_report().derived_loaded, [KP, KI], "{what}");
        check(&e, t, Some(P), Some(I), &model, what);
    }
}

/// `Table::note_mutation` is monotone (code review of item 5a, M1): the engine start never
/// lowers a stored value; a table without a replayed mutation starts at 0.
#[test]
fn last_mutation_after_recovery_without_a_tail() {
    let vfs = SimVfs::new(17);
    let (e, t, u) = fixture(&vfs, config(RowStorage::Reference));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Reference)).unwrap();
    assert_eq!(e.table_last_mutation(t), Timestamp::ZERO);
    assert_eq!(e.table_last_mutation(u), Timestamp::ZERO);
    let ts = put(&e, t, 0..1, 9);
    assert_eq!(e.table_last_mutation(t), ts);
    // With last_mut 0 the unchanged `u`-only commit would raise; `t` changed: written.
    let p = persisted(&e, KP);
    e.checkpoint_flushing().unwrap();
    assert_ne!(persisted(&e, KP).file, p.file);
}

/// Review finding 14-1 through recovery: persisted at `C1`, a commit to the table, a disconnect
/// (injected panic), a rebuild and re-attach (no executor) with commits before and after `Tb`,
/// a checkpoint that must write (not raise), a crash, and a reopen that loads content equal to
/// the row store.
#[test]
fn a_raise_across_incarnations_is_a_write_and_reloads_equal() {
    let run = |inject: Option<Timestamp>| {
        let vfs = SimVfs::new(18);
        let mut cfg = config(RowStorage::Reference);
        cfg.test.inject_rep_panic = inject.map(|ts| (RepId::Index(P), ts));
        let (e, t, u) = fixture(&vfs, cfg);
        attach(&e);
        e.checkpoint().unwrap();
        let p1 = persisted(&e, KP);
        let failed = put(&e, t, 0..1, 7);
        put(&e, t, 1..2, 7); // before `Tb`
        (vfs, e, t, u, p1, failed)
    };
    let (_, _, _, _, _, failed) = run(None);
    let (vfs, e, t, u, p1, _) = run(Some(failed));
    assert_ne!(e.index_lifecycle(P), Some(Lifecycle::Attached));
    attach(&e); // rebuilt at `Tb`
    put(&e, u, 0..1, 7); // after `Tb`: only another table
    e.checkpoint().unwrap();
    let p2 = persisted(&e, KP);
    assert_ne!(p2.file, p1.file, "written, not raised");
    let model = rows(&e, t);
    drop(e);
    let crashed = vfs.crash(3);
    let e = Engine::open(shared(&crashed), config(RowStorage::Reference)).unwrap();
    assert_eq!(e.recovery_report().derived_loaded, [KP, KI]);
    check(&e, t, Some(P), Some(I), &model, "after the rebuild");
}

/// A randomized differential with reopen steps (exit criterion 3; the row and representation
/// paths, tiny LSM settings under `RIZZDB_LSM_TINY=1`): random upserts and deletes, held
/// snapshots, GC, maintenance, plain and flushing checkpoints, clean reopens and crashes. After
/// every reopen the row store equals the model, every representation with a persisted entry
/// was loaded (none rebuilt for "file check", "replay panic" or "settle read error"), forced
/// queries answer at once and equal the row store, and equal an engine opened from the same
/// directory with `load_representations = false` (rebuilt). The seeds cycle the LSM, reference
/// and column storages. Seeded: `RIZZDB_SEED`.
#[test]
fn slow_representations_load_across_reopens_like_a_rebuilt_engine() {
    let seeds: Vec<u64> = match std::env::var("RIZZDB_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => (0..12).collect(),
    };
    let (mut loaded_total, mut reopens) = (0usize, 0usize);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        // The three storages in turn (LSM, reference, and column-primary).
        let storage =
            [RowStorage::Lsm, RowStorage::Reference, RowStorage::Column][seed as usize % 3];
        let cfg = EngineConfig {
            test: TestHooks {
                work_batch: 4,
                ..config(storage).test
            },
            ..config(storage)
        };
        let mut vfs = SimVfs::new(seed);
        let mut e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        let mut model: BTreeMap<i64, i64> = BTreeMap::new();
        let mut reps = (false, false);
        for step in 0..160 {
            match rng.random_range(0..100) {
                0..=49 => {
                    let mut tx = e.begin();
                    let mut writes = BTreeMap::new();
                    for _ in 0..rng.random_range(1..5) {
                        let k = rng.random_range(0..40);
                        let v = rng.random_range(0..6);
                        match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                            Some((id, _)) if rng.random_bool(0.3) => {
                                tx.delete(t, id).unwrap();
                                writes.insert(k, None);
                            }
                            Some((id, _)) => {
                                tx.update(t, id, row(k, v)).unwrap();
                                writes.insert(k, Some(v));
                            }
                            None => {
                                tx.insert(t, row(k, v)).unwrap();
                                writes.insert(k, Some(v));
                            }
                        }
                    }
                    tx.commit().unwrap();
                    for (k, v) in writes {
                        match v {
                            Some(v) => model.insert(k, v),
                            None => model.remove(&k),
                        };
                    }
                }
                50..=54 => {
                    put(&e, u, 0..1, step);
                }
                55..=59 if !reps.0 => {
                    e.create_index("p", t, ColumnId::ZERO).unwrap();
                    reps.0 = true;
                }
                60..=64 if !reps.1 => {
                    e.create_index("i", t, ColumnId::new(1)).unwrap();
                    reps.1 = true;
                }
                65..=69 => {
                    // A held snapshot across updates, GC and a checkpoint: index rows in D in
                    // the file (settled at the next recovery).
                    let pin = e.begin_read_only();
                    let (from, v) = (rng.random_range(0..40), rng.random_range(0..6));
                    put(&e, t, from..40, v);
                    for k in from..40 {
                        model.insert(k, v);
                    }
                    e.gc();
                    e.maintain();
                    e.checkpoint_flushing().unwrap();
                    drop(pin);
                }
                70..=74 => {
                    e.gc();
                }
                75..=84 => {
                    for _ in 0..rng.random_range(1..4) {
                        e.maintain();
                    }
                    if rng.random_bool(0.4) {
                        e.checkpoint_flushing().unwrap();
                    } else {
                        e.checkpoint().unwrap();
                    }
                }
                85..=99 => {
                    assert_eq!(rows(&e, t), model, "seed {seed} step {step}: before reopen");
                    let manifest = e.current_manifest();
                    drop(e);
                    if rng.random_bool(0.5) {
                        vfs = vfs.crash(rng.random());
                    }
                    e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
                    reopens += 1;
                    let r = e.recovery_report().clone();
                    for (key, why) in &r.derived_rebuilt {
                        assert!(
                            why == "rebuild-required" || why == "created in the tail",
                            "seed {seed} step {step}: {key:?} {why}"
                        );
                    }
                    let persisted: Vec<RepKey> = manifest
                        .derived
                        .iter()
                        .filter(|(_, s)| s.persisted().is_some())
                        .map(|(k, _)| *k)
                        .collect();
                    assert_eq!(r.derived_loaded, persisted, "seed {seed} step {step}");
                    loaded_total += persisted.len();
                    // The ids follow the creation order, which the history draws.
                    let named = |name: &str| e.begin_read_only().index(name);
                    let (p, i) = (named("p"), named("i"));
                    if let Some(p) = p.filter(|p| r.derived_loaded.contains(&RepKey::Index(*p))) {
                        check(
                            &e,
                            t,
                            Some(p),
                            None,
                            &model,
                            &format!("seed {seed} step {step}"),
                        );
                    }
                    if let Some(i) = i.filter(|i| r.derived_loaded.contains(&RepKey::Index(*i))) {
                        check(
                            &e,
                            t,
                            None,
                            Some(i),
                            &model,
                            &format!("seed {seed} step {step}"),
                        );
                    }
                    // Like a rebuilt engine over the same directory.
                    let copy = vfs.crash(rng.random());
                    let rebuilt = Engine::open(
                        shared(&copy),
                        EngineConfig {
                            test: TestHooks {
                                load_representations: false,
                                ..cfg.clone().test
                            },
                            ..cfg.clone()
                        },
                    )
                    .unwrap();
                    attach(&rebuilt);
                    attach(&e);
                    let (a, b) = (e.begin_read_only(), rebuilt.begin_read_only());
                    if let Some(p) = p {
                        for k in 0..40 {
                            let k = Value::Int64(k);
                            assert_eq!(
                                a.index_lookup(p, &k).unwrap(),
                                b.index_lookup(p, &k).unwrap(),
                                "seed {seed} step {step}: loaded vs rebuilt index p"
                            );
                        }
                    }
                    if let Some(i) = i {
                        for v in 0..6 {
                            let v = Value::Int64(v);
                            assert_eq!(
                                a.index_lookup(i, &v).unwrap(),
                                b.index_lookup(i, &v).unwrap(),
                                "seed {seed} step {step}: loaded vs rebuilt index i"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        check(&e, t, None, None, &model, "end");
    }
    eprintln!("{reopens} reopens, {loaded_total} representations loaded");
    if std::env::var("RIZZDB_SEED").is_err() {
        assert!(loaded_total >= 20, "not vacuous: {loaded_total} loaded");
    }
}

/// A [`Vfs`] whose reads of one `<id>.idx` file fail.
struct FailIndexReads(SimVfs, String);

impl FailIndexReads {
    fn fail(name: &str) -> rizzdb_core::Error {
        rizzdb_core::Error::Io {
            op: "read",
            file: name.to_owned(),
            message: "injected".to_owned(),
        }
    }
}

impl Vfs for FailIndexReads {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        self.0.create(name)
    }
    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        if name == self.1 {
            return Err(Self::fail(name));
        }
        self.0.open(name)
    }
    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsReadFile>> {
        if name == self.1 {
            return Err(Self::fail(name));
        }
        self.0.open_read(name)
    }
    fn list(&self) -> rizzdb_core::Result<Vec<String>> {
        self.0.list()
    }
    fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
        self.0.rename(from, to)
    }
    fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
        self.0.remove(name)
    }
    fn sync_dir(&self) -> rizzdb_core::Result<()> {
        self.0.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.0.random_u64()
    }
    fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
        self.0.lock()
    }
    fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
        self.0.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn rizzdb_log::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        self.0.export(name, len, dest, to)
    }
}

/// Code review of item 6, L2: an I/O error reading a representation file is not a content
/// failure: the representation is rebuilt with the reason `"file read error: …"` (not "file
/// check"), the open succeeds, the other representation is loaded, and the rebuilt index
/// answers like the row store.
#[test]
fn a_file_read_error_rebuilds_with_its_own_reason() {
    let vfs = SimVfs::new(12);
    let (e, t, _u) = fixture(&vfs, config(RowStorage::Reference));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let failing = name(KI, persisted(&e, KI).file);
    put(&e, t, 0..2, 3);
    let model = rows(&e, t);
    drop(e);
    let e = Engine::open(
        Arc::new(FailIndexReads(vfs.clone(), failing)),
        config(RowStorage::Reference),
    )
    .unwrap();
    let r = e.recovery_report().clone();
    assert_eq!(r.derived_loaded, [KP]);
    assert_eq!(r.derived_rebuilt.len(), 1, "{:?}", r.derived_rebuilt);
    let (key, why) = &r.derived_rebuilt[0];
    assert_eq!(*key, KI);
    assert!(why.starts_with("file read error: "), "{why}");
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    check(&e, t, Some(P), Some(I), &model, "after the read error");
}

/// `t3(k, v, w)` with rows 0..20 (`v = k % 4`, `w = 0`), the indexes `P (k)`
/// and `I (v)` on it, and the two-column table `u`.
fn patch_fixture(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let e = Engine::create(shared(vfs), cfg).unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: "t3".to_owned(),
            columns: vec![col("k"), col("v"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    let mut tx = e.begin();
    for k in 0..20 {
        let r = Row::new(vec![Value::Int64(k), Value::Int64(k % 4), Value::Int64(0)]);
        tx.insert(t, r).unwrap();
    }
    tx.commit().unwrap();
    put(&e, u, 0..3, 0);
    e.create_index("p", t, ColumnId::ZERO).unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    (e, t, u)
}

/// Patches slot `slot` of rows `keys` of `t` to `v` in one commit; its commit timestamp.
fn patch(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>, slot: u16, v: i64) -> Timestamp {
    let mut tx = e.begin();
    for k in keys {
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
        tx.update_columns(t, id, &[(ColumnId::new(slot), Value::Int64(v))])
            .unwrap();
    }
    tx.commit().unwrap().expect("a write commit")
}

/// Loaded indexes across patches the table also replays: persisted representations, then patches
/// naming and not naming the indexed slot `v` above both their and the table's `replay_from`;
/// after recovery both are loaded (not rebuilt) and equal the row store, on all three storages.
#[test]
fn loaded_representations_replay_patches_the_table_replays() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let what = format!("{storage:?}");
        let vfs = SimVfs::new(21);
        let (e, t, _u) = patch_fixture(&vfs, config(storage));
        attach(&e);
        e.checkpoint().unwrap();
        let m = e.current_manifest();
        let table_from = m.tables[&t].replay_from();
        let rep_from = persisted(&e, KP)
            .replay_from
            .max(persisted(&e, KI).replay_from);
        let first = patch(&e, t, 0..5, 1, 7); // the slot `I` indexes
        patch(&e, t, 3..9, 2, 9); // neither
        patch(&e, t, 4..6, 1, 6);
        // Code review of items 8c and 8d, L7: every patch lies above both replay points.
        assert!(
            rep_from < first && table_from < first,
            "{what}: {rep_from}, {table_from} < {first}"
        );
        let model = rows(&e, t);
        drop(e);
        let e = Engine::open(shared(&vfs), config(storage)).unwrap();
        let r = e.recovery_report().clone();
        assert_eq!(r.derived_loaded, [KP, KI], "{what}");
        assert!(
            r.derived_rebuilt.is_empty(),
            "{what}: {:?}",
            r.derived_rebuilt
        );
        check(&e, t, Some(P), Some(I), &model, &what);
        let w: Vec<Value> = e
            .begin_read_only()
            .scan(t)
            .unwrap()
            .iter()
            .map(|(_, r)| r.values()[2].clone())
            .collect();
        assert_eq!(
            w.iter().filter(|v| **v == Value::Int64(9)).count(),
            6,
            "{what}"
        );
    }
}

/// Derived-only patch replay (ADR-0035): with the representations held below
/// the table (LSM rule A), the records between are replayed only for them. A patch there gives
/// them no after-image: the loaded indexes replay it by the patch rule (one naming the column
/// of `I`, one not) and stay loaded; afterwards both equal the row store.
#[test]
fn derived_only_patches_keep_both_indexes() {
    let vfs = SimVfs::new(22);
    let (e, t, u) = patch_fixture(&vfs, config(RowStorage::Lsm));
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let first = patch(&e, t, 0..2, 1, 5); // names the column of `I`
    let last = patch(&e, t, 2..4, 2, 8); // does not
    e.lsm_freeze(t).unwrap();
    e.lsm_freeze(u).unwrap();
    e.checkpoint().unwrap(); // the tables move above; the representations stay
    let m = e.current_manifest();
    let table_from = m.tables[&t].replay_from();
    let rep_from = persisted(&e, KP).replay_from;
    assert_eq!(persisted(&e, KI).replay_from, rep_from);
    // Code review of items 8c and 8d, L7: both patches lie in the derived-only range.
    assert!(
        rep_from < first && last <= table_from,
        "{rep_from} < {first} .. {last} <= {table_from}"
    );
    let model = rows(&e, t);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm)).unwrap();
    let r = e.recovery_report().clone();
    assert_eq!(
        r.derived_loaded,
        [KP, KI],
        "the indexes replay the derived-only patches"
    );
    assert!(r.derived_rebuilt.is_empty(), "{:?}", r.derived_rebuilt);
    assert_eq!(rizzdb_txn::testing::content_fallbacks(&r), []);
    check(&e, t, Some(P), Some(I), &model, "loaded indexes");
}

/// A [`Vfs`] that records the names it opens for writing ([`Vfs::open`]).
struct RecordWriteOpens(SimVfs, Arc<std::sync::Mutex<Vec<String>>>);

impl Vfs for RecordWriteOpens {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        self.0.create(name)
    }
    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        self.1.lock().unwrap().push(name.to_owned());
        self.0.open(name)
    }
    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsReadFile>> {
        self.0.open_read(name)
    }
    fn list(&self) -> rizzdb_core::Result<Vec<String>> {
        self.0.list()
    }
    fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
        self.0.rename(from, to)
    }
    fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
        self.0.remove(name)
    }
    fn sync_dir(&self) -> rizzdb_core::Result<()> {
        self.0.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.0.random_u64()
    }
    fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
        self.0.lock()
    }
    fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
        self.0.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn rizzdb_log::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        self.0.export(name, len, dest, to)
    }
}

/// An open reads the files the manifest references (indexes, system files) read-only: a
/// handle opened for writing makes an overlay filesystem copy the whole file (into memory in a
/// container) to be read. Only the WAL is opened for writing.
#[test]
fn an_open_writes_no_referenced_file() {
    for storage in [RowStorage::Reference, RowStorage::Lsm] {
        let vfs = SimVfs::new(13);
        let (e, _t, _u) = fixture(&vfs, config(storage));
        attach(&e);
        e.checkpoint_flushing().unwrap();
        assert!(matches!(derived(&e, KI), DerivedState::Persisted(_)));
        drop(e);
        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let e = Engine::open(
            Arc::new(RecordWriteOpens(vfs.clone(), opened.clone())),
            config(storage),
        )
        .unwrap();
        attach(&e);
        let opened = opened.lock().unwrap().clone();
        assert!(
            opened.iter().all(|n| n.starts_with("wal-")),
            "{storage:?}: opened for writing: {opened:?}"
        );
    }
}

/// End-to-end `Engine` verification of stronger `SimVfs` fault injection (`ADR-0011`):
/// 1. Resting bit rot on synced WAL frames, manifest, and LSM `.run` blocks surfaces
///    `WalCorrupted`, `ManifestCorrupted`, or `StorageCorrupted` (never silent wrong rows).
/// 2. Persistent `ENOSPC` rejects commits, checkpoints, and `bulk_load` without corrupting prior
///    durable state, and once cleared, crash-and-reopen recovers 100% of prior durable commits and
///    resumes normal writes.
/// 3. Injected `create`, `rename`, `read`, and `open` faults surface clean I/O errors and leave
///    durable state recoverable.
#[test]
fn synced_bit_rot_enospc_and_vfs_faults_surface_cleanly() {
    use rizzdb_core::Error;
    use rizzdb_log::Vfs;

    let vfs = SimVfs::new(0xFA17);
    let mut cfg = config(RowStorage::Lsm);
    cfg.lsm.row_cache_bytes = 0; // force every read through Vfs::read_at
    let (e, t, u) = fixture(&vfs, cfg.clone());
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let _ = put(&e, t, 20..22, 9);
    let active_wal = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("wal-") && n.ends_with(".log"))
        .max()
        .expect("active wal segment");
    let after_first = vfs.durable_content(&active_wal).unwrap().len();
    let post_ckpt_ts = put(&e, t, 22..24, 9);
    let expected_rows = rows(&e, t);
    drop(e);

    // 1a. Bit rot inside a synced WAL frame followed by a synced frame whose `synced_through`
    // covers it surfaces `WalCorrupted`.
    {
        let rot = vfs.crash(101);
        assert!(rot.corrupt_synced_bit(&active_wal, after_first - 8, 0));
        match Engine::open(shared(&rot), cfg.clone()) {
            Err(Error::WalCorrupted { .. }) => {}
            Ok(_) => panic!("expected WalCorrupted on bit-rotted synced WAL frame"),
            Err(other) => panic!("expected WalCorrupted, got {other:?}"),
        }
    }

    // 1b. Bit rot on synced `MANIFEST-*` surfaces `CheckpointCorrupted`.
    {
        let rot = vfs.crash(102);
        let manifest_name = rot
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .max()
            .expect("manifest file");
        let mlen = rot.durable_content(&manifest_name).unwrap().len();
        assert!(rot.corrupt_synced_bit(&manifest_name, mlen / 2, 3));
        match Engine::open(shared(&rot), cfg.clone()) {
            Err(Error::CheckpointCorrupted { .. }) => {}
            Ok(_) => panic!("expected CheckpointCorrupted on bit-rotted manifest"),
            Err(other) => panic!("expected CheckpointCorrupted, got {other:?}"),
        }
    }

    // 1c. Bit rot on synced LSM `.run` file surfaces `StorageCorrupted` on read.
    let run_name = vfs
        .list()
        .unwrap()
        .into_iter()
        .find(|n| {
            std::path::Path::new(n)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("run"))
        })
        .expect("flushed .run file");
    {
        let rot = vfs.crash(103);
        let rlen = rot.durable_content(&run_name).unwrap().len();
        assert!(rot.corrupt_random_synced_bit(&run_name, 0..rlen).is_some());
        match Engine::open(shared(&rot), cfg.clone()) {
            Err(Error::StorageCorrupted { .. }) => {}
            Ok(reopened) => {
                let err = reopened.begin_read_only().scan(t).unwrap_err();
                assert!(
                    matches!(err, Error::StorageCorrupted { .. }),
                    "expected StorageCorrupted on bit-rotted .run read, got {err:?}"
                );
            }
            Err(other) => panic!("unexpected open error: {other:?}"),
        }
    }

    // 2. Persistent `ENOSPC` + `create`/`rename`/`read`/`open` faults preserve durable state.
    {
        let create_fault_vfs = vfs.crash(108);
        let e = Engine::open(shared(&create_fault_vfs), cfg.clone()).unwrap();
        assert_eq!(e.visible_ts(), post_ckpt_ts);
        assert_eq!(rows(&e, t), expected_rows);
        put(&e, t, 26..28, 3);
        create_fault_vfs.fail_creates_matching("00000000");
        assert!(e.checkpoint_flushing().is_err());
    }

    let clean = vfs.crash(104);
    clean.fail_opens_matching("MANIFEST-");
    assert!(matches!(
        Engine::open(shared(&clean), cfg.clone()),
        Err(Error::Io { .. })
    ));

    let clean_read = vfs.crash(105);
    clean_read.fail_reads_matching(&run_name);
    match Engine::open(shared(&clean_read), cfg.clone()) {
        Err(Error::Io { .. }) => {}
        Ok(reopened) => {
            assert!(matches!(
                reopened.begin_read_only().scan(t),
                Err(Error::Io { .. })
            ));
        }
        Err(other) => panic!("expected Io error on .run read fault, got {other:?}"),
    }

    // Persistent ENOSPC rejects bulk_load, checkpoint, and WAL growth, then recovers cleanly once
    // space is restored.
    let full_vfs = vfs.crash(106);
    let e_full = Engine::open(shared(&full_vfs), cfg.clone()).unwrap();
    let (empty_t, _) = e_full.create_table(table("bulk_enospc")).unwrap();
    let expected_with_ddl = rows(&e_full, t);
    full_vfs.set_enospc(true);
    assert!(
        e_full
            .bulk_load(
                empty_t,
                (0..10).map(|k| rizzdb_core::Row::new(vec![
                    rizzdb_core::Value::Int64(k),
                    rizzdb_core::Value::Int64(k),
                ]))
            )
            .is_err()
    );
    assert!(e_full.checkpoint().is_err());
    let mut tx = e_full.begin();
    tx.insert(
        u,
        rizzdb_core::Row::new(vec![
            rizzdb_core::Value::Int64(999),
            rizzdb_core::Value::Int64(1),
        ]),
    )
    .unwrap();
    assert!(tx.commit().is_err());
    drop(e_full);

    let after_enospc = full_vfs.crash(107);
    after_enospc.set_enospc(false);
    let recovered = Engine::open(shared(&after_enospc), cfg).unwrap();
    assert_eq!(rows(&recovered, t), expected_with_ddl);
    put(&recovered, t, 30..32, 4);
    assert_eq!(recovered.begin_read_only().scan(t).unwrap().len(), 26);
}

/// Fast multi-writer crash-recovery smoke test (`< 1 s`): concurrent group-commit writers
/// alongside `bulk_load`, `CREATE INDEX`, `ALTER TABLE`, and `checkpoint` recover every
/// acknowledged `Sync` commit and index cleanly after a `SimVfs` halt (`ADR-0006`, `ADR-0011`).
#[test]
#[allow(clippy::disallowed_methods)]
fn multi_writer_group_commit_ddl_and_bulk_load_crash_smoke() {
    use rizzdb_core::{ColumnDef, DataType, Row, Value};
    use rizzdb_txn::Durability;

    let vfs = SimVfs::new(0x4D57);
    let mut cfg = config(RowStorage::Lsm);
    cfg.clock = rizzdb_txn::testing::SimHaltClock::new(vfs.clone());
    let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
    let (t, _) = e.create_table(table("mw_t")).unwrap();
    let (idx, _) = e.create_index("mw_idx", t, ColumnId::new(1)).unwrap();

    let acked = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for wid in 0..2usize {
        let ew = Arc::clone(&e);
        let vw = vfs.clone();
        let aw = Arc::clone(&acked);
        let bw = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bw.wait();
            for step in 0..16i64 {
                if vw.halted() {
                    break;
                }
                let k = (wid as i64 * 100) + step;
                let v = (step + 1) * 7;
                let mut tx = ew.begin();
                tx.set_durability(Durability::Sync);
                let Ok(def) = tx.table_def(t) else { break };
                let mut vals = vec![Value::Int64(k), Value::Int64(v)];
                while vals.len() < def.columns.len() {
                    vals.push(Value::Int64(0));
                }
                if tx.insert(t, Row::new(vals)).is_err() {
                    break;
                }
                if tx.commit().is_ok() {
                    aw.lock().unwrap().insert(k, v);
                } else if vw.halted() {
                    break;
                }
            }
        }));
    }

    // Durable baseline auxiliary table before arming the mid-flight crash.
    let (aux0, _) = e.create_table(table("mw_aux_0")).unwrap();
    assert_eq!(
        e.bulk_load(
            aux0,
            (0..20i64).map(|k| Row::new(vec![Value::Int64(k), Value::Int64(k * 2)]))
        )
        .unwrap(),
        20
    );

    // Arm `halt_after` *before* releasing concurrent group-commit writers + in-flight `bulk_load`,
    // `ALTER TABLE`, `CREATE INDEX`, and `checkpoint`.
    vfs.halt_after(18);
    barrier.wait();

    let acked_aux1 = e
        .create_table(table("mw_aux_1"))
        .and_then(|(aux1, _)| {
            e.bulk_load(
                aux1,
                (0..20i64).map(|k| Row::new(vec![Value::Int64(k), Value::Int64(k * 3)])),
            )
        })
        .is_ok_and(|n| n == 20);
    let _ = e.add_column(
        t,
        ColumnDef {
            name: "extra".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        },
        Value::Int64(0),
    );
    let _ = e.create_ordered_index("mw_ord", t, vec![ColumnId::new(1)], false);
    let _ = e.checkpoint();

    for h in handles {
        h.join().unwrap();
    }
    drop(e);

    let crashed = vfs.crash(0x99);
    cfg.clock = rizzdb_txn::testing::SimHaltClock::new(crashed.clone());
    let recovered = Engine::open(shared(&crashed), cfg).unwrap();
    let ro = recovered.begin_read_only();
    let got: std::collections::BTreeMap<i64, i64> = ro
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match (&r.values()[0], &r.values()[1]) {
            (Value::Int64(k), Value::Int64(v)) => (*k, *v),
            other => panic!("unexpected row: {other:?}"),
        })
        .collect();
    for (&k, &v) in acked.lock().unwrap().iter() {
        assert_eq!(got.get(&k), Some(&v), "lost acked Sync key {k}");
    }
    let aux0_id = ro.table("mw_aux_0").unwrap();
    assert_eq!(ro.scan(aux0_id).unwrap().len(), 20);
    if acked_aux1 {
        let aux1_id = ro.table("mw_aux_1").unwrap();
        assert_eq!(ro.scan(aux1_id).unwrap().len(), 20);
    }
    drop(ro);
    attach(&recovered);
    recovered.check_bitmap_index_fresh(idx).unwrap();
}
