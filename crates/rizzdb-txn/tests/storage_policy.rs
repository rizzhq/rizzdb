//! Phase 26 item 26a/4 (exit 3, ADR 0037): the change-driven storage policy through the
//! engine. No storage decision reads the clock (`storage_bytes_ignore_the_clock`); a deleted
//! table reclaims its space once it is idle by volume, while a tree that keeps flushing, or is
//! written once per 1.05 × `checkpoint_wal_bytes`, makes no idle push-down, and a 2.1 C trickle
//! stays within the cost limit; a flush that writes no run into a tree leaves its idle mark;
//! storage steps of a delete-heavy level 0 terminate within the work bound. An explicit
//! `checkpoint_flushing` marks quiet trees idle once (spec note 70).

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LockClass, LsmConfig, RowStorage, SimClock, TestHooks};

/// `checkpoint_wal_bytes` of the idle tests: the WAL-retention rule, the idle interval and the
/// cost limit's least WAL.
const C: u64 = 64 << 10;

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "g".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, round: u64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64(k % 7),
        Value::text(&format!("value-{k:06}-{round}")),
    ])
}

fn config(storage: RowStorage, lsm: LsmConfig) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 16 << 10,
            ..DurableConfig::default()
        },
        lsm,
        test: TestHooks {
            work_batch: 3,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

/// Standard level-0 rules (trigger 4, stop 12) on small files, `checkpoint_wal_bytes` = `C`.
fn small() -> LsmConfig {
    LsmConfig {
        memory_budget: 4 << 20,
        block_bytes: 512,
        run_target_bytes: 8 << 10,
        level_base_bytes: 64 << 10,
        checkpoint_wal_bytes: C,
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(256 << 10)
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &Engine, t: TableId, keys: std::ops::Range<i64>, round: u64) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k, round)).unwrap();
    }
    tx.commit().unwrap();
}

fn delete(e: &Engine, t: TableId, keys: impl IntoIterator<Item = i64>) {
    let mut tx = e.begin();
    for k in keys {
        if let Some((rid, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            tx.delete(t, rid).unwrap();
        }
    }
    tx.commit().unwrap();
}

fn update(e: &Engine, t: TableId, k: i64, round: u64) {
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
    tx.update(t, rid, row(k, round)).unwrap();
    tx.commit().unwrap();
}

fn live(e: &Engine, t: TableId) -> usize {
    e.begin_read_only().scan(t).unwrap().len()
}

/// Storage steps until none has work, GC, and storage steps again (the horizon moved).
fn settle(e: &Engine) {
    e.maintain_storage();
    e.gc();
    e.maintain_storage();
}

/// Other traffic: inserts of fresh keys into `u` until `bytes` more WAL was appended, with
/// storage steps every 1/32 of `C` (as a storage task would run them).
struct Traffic {
    u: TableId,
    next: i64,
}

impl Traffic {
    fn new(e: &Engine) -> Self {
        let (u, _) = e.create_table(table("other")).unwrap();
        e.checkpoint().unwrap();
        Self { u, next: 0 }
    }

    fn write(&mut self, e: &Engine, bytes: u64) {
        let until = e.wal_appended_bytes() + bytes;
        let mut stepped = e.wal_appended_bytes();
        while e.wal_appended_bytes() < until {
            insert(e, self.u, self.next..self.next + 8, 0);
            self.next += 8;
            if e.wal_appended_bytes() - stepped >= C / 32 {
                stepped = e.wal_appended_bytes();
                settle(e);
            }
        }
        settle(e);
    }
}

/// A table of `rows` rows, flushed and settled into level 1.
fn filled(e: &Engine, name: &str, rows: i64) -> TableId {
    let (t, _) = e.create_table(table(name)).unwrap();
    e.checkpoint().unwrap(); // the table's manifest entry: its flushes install durably
    for start in (0..rows).step_by(50) {
        insert(e, t, start..(start + 50).min(rows), 0);
    }
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    settle(e);
    let s = e.lsm_status(t).unwrap();
    assert_eq!((s.row_runs[0], s.key_runs[0]), (0, 0), "settled: {s:?}");
    t
}

/// Exit 3, the clock (ADR 0037 decision 4): the same 20 000-commit sequence, driven without
/// an executor by `maintain()` and `maintain_storage()`, holding no pin across commits (every
/// transaction ends before the next begins), writes byte-identical run, system, index and
/// manifest totals and the same flushes, compactions and installs whether the simulated clock
/// advances 1 ms or 1 s per commit. Fails before Phase 26: the age rule froze about every 60
/// commits at 1 s per commit, and never at 1 ms.
#[test]
fn storage_bytes_ignore_the_clock() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let fast = clock_run(storage, Duration::from_millis(1));
        let slow = clock_run(storage, Duration::from_secs(1));
        eprintln!("{storage:?}: {fast:?}");
        assert_eq!(fast, slow, "{storage:?}: totals differ with the clock");
        let [run, sys, _idx, manifest, flushes, compactions, installs] = fast;
        assert!(run > 0 && sys > 0 && manifest > 0, "{fast:?}");
        assert!(
            flushes >= 4 && compactions >= 2 && installs >= 4,
            "{fast:?}"
        );
    }
}

