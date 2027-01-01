//! Change-driven storage policy (docs/internals/storage-and-wal.md) through the
//! engine. No storage decision reads the clock (`storage_bytes_ignore_the_clock`); a deleted
//! table reclaims its space once it is idle by volume, while a tree that keeps flushing, or is
//! written once per 1.05 × `checkpoint_wal_bytes`, makes no idle push-down, and a 2.1 C trickle
//! stays within the cost limit; a flush that writes no run into a tree leaves its idle mark;
//! storage steps of a delete-heavy level 0 terminate within the work bound. An explicit
//! `checkpoint_flushing` marks quiet trees idle once (spec note 70).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, Executor, LockClass, LsmConfig, RowStorage, SimClock, Step, TaskHandle,
    TaskName, TestHooks, WorkerPool,
};

/// `checkpoint_wal_bytes` of the idle tests: the WAL-retention rule, the idle interval and the
/// cost limit's least WAL.
const C: u64 = 64 << 10;

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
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

/// Exit 3, the clock (docs/internals/storage-and-wal.md): the same 20 000-commit sequence, driven without
/// an executor by `maintain()` and `maintain_storage()`, holding no pin across commits (every
/// transaction ends before the next begins), writes byte-identical run, system, index and
/// manifest totals and the same flushes, compactions and installs whether the simulated clock
/// advances 1 ms or 1 s per commit (regression test against time-based age freezes).
#[test]
fn slow_storage_bytes_ignore_the_clock() {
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
        vfs.appended_bytes_ending(".seg"),
        vfs.appended_bytes("MANIFEST-"),
        s.flushes,
        s.compactions,
        e.checkpoint_stats().installs,
    ]
}

/// Exit 3, reclamation (docs/internals/storage-and-wal.md): a table whose rows were all deleted and flushed keeps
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
fn slow_push_downs_are_not_per_flush() {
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
fn slow_trickle_table_is_not_idle() {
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

/// Spec note 70 (26a/4 follow-up, docs/internals/storage-and-wal.md): an explicit `checkpoint_flushing` marks a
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
/// per tree), and every hold outside the commit section stays within ADR-0019's work bound.
#[test]
fn slow_delete_heavy_l0_terminates() {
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

#[test]
fn column_primary_hot_row_mvcc_versions_split_at_max_group_bytes_and_read_cleanly() {
    let lsm = LsmConfig {
        group_entries: [64, 512],
        group_bytes: [512, 1_024],
        max_group_bytes: 4_096,
        max_group_entries: 10_000,
        cluster_bytes: 0,
        ..small()
    };
    let vfs = SimVfs::new(4302);
    let e = Engine::create(shared(&vfs), config(RowStorage::Column, lsm)).unwrap();
    let (t, _) = e.create_table(table("hot_col")).unwrap();
    e.checkpoint().unwrap();

    let rid = {
        let mut tx = e.begin();
        let rid = tx
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(0),
                    Value::text(&"v0-".repeat(300)),
                ]),
            )
            .unwrap();
        tx.commit().unwrap();
        rid
    };
    // Pin an early snapshot so flush and compaction must retain all 25 large MVCC versions of the
    // single `RowId` sequence across `continued`/`continues` row groups bounded by `max_group_bytes`.
    let early = e.begin_read_only();
    let mut mid_snap = None;
    for ver in 1..=24i64 {
        let payload = format!("ver-{ver:02}-{}", "z".repeat(950));
        let mut tx = e.begin();
        tx.update(
            t,
            rid,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(ver),
                Value::text(&payload),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        if ver == 12 {
            mid_snap = Some(e.begin_read_only());
        }
    }

    e.lsm_freeze(t).unwrap();
    e.lsm_flush(t).unwrap();
    while e.lsm_compact(t).unwrap() {}

    let early_row = early.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap().1;
    assert_eq!(early_row.values()[1], Value::Int64(0));

    let mid_row = mid_snap
        .as_ref()
        .unwrap()
        .get_by_pk(t, &[Value::Int64(1)])
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(mid_row.values()[1], Value::Int64(12));

    let latest = e.begin_read_only();
    let latest_row = latest.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap().1;
    assert_eq!(latest_row.values()[1], Value::Int64(24));
    let scanned = latest.scan(t).unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].1.values()[1], Value::Int64(24));

    drop(early);
    drop(mid_snap);
    drop(latest);
    e.checkpoint_flushing().unwrap();
    e.close().unwrap();

    // Reopen validates all `GroupMeta` directory invariants (including `MAX_GROUP_BYTES` and
    // `continued`/`continues` counts) and preserves exact reads.
    let reopened = Engine::open(shared(&vfs), config(RowStorage::Column, lsm)).unwrap();
    let ro = reopened.begin_read_only();
    let row = ro.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap().1;
    assert_eq!(row.values()[1], Value::Int64(24));
}

