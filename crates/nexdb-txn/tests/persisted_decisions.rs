//! Phase 14 work item 5a: the checkpoint decisions for projections and indexes (exit
//! criterion 2, decision table), the no-op rule, `checkpoint_flushing`, raises across
//! incarnations (review finding 14-1, the epoch check), and WAL retention (exit criterion 4b:
//! a disconnected representation releases the WAL at the next checkpoint; 4c: the WAL an
//! attached representation holds back stays bounded). Since item 5b the representation files
//! are real segment and index files; their content is checked against the shadow state here
//! and in `checkpoint.rs` (content equality).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, ProjectionId, Row, TableDefInput, TableId, Timestamp,
    Value,
};
use nexdb_log::files::{FileRef, file_name};
use nexdb_log::manifest::{DerivedEntry, DerivedState, RepKey};
use nexdb_log::{DurableConfig, SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RepId, RowStorage};

const WAIT: Duration = Duration::from_secs(10);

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

/// Reference tables (written at every checkpoint they changed in, so the WAL on disk is what
/// the representations hold), 1 KiB WAL segments, the given `checkpoint_wal_bytes`.
fn config(checkpoint_wal_bytes: u64) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Reference,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            checkpoint_wal_bytes,
            ..LsmConfig::default()
        },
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
        match tx.get_by_pk(t, &Value::Int64(k)).unwrap() {
            Some((id, _)) => tx.update(t, id, row(k, v)).unwrap(),
            None => {
                tx.insert(t, row(k, v)).unwrap();
            }
        }
    }
    tx.commit().unwrap().unwrap()
}

const P: ProjectionId = ProjectionId::ZERO;
const I: IndexId = IndexId::ZERO;
const KP: RepKey = RepKey::Projection(P);
const KI: RepKey = RepKey::Index(I);

fn derived(e: &EngineInner, key: RepKey) -> DerivedState {
    e.current_manifest().derived[&key]
}

fn persisted(e: &EngineInner, key: RepKey) -> DerivedEntry {
    match derived(e, key) {
        DerivedState::Persisted(entry) => entry,
        DerivedState::RebuildRequired => panic!("{key:?}: persisted entry expected"),
    }
}

fn exists(vfs: &SimVfs, key: RepKey, file: FileRef) -> bool {
    vfs.list()
        .unwrap()
        .contains(&file_name(file.id, key.file_kind()))
}

/// Attaches the projection and the index (no executor: maintenance runs in the waits).
fn attach(e: &EngineInner) {
    let ts = e.visible_ts();
    assert!(e.wait_for_coverage(P, ts, WAIT));
    if e.index_lifecycle(I).is_some() {
        assert!(e.wait_for_index(I, ts, WAIT));
    }
}

/// A table `t` with rows 0..10, the projection `P (k, v)` and the index `I (v)` on it, and an
/// unrelated table `u`.
fn fixture(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let (e, t, u) = fixture_without_index(vfs, cfg);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    (e, t, u)
}