/// Run, system, index and manifest bytes, flushes, compactions and manifest installs of the
/// clock test's sequence with the clock advanced `tick` per commit.
fn clock_run(storage: RowStorage, tick: Duration) -> [u64; 7] {
    let clock = SimClock::new();
    let mut cfg = config(
        storage,
        LsmConfig {
            checkpoint_wal_bytes: 256 << 10,
            level_base_bytes: 256 << 10,
            run_target_bytes: 64 << 10,
            block_bytes: 1 << 10,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(128 << 10),
    );
    cfg.clock = clock.clone();
    let vfs = SimVfs::new(26);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.create_index("g", t, ColumnId::new(1)).unwrap();
    let mut present = BTreeSet::new();
    let mut lcg: u64 = 0x2604;
    let mut next = || {
        lcg = lcg
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        lcg >> 33
    };
    for c in 0..20_000u64 {
        let k = i64::try_from(next() % 2_000).unwrap();
        let mut tx = e.begin();
        match (present.contains(&k), next() % 4) {
            (false, _) => {
                tx.insert(t, row(k, c)).unwrap();
                present.insert(k);
            }
            (true, 0) => {
                let (rid, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
                tx.delete(t, rid).unwrap();
                present.remove(&k);
            }
            (true, _) => {
                let (rid, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
                tx.update(t, rid, row(k, c)).unwrap();
            }
        }
        tx.commit().unwrap();
        clock.advance(tick);
        e.maintain_storage();
        if c % 100 == 99 {
            e.maintain();
        }
    }
    e.maintain_storage();
    assert_eq!(live(&e, t), present.len());
    let s = e.lsm_stats();
    [
        vfs.appended_bytes_ending(".run"),
        vfs.appended_bytes_ending(".sys"),
        vfs.appended_bytes_ending(".idx"),
        vfs.appended_bytes("MANIFEST-"),
        s.flushes,
        s.compactions,
        e.checkpoint_stats().installs,
    ]
}

/// Exit 3, reclamation (ADR 0037 rule 4): a table whose rows were all deleted and flushed keeps
/// its tombstones in level 0 while it was just flushed (the byte rule never fires on a quiet
/// tree), and once `checkpoint_wal_bytes` of other tables' WAL passed without a write or flush
/// of it, an idle push-down takes them to their base level, where they and the rows they hide
/// are dropped: no run is left.
#[test]
fn deleted_table_reclaims_when_idle() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(41);
        let e = Engine::create(shared(&vfs), config(storage, small())).unwrap();
        let mut other = Traffic::new(&e);
        let t = filled(&e, "t", 300);
        let before = e.lsm_status(t).unwrap().run_bytes;
        delete(&e, t, 0..300);
        e.lsm_freeze(t).unwrap();
        e.lsm_flush(t).unwrap();
        settle(&e);
        let s = e.lsm_status(t).unwrap();
        assert_eq!(
            (s.row_runs[0], s.key_runs[0]),
            (1, 1),
            "{storage:?}: the tombstones wait in level 0: {s:?}"
        );
        assert_eq!(e.lsm_stats().idle_push_downs, 0);
        other.write(&e, C / 2);
        let s = e.lsm_status(t).unwrap();
        assert_eq!(
            (s.row_runs[0], s.key_runs[0]),
            (1, 1),
            "not idle yet: {s:?}"
        );
        // Idle from `C` on; the row tree's push-down also waits for its cost limit,
        // `max(C, 4 × (B0 + O))` of WAL since the open.
        other.write(&e, 2 * C);
        let s = e.lsm_status(t).unwrap();
        eprintln!("{storage:?}: {before} run bytes before the delete, now {s:?}");
        assert_eq!(live(&e, t), 0);
        assert_eq!(e.lsm_stats().idle_push_downs, 2, "one per tree");
        for (tree, runs) in [("rows", s.row_runs), ("keys", s.key_runs)] {
            assert!(
                runs.iter().sum::<usize>() <= 1,
                "{storage:?} {tree}: at most one (empty) run left: {runs:?}"
            );
        }
        assert_eq!(
            s.run_bytes, 0,
            "{storage:?}: everything dropped at the base level"
        );
    }
}

/// Exit 3 (round 2 L4): a delete-heavy table flushed every 1/8 of `checkpoint_wal_bytes` is
/// never idle, so it makes no idle push-down from level 0 however tombstone-heavy its level 0
/// is; its tombstones leave with the byte rule's L0 → L1 merges.
#[test]
fn push_downs_are_not_per_flush() {
    let vfs = SimVfs::new(42);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, small())).unwrap();
    let t = filled(&e, "t", 400);
    let mut next = 400;
    let mut oldest = 0;
    let start = e.wal_appended_bytes();
    while e.wal_appended_bytes() - start < 6 * C {
        let mark = e.wal_appended_bytes();
        while e.wal_appended_bytes() - mark < C / 8 {
            // Delete-heavy: as many deletes as inserts, so every flushed run is half
            // tombstones.
            delete(&e, t, oldest..oldest + 6);
            oldest += 6;
            insert(&e, t, next..next + 6, 0);
            next += 6;
        }
        e.lsm_freeze(t).unwrap();
        e.lsm_flush(t).unwrap();
        settle(&e);
    }
    let s = e.lsm_stats();
    eprintln!("{:?} {:?}", s.compactions_by_kind, e.lsm_status(t).unwrap());
    assert_eq!(
        s.idle_push_downs, 0,
        "no idle push-down while the tree keeps flushing"
    );
    assert!(s.compactions_by_kind[0] > 0, "byte-rule merges ran: {s:?}");
    assert_eq!(live(&e, t), usize::try_from(next - oldest).unwrap());
}

