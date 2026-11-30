//! Phase 14 work item 8, exit criterion 5: a `SimVfs` crash at every operation index of a
//! checkpoint that writes two index files, of a checkpoint that turns a representation
//! `rebuild-required`, of a checkpoint that raises the representations' `replay_from` without
//! writing, and of a recovery that loads both files, replays a tail,
//! settles a loaded dirty set and re-persists while rule A holds its LSM table below the
//! representations. After every crash the recovery equals the model (the operation changes no
//! rows), loads exactly the representations the durable manifest persisted, never falls back
//! for a file check, a read error, a replay panic or error or a settle read error, and the
//! representations answer forced queries like the row store; the next recovery that writes a
//! manifest leaves exactly the referenced files. Phase 25b (ADR 0035): the second
//! representation is a bitmap index `J (k)` in place of the projection `P (k, v)`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::manifest::{DerivedState, RepKey, TableComponent};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RepId, RowStorage, TestHooks};

const WAIT: Duration = Duration::from_secs(10);
const I: IndexId = IndexId::ZERO;
const J: IndexId = IndexId::new(1);
const KI: RepKey = RepKey::Index(I);
const KJ: RepKey = RepKey::Index(J);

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

/// LSM tables with a memtable large enough that a checkpoint keeps it in the WAL (rule A
/// holds the table below the representations), 1 KiB WAL segments, small work batches (the
/// checkpoint reads in many chunks) and an optional injected representation panic.
fn config(inject: Option<(RepId, Timestamp)>) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            checkpoint_wal_bytes: 64 << 20,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(1 << 20),
        test: TestHooks {
            work_batch: 16,
            inject_rep_panic: inject,
            ..TestHooks::default()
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
            None => drop(tx.insert(t, row(k, v)).unwrap()),
        }
    }
    tx.commit().unwrap().unwrap()
}

