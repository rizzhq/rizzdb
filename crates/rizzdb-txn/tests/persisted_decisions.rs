//! Phase 14 work item 5a: the checkpoint decisions for representations (exit
//! criterion 2, decision table), the no-op rule, `checkpoint_flushing`, raises across
//! incarnations (review finding 14-1, the epoch check), and WAL retention (exit criterion 4b:
//! a disconnected representation releases the WAL at the next checkpoint; 4c: the WAL an
//! attached representation holds back stays bounded). Since item 5b the representation files
//! are real index files; their content is checked against the shadow state here and in
//! `checkpoint.rs` (content equality). Phase 25b (ADR 0035): the representation `P` is a
//! bitmap index on `k` in place of the projection `P (k, v)`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::files::{FileRef, file_name};
use rizzdb_log::manifest::{DerivedEntry, DerivedState, RepKey};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RepId, RowStorage};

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
        primary_key: vec![ColumnId::ZERO],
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

const P: IndexId = IndexId::ZERO;
const I: IndexId = IndexId::new(1);
const KP: RepKey = RepKey::Index(P);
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

/// Attaches `P` and, if it exists, `I` (no executor: maintenance runs in the waits).
fn attach(e: &EngineInner) {
    let ts = e.visible_ts();
    assert!(e.wait_for_index(P, ts, WAIT));
    if e.index_lifecycle(I).is_some() {
        assert!(e.wait_for_index(I, ts, WAIT));
    }
}

/// A table `t` with rows 0..10, the indexes `P (k)` and `I (v)` on it, and an
/// unrelated table `u`.
fn fixture(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let (e, t, u) = fixture_without_index(vfs, cfg);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    (e, t, u)
}