/// Exit 3 (round 3 M3): a table written once per 1.05 × `checkpoint_wal_bytes` of other traffic
/// (each write a tombstone over its level 1) has its traffic flag set or was flushed within `C`
/// at every moment, so it makes no idle push-down; written once per 2.1 C, it has idle intervals,
/// and its idle push-downs write at most a quarter of the WAL appended (the cost limit).
#[test]
fn trickle_table_is_not_idle() {
    for (every, idle) in [(105, false), (210, true)] {
        let vfs = SimVfs::new(43);
        let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, small())).unwrap();
        let mut other = Traffic::new(&e);
        let t = filled(&e, "t", 300);
        let start = e.wal_appended_bytes();
        for k in 0..12 {
            delete(&e, t, [k * 7]);
            other.write(&e, C * every / 100);
        }
        let s = e.lsm_stats();
        let wal = e.wal_appended_bytes() - start;
        eprintln!(
            "every {every}/100 C: {} idle push-downs, {} bytes, {wal} WAL bytes, {:?}",
            s.idle_push_downs,
            s.idle_push_down_bytes,
            e.lsm_status(t).unwrap()
        );
        if idle {
            assert!(s.idle_push_downs > 0, "idle intervals occur at 2.1 C");
            assert!(
                s.idle_push_down_bytes * 4 <= wal,
                "the cost limit: {} bytes of idle push-downs for {wal} of WAL",
                s.idle_push_down_bytes
            );
        } else {
            assert_eq!(s.idle_push_downs, 0, "a 1.05 C trickle is never idle");
        }
        assert_eq!(live(&e, t), 300 - 12);
    }
}