/// [`fixture`] without the index.
fn fixture_without_index(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let e = Engine::create(shared(vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..10, 0);
    put(&e, u, 0..3, 0);
    e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    (e, t, u)
}

/// Decision table, rows 1, 2 and 4: a representation not attached at the capture is
/// `rebuild-required`; an attached one without an entry is written at `C` (a file of its
/// kind); unchanged since its entry (only another table committed) it is raised to the new
/// `C` with its file kept. A reopen keeps working with the raised entry (`written_at <
/// replay_from`; loading it is work item 6).
#[test]
fn not_attached_then_written_then_raised() {
    let vfs = SimVfs::new(1);
    let (e, _t, u) = fixture(&vfs, config(64 << 20));
    e.checkpoint().unwrap();
    assert_eq!(derived(&e, KP), DerivedState::RebuildRequired);
    assert_eq!(derived(&e, KI), DerivedState::RebuildRequired);

    attach(&e);
    e.checkpoint().unwrap();
    let c1 = e.visible_ts();
    let (p1, i1) = (persisted(&e, KP), persisted(&e, KI));
    assert_eq!((p1.replay_from, i1.replay_from), (c1, c1));
    assert!(exists(&vfs, KP, p1.file) && exists(&vfs, KI, i1.file));
    let stats = e.checkpoint_stats();
    assert_eq!(stats.segment_bytes, p1.file.len);
    assert_eq!(stats.index_bytes, i1.file.len);

    put(&e, u, 0..1, 1);
    e.checkpoint().unwrap();
    let c2 = e.visible_ts();
    assert!(c2 > c1);
    assert_eq!(
        persisted(&e, KP),
        DerivedEntry {
            replay_from: c2,
            file: p1.file
        },
        "raised, same file"
    );
    assert_eq!(persisted(&e, KI).file, i1.file);
    assert_eq!(e.checkpoint_stats().segment_bytes, p1.file.len, "no write");
    assert_eq!(e.current_manifest().min_replay_from(), c2);

    drop(e);
    let e = Engine::open(shared(&vfs), config(64 << 20)).unwrap();
    assert_eq!(persisted(&e, KP).file, p1.file, "nothing replayed");
    // Not loaded at open (work item 6): the first attached capture writes, never raises a
    // file this open did not load.
    attach(&e);
    e.checkpoint().unwrap();
    assert_ne!(persisted(&e, KP).file, p1.file);
    assert_ne!(persisted(&e, KI).file, i1.file);
    assert!(!exists(&vfs, KP, p1.file), "the replaced file is deleted");
}

/// Decision table, row 3 (review finding 14-1): a representation rebuilt since its entry is
/// written, never raised, even with its table unchanged and no commit at all.
#[test]
fn a_rebuilt_representation_is_written_not_raised() {
    let vfs = SimVfs::new(2);
    let (e, _t, _u) = fixture(&vfs, config(64 << 20));
    attach(&e);
    e.checkpoint().unwrap();
    let c = e.visible_ts();
    let p1 = persisted(&e, KP);
    e.rebuild_projection(P);
    attach(&e);
    assert_eq!(e.visible_ts(), c, "no commit");
    e.checkpoint().unwrap();
    let p2 = persisted(&e, KP);
    assert_eq!(p2.replay_from, c);
    assert_ne!(p2.file, p1.file, "written");
    assert!(!exists(&vfs, KP, p1.file));
    // The index (same incarnation, unchanged) was not touched.
    let n = e.current_manifest().n;
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n, "now unchanged: no install");
}

/// Decision table, rows 5–7: a changed representation below the threshold keeps its entry
/// (and the WAL after it); `checkpoint_flushing` writes it while an unchanged one is raised;
/// past `max(checkpoint_wal_bytes / 2, F)` of WAL since its entry a plain checkpoint writes it.
#[test]
fn keep_below_the_threshold_write_when_flushing_or_past_it() {
    const CWB: u64 = 8 << 10;
    let vfs = SimVfs::new(3);
    let cfg = config(CWB);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..10, 0);
    put(&e, u, 0..10, 0);
    e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    e.create_index("i", u, ColumnId::new(1)).unwrap(); // on the other table
    attach(&e);
    e.checkpoint().unwrap();
    let c1 = e.visible_ts();
    let (p1, i1) = (persisted(&e, KP), persisted(&e, KI));

    // Keep: one small commit to `t`.
    put(&e, t, 0..1, 1);
    e.checkpoint().unwrap();
    assert_eq!(persisted(&e, KP), p1, "kept: entry unchanged");
    assert_eq!(persisted(&e, KI).replay_from, e.visible_ts(), "raised");
    assert_eq!(
        e.current_manifest().min_replay_from(),
        c1,
        "the kept entry holds the WAL"
    );

    // Forced by `checkpoint_flushing`.
    e.checkpoint_flushing().unwrap();
    let c2 = e.visible_ts();
    let p2 = persisted(&e, KP);
    assert_eq!(p2.replay_from, c2);
    assert_ne!(p2.file, p1.file);
    assert_eq!(
        persisted(&e, KI).file,
        i1.file,
        "unchanged: raised, not written"
    );
    assert_eq!(e.current_manifest().min_replay_from(), c2);

    // The threshold: kept while less than `CWB / 2` (the 10-row file is far smaller) was
    // appended since the entry, written once more than that was.
    let mark = vfs.appended_bytes("wal-");
    let mut k = 100;
    let mut kept = 0;
    loop {
        put(&e, t, k..k + 1, k);
        k += 1;
        let since = vfs.appended_bytes("wal-") - mark;
        e.checkpoint().unwrap();
        let entry = persisted(&e, KP);
        if since < CWB / 2 - 256 {
            assert_eq!(entry, p2, "kept at {since} bytes");
            kept += 1;
        } else if since > CWB / 2 + 256 {
            assert_eq!(
                entry.replay_from,
                e.visible_ts(),
                "written at {since} bytes"
            );
            assert_ne!(entry.file, p2.file);
            break;
        } else if entry != p2 {
            break; // written near the threshold (frame accounting)
        }
    }
    assert!(kept > 5, "{kept} keeps");
}