fn rows_of(e: &EngineInner, t: TableId) -> Vec<(i64, i64)> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values() {
            [Value::Int64(k), Value::Int64(v)] => (*k, *v),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Waits until both indexes cover `visible_ts` (no executor: maintenance runs in the waits).
fn attach(e: &EngineInner) {
    let ts = e.visible_ts();
    assert!(e.wait_for_index(I, ts, WAIT));
    assert!(e.wait_for_index(J, ts, WAIT));
}

fn derived(e: &EngineInner, key: RepKey) -> DerivedState {
    e.current_manifest().derived[&key]
}

/// The representations the durable manifest of `vfs` persisted.
fn persisted_entries(vfs: &SimVfs) -> BTreeSet<RepKey> {
    rizzdb_txn::testing::persisted_derived(&shared(vfs)).unwrap()
}

/// Rows of `t` and `u` the recovery must hold.
struct Expected {
    t: Vec<(i64, i64)>,
    u: Vec<(i64, i64)>,
}

/// A database with tables `t` (rows 0..40) and `u` (rows 0..5), the indexes `I (v)` and
/// `J (k)` on `t`, attached, and one checkpoint that persisted both.
fn base(seed: u64, inject: Option<(RepId, Timestamp)>) -> (SimVfs, Engine, TableId, TableId) {
    let vfs = SimVfs::new(seed);
    let e = Engine::create(shared(&vfs), config(inject)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..40, 0);
    put(&e, u, 0..5, 0);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    e.create_index("j", t, ColumnId::ZERO).unwrap();
    attach(&e);
    e.checkpoint().unwrap();
    assert!(matches!(derived(&e, KI), DerivedState::Persisted(_)));
    assert!(matches!(derived(&e, KJ), DerivedState::Persisted(_)));
    (vfs, e, t, u)
}

/// Exit criterion 5's forbidden fallbacks ([`rizzdb_txn::testing::CONTENT_FALLBACKS`]).
fn assert_no_content_fallback(e: &EngineInner, what: &str) {
    let fallbacks = rizzdb_txn::testing::content_fallbacks(e.recovery_report());
    assert!(fallbacks.is_empty(), "{what}: rebuilt: {fallbacks:?}");
}

/// Checks a recovered engine: the expected rows, the persisted representations loaded and
/// attached at open, no forbidden fallback, and both representations answering like the row
/// store (the others after their rebuild).
fn check(e: &EngineInner, persisted: &BTreeSet<RepKey>, expected: &Expected, what: &str) {
    let tx = e.begin_read_only();
    let (t, u) = (tx.table("t").unwrap(), tx.table("u").unwrap());
    drop(tx);
    assert_eq!(rows_of(e, t), expected.t, "{what}: t");
    assert_eq!(rows_of(e, u), expected.u, "{what}: u");
    assert_no_content_fallback(e, what);
    let r = e.recovery_report();
    let loaded: BTreeSet<RepKey> = r.derived_loaded.iter().copied().collect();
    assert_eq!(&loaded, persisted, "{what}: {:?}", r.derived_rebuilt);
    let ts = e.visible_ts();
    for (key, i) in [(KI, I), (KJ, J)] {
        if loaded.contains(&key) {
            assert_eq!(
                e.index_lifecycle(i),
                Some(rizzdb_txn::Lifecycle::Attached),
                "{what}: {key:?}"
            );
            assert_eq!(
                e.index_coverage(i).map(|c| c.upper),
                Some(ts),
                "{what}: {key:?}"
            );
        }
    }
    attach(e);
    let tx = e.begin_read_only();
    for v in 0..12 {
        let v = Value::Int64(v);
        assert_eq!(
            tx.index_lookup(I, &v).unwrap(),
            tx.lookup_by_scan(I, &v).unwrap(),
            "{what}: index lookup of {v:?}"
        );
    }
    for k in [0, 7, 39, 100] {
        let k = Value::Int64(k);
        assert_eq!(
            tx.index_lookup(J, &k).unwrap(),
            tx.lookup_by_scan(J, &k).unwrap(),
            "{what}: index lookup of key {k:?}"
        );
    }
}

/// Exactly the id-named files the manifest references remain.
fn assert_exact_directory(vfs: &SimVfs, e: &EngineInner, what: &str) {
    let referenced: BTreeSet<String> = e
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

/// The fixture of a case: the file system, the engine (`None` when the operation is the
/// recovery itself) and the rows.
type Fixture = (SimVfs, Option<Engine>, Expected);

/// Runs `op` on a fresh `fixture()` with a halt after every operation index (and once
/// without), crashes, recovers and [`check`]s; then a commit, a second recovery (checked
/// again with the newly durable manifest's entries) and a flushing checkpoint, after which
/// exactly the referenced files remain. Returns the operation count.
fn crash_at_every_operation(
    what: &str,
    fixture: &dyn Fn() -> Fixture,
    op: &dyn Fn(&SimVfs, Option<Engine>),
) -> u64 {
    let (vfs, e, _) = fixture();
    let start = vfs.ops();
    op(&vfs, e);
    let total = vfs.ops() - start;
    assert!(total >= 5, "{what}: {total} operations");
    for k in 0..=total {
        let what = format!("{what}: op {k} of {total}");
        let (vfs, e, expected) = fixture();
        vfs.halt_after(k);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&vfs, e)));
        assert!(r.is_ok(), "{what}: panicked");
        let crashed = vfs.crash(k);
        let persisted = persisted_entries(&crashed);
        let e = Engine::open(shared(&crashed), config(None)).unwrap();
        check(&e, &persisted, &expected, &what);
        // The second recovery, after one more commit to `t` (a tail to replay).
        let t = e.begin_read_only().table("t").unwrap();
        put(&e, t, 100..101, 1);
        let expected = Expected {
            t: rows_of(&e, t),
            u: expected.u,
        };
        drop(e);
        let crashed = crashed.crash(k + 1);
        let persisted = persisted_entries(&crashed);
        let e = Engine::open(shared(&crashed), config(None)).unwrap();
        check(
            &e,
            &persisted,
            &expected,
            &format!("{what}: second recovery"),
        );
        e.checkpoint_flushing().unwrap();
        assert_exact_directory(&crashed, &e, &what);
    }
    eprintln!("{what}: {total} crash points");
    total
}

fn expected(e: &EngineInner, t: TableId, u: TableId) -> Expected {
    Expected {
        t: rows_of(e, t),
        u: rows_of(e, u),
    }
}