/// [`fixture`] without the index `I`.
fn fixture_without_index(vfs: &SimVfs, cfg: EngineConfig) -> (Engine, TableId, TableId) {
    let e = Engine::create(shared(vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..10, 0);
    put(&e, u, 0..3, 0);
    e.create_index("p", t, ColumnId::ZERO).unwrap();
    (e, t, u)
}

/// Decision table, rows 1, 2 and 4: a representation not attached at the capture is
/// `rebuild-required`; an attached one without an entry is written at `C` (a file of its
/// kind); unchanged since its entry (only another table committed) it is raised to the new
/// `C` with its file kept. A reopen loads the raised entry (`written_at < replay_from`,
/// work item 6).
#[test]
fn not_attached_then_written_then_raised() {
    let vfs = SimVfs::new(1);
    let (e, t, u) = fixture(&vfs, config(64 << 20));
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
    assert_eq!(stats.index_bytes, p1.file.len + i1.file.len);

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
    assert_eq!(
        e.checkpoint_stats().index_bytes,
        p1.file.len + i1.file.len,
        "no write"
    );
    assert_eq!(e.current_manifest().min_replay_from(), c2);

    drop(e);
    let e = Engine::open(shared(&vfs), config(64 << 20)).unwrap();
    assert_eq!(persisted(&e, KP).file, p1.file, "nothing replayed");
    // Work item 6: the raised file (`written_at < replay_from`) is loaded and attached at
    // open; a checkpoint without commits keeps it, a commit to its table writes it.
    assert_eq!(e.recovery_report().derived_loaded, [KP, KI]);
    assert!(e.recovery_report().derived_rebuilt.is_empty());
    assert_eq!(e.index_lifecycle(P), Some(rizzdb_txn::Lifecycle::Attached));
    e.checkpoint().unwrap();
    assert_eq!(persisted(&e, KP).file, p1.file, "unchanged: kept");
    assert_eq!(persisted(&e, KI).file, i1.file, "unchanged: kept");
    put(&e, t, 0..1, 5);
    e.checkpoint_flushing().unwrap();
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
    e.rebuild_index(P);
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
    e.create_index("p", t, ColumnId::ZERO).unwrap();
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
    // Phase 26: installs are counted (an appended edit keeps the manifest's number).
    let n = e.checkpoint_stats().installs;
    e.checkpoint().unwrap();
    assert_eq!(e.checkpoint_stats().installs, n, "unchanged: no install");
    let c = e.visible_ts();
    attach(&e);
    assert_eq!(e.visible_ts(), c, "attaching commits nothing");
    e.checkpoint().unwrap();
    assert_eq!(e.checkpoint_stats().installs, n + 1);
    assert_eq!(persisted(&e, KP).replay_from, c);
    assert_eq!(persisted(&e, KI).replay_from, c);
    e.checkpoint().unwrap();
    assert_eq!(
        e.checkpoint_stats().installs,
        n + 1,
        "raised to the same C: no install"
    );
}

/// Review finding 14-1, the 5a part of "Raise across incarnations": persisted at `C1`, the
/// table changes, the index `P` disconnects (injected panic) and is rebuilt from the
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
        cfg.test.inject_rep_panic = inject.map(|ts| (RepId::Index(P), ts));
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
    assert_ne!(e.index_lifecycle(P), Some(rizzdb_txn::Lifecycle::Attached));
    assert!(
        e.sync_stats()
            .disconnects
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
    attach(&e); // rebuilt at Tb after both commits
    put(&e, u, 0..1, 7); // C moves; `P`'s table does not change after Tb
    e.checkpoint().unwrap();
    let p2 = persisted(&e, KP);
    assert_eq!(p2.replay_from, e.visible_ts());
    assert_ne!(p2.file, p1.file, "written, not raised");
    assert!(!exists(&vfs, KP, p1.file));
}

/// Review finding 14-1, second case: a rebuild between a capture and its install. The capture
/// decided `Raise` with the old epoch; the install stores that epoch, so the next checkpoint
/// (nothing committed in between) writes the rebuilt index instead of treating its entry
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
            e.rebuild_index(P);
            assert!(e.wait_for_index(P, e.visible_ts(), WAIT));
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
    let n = e.checkpoint_stats().installs;
    e.checkpoint().unwrap();
    assert_eq!(e.checkpoint_stats().installs, n + 1, "not a no-op");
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
/// index holds the WAL after its entry; disconnected by an injected panic, it becomes
/// `rebuild-required` at the next checkpoint, its file is deleted and the WAL it held is
/// released by that install's cleanup.
#[test]
fn a_disconnected_representation_releases_the_wal() {
    let run = |inject: Option<Timestamp>| {
        let vfs = SimVfs::new(7);
        let mut cfg = config(64 << 20);
        cfg.test.inject_rep_panic = inject.map(|ts| (RepId::Index(P), ts));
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
        e.index_lifecycle(P),
        Some(rizzdb_txn::Lifecycle::Disconnected)
    );
    e.checkpoint().unwrap();
    assert_eq!(derived(&e, KP), DerivedState::RebuildRequired);
    assert!(!exists(&vfs, KP, p1.file), "its file retired and deleted");
    // The tables are at `C`: nothing holds the WAL.
    assert_eq!(e.current_manifest().min_replay_from(), e.visible_ts());
    let left = wal_segments(&vfs);
    assert!(left <= 2, "{held} segments before, {left} after");
}

/// Exit criterion 4c (code review of item 5a, M2): with the checkpoint task's rule (a
/// checkpoint once more than `cwb = checkpoint_wal_bytes` was appended since the last capture,
/// run here by the single writer) and extra checkpoints that keep the entry and restart the
/// task's count — at random points and at the **worst** one, the last commit after a write
/// that still keeps `since < max(cwb / 2, F)` — the WAL an attached, changing index holds
/// back stays at most `max(cwb / 2, F) + cwb` plus one segment and the frames of one commit
/// (the spec's `max(1.5 × cwb, F + cwb)` with its terms: the segment that holds the entry's
/// position is kept whole, the task notices the volume one commit late; a single writer
/// appends nothing during a checkpoint). `F` is the current file's length. Asserted after
/// every commit, with a small index (`F < cwb / 2`) and one whose file is larger than
/// `cwb / 2` (the `F + cwb` term), over 8 × `cwb` of writes each, at 3 seeds.
#[test]
fn the_wal_an_attached_representation_holds_stays_bounded() {
    rizzdb_model::seed::for_each_seed(3, |seed| {
        let small = bounded_run(seed, 8 << 10, 10);
        assert!(small.f < (8 << 10) / 2, "small file: {small:?}");
        // Phase 25b: an index file on `k` holds a bitmap per key (about 40 bytes a row), so 60
        // rows give a file above `cwb / 2` that the 8 × `cwb` of writes still rewrite.
        let large = bounded_run(seed, 2 << 10, 60);
        assert!(large.f > (2 << 10) / 2, "file above cwb / 2: {large:?}");
    });
}

/// What [`bounded_run`] saw.
#[derive(Debug)]
#[allow(dead_code)] // printed
struct BoundRun {
    writes: usize,
    keeps: usize,
    worst_keeps: usize,
    /// The largest held WAL and the bound at that point.
    max_held: (u64, u64),
    /// The largest `held / bound` seen.
    closest: f64,
    /// The last file's length.
    f: u64,
}

/// One run of the bound test: a table of `rows` rows with the index `P`, `cwb`, upserts of one
/// row per commit.
fn bounded_run(seed: u64, cwb: u64, rows: i64) -> BoundRun {
    use rand::{Rng, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let vfs = SimVfs::new(8);
    let e = Engine::create(shared(&vfs), config(cwb)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for from in (0..rows).step_by(100) {
        put(&e, t, from..(from + 100).min(rows), 0);
    }
    e.create_index("p", t, ColumnId::ZERO).unwrap();
    attach(&e);
    e.checkpoint_flushing().unwrap();
    let segment = e.wal_segment_size();
    let start = vfs.appended_bytes("wal-");
    // `captured`: the WAL position of the last capture (the task's mark); `written`: the
    // entry's (`RepPersist::replay_wal`).
    let (mut captured, mut written) = (start, start);
    let mut worst_done = false;
    let (mut writes, mut keeps, mut worst_keeps) = (0, 0, 0);
    let (mut max_held, mut closest) = ((0, 0), 0.0_f64);
    let mut max_commit = 0;
    let mut k = 0;
    let mut v = 1;
    while vfs.appended_bytes("wal-") - start < 8 * cwb {
        let before = vfs.appended_bytes("wal-");
        put(&e, t, k % rows..k % rows + 1, v);
        k += 1;
        v += 1;
        let now = vfs.appended_bytes("wal-");
        let last_commit = now - before;
        max_commit = max_commit.max(last_commit);
        let f = persisted(&e, KP).file.len;
        let threshold = (cwb / 2).max(f);
        let bound = threshold + cwb + segment + max_commit;
        let held = wal_on_disk(&vfs);
        if held > max_held.0 {
            max_held = (held, bound);
        }
        #[allow(clippy::cast_precision_loss)]
        {
            closest = closest.max(held as f64 / bound as f64);
        }
        assert!(
            held <= bound,
            "seed {seed}, cwb {cwb}: {held} > {bound} (F = {f})"
        );
        let since = now - written;
        let task = now - captured > cwb;
        // The worst point: this commit keeps `since` below the threshold, the next one (of
        // the same size) would not.
        let worst = !worst_done && since < threshold && since + last_commit >= threshold;
        let random = since < threshold && rng.random_bool(0.02);
        if !(task || worst || random) {
            continue;
        }
        let entry = persisted(&e, KP);
        e.checkpoint().unwrap();
        captured = vfs.appended_bytes("wal-");
        if persisted(&e, KP) == entry {
            assert!(since < threshold, "kept below the threshold only");
            keeps += 1;
            if worst && !task {
                worst_keeps += 1;
                worst_done = true;
            }
        } else {
            assert!(since >= threshold, "written at the threshold");
            writes += 1;
            written = captured;
            worst_done = false;
        }
        assert_eq!(
            e.current_manifest().min_replay_from(),
            persisted(&e, KP).replay_from,
            "the index is the oldest component"
        );
        let held = wal_on_disk(&vfs);
        assert!(
            held <= bound,
            "seed {seed}, cwb {cwb}: after: {held} > {bound}"
        );
    }
    let run = BoundRun {
        writes,
        keeps,
        worst_keeps,
        max_held,
        closest,
        f: persisted(&e, KP).file.len,
    };
    eprintln!("seed {seed}, cwb {cwb}, {rows} rows: {run:?} (commits ≤ {max_commit} B)");
    assert!(
        run.writes >= 3 && run.worst_keeps >= 2,
        "the worst point was reached: {run:?}"
    );
    assert!(run.closest > 0.8, "near the bound: {run:?}");
    run
}