/// The no-op rule: a checkpoint at the manifest's `checkpoint_ts` with nothing changed installs
/// nothing, but a representation that attached since the manifest is written by it although
/// nothing was committed.
#[test]
fn the_no_op_rule_writes_a_newly_attached_representation() {
    let vfs = SimVfs::new(4);
    let (e, _t, _u) = fixture(&vfs, config(64 << 20));
    e.checkpoint().unwrap();
    let n = e.current_manifest().n;
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n, "unchanged: no install");
    let c = e.visible_ts();
    attach(&e);
    assert_eq!(e.visible_ts(), c, "attaching commits nothing");
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n + 1);
    assert_eq!(persisted(&e, KP).replay_from, c);
    assert_eq!(persisted(&e, KI).replay_from, c);
    e.checkpoint().unwrap();
    assert_eq!(
        e.current_manifest().n,
        n + 1,
        "raised to the same C: no install"
    );
}

/// Review finding 14-1, the 5a part of "Raise across incarnations": persisted at `C1`, the
/// table changes, the projection disconnects (injected panic) and is rebuilt from the
/// authority at `Tb` after those commits, with no commit of its table after `Tb`; the next
/// checkpoint must write it. A writer-side change mark would see no change since the attach
/// and raise the stale file (hand check: with the epoch check removed and `last_mut` replaced
/// by such a mark, this test fails).
#[test]
fn a_raise_across_a_disconnect_and_rebuild_is_a_write() {
    // Learn the timestamp of the commit that will fail, then run with the injection.
    let run = |inject: Option<Timestamp>| {
        let vfs = SimVfs::new(5);
        let mut cfg = config(64 << 20);
        cfg.inject_rep_panic = inject.map(|ts| (RepId::Projection(P), ts));
        let (e, t, u) = fixture(&vfs, cfg);
        attach(&e);
        e.checkpoint().unwrap();
        let p1 = persisted(&e, KP);
        let failed = put(&e, t, 0..1, 7);
        put(&e, t, 1..2, 7);
        (vfs, e, u, p1, failed)
    };
    let (_, _, _, _, failed) = run(None);
    let (vfs, e, u, p1, _) = run(Some(failed));
    assert_ne!(
        e.projection_lifecycle(P),
        Some(nexdb_txn::Lifecycle::Attached)
    );
    assert!(
        e.sync_stats()
            .disconnects
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
    attach(&e); // rebuilt at Tb after both commits
    put(&e, u, 0..1, 7); // C moves; the projection's table does not change after Tb
    e.checkpoint().unwrap();
    let p2 = persisted(&e, KP);
    assert_eq!(p2.replay_from, e.visible_ts());
    assert_ne!(p2.file, p1.file, "written, not raised");
    assert!(!exists(&vfs, KP, p1.file));
}

/// Review finding 14-1, second case: a rebuild between a capture and its install. The capture
/// decided `Raise` with the old epoch; the install stores that epoch, so the next checkpoint
/// (nothing committed in between) writes the rebuilt projection instead of treating its entry
/// as the new incarnation's.
#[test]
fn a_rebuild_between_capture_and_install_makes_the_next_checkpoint_write() {
    let vfs = SimVfs::new(6);
    let (e, _t, u) = fixture(&vfs, config(64 << 20));
    attach(&e);
    e.checkpoint().unwrap();
    let p1 = persisted(&e, KP);
    put(&e, u, 0..1, 1); // `u` dirty: its file write runs the hook
    let once = std::sync::atomic::AtomicBool::new(false);
    e.set_checkpoint_hook(Some(Arc::new(move |e: &EngineInner| {
        if !once.swap(true, std::sync::atomic::Ordering::Relaxed) {
            e.rebuild_projection(P);
            assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
        }
    })));
    e.checkpoint().unwrap();
    e.set_checkpoint_hook(None);
    let c = e.visible_ts();
    assert_eq!(
        persisted(&e, KP),
        DerivedEntry {
            replay_from: c,
            file: p1.file
        },
        "raised by the capture before the rebuild"
    );
    let n = e.current_manifest().n;
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n + 1, "not a no-op");
    let p2 = persisted(&e, KP);
    assert_eq!(p2.replay_from, c);
    assert_ne!(p2.file, p1.file, "the rebuilt incarnation is written");
}

/// Bytes of WAL segments on disk.
fn wal_on_disk(vfs: &SimVfs) -> u64 {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|n| n.starts_with("wal-"))
        .map(|n| vfs.open(n).unwrap().len().unwrap())
        .sum()
}

fn wal_segments(vfs: &SimVfs) -> usize {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|n| n.starts_with("wal-"))
        .count()
}