/// A checkpoint that writes two new index files (both changed since the base checkpoint;
/// `checkpoint_flushing` forces the write), replacing the old ones.
#[test]
fn a_checkpoint_writing_both_files_crashed_at_every_operation() {
    let fixture = || {
        let (vfs, e, t, u) = base(1, None);
        for k in 0..20 {
            put(&e, t, k..k + 1, k % 7 + 1);
        }
        let exp = expected(&e, t, u);
        (vfs, Some(e), exp)
    };
    let (_, e, _) = fixture();
    let e = e.unwrap();
    let before = e.checkpoint_stats();
    let files = |e: &EngineInner| {
        let m = e.current_manifest();
        (
            m.derived[&KI].persisted().unwrap().file,
            m.derived[&KJ].persisted().unwrap().file,
        )
    };
    let old = files(&e);
    e.checkpoint_flushing().unwrap();
    let after = e.checkpoint_stats();
    assert!(
        after.index_bytes > before.index_bytes,
        "index files were written"
    );
    let new = files(&e);
    assert!(old.0 != new.0 && old.1 != new.1, "both files replaced");
    drop(e);
    crash_at_every_operation("checkpoint writing two .idx", &fixture, &|_, e| {
        let _ = e.unwrap().checkpoint_flushing();
    });
}

/// A checkpoint that turns the index `rebuild-required` (disconnected by an injected panic in
/// its apply, no executor, so no handover re-attaches it first) and writes the other index.
#[test]
fn a_checkpoint_turning_one_rebuild_required_crashed_at_every_operation() {
    let failing = || {
        let (vfs, e, t, _) = base(2, None);
        let ts = e.visible_ts().next();
        drop((vfs, e, t));
        ts
    };
    let at = failing();
    let fixture = || {
        let (vfs, e, t, u) = base(2, Some((RepId::Index(I), at)));
        assert_eq!(put(&e, t, 0..5, 9), at);
        assert_eq!(
            e.index_lifecycle(I),
            Some(rizzdb_txn::Lifecycle::Disconnected)
        );
        let exp = expected(&e, t, u);
        (vfs, Some(e), exp)
    };
    let (_, e, _) = fixture();
    let e = e.unwrap();
    e.checkpoint_flushing().unwrap();
    assert_eq!(derived(&e, KI), DerivedState::RebuildRequired);
    assert!(matches!(derived(&e, KJ), DerivedState::Persisted(_)));
    drop(e);
    crash_at_every_operation(
        "checkpoint turning the index rebuild-required",
        &fixture,
        &|_, e| {
            let _ = e.unwrap().checkpoint_flushing();
        },
    );
}

/// A checkpoint that raises both representations' `replay_from` without writing (only the
/// unrelated table `u` committed since the base checkpoint).
#[test]
fn a_checkpoint_raising_crashed_at_every_operation() {
    let fixture = || {
        let (vfs, e, t, u) = base(3, None);
        for k in 0..10 {
            put(&e, u, k..k + 1, k);
        }
        let exp = expected(&e, t, u);
        (vfs, Some(e), exp)
    };
    let (_, e, _) = fixture();
    let e = e.unwrap();
    let old = (
        *derived(&e, KI).persisted().unwrap(),
        *derived(&e, KJ).persisted().unwrap(),
    );
    let before = e.checkpoint_stats();
    e.checkpoint_flushing().unwrap();
    let new = (
        *derived(&e, KI).persisted().unwrap(),
        *derived(&e, KJ).persisted().unwrap(),
    );
    assert_eq!(
        (new.0.file, new.1.file),
        (old.0.file, old.1.file),
        "files kept"
    );
    assert!(new.0.replay_from > old.0.replay_from && new.1.replay_from > old.1.replay_from);
    let after = e.checkpoint_stats();
    assert_eq!(after.index_bytes, before.index_bytes, "nothing written");
    drop(e);
    crash_at_every_operation("checkpoint raising both", &fixture, &|_, e| {
        let _ = e.unwrap().checkpoint_flushing();
    });
}