#[test]
fn memory_budget_accounts_key_log_drop_table_conflicts_indexes_and_trims_block_cache() {
    // `memory_budget = 512 KiB`: `cache_bytes = 256 KiB`, `write_buffer_bytes = 128 KiB`,
    // `resident_share = 128 KiB`, `memtable_bytes = 32 KiB`.
    let lsm = LsmConfig {
        memory_budget: 512 << 10,
        block_bytes: 512,
        run_target_bytes: 64 << 10,
        level_base_bytes: 256 << 10,
        checkpoint_wal_bytes: 1 << 20,
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(32 << 10);
    let vfs = SimVfs::new(4303);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, lsm)).unwrap();
    let (t1, _) = e.create_table(table("t1")).unwrap();
    let (t2, _) = e.create_table(table("t2")).unwrap();

    insert(&e, t1, 0..40, 0);
    insert(&e, t2, 0..40, 0);
    let s0 = e.lsm_stats();
    assert!(s0.key_log_bytes > 0 && s0.key_log_bytes < s0.memtable_bytes);
    assert!(s0.conflict_bytes > 0);
    assert_eq!(s0.effective_write_buffer_bytes, s0.write_buffer_bytes);

    // Dropping `t2` with unflushed memtable data and reaping it must release `t2`'s memtable and
    // key-log bytes via `Drop for LsmAuthority`.
    let t1_mem = e.lsm_status(t1).unwrap().memtable_bytes as u64;
    e.drop_table(t2).unwrap();
    e.gc();
    let after_drop = e.lsm_stats();
    assert_eq!(after_drop.memtable_bytes, t1_mem);

    // Flush `t1` and populate `BlockCache` via point reads.
    e.lsm_freeze(t1).unwrap();
    e.lsm_flush(t1).unwrap();
    assert_eq!(e.lsm_stats().memtable_bytes, 0);
    assert_eq!(e.lsm_stats().key_log_bytes, 0);
    {
        let ro = e.begin_read_only();
        for k in 0..40 {
            assert!(ro.get_by_pk(t1, &[Value::Int64(k)]).unwrap().is_some());
        }
    }
    assert!(
        e.lsm_cache_stats().bytes > 0,
        "point reads must populate BlockCache before resident pressure"
    );

    // Build sidecar FTS + JsonBitmap indexes and hold a snapshot pin while recording enough
    // distinct conflict keys + index terms to push resident bytes (`conflict_bytes + index_bytes +
    // metadata_bytes`) past `resident_share + cache_bytes` (128 KiB + 256 KiB = 384 KiB).
    let (docs, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (fts_idx, _) = e
        .create_fulltext_index("docs_fts", docs, vec![ColumnId::new(1)])
        .unwrap();
    let (jbm_idx, _) = e
        .create_json_bitmap_index("docs_jbm", docs, ColumnId::new(2))
        .unwrap();

    let held_pin = e.begin();
    for batch in 0..100i64 {
        let mut tx = e.begin();
        for i in 0..15i64 {
            let id = batch * 15 + i;
            let body = format!("term{id} alpha{id} beta{id}");
            let v = id % 48;
            let meta = rizzdb_core::Json::parse(&format!(
                r#"{{"f0":"v{v}","f1":"v{v}","f2":"v{v}","f3":"v{v}","f4":"v{v}","f5":"v{v}","b":{batch}}}"#
            ))
            .unwrap();
            tx.insert(
                docs,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&body),
                    Value::Json(meta),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        while e.maintain_storage() {}
    }

    // Segmented JsonBitmapStore flushes deltas during `maintain_storage()`, keeping resident delta
    // memory strictly bounded; commit one unflushed row so its live delta is also measured in
    // `RepresentationBytes.json_bitmap` and `lsm_stats().index_bytes`.
    assert!(
        e.representation_bytes().json_bitmap <= 64 << 10,
        "segmented JsonBitmapStore must stay bounded across maintain_storage()"
    );
    {
        let mut tx = e.begin();
        let meta = rizzdb_core::Json::parse(r#"{"f0":"live","b":99}"#).unwrap();
        tx.insert(
            docs,
            Row::new(vec![
                Value::Int64(99_999),
                Value::text("live delta row"),
                Value::Json(meta),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let rep = e.representation_bytes();
    assert!(rep.fts > 0, "RepresentationBytes must include FtsStore");
    assert!(
        rep.json_bitmap > 0,
        "RepresentationBytes must include JsonBitmapStore"
    );
    assert_eq!(rep.total(), rep.indexes + rep.fts + rep.json_bitmap);

    let pressured = e.lsm_stats();
    assert!(pressured.index_bytes >= (rep.fts + rep.json_bitmap) as u64);
    assert!(pressured.conflict_bytes > 64 << 10);
    // Fixed shares (`ADR-0088`): resident metadata / conflict overage never evicts BlockCache or
    // shrinks the write buffer share.
    assert!(
        e.lsm_cache_stats().bytes > 0,
        "fixed Cache share must retain cached blocks despite ResidentMeta pressure"
    );
    assert_eq!(
        pressured.effective_write_buffer_bytes, pressured.write_buffer_bytes,
        "fixed WriteBuffer share must never shrink under ResidentMeta pressure ({:?})",
        pressured
    );
    let mem = e.metrics().memory;
    assert_eq!(mem.share(rizzdb_core::MemoryClass::Cache), 192 << 10);
    assert_eq!(mem.share(rizzdb_core::MemoryClass::WriteBuffer), 96 << 10);
    assert_eq!(mem.share(rizzdb_core::MemoryClass::IndexDelta), 64 << 10);
    assert_eq!(mem.share(rizzdb_core::MemoryClass::Query), 64 << 10);
    assert!(
        mem.used(rizzdb_core::MemoryClass::IndexDelta) > 0,
        "live FTS + JSON deltas must report under MemoryClass::IndexDelta"
    );

    // Releasing the pin, dropping the sidecar indexes, running GC, and committing once prunes the
    // conflict table (scaled aggressively above ResidentMeta share) and clears IndexDelta.
    drop(held_pin);
    e.drop_index(fts_idx).unwrap();
    e.drop_index(jbm_idx).unwrap();
    e.gc();
    for k in 1_000..1_010 {
        insert(&e, t1, k..k + 1, 1);
    }
    let recovered = e.lsm_stats();
    assert_eq!(recovered.index_bytes, 0);
    assert_eq!(
        e.metrics()
            .memory
            .used(rizzdb_core::MemoryClass::IndexDelta),
        0
    );
    assert!(recovered.conflict_bytes < pressured.conflict_bytes / 4);
    assert_eq!(
        recovered.effective_write_buffer_bytes,
        recovered.write_buffer_bytes
    );
}

#[test]
fn index_delta_fixed_share_enforces_backpressure_and_flushes_without_shrinking_other_shares() {
    // Tight `IndexDelta` fixed share (8 KiB) with manual maintenance: writing rows to an indexed
    // table crosses the 8 KiB `IndexDelta` share, triggering `Stall::IndexDelta` inline help flush
    // on the next commit without shrinking `BlockCache` or `WriteBuffer`.
    let lsm = LsmConfig {
        memory_budget: 256 << 10,
        block_bytes: 512,
        run_target_bytes: 64 << 10,
        level_base_bytes: 256 << 10,
        checkpoint_wal_bytes: 4 << 20,
        stall_timeout: Duration::from_secs(5),
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(32 << 10);
    let mut cfg = config(RowStorage::Lsm, lsm);
    cfg.memory_shares = Some(lsm.memory_shares().with_index_delta(8 << 10));
    let vfs = SimVfs::new(4306);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (docs, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "tag".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    e.create_fulltext_index("docs_fts", docs, vec![ColumnId::new(1)])
        .unwrap();
    e.create_bitmap_index(
        "docs_bm",
        docs,
        &[rizzdb_core::BitmapColumn::plain(ColumnId::new(2))],
    )
    .unwrap();

    // Commit 1 pushes aggregate `IndexDelta` bytes past the 8 KiB share.
    {
        let mut tx = e.begin();
        for i in 0..160i64 {
            let body = format!("alpha{i} beta{i} gamma{i} delta{i} epsilon{i}");
            let tag = format!("tag_{}", i % 40);
            tx.insert(
                docs,
                Row::new(vec![Value::Int64(i), Value::text(&body), Value::text(&tag)]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let before = e.metrics().memory;
    assert_eq!(before.share(rizzdb_core::MemoryClass::IndexDelta), 8 << 10);
    assert!(
        before.used(rizzdb_core::MemoryClass::IndexDelta) > 8 << 10,
        "expected IndexDelta to exceed 8 KiB share before stall, got {}",
        before.used(rizzdb_core::MemoryClass::IndexDelta)
    );
    assert_eq!(
        e.lsm_stats().effective_write_buffer_bytes,
        e.lsm_stats().write_buffer_bytes
    );

    // Commit 2 triggers `Stall::IndexDelta`, which freezes and flushes the largest derived index
    // delta inline (manual maintenance), bringing `IndexDelta` back within its fixed share.
    let stalls_before = e.lsm_stats().stalls;
    {
        let mut tx = e.begin();
        tx.insert(
            docs,
            Row::new(vec![
                Value::Int64(9_999),
                Value::text("after stall"),
                Value::text("tag_after"),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let stats_after = e.lsm_stats();
    assert!(
        stats_after.stalls > stalls_before,
        "expected IndexDelta cap to trigger back-pressure stall"
    );
    assert_eq!(stats_after.stall_timeouts, 0);
    assert!(
        e.metrics()
            .memory
            .used(rizzdb_core::MemoryClass::IndexDelta)
            <= 8 << 10,
        "IndexDelta should drop back within its 8 KiB share after stall help flush, got {}",
        e.metrics()
            .memory
            .used(rizzdb_core::MemoryClass::IndexDelta)
    );
    assert_eq!(
        stats_after.effective_write_buffer_bytes,
        stats_after.write_buffer_bytes
    );
}

/// Forwards to a worker pool but keeps checkpoint and index maintenance tasks idle while `hold` is
/// set, so a test can build up state that a checkpoint or delta flush would release (memtables,
/// dirty full-text indexes).
struct HoldCheckpoint {
    pool: Arc<WorkerPool>,
    hold: Arc<AtomicBool>,
}

impl Executor for HoldCheckpoint {
    fn spawn(&self, name: TaskName, mut task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
        if matches!(name, TaskName::Checkpoint | TaskName::Index(_)) {
            let hold = Arc::clone(&self.hold);
            let gated = move || {
                if hold.load(Ordering::Acquire) {
                    Step::Idle
                } else {
                    task()
                }
            };
            return self.pool.spawn(name, Box::new(gated));
        }
        self.pool.spawn(name, task)
    }

    fn shutdown(&self) {
        self.pool.shutdown();
    }

    fn concurrent_workers(&self) -> usize {
        self.pool.concurrent_workers()
    }
}

#[test]
fn multi_table_budget_stall_wakes_rotating_target_tables_and_bulk_load_caps_single_row() {
    let lsm = LsmConfig {
        memory_budget: 128 << 10, // fixed write_buffer_bytes = 32 KiB, cache = 64 KiB
        block_bytes: 512,
        run_target_bytes: 64 << 10,
        level_base_bytes: 256 << 10,
        checkpoint_wal_bytes: 4 << 20,
        stall_timeout: Duration::from_millis(500),
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(32 << 10);
    let vfs = SimVfs::new(4304);
    let mut cfg = config(RowStorage::Column, lsm);
    let hold = Arc::new(AtomicBool::new(true));
    let pool = WorkerPool::with_clock(2, cfg.clock.clone(), cfg.maintenance_tick);
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(Arc::new(HoldCheckpoint {
        pool: Arc::clone(&pool),
        hold: Arc::clone(&hold),
    }));
    let e = Engine::create(shared(&vfs), cfg).unwrap();

    // Direct-run bulk_load on an empty column-primary table externalizes values above
    // `inline_value_threshold` into `.blb` files (`ADR-0089`), so a single > 16 MiB non-PK text
    // value succeeds without exceeding `MAX_GROUP_BYTES`. Reading that > 16 MiB blob back under
    // this 128 KiB engine's 16 KiB `Query` share must fail cleanly with `MemoryBudgetExceeded`
    // (`ADR-0113`), while reopening or reading under a standard `memory_budget` reads back intact.
    let (bulk_tbl, _) = e.create_table(table("bulk_cap")).unwrap();
    let huge = "x".repeat(rizzdb_log::wal::MAX_RECORD + 128);
    let report = e
        .bulk_load(
            bulk_tbl,
            vec![Row::new(vec![
                Value::Int64(1),
                Value::Int64(1),
                Value::text(&huge),
            ])],
        )
        .unwrap();
    assert_eq!(report, 1);
    let tx = e.begin();
    assert!(
        matches!(
            tx.scan(bulk_tbl),
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })
        ),
        "16 MiB blob decode must be bounded by the 128 KiB engine's Query share"
    );
    drop(tx);

    // On a 512 MiB engine (64 MiB Query share, fitting the 2x `Arc<str>` decode overlap for a
    // > 16 MiB Text blob), the same value reads back intact.
    let bulk_vfs = SimVfs::new(4305);
    let bulk_engine = Engine::create(
        shared(&bulk_vfs),
        config(
            RowStorage::Column,
            LsmConfig {
                memory_budget: 512 << 20,
                ..LsmConfig::standard()
            },
        ),
    )
    .unwrap();
    let (bulk_tbl_std, _) = bulk_engine.create_table(table("bulk_cap_std")).unwrap();
    let std_report = bulk_engine
        .bulk_load(
            bulk_tbl_std,
            vec![Row::new(vec![
                Value::Int64(1),
                Value::Int64(1),
                Value::text(&huge),
            ])],
        )
        .unwrap();
    assert_eq!(std_report, 1);
    let std_tx = bulk_engine.begin();
    let rows = std_tx.scan(bulk_tbl_std).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.values()[2], Value::text(&huge));
    drop(std_tx);
    bulk_engine.close().unwrap();

    // Two tables both accumulate ~22 KiB active memtables (`22 + 22 = 44 KiB > 32 KiB` fixed
    // write buffer). Writing to `t2` must wake `t1` and then `t2` as `Stall::Budget` rotates,
    // completing well within `stall_timeout` (500 ms).
    let (t1, _) = e.create_table(table("rot1")).unwrap();
    let (t2, _) = e.create_table(table("rot2")).unwrap();
    for k in 0..18i64 {
        let mut tx = e.begin();
        tx.insert(
            t1,
            Row::new(vec![
                Value::Int64(k),
                Value::Int64(k),
                Value::text(&"a".repeat(900)),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    for k in 0..18i64 {
        let mut tx = e.begin();
        tx.insert(
            t2,
            Row::new(vec![
                Value::Int64(k),
                Value::Int64(k),
                Value::text(&"b".repeat(900)),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    assert_eq!(e.lsm_stats().effective_write_buffer_bytes, 24 << 10);
    hold.store(false, Ordering::Release);

    // Writing to `t2` while `t1 + t2` exceeds `effective_write_buffer_bytes` must wake `t1` and
    // `t2` in turn without timing out on `WriteStalled`.
    for k in 100..115i64 {
        let mut tx = e.begin();
        tx.insert(
            t2,
            Row::new(vec![
                Value::Int64(k),
                Value::Int64(k),
                Value::text(&"c".repeat(900)),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(e.lsm_stats().stall_timeouts, 0);
    e.close().unwrap();
    pool.shutdown();
}

#[test]
fn background_maintenance_compacts_dirty_fts_deltas_and_persist_rebases_concurrent_writes() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        // Part A: `maintain_storage()` triggers `checkpoint_step` when dirty FTS memory exceeds
        // `write_buffer_bytes / 4` (even when `checkpoint_wal_bytes` is huge), swapping the FTS
        // delta to a lazy disk-backed segment and dropping resident `rep.fts` sharply.
        let lsm = LsmConfig {
            memory_budget: 256 << 10,
            block_bytes: 512,
            run_target_bytes: 64 << 10,
            level_base_bytes: 256 << 10,
            checkpoint_wal_bytes: 64 << 20, // huge so WAL size alone never triggers checkpoint
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(16 << 10);
        let vfs = SimVfs::new(4305);
        let e = Arc::new(Engine::create(shared(&vfs), config(storage, lsm)).unwrap());
        let (docs, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "body".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        e.create_fulltext_index("docs_fts", docs, vec![ColumnId::new(1)])
            .unwrap();

        // Populate enough distinct FTS terms to push dirty delta well above write_buffer_bytes / 4.
        for batch in 0..8i64 {
            let mut tx = e.begin();
            for i in 0..40i64 {
                let id = batch * 40 + i;
                let body = format!("alpha{id} beta{id} gamma{id} delta{id} eps{id}");
                tx.insert(docs, Row::new(vec![Value::Int64(id), Value::text(&body)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        let fts_before = e.representation_bytes().fts;
        assert!(
            fts_before > (lsm.write_buffer_bytes() / 4) as usize,
            "[{storage:?}] expected dirty FTS delta > write_buffer_bytes/4, got {fts_before}"
        );

        let mut steps = 0usize;
        while e.maintain_storage() {
            steps += 1;
            assert!(
                steps < 64,
                "[{storage:?}] maintain_storage did not converge"
            );
        }
        let fts_after = e.representation_bytes().fts;
        assert!(
            fts_after < fts_before / 2,
            "[{storage:?}] background maintenance must compact dirty FTS delta to disk ({fts_before} -> {fts_after})"
        );

        // Part B: Continuous concurrent FTS commits during repeated `checkpoint()` calls must
        // rebase onto the newly persisted lazy disk-backed segment without losing any commit or
        // letting FTS heap memory grow unboundedly.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_e = Arc::clone(&e);
        let writer_stop = Arc::clone(&stop);
        let written = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let writer_count = Arc::clone(&written);
        #[allow(clippy::disallowed_methods)]
        let writer = std::thread::spawn(move || {
            let mut next_id = 1_000i64;
            while !writer_stop.load(std::sync::atomic::Ordering::Acquire) && next_id < 1_160 {
                let mut tx = writer_e.begin();
                let body = format!("concurrent{next_id} stream{next_id} token{next_id}");
                tx.insert(
                    docs,
                    Row::new(vec![Value::Int64(next_id), Value::text(&body)]),
                )
                .unwrap();
                tx.commit().unwrap();
                next_id += 1;
                writer_count.store(next_id - 1_000, std::sync::atomic::Ordering::Release);
            }
        });

        let mut ckpts = 0usize;
        while written.load(std::sync::atomic::Ordering::Acquire) < 40 && ckpts < 64 {
            e.checkpoint().unwrap();
            ckpts += 1;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        writer.join().unwrap();

        let total_concurrent = written.load(std::sync::atomic::Ordering::Acquire);
        assert!(
            total_concurrent > 0,
            "[{storage:?}] writer must commit rows"
        );
        for id in [0i64, 319, 1_000, 1_000 + total_concurrent - 1] {
            let term = if id < 1_000 {
                format!("alpha{id}")
            } else {
                format!("concurrent{id}")
            };
            let hits = e.fts_search("docs_fts", &term, 10).unwrap();
            assert_eq!(
                hits.total_hits, 1,
                "[{storage:?}] live FTS missing committed doc {id} ({term}) after concurrent checkpoint"
            );
        }

        e.close_shared().unwrap();
        drop(e);
        let reopened = Engine::open(shared(&vfs), config(storage, lsm)).unwrap();
        for id in [0i64, 319, 1_000, 1_000 + total_concurrent - 1] {
            let term = if id < 1_000 {
                format!("alpha{id}")
            } else {
                format!("concurrent{id}")
            };
            let hits = reopened.fts_search("docs_fts", &term, 10).unwrap();
            assert_eq!(
                hits.total_hits, 1,
                "[{storage:?}] reopened FTS missing committed doc {id} ({term})"
            );
        }
    }
}

#[test]
fn conflict_table_refreshes_horizon_under_resident_meta_pressure_without_gc() {
    // Under `Maintenance::Manual` with no explicit `gc()` calls and no active read-write snapshot
    // pin, rapid single-row commits must refresh `conflict_horizon` once `ConflictTable` crosses
    // half the `ResidentMeta` share rather than leaking `ResidentMeta` until OOM.
    let lsm = LsmConfig {
        memory_budget: 512 << 10,
        block_bytes: 512,
        run_target_bytes: 64 << 10,
        level_base_bytes: 256 << 10,
        checkpoint_wal_bytes: 1 << 20,
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(32 << 10);
    let vfs = SimVfs::new(4319);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, lsm)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let resident_share = e
        .memory_manager()
        .share(rizzdb_core::MemoryClass::ResidentMeta);
    assert!(resident_share > 0);

    for k in 0..800i64 {
        insert(&e, t, k..k + 1, 0);
    }
    let stats = e.lsm_stats();
    assert!(
        stats.conflict_bytes <= resident_share,
        "ConflictTable must self-prune under ResidentMeta pressure without explicit gc(): conflict_bytes={} resident_share={}",
        stats.conflict_bytes,
        resident_share
    );
}