/// Exit criterion 4b: without an executor (the handover cannot re-attach first), a persisted
/// projection holds the WAL after its entry; disconnected by an injected panic, it becomes
/// `rebuild-required` at the next checkpoint, its file is deleted and the WAL it held is
/// released by that install's cleanup.
#[test]
fn a_disconnected_representation_releases_the_wal() {
    let run = |inject: Option<Timestamp>| {
        let vfs = SimVfs::new(7);
        let mut cfg = config(64 << 20);
        cfg.inject_rep_panic = inject.map(|ts| (RepId::Projection(P), ts));
        let (e, t, _u) = fixture_without_index(&vfs, cfg);
        attach(&e);
        e.checkpoint().unwrap();
        let p1 = persisted(&e, KP);
        for k in 0..40 {
            put(&e, t, k % 10..k % 10 + 1, k);
        }
        e.checkpoint().unwrap();
        (vfs, e, t, p1)
    };
    let (vfs, e, t, p1) = run(None);
    let failed = e.visible_ts().next();
    drop((vfs, e, t, p1));
    let (vfs, e, t, p1) = run(Some(failed));
    assert_eq!(persisted(&e, KP), p1, "kept: holds the WAL");
    let held = wal_segments(&vfs);
    assert!(held > 3, "{held} segments held");
    assert_eq!(put(&e, t, 0..1, 99), failed);
    assert_eq!(
        e.projection_lifecycle(P),
        Some(nexdb_txn::Lifecycle::Disconnected)
    );
    e.checkpoint().unwrap();
    assert_eq!(derived(&e, KP), DerivedState::RebuildRequired);
    assert!(!exists(&vfs, KP, p1.file), "its file retired and deleted");
    // The tables are at `C`: nothing holds the WAL.
    assert_eq!(e.current_manifest().min_replay_from(), e.visible_ts());
    let left = wal_segments(&vfs);
    assert!(left <= 2, "{held} segments before, {left} after");
}

/// Exit criterion 4c: with the checkpoint task's rule (a checkpoint once more than
/// `checkpoint_wal_bytes` was appended since the last capture, run here by the single writer)
/// and one extra checkpoint `0.45 × cwb` after each write of the projection (it keeps the
/// entry, and restarts the task's count: the worst case of the bound), the WAL an attached,
/// changing projection holds back stays below `max(1.5 × cwb, F + cwb)` plus one segment and
/// the frames of one commit (`F`, the placeholder's size, is far below `cwb / 2`); asserted
/// before and after every checkpoint over 8 × `cwb` of writes.
#[test]
fn the_wal_an_attached_representation_holds_stays_bounded() {
    const CWB: u64 = 8 << 10;
    let vfs = SimVfs::new(8);
    let (e, t, _u) = fixture_without_index(&vfs, config(CWB));
    attach(&e);
    e.checkpoint().unwrap();
    let segment = e.wal_segment_size();
    let limit = CWB * 3 / 2 + 2 * segment + 512;
    let start = vfs.appended_bytes("wal-");
    let (mut captured, mut written) = (start, start);
    let mut extra_done = false;
    let (mut writes, mut keeps, mut max_held) = (0, 0, 0);
    let mut k = 0;
    while vfs.appended_bytes("wal-") - start < 8 * CWB {
        put(&e, t, k % 10..k % 10 + 1, k);
        k += 1;
        let now = vfs.appended_bytes("wal-");
        let task = now - captured > CWB;
        let extra = !extra_done && now - written >= CWB * 45 / 100;
        if !(task || extra) {
            continue;
        }
        let held = wal_on_disk(&vfs);
        max_held = max_held.max(held);
        assert!(held <= limit, "before checkpoint: {held} > {limit}");
        let before = persisted(&e, KP);
        e.checkpoint().unwrap();
        captured = vfs.appended_bytes("wal-");
        if persisted(&e, KP) == before {
            assert!(!task || now - written < CWB / 2, "a task checkpoint writes");
            keeps += 1;
            extra_done = true;
        } else {
            writes += 1;
            written = captured;
            extra_done = false;
        }
        assert_eq!(
            e.current_manifest().min_replay_from(),
            persisted(&e, KP).replay_from,
            "the projection is the oldest component"
        );
        let held = wal_on_disk(&vfs);
        assert!(held <= limit, "after checkpoint: {held} > {limit}");
    }
    eprintln!("{writes} writes, {keeps} keeps, max held {max_held} (limit {limit})");
    assert!(writes >= 4 && keeps >= 4, "{writes} writes, {keeps} keeps");
    assert!(max_held > CWB * 5 / 4, "near the bound: {max_held}");
}