/// A recovery that loads both files, replays a tail into them, settles the index's loaded
/// dirty set and re-persists, with rule A holding the LSM table `t` below the
/// representations: `t` has an entry from an earlier checkpoint and its later rows stay in its
/// memtable (in the WAL), while the representations, created after that checkpoint, have no
/// entry and are written at the next one.
#[test]
fn a_recovery_loading_replaying_settling_repersisting_crashed_at_every_operation() {
    let fixture = || {
        let vfs = SimVfs::new(4);
        let e = Engine::create(shared(&vfs), config(None)).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        put(&e, t, 0..40, 0);
        put(&e, u, 0..5, 0);
        e.checkpoint().unwrap();
        put(&e, t, 40..50, 0);
        e.create_index("i", t, ColumnId::new(1)).unwrap();
        e.create_index("j", t, ColumnId::ZERO).unwrap();
        attach(&e);
        // Changed index values under no GC: the index file's dirty set holds them.
        for k in 0..15 {
            put(&e, t, k..k + 1, k % 5 + 1);
        }
        e.checkpoint().unwrap();
        let m = e.current_manifest();
        let rep_from = m.derived[&KI].replay_from().expect("the index persisted");
        assert!(
            m.derived[&KJ].replay_from().is_some(),
            "the second index persisted"
        );
        let TableComponent::Lsm(entry) = &m.tables[&t] else {
            panic!("an LSM table")
        };
        assert!(
            entry.replay_from < rep_from,
            "rule A holds t below the index"
        );
        // The tail.
        for k in 15..25 {
            put(&e, t, k..k + 1, k % 5 + 6);
        }
        let exp = expected(&e, t, u);
        drop(e);
        (vfs, None, exp)
    };
    let (vfs, _, _) = fixture();
    let e = Engine::open(shared(&vfs), config(None)).unwrap();
    let r = e.recovery_report();
    assert_eq!(r.derived_loaded, [KI, KJ]);
    assert!(r.replayed > 0, "a tail replayed");
    assert!(r.settle_rows > 0, "a dirty set settled");
    assert!(r.checkpointed, "re-persisted");
    drop(e);
    crash_at_every_operation(
        "recovery loading, replaying, settling, re-persisting",
        &fixture,
        &|vfs, _| {
            let _ = Engine::open(shared(vfs), config(None));
        },
    );
}

/// Exit criterion 9 (regression part): a database as Phase 13b wrote it — every derived
/// entry kind 4 (`rebuild-required`), a WAL tail after the checkpoint — opens, rebuilds both
/// representations through the handover (reason "rebuild-required"), its next checkpoint
/// persists them (kind 5), and a reopen loads them. The fixture is written by this engine with
/// the representations not yet attached at the checkpoint, which installs exactly the 13b
/// entries (the kind 4 codec is unchanged since 13b; item 3's manifest tests decode a 13b
/// manifest unchanged).
#[test]
fn a_13b_database_rebuilds_then_persists_its_representations() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(None)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    put(&e, t, 0..40, 0);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    e.create_index("j", t, ColumnId::ZERO).unwrap();
    e.checkpoint().unwrap(); // before the builds ran: no executor, nothing attached
    assert_eq!(derived(&e, KI), DerivedState::RebuildRequired);
    assert_eq!(derived(&e, KJ), DerivedState::RebuildRequired);
    put(&e, t, 0..10, 3);
    let rows = rows_of(&e, t);
    drop(e);

    let e = Engine::open(shared(&vfs), config(None)).unwrap();
    let r = e.recovery_report();
    assert!(r.derived_loaded.is_empty());
    assert_eq!(
        r.derived_rebuilt,
        [
            (KI, "rebuild-required".to_owned()),
            (KJ, "rebuild-required".to_owned())
        ]
    );
    assert_eq!(rows_of(&e, t), rows);
    attach(&e);
    assert_eq!(
        e.index_stats()
            .builds
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    e.checkpoint().unwrap();
    assert!(matches!(derived(&e, KI), DerivedState::Persisted(_)));
    assert!(matches!(derived(&e, KJ), DerivedState::Persisted(_)));
    drop(e);

    let e = Engine::open(shared(&vfs), config(None)).unwrap();
    let r = e.recovery_report();
    assert_eq!(r.derived_loaded, [KI, KJ]);
    assert!(r.derived_rebuilt.is_empty());
    assert_eq!(rows_of(&e, t), rows);
    assert_eq!(
        e.index_stats()
            .builds
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}