/// Exit 3 (round 3 L2): a table flush that writes no run into the key tree (an update-only
/// memtable is row-tree traffic only) leaves the key tree's idle mark, so the key tree's
/// level-0 tombstones are pushed down `C` after its own last flush, while the row tree, flushed
/// later, keeps its level 0.
#[test]
fn idle_mark_ignores_other_trees_flushes() {
    let vfs = SimVfs::new(44);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, small())).unwrap();
    let mut other = Traffic::new(&e);
    let t = filled(&e, "t", 300);
    delete(&e, t, 0..120);
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    settle(&e);
    other.write(&e, C * 6 / 10);
    // A row-tree-only flush.
    update(&e, t, 200, 1);
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    settle(&e);
    let s = e.lsm_status(t).unwrap();
    assert_eq!((s.row_runs[0], s.key_runs[0]), (2, 1), "{s:?}");
    other.write(&e, C * 6 / 10);
    let s = e.lsm_status(t).unwrap();
    assert_eq!(s.key_runs[0], 0, "the key tree is idle: pushed down: {s:?}");
    assert_eq!(
        s.row_runs[0], 2,
        "the row tree was flushed 0.6 C ago: {s:?}"
    );
    assert_eq!(e.lsm_stats().idle_push_downs, 1);
    other.write(&e, C / 2);
    let s = e.lsm_status(t).unwrap();
    assert_eq!(s.row_runs[0], 0, "then the row tree: {s:?}");
    assert_eq!(e.lsm_stats().idle_push_downs, 2);
    assert_eq!(live(&e, t), 180);
}

/// The tombstones in `t`'s row runs (every level).
fn row_tombstones(e: &Engine, t: TableId) -> u64 {
    e.lsm_row_runs(t)
        .unwrap()
        .iter()
        .map(|r| r.props().tombstones)
        .sum()
}

/// Spec note 70 (26a/4 follow-up, ADR 0037 rule 4): an explicit `checkpoint_flushing` marks a
/// quiet tree idle although its own flushes just reset the volume mark, so the next storage
/// steps push a delete-heavy level 0 down without other traffic and without the cost limit:
/// level 0 is empty and no tombstone is left at the base level. Failed before the note: the
/// checkpoint's flushes made both trees "just flushed", and the level-0 runs stayed.
#[test]
fn flushing_checkpoint_reclaims_a_quiet_tree() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(47);
        let e = Engine::create(shared(&vfs), config(storage, small())).unwrap();
        let t = filled(&e, "t", 300);
        delete(&e, t, 0..240);
        e.checkpoint_flushing().unwrap();
        settle(&e);
        let s = e.lsm_status(t).unwrap();
        eprintln!("{storage:?}: {s:?}");
        assert_eq!(
            (s.row_runs[0], s.key_runs[0]),
            (0, 0),
            "{storage:?}: level 0 pushed down: {s:?}"
        );
        assert_eq!(e.lsm_stats().idle_push_downs, 2, "one per tree");
        assert_eq!(
            row_tombstones(&e, t),
            0,
            "{storage:?}: dropped at the base level"
        );
        assert_eq!(live(&e, t), 60);
        // Consumed: a later delete's flush waits in level 0 again.
        delete(&e, t, 240..250);
        e.lsm_freeze(t).unwrap();
        e.lsm_flush(t).unwrap();
        settle(&e);
        let s = e.lsm_status(t).unwrap();
        assert_eq!((s.row_runs[0], s.key_runs[0]), (1, 1), "{storage:?}: {s:?}");
        assert_eq!(e.lsm_stats().idle_push_downs, 2);
    }
}

/// Spec note 70: a plain `checkpoint()` (the checkpoint task's kind) sets no idle mark, so the
/// gated write-amplification paths are unchanged: a just-flushed delete-heavy level 0 waits.
#[test]
fn plain_checkpoint_does_not_mark_idle() {
    let vfs = SimVfs::new(48);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, small())).unwrap();
    let t = filled(&e, "t", 300);
    delete(&e, t, 0..240);
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    e.checkpoint().unwrap();
    settle(&e);
    let s = e.lsm_status(t).unwrap();
    assert_eq!((s.row_runs[0], s.key_runs[0]), (1, 1), "{s:?}");
    assert_eq!(e.lsm_stats().idle_push_downs, 0);
    assert!(row_tombstones(&e, t) >= 240);
}

/// Spec note 70: the explicit mark expires per tree at the tree's next write (its traffic
/// flag) or flush. After the checkpoint an update writes the row tree only: the key tree (no
/// traffic) is pushed down, the row tree is not, and the update's flush leaves the row tree's
/// level 0 waiting.
#[test]
fn explicit_idle_mark_expires_at_the_next_write_or_flush() {
    let vfs = SimVfs::new(49);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, small())).unwrap();
    let t = filled(&e, "t", 300);
    delete(&e, t, 0..120);
    e.checkpoint_flushing().unwrap();
    update(&e, t, 200, 1);
    settle(&e);
    let s = e.lsm_status(t).unwrap();
    assert_eq!(
        (s.row_runs[0], s.key_runs[0]),
        (1, 0),
        "the written row tree waits, the key tree is pushed down: {s:?}"
    );
    assert_eq!(e.lsm_stats().idle_push_downs, 1);
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    settle(&e);
    let s = e.lsm_status(t).unwrap();
    assert_eq!(s.row_runs[0], 2, "the row tree's mark expired: {s:?}");
    assert_eq!(e.lsm_stats().idle_push_downs, 1);
    assert_eq!(live(&e, t), 180);
}

/// Exit 3 (round 1 M3): random keys with half deletes under tiny settings, then storage steps
/// without new writes until none has work: they end within the lexicographic measure's bound
/// (at most `LEVELS` moves per entry plus one per level-0 run; every write is at most one entry
/// per tree), and every hold outside the commit section stays within ADR 0019's work bound.
#[test]
fn delete_heavy_l0_terminates() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let mut cfg = config(storage, LsmConfig::tiny());
        cfg.lock_stats = true;
        let vfs = SimVfs::new(45);
        let e = Engine::create(shared(&vfs), cfg).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let seed = rizzdb_model::seed::env_seed().unwrap_or(26_004);
        eprintln!("seed={seed} reproduce: RIZZDB_SEED={seed} cargo nextest run delete_heavy");
        let mut lcg = seed;
        let mut present = BTreeMap::new();
        let mut writes = 0u64;
        for c in 0..1_500u64 {
            lcg = lcg
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let k = i64::try_from((lcg >> 33) % 400).unwrap();
            if present.remove(&k).is_some() {
                delete(&e, t, [k]);
            } else {
                insert(&e, t, k..k + 1, c);
                present.insert(k, c);
            }
            writes += 1;
            if c % 7 == 0 {
                e.maintain_storage();
            }
        }
        e.lsm_freeze(t).unwrap();
        e.gc();
        let before = e.lsm_stats().compactions;
        let status = e.lsm_status(t).unwrap();
        let l0_runs = (status.row_runs[0] + status.key_runs[0]) as u64;
        let mut steps = 0;
        while e.maintain_storage() {
            steps += 1;
            assert!(steps < 1_000, "storage steps do not end");
        }
        assert!(!e.maintain_storage(), "no work is left");
        let compactions = e.lsm_stats().compactions - before;
        let bound = rizzdb_lsm::LEVELS as u64 * 2 * writes + l0_runs;
        eprintln!("{storage:?}: {compactions} compactions after the writes (bound {bound})");
        assert!(compactions <= bound, "{compactions} > {bound}");
        assert_eq!(live(&e, t), present.len());
        for (class, s) in e.lock_stats() {
            if class != LockClass::Commit {
                assert!(
                    s.max_work <= rizzdb_txn::locks::WORK_BOUND as u64,
                    "{class:?}: {} items",
                    s.max_work
                );
            }
        }
    }
}

/// Review of 26a/4 (regression): with `l0_trigger` 1, a small level-0 run over a large level 1
/// is not rewritten forever by one-run intra-L0 merges: `lsm_compact` runs out of work, and no
/// intra-L0 merge ran.
#[test]
fn l0_trigger_one_compaction_ends() {
    let lsm = LsmConfig {
        l0_trigger: 1,
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(1 << 20);
    let vfs = SimVfs::new(46);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, lsm)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    for start in (0..2_000).step_by(100) {
        insert(&e, t, start..start + 100, 0);
    }
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    while e.lsm_compact(t).unwrap() {}
    // Two updates whose row-tree keys span level 1's (its whole level 1 overlaps them).
    update(&e, t, 10, 1);
    update(&e, t, 1_990, 1);
    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    let mut n = 0;
    while e.lsm_compact(t).unwrap() {
        n += 1;
        assert!(n < 20, "compaction does not end: {:?}", e.lsm_stats());
    }
    assert_eq!(e.lsm_stats().compactions_by_kind[4], 0, "no intra-L0 merge");
    assert_eq!(live(&e, t), 2_000);
    assert_eq!(
        e.lsm_status(t).unwrap().row_runs[0],
        1,
        "the run waits in level 0"
    );
}
