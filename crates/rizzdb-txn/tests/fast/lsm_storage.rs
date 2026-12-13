//! Storage tasks, write stalls and help, the WAL-retention and budget rules, corrupt
//! trees, the checkpoint task, and crash tests at every operation of a flush (a table with an
//! entry, and an entry-less table with its creating checkpoint), of a recovery that spills and
//! re-persists (a table created in the replayed tail included) and of the lost-run scenario's
//! naming checkpoint; failed checkpoints that retire no installed run.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads in the stall tests

use std::sync::Arc;
use std::time::Duration;

use crate::common;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::manifest::{LsmEntry, TableComponent};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::testing::ReadFaults;
use rizzdb_txn::{
    Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, SeededExecutor, SimClock, Step,
    TestHooks,
};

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
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

fn config(memtable: usize) -> EngineConfig {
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
            level_base_bytes: 4_096,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(memtable),
        test: TestHooks {
            work_batch: 3,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

fn keys_of(e: &EngineInner, t: TableId) -> Vec<i64> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

fn lsm_entry(e: &EngineInner, t: TableId) -> LsmEntry {
    match &e.current_manifest().tables[&t] {
        TableComponent::Lsm(entry) => entry.clone(),
        TableComponent::FullState(_) => panic!("an LSM entry expected"),
    }
}

/// Exactly the run files the manifest references remain.
fn assert_only_referenced_runs(vfs: &SimVfs, e: &EngineInner, what: &str) {
    let referenced: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .collect();
    for name in vfs.list().unwrap() {
        if name.ends_with(".run") {
            assert!(
                referenced.contains(&name),
                "{what}: unreferenced run {name}"
            );
        }
    }
}

/// The second recovery of a crash test: one more commit, a reopen (which re-persists), the
/// same rows, and exactly the referenced runs.
fn settle(vfs: &SimVfs, e: Engine, t: TableId, cfg: &EngineConfig, what: &str) {
    insert(&e, t, 1_000_000..1_000_001);
    let expected = keys_of(&e, t);
    drop(e);
    let e = Engine::open(shared(vfs), cfg.clone()).unwrap();
    assert_eq!(keys_of(&e, t), expected, "{what}: settled");
    assert_only_referenced_runs(vfs, &e, what);
}

/// Runs `op` on a fresh `fixture()` with a halt after every operation index (and once
/// without), crashes, recovers, and checks the rows and the second recovery.
fn crash_at_every_operation(
    what: &str,
    cfg: &EngineConfig,
    fixture: &dyn Fn() -> (SimVfs, Engine, TableId, Vec<i64>),
    op: &dyn Fn(&Engine),
) -> u64 {
    let (vfs, e, _, _) = fixture();
    let start = vfs.ops();
    op(&e);
    let total = vfs.ops() - start;
    drop(e);
    assert!(total > 5, "{what}: {total} operations");
    for k in 0..=total {
        let (vfs, e, t, expected) = fixture();
        vfs.halt_after(k);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&e)));
        assert!(r.is_ok(), "{what}: op {k} panicked");
        drop(e);
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        assert_eq!(keys_of(&e, t), expected, "{what}: op {k}");
        settle(&crashed, e, t, cfg, &format!("{what}: op {k}"));
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Stalls and help
// ---------------------------------------------------------------------------------------------

/// Spec "Write stall": with the storage task held (a seeded executor that is not run), a
/// commit to a table with `max_frozen` frozen memtables waits, and with a `SimClock` it fails
/// with `WriteStalled` once the clock passes `stall_timeout` (the clock's wake hook ends the
/// wait at once); nothing was written. Running the tasks (in the seed's order, through
/// `SeededExecutor`) clears the stall.
#[test]
fn a_held_storage_task_stalls_commits_until_the_timeout() {
    rizzdb_seed::for_each_seed(1, held_storage_task_stalls);
}

fn held_storage_task_stalls(seed: u64) {
    let clock = SimClock::new();
    let x = SeededExecutor::new(seed, clock.clone());
    let mut cfg = config(1_024);
    cfg.clock = clock.clone();
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(x.clone());
    let e = Arc::new(Engine::create(Arc::new(SimVfs::new(1)), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    assert_eq!(
        e.task_count(),
        3,
        "a storage task, the checkpoint task and the GC task"
    );
    let mut k = 0;
    while e.lsm_status(t).unwrap().frozen < 2 {
        insert(&e, t, k..k + 4);
        k += 4;
    }
    let visible = e.visible_ts();
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, row(-1)).unwrap();
        tx.commit()
    });
    while e.lsm_stats().stalls == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert!(!committer.is_finished(), "the commit waits");
    clock.advance(Duration::from_secs(61));
    let err = committer.join().unwrap().unwrap_err();
    assert!(
        matches!(err, Error::WriteStalled { table, .. } if table == t),
        "{err:?}"
    );
    assert_eq!(e.visible_ts(), visible, "nothing was written");
    let stats = e.lsm_stats();
    assert_eq!((stats.stall_timeouts, stats.help_calls), (1, 0));
    assert!(stats.stall_nanos >= 60_000_000_000, "{stats:?}");
    // The tasks run: the stall clears and a new transaction commits.
    x.run_until_idle();
    assert_eq!(e.lsm_status(t).unwrap().frozen, 0);
    insert(&e, t, -1..0);
    assert_eq!(keys_of(&e, t).len() as i64, k + 1);
}

/// Spec "Write stall", help (reviews 13b-5, 13b-16): without an executor a committer stalled
/// by frozen memtables flushes one, and one stalled by `l0_stop` level-0 runs runs the steps of
/// one compaction; every commit succeeds, nothing times out, the help calls are counted.
#[test]
fn without_an_executor_stalled_committers_help() {
    let mut cfg = config(1_024);
    cfg.lsm.l0_stop = 3; // l0_trigger 2: the stall's help picks the level-0 compaction
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // an entry: flushes install durably, compactions can run
    for k in 0..90 {
        insert(&e, t, k * 3..k * 3 + 3);
        let s = e.lsm_status(t).unwrap();
        assert!(s.frozen <= 2 && s.row_runs[0] <= 3, "{s:?}");
    }
    let stats = e.lsm_stats();
    assert!(stats.stalls > 0 && stats.help_calls > 0, "{stats:?}");
    assert!(
        stats.compactions > 0,
        "the level-0 rule's help compacted: {stats:?}"
    );
    assert_eq!(stats.stall_timeouts, 0);
    assert_eq!(keys_of(&e, t), (0..270).collect::<Vec<_>>());
    drop(e);
    let e = Engine::open(shared(&vfs.crash(2)), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..270).collect::<Vec<_>>());
}

/// Review 13b-3.1 (test plan, "Table without an entry, no executor") and the agent code
/// review of item 6 (finding 4): a freshly created table with tiny memtables takes thousands
/// of commits without a timeout; stalled committers flush in memory, and once the table has
/// `l0_stop` uninstalled runs the helper checkpoints (naming them), so uninstalled runs and
/// the WAL stay bounded; a reopen reads every row.
#[test]
fn a_fresh_table_with_tiny_memtables_takes_thousands_of_commits() {
    let cfg = config(4_096);
    let stop = cfg.lsm.l0_stop;
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let first_segment = rizzdb_log::wal::list_segments(&vfs).unwrap()[0].0;
    let mut max_uninstalled = 0;
    for k in 0..1_000 {
        insert(&e, t, k..k + 1);
        max_uninstalled = max_uninstalled.max(e.lsm_status(t).unwrap().uninstalled);
    }
    assert!(
        max_uninstalled <= stop,
        "uninstalled runs stay bounded: {max_uninstalled}"
    );
    let status = e.lsm_status(t).unwrap();
    assert!(status.has_entry, "a helper's checkpoint created the entry");
    let stats = e.lsm_stats();
    assert_eq!((stats.stall_timeouts, stats.task_checkpoints), (0, 0));
    assert!(
        stats.help_calls > 0 && stats.help_checkpoints > 0,
        "{stats:?}"
    );
    assert!(
        rizzdb_log::wal::list_segments(&vfs).unwrap()[0].0 > first_segment,
        "the WAL is released"
    );
    // Work item 9: a flushing checkpoint, so the reopen replays nothing.
    e.checkpoint_flushing().unwrap();
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 0);
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..1_000).collect::<Vec<_>>());
    assert_eq!(e.recovery_report().replayed, 0);
}

/// A stalled committer's help checkpoint (ADR-0014
/// amendment 12, inside `commit()`) never writes a representation file. (a) Attached
/// representations without a persisted entry, on the stalled entry-less table: help
/// checkpoints install them `rebuild-required` and no `.idx` file is ever written. (b)
/// Persisted representations (a regular checkpoint first) on a table that keeps changing past
/// the rewrite threshold (`checkpoint_wal_bytes` 1 KiB) while an entry-less table stalls: help
/// checkpoints keep them (same files, no index bytes written). In both, the next
/// regular checkpoint writes them.
#[test]
fn slow_a_help_checkpoint_writes_no_representation_file() {
    use rizzdb_core::IndexId;
    use rizzdb_log::manifest::{DerivedState, RepKey};
    for persisted_first in [false, true] {
        let mut cfg = config(4_096);
        cfg.lsm.checkpoint_wal_bytes = 1_024;
        let vfs = SimVfs::new(5);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        insert(&e, t, 0..10);
        e.create_index("p", t, ColumnId::ZERO).unwrap();
        e.create_index("i", t, ColumnId::ZERO).unwrap();
        // Attach through the representations' own steps (`maintain()` would also step the
        // checkpoint task, which persists them).
        for rep in [
            rizzdb_txn::RepId::Index(IndexId::ZERO),
            rizzdb_txn::RepId::Index(IndexId::new(1)),
        ] {
            for _ in 0..100 {
                e.maintain_one(rep);
            }
        }
        assert_eq!(
            e.index_lifecycle(IndexId::ZERO),
            Some(rizzdb_txn::Lifecycle::Attached)
        );
        assert_eq!(
            e.index_lifecycle(IndexId::new(1)),
            Some(rizzdb_txn::Lifecycle::Attached)
        );
        let keys = [RepKey::Index(IndexId::ZERO), RepKey::Index(IndexId::new(1))];
        // The table that stalls: `t` itself in (a), a new entry-less table in (b).
        let stalled = if persisted_first {
            e.checkpoint().unwrap();
            assert!(
                keys.iter()
                    .all(|k| e.current_manifest().derived[k].persisted().is_some())
            );
            e.create_table(table("u")).unwrap().0
        } else {
            t
        };
        let before = e.current_manifest();
        let stats = e.checkpoint_stats();
        for k in 10..2_000 {
            insert(&e, stalled, k..k + 1);
            if persisted_first && k % 10 == 0 {
                insert(&e, t, k + 10_000..k + 10_001); // changed past the threshold
            }
        }
        let s = e.lsm_stats();
        assert!(s.help_checkpoints > 0, "{persisted_first}: {s:?}");
        assert_eq!(s.task_checkpoints, 0, "no executor: only help checkpoints");
        let after = e.checkpoint_stats();
        assert!(
            after.installs > stats.installs,
            "help checkpoints installed"
        );
        assert_eq!(
            after.index_bytes, stats.index_bytes,
            "persisted first: {persisted_first}: no representation written"
        );
        let m = e.current_manifest();
        for key in keys {
            if persisted_first {
                // Kept, or `rebuild-required` once the keep reached its cap (code review of
                // item 6, M1: `help_checkpoints_hold_the_wal_at_most_twice_the_threshold`);
                // never a new file.
                assert!(
                    m.derived[&key] == before.derived[&key]
                        || m.derived[&key] == DerivedState::RebuildRequired,
                    "{key:?} kept or released: {:?}",
                    m.derived[&key]
                );
            } else {
                assert_eq!(m.derived[&key], DerivedState::RebuildRequired, "{key:?}");
            }
        }
        if !persisted_first {
            assert!(
                vfs.list()
                    .unwrap()
                    .iter()
                    .all(|n| !n.ends_with(".seg") && !n.ends_with(".idx")),
                "no representation file"
            );
        }
        // The next regular checkpoint writes both.
        e.checkpoint_flushing().unwrap();
        let m = e.current_manifest();
        for key in keys {
            let entry = m.derived[&key].persisted().copied().unwrap();
            assert_eq!(entry.replay_from, e.visible_ts(), "{key:?}");
        }
        assert_eq!(e.checkpoint_stats().derived_mismatches, 0);
    }
}

/// Without an executor and without user checkpoints, help
/// checkpoints are the only ones; one runs whenever an entry-less table reaches `l0_stop`
/// uninstalled runs (once per table: its checkpoint gives it an entry), so a workload that keeps
/// creating tables keeps running them. They keep the persisted entries of a changing table past
/// the rewrite threshold `max(cwb / 2, F)`, but only while the entries hold back less than `2 ×
/// max(cwb / 2, F)` of WAL since their checkpoint; the first help checkpoint past that installs
/// `rebuild-required` (the writers stay attached, the WAL they held is released), later ones keep
/// it so, no representation file is ever written, and the next regular checkpoint writes both.
/// Checked at every help checkpoint, with the WAL position before the helping commit (file bytes
/// include segment headers: an eighth of the cap as slack).
#[test]
fn help_checkpoints_hold_the_wal_at_most_twice_the_threshold() {
    use rizzdb_core::IndexId;
    use rizzdb_log::manifest::{DerivedState, RepKey};
    let mut cfg = config(4_096);
    let cwb: u64 = 32 << 10;
    cfg.lsm.checkpoint_wal_bytes = cwb;
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..10);
    e.create_index("p", t, ColumnId::ZERO).unwrap();
    e.create_index("i", t, ColumnId::ZERO).unwrap();
    for rep in [
        rizzdb_txn::RepId::Index(IndexId::ZERO),
        rizzdb_txn::RepId::Index(IndexId::new(1)),
    ] {
        for _ in 0..100 {
            e.maintain_one(rep);
        }
    }
    let keys = [RepKey::Index(IndexId::ZERO), RepKey::Index(IndexId::new(1))];
    e.checkpoint().unwrap();
    let entries = e.current_manifest().derived.clone();
    let entry_ts = entries[&keys[0]].persisted().unwrap().replay_from;
    let mark = vfs.appended_bytes("wal-");
    let f = keys
        .iter()
        .map(|k| entries[k].persisted().unwrap().file.len)
        .max()
        .unwrap();
    let threshold = (cwb / 2).max(f);
    let (cap, slack) = (2 * threshold, 2 * threshold / 8);
    let stats = e.checkpoint_stats();
    let (mut helps, mut kept_past_threshold, mut released) = (0, 0, None);
    let mut rounds_after = 0;
    let mut k = 0;
    for round in 0..40 {
        // A new entry-less table, written until its help checkpoint runs.
        let u = e.create_table(table(&format!("u{round}"))).unwrap().0;
        let pre = loop {
            let pre = vfs.appended_bytes("wal-");
            insert(&e, u, k..k + 1);
            if k % 10 == 0 {
                insert(&e, t, k + 1_000_000..k + 1_000_001);
            }
            k += 1;
            if e.lsm_stats().help_checkpoints > helps {
                break pre;
            }
            assert!(k < 1_000_000, "a help checkpoint runs");
        };
        helps = e.lsm_stats().help_checkpoints;
        let held = pre - mark;
        let m = e.current_manifest();
        for key in keys {
            if m.derived[&key] == entries[&key] {
                assert!(released.is_none(), "{key:?}: kept after the release");
                assert!(
                    held < cap + slack,
                    "{key:?}: kept with {held} B held, cap {cap} (threshold {threshold})"
                );
                kept_past_threshold += usize::from(held >= threshold + slack);
            } else {
                assert_eq!(m.derived[&key], DerivedState::RebuildRequired, "{key:?}");
                assert!(held + slack >= cap, "{key:?}: released early at {held} B");
                released.get_or_insert(held);
            }
        }
        if released.is_some() {
            assert!(m.min_replay_from() > entry_ts, "the WAL the entries held");
            rounds_after += 1;
            if rounds_after == 3 {
                break;
            }
        }
    }
    let s = e.lsm_stats();
    assert_eq!(s.task_checkpoints, 0, "no executor: only help checkpoints");
    eprintln!(
        "help checkpoints {helps}, kept past the threshold {kept_past_threshold}, released at \
         {released:?} B (threshold {threshold}, cap {cap})"
    );
    assert!(kept_past_threshold > 0, "kept past the rewrite threshold");
    assert!(released.is_some(), "the keep reached its cap");
    assert_eq!(rounds_after, 3, "help checkpoints after the release");
    let after = e.checkpoint_stats();
    assert_eq!(
        after.index_bytes, stats.index_bytes,
        "help checkpoints write no representation file"
    );
    assert_eq!(
        e.index_lifecycle(IndexId::ZERO),
        Some(rizzdb_txn::Lifecycle::Attached),
        "the writers stay attached"
    );
    assert_eq!(
        e.index_lifecycle(IndexId::new(1)),
        Some(rizzdb_txn::Lifecycle::Attached)
    );
    e.checkpoint().unwrap();
    let m = e.current_manifest();
    for key in keys {
        let entry = m.derived[&key].persisted().copied().unwrap();
        assert_eq!(entry.replay_from, e.visible_ts(), "{key:?} written");
    }
    assert_eq!(e.checkpoint_stats().derived_mismatches, 0);
}

// ---------------------------------------------------------------------------------------------
// Storage rules
// ---------------------------------------------------------------------------------------------

/// WAL-retention freeze (ADR-0037 decision 1): a quiet table's active memtable is frozen
/// and flushed once `checkpoint_wal_bytes`
/// of WAL was appended since its first entry (the **WAL-retention rule**), with the clock never
/// advanced, so the next checkpoint releases its WAL: replay stays bounded by volume.
#[test]
fn wal_retention_freezes_quiet_memtable() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.lsm.checkpoint_wal_bytes = 64 << 10;
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..1);
    let committed = e.visible_ts();
    let from = e.wal_appended_bytes();
    // Other tables' traffic, up to just below the rule.
    let mut k = 10;
    while e.wal_appended_bytes() - from < (64 << 10) - 2_048 {
        insert(&e, u, k..k + 8);
        k += 8;
    }
    e.maintain_storage();
    assert!(
        e.lsm_status(t).unwrap().active_since.is_some(),
        "below the rule: not frozen"
    );
    assert_eq!(e.lsm_stats().wal_retention_freezes, 0);
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 0);
    while e.wal_appended_bytes() - from < 64 << 10 {
        insert(&e, u, k..k + 8);
        k += 8;
    }
    assert!(e.maintain_storage());
    let status = e.lsm_status(t).unwrap();
    // Flushed (and, over an empty level 1, moved there: ADR-0037 rule 1).
    assert_eq!(
        (
            status.active_since,
            status.frozen,
            status.row_runs.iter().sum::<usize>()
        ),
        (None, 0, 1)
    );
    // `t`'s freeze, and maybe `u`'s (its first entry is as old).
    assert!(e.lsm_stats().wal_retention_freezes >= 1);
    assert!(lsm_entry(&e, t).replay_from >= committed);
    insert(&e, u, k..k + 1);
    e.checkpoint().unwrap();
    // The WAL holding the entry is released: no segment before the first later commit's.
    let segments = rizzdb_log::wal::list_segments(&vfs).unwrap();
    assert!(
        segments.first().is_none_or(|s| s.0 > committed.next()),
        "the WAL holding the entry is released: {segments:?}"
    );
    let start = rizzdb_txn::Clock::now(&*SimClock::new());
    assert_eq!(
        rizzdb_txn::Clock::now(&*clock),
        start,
        "the clock never moved"
    );
}

/// Spec "Storage tasks", the budget rule: while all memtables exceed half the write buffer,
/// the storage step freezes the largest active memtable (and then flushes it).
#[test]
fn the_budget_rule_freezes_the_largest_memtable() {
    let mut cfg = config(1 << 20);
    cfg.lsm.memory_budget = 64 << 10; // write buffer 16 KiB
    let e = Engine::create(Arc::new(SimVfs::new(5)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    insert(&e, t, 0..10);
    insert(&e, u, 0..120);
    let (st, su) = (e.lsm_status(t).unwrap(), e.lsm_status(u).unwrap());
    assert!(st.active_bytes + su.active_bytes > 8 << 10, "{st:?} {su:?}");
    assert!(e.maintain_storage());
    assert!(e.lsm_stats().budget_freezes >= 1);
    let after = e.lsm_status(u).unwrap();
    assert!(
        after.active_bytes < su.active_bytes / 10,
        "the largest was frozen: {after:?}"
    );
    assert!(after.flushes >= 1);
    assert_eq!(
        e.lsm_status(t).unwrap().active_bytes,
        st.active_bytes,
        "the smaller one was not"
    );
    assert_eq!(keys_of(&e, u).len(), 120);
}

/// Review 13b-11: a run block corrupted on disk stops its tree's compaction
/// (`corrupt_trees`); commits to that table fail fast with `StorageCorrupted` in `prepare`
/// (nothing written, not poisoned), reads of other keys still work, another table commits,
/// and the corrupt table's memtables are excluded from the global write-buffer rule.
#[test]
fn a_corrupt_tree_fails_its_commits_fast() {
    let mut cfg = config(1 << 20);
    cfg.lsm.memory_budget = 64 << 10; // write buffer 16 KiB
    cfg.lsm.l0_trigger = 100;
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    e.checkpoint().unwrap();
    // Two overlapping row runs (inserts, then updates of the same rows): a merge, which
    // reads the blocks.
    insert(&e, t, 0..20);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let tx = e.begin_read_only();
    let ids: Vec<_> = tx.scan(t).unwrap().into_iter().map(|(id, _)| id).collect();
    drop(tx);
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate() {
        let k = i64::try_from(k).unwrap();
        tx.update(t, *id, Row::new(vec![Value::Int64(k), Value::text("u")]))
            .unwrap();
    }
    tx.commit().unwrap();
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let run = lsm_entry(&e, t).rows.levels[0][0].clone();
    drop(e);
    // Flip a byte inside the first data block of a row run.
    let name = rizzdb_log::files::file_name(run.file.id, rizzdb_log::files::FileKind::Run);
    let mut bytes = vfs.open(&name).unwrap().read_all().unwrap();
    bytes[40] ^= 0xff;
    vfs.remove(&name).unwrap();
    let mut f = vfs.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    cfg.lsm.l0_trigger = 2;
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    // A big active memtable of t (above the whole write buffer), then the compaction meets
    // the corrupt block.
    insert(&e, t, 1_000..1_400);
    assert!(e.lsm_status(t).unwrap().memtable_bytes > 16 << 10);
    e.maintain_storage();
    assert_eq!(e.lsm_stats().corrupt_trees, 1);
    assert!(e.lsm_status(t).unwrap().corrupt[0]);
    let visible = e.visible_ts();
    let mut tx = e.begin();
    tx.insert(t, row(-5)).unwrap();
    assert!(matches!(tx.commit(), Err(Error::StorageCorrupted { .. })));
    assert_eq!(e.visible_ts(), visible, "nothing written");
    assert!(
        e.begin_read_only()
            .get_by_pk(t, &[Value::Int64(1_005)])
            .unwrap()
            .is_some(),
        "reads of other keys work"
    );
    let stalls = e.lsm_stats().stalls;
    insert(&e, u, 0..5);
    assert_eq!(
        e.lsm_stats().stalls,
        stalls,
        "the corrupt table's memtable is ignored"
    );
    assert_eq!(keys_of(&e, u), (0..5).collect::<Vec<_>>());
    assert!(!e.maintain_storage() || e.lsm_stats().corrupt_trees == 1);
}

/// Spec "Checkpoint task": a table without an entry with `l0_trigger` uninstalled runs
/// requests a checkpoint, which the checkpoint task's step (here through `maintain()`) runs;
/// it creates the entry, after which compactions run.
#[test]
fn an_entry_less_table_requests_a_checkpoint() {
    let e = Engine::create(Arc::new(SimVfs::new(7)), config(1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for round in 0..2 {
        insert(&e, t, round * 10..round * 10 + 10);
        assert!(e.lsm_freeze(t).unwrap());
    }
    while e.maintain() == Step::Progress {}
    let stats = e.lsm_stats();
    assert_eq!((stats.checkpoint_requests, stats.task_checkpoints), (1, 1));
    assert!(e.lsm_status(t).unwrap().has_entry);
    assert!(stats.compactions + e.lsm_stats().compactions > 0);
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}

/// The checkpoint task's WAL-volume rule (ADR-0018): after `checkpoint_wal_bytes` of WAL the
/// checkpoint step checkpoints; below it, it does nothing.
#[test]
fn the_checkpoint_task_follows_wal_volume() {
    let mut cfg = config(1 << 20);
    cfg.lsm.checkpoint_wal_bytes = 4_096;
    let e = Engine::create(Arc::new(SimVfs::new(8)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..2);
    e.checkpoint().unwrap();
    e.maintain_storage();
    assert_eq!(e.lsm_stats().task_checkpoints, 0);
    let n = e.current_manifest().checkpoint_ts;
    for k in 0..60 {
        insert(&e, t, k * 3 + 10..k * 3 + 13);
    }
    e.maintain_storage();
    assert!(e.lsm_stats().task_checkpoints >= 1);
    assert!(e.current_manifest().checkpoint_ts > n);
}

// ---------------------------------------------------------------------------------------------
// Crash at every operation
// ---------------------------------------------------------------------------------------------

/// Exit criterion 4: a crash at every operation of a flush of a table with an entry.
#[test]
fn a_flush_crashed_at_every_operation() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(10);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        insert(&e, t, 0..30);
        assert!(e.lsm_freeze(t).unwrap());
        insert(&e, t, 30..35);
        (vfs, e, t, (0..35).collect())
    };
    let n = crash_at_every_operation("flush", &cfg, &fixture, &|e| {
        let _ = e.lsm_flush(TableId::ZERO);
    });
    eprintln!("{n} crash points of a flush");
}

/// Exit criterion 4: an entry-less table's in-memory flush and its creating checkpoint (the
/// `Replace(LsmEntry)` naming the run), crashed at every operation; before the checkpoint
/// install the run is an orphan and the WAL from `created_at` replays its rows.
#[test]
fn slow_an_entry_less_flush_and_its_creating_checkpoint_crashed_at_every_operation() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(11);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        insert(&e, t, 0..30);
        assert!(e.lsm_freeze(t).unwrap());
        insert(&e, t, 30..35);
        (vfs, e, t, (0..35).collect())
    };
    let n = crash_at_every_operation("entry-less flush + checkpoint", &cfg, &fixture, &|e| {
        if e.lsm_flush(TableId::ZERO).is_ok() {
            let _ = e.checkpoint();
        }
    });
    eprintln!("{n} crash points of an entry-less flush and its checkpoint");
}

/// Exit criterion 4: a recovery that spills during replay (a table with an entry, and one
/// created in the replayed tail) and installs the spills at its re-persist, crashed at every
/// operation of `Engine::open`.
#[test]
fn slow_a_spilling_recovery_crashed_at_every_operation() {
    spilling_recovery_crashed(config(2_048));
}

/// The same with column-primary tables.
#[test]
fn slow_a_column_spilling_recovery_crashed_at_every_operation() {
    let mut cfg = config(2_048);
    cfg.row_storage = RowStorage::Column;
    common::small_column_blocks(&mut cfg);
    spilling_recovery_crashed(cfg);
}

fn spilling_recovery_crashed(cfg: EngineConfig) {
    let make = || {
        let vfs = SimVfs::new(12);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        // The storage would flush these; without help or tasks before the crash, the WAL
        // holds them (a huge timeout keeps commits out of the stall's way: no help needed
        // with max_frozen high).
        for k in 0..12 {
            insert(&e, t, k * 5..k * 5 + 5);
        }
        let (u, _) = e.create_table(table("u")).unwrap();
        for k in 0..12 {
            insert(&e, u, k * 5..k * 5 + 5);
        }
        drop(e);
        (vfs, t, u)
    };
    let (vfs, _, _) = make();
    let start = vfs.ops();
    let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
    let total = vfs.ops() - start;
    assert!(e.recovery_report().checkpointed);
    // The recovery spilled (and installed) runs for both tables.
    for t in [TableId::ZERO, TableId::new(1)] {
        let status = e.lsm_status(t).unwrap();
        assert_eq!(status.spills_skipped, 0, "{t:?}");
        assert!(
            status.row_runs.iter().sum::<usize>() >= 1,
            "{t:?}: {status:?}"
        );
    }
    drop(e);
    for k in 0..=total {
        let (vfs, t, u) = make();
        vfs.halt_after(k);
        if let Ok(e) = Engine::open(shared(&vfs), cfg.clone()) {
            drop(e);
        }
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        assert_eq!(keys_of(&e, t), (0..60).collect::<Vec<_>>(), "op {k}");
        assert_eq!(keys_of(&e, u), (0..60).collect::<Vec<_>>(), "op {k}");
        settle(&crashed, e, u, &cfg, &format!("spilling recovery: op {k}"));
    }
    eprintln!("{total} crash points of a spilling recovery");
}

/// The lost-run scenario end to end with a crash at every operation of the naming
/// checkpoint C2 (from its capture on): T has an entry and the uninstalled run R2 (flushed in
/// memory between the creating checkpoint's capture and install); C2 names it with
/// `AddL0Runs` and truncates the WAL; recovery reads R2's rows at every crash point.
#[test]
fn slow_the_lost_run_scenario_crashed_at_every_operation_of_the_naming_checkpoint() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(13);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        insert(&e, t, 0..5);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = fired.clone();
        e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
            if !f.swap(true, std::sync::atomic::Ordering::SeqCst) {
                insert(inner, t, 100..110);
                assert!(inner.lsm_freeze(t).unwrap());
                assert!(inner.lsm_flush(t).unwrap());
                assert!(inner.lsm_flush(t).unwrap());
            }
        })));
        e.checkpoint().unwrap();
        e.set_checkpoint_hook(None);
        assert_eq!(e.lsm_status(t).unwrap().uninstalled, 1);
        let (u, _) = e.create_table(table("u")).unwrap();
        for k in 0..30 {
            insert(&e, u, k * 4..k * 4 + 4);
        }
        let mut expected: Vec<i64> = (0..5).collect();
        expected.extend(100..110);
        (vfs, e, t, expected)
    };
    let n = crash_at_every_operation("lost-run C2", &cfg, &fixture, &|e| {
        let _ = e.checkpoint();
    });
    eprintln!("{n} crash points of the naming checkpoint");
}

// ---------------------------------------------------------------------------------------------
// Failed checkpoints
// ---------------------------------------------------------------------------------------------

/// Review of 13b item 1, finding 3: a checkpoint whose `write_checkpoint` flushed a frozen
/// memtable of T with its own durable install, then failed at a later table's read, retires
/// no run of T: the file survives the next checkpoint's cleanup and T reads it after a reopen.
#[test]
fn a_failed_checkpoint_retires_no_durably_installed_run() {
    let faults = ReadFaults::new("z");
    let mut cfg = config(1 << 20);
    cfg.test.read_faults = Some(faults.clone());
    let vfs = SimVfs::new(14);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..20);
    insert(&e, z, 0..2);
    assert!(e.lsm_freeze(t).unwrap());
    // Work item 9: frozen, so `z` is dirty and its `write_checkpoint` (which fails) runs.
    assert!(e.lsm_freeze(z).unwrap());
    faults.fail_reads(true);
    assert!(e.checkpoint().is_err());
    faults.fail_reads(false);
    let runs = e.lsm_run_ids(t);
    assert!(!runs.is_empty());
    assert_eq!(
        lsm_entry(&e, t).rows.levels[0].len(),
        1,
        "installed by the flush"
    );
    e.checkpoint().unwrap();
    for id in &runs {
        let name = rizzdb_log::files::file_name(*id, rizzdb_log::files::FileKind::Run);
        assert!(
            vfs.list().unwrap().contains(&name),
            "{name} survives the cleanup"
        );
    }
    assert_only_referenced_runs(&vfs, &e, "after the failed checkpoint");
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}

/// Review of 13b item 1, finding 3: an entry-less table whose checkpoint flushes ran (in
/// memory), then the checkpoint fails at a later table: its runs stay uninstalled and
/// readable, the next checkpoint's `Replace` names them, and exactly the referenced runs
/// remain.
#[test]
fn a_failed_checkpoint_leaves_an_entry_less_tables_runs_uninstalled() {
    let faults = ReadFaults::new("z");
    let mut cfg = config(1 << 20);
    cfg.test.read_faults = Some(faults.clone());
    let vfs = SimVfs::new(15);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (z, _) = e.create_table(table("a")).unwrap(); // placeholder id 0
    let _ = z;
    let (t, _) = e.create_table(table("t")).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    insert(&e, t, 0..20);
    insert(&e, z, 0..2);
    faults.fail_reads(true);
    assert!(e.checkpoint().is_err());
    faults.fail_reads(false);
    let status = e.lsm_status(t).unwrap();
    assert!(!status.has_entry);
    assert_eq!((status.uninstalled, status.frozen), (1, 0));
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
    let runs = e.lsm_run_ids(t);
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    let named: Vec<_> = entry
        .rows
        .runs()
        .chain(entry.keys.runs())
        .map(|r| r.file.id)
        .collect();
    for id in &runs {
        assert!(named.contains(id), "the next checkpoint names run {id:?}");
    }
    assert_only_referenced_runs(&vfs, &e, "after the naming checkpoint");
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}

// ---------------------------------------------------------------------------------------------
// Agent code review of item 6
// ---------------------------------------------------------------------------------------------

/// Finding 1: a frozen memtable whose flush does not run (here: only the other table's
/// storage steps run, as when its flush backs off) makes the total exceed half the write
/// buffer, but the budget rule compares the active memtables: the other table's tiny active
/// memtable is not frozen at every step (it was, in a busy freeze/flush loop).
#[test]
fn a_slow_frozen_flush_does_not_make_the_budget_rule_freeze_tiny_memtables() {
    let mut cfg = config(1 << 20);
    // Write buffer 128 KiB, budget rule above 64 KiB (a fresh memtable's heap is ~25 KiB).
    cfg.lsm.memory_budget = 512 << 10;
    let e = Engine::create(Arc::new(SimVfs::new(21)), cfg).unwrap();
    let (a, _) = e.create_table(table("a")).unwrap();
    let (b, _) = e.create_table(table("b")).unwrap();
    let mut k = 0;
    while e.lsm_status(a).unwrap().active_bytes <= 64 << 10 {
        insert(&e, a, k..k + 5);
        k += 5;
    }
    let a_bytes = e.lsm_status(a).unwrap().active_bytes;
    assert!(a_bytes < 96 << 10, "no stall: {a_bytes}");
    assert!(e.lsm_freeze(a).unwrap());
    for j in 0..5 {
        insert(&e, b, j..j + 1);
        e.maintain_storage_for(b);
    }
    let stats = e.lsm_stats();
    assert_eq!((stats.budget_freezes, stats.stalls), (0, 0), "{stats:?}");
    assert_eq!(e.lsm_status(b).unwrap().flushes, 0);
    assert_eq!(e.lsm_status(a).unwrap().frozen, 1, "a's flush never ran");
}

/// Finding 2: a storage task that panics ends (the executor records the panic), and the
/// table is marked so stalled committers help instead of waiting for it until the timeout.
#[test]
fn slow_a_panicked_storage_task_makes_committers_help() {
    let x = rizzdb_txn::WorkerPool::new(2);
    let mut cfg = config(1_024);
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(x.clone());
    let e = Engine::create(Arc::new(SimVfs::new(22)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // an entry: the checkpoint task has nothing to do
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fired.clone();
    e.set_lsm_flush_hook(
        t,
        Some(Arc::new(move || {
            assert!(
                f.swap(true, std::sync::atomic::Ordering::SeqCst),
                "injected storage task panic"
            );
        })),
    )
    .unwrap();
    for k in 0..300 {
        insert(&e, t, k * 3..k * 3 + 3);
    }
    assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    let panics = x.panics();
    assert_eq!(panics.len(), 1, "{panics:?}");
    assert!(panics[0].contains("injected"), "{panics:?}");
    let stats = e.lsm_stats();
    assert_eq!(stats.stall_timeouts, 0);
    assert!(stats.help_calls > 0, "committers helped: {stats:?}");
    assert_eq!(keys_of(&e, t), (0..900).collect::<Vec<_>>());
}

/// Finding 3: a checkpoint task whose checkpoints fail backs off `rebuild_backoff × 2^(k−1)`
/// (clock seam) instead of retrying at every step.
#[test]
fn a_failing_checkpoint_task_backs_off() {
    let clock = SimClock::new();
    let faults = ReadFaults::new("z");
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.test.read_faults = Some(faults.clone());
    cfg.rebuild_backoff = Duration::from_millis(10);
    cfg.lsm.checkpoint_wal_bytes = 1;
    let e = Engine::create(Arc::new(SimVfs::new(23)), cfg).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    insert(&e, z, 0..2);
    faults.fail_reads(true);
    let attempts = |e: &Engine| e.lsm_stats().task_checkpoint_failures;
    e.maintain();
    assert_eq!(attempts(&e), 1);
    for _ in 0..10 {
        e.maintain();
    }
    assert_eq!(attempts(&e), 1, "backing off");
    clock.advance(Duration::from_millis(10));
    e.maintain();
    assert_eq!(attempts(&e), 2);
    clock.advance(Duration::from_millis(10));
    e.maintain();
    assert_eq!(attempts(&e), 2, "the second delay is 20 ms");
    clock.advance(Duration::from_millis(10));
    e.maintain();
    assert_eq!(attempts(&e), 3);
    faults.fail_reads(false);
    clock.advance(Duration::from_secs(1));
    e.maintain();
    assert_eq!(e.lsm_stats().task_checkpoints, 1);
    assert!(e.lsm_status(z).unwrap().has_entry);
}

/// An explicit checkpoint that runs between the checkpoint task's due check and its run is
/// not undone: the task, whose run would fail, runs nothing (it evaluates the due check again
/// under the checkpoint-run mutex), and after the backoff it runs no checkpoint while the WAL
/// appended since the explicit one is below the threshold.
#[test]
fn a_checkpoint_before_a_failed_task_run_keeps_its_wal_mark() {
    let clock = SimClock::new();
    let vfs = Arc::new(FailRuns::failing(SimVfs::new(28), ".sys"));
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.rebuild_backoff = Duration::from_millis(10);
    cfg.lsm.checkpoint_wal_bytes = 4_096;
    let e = Engine::create(vfs.clone(), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let start = e.wal_appended_bytes();
    let mut k = 0;
    while e.wal_appended_bytes() - start <= 4_096 {
        insert(&e, t, k..k + 10); // the volume rule becomes due
        k += 10;
    }
    let probed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (p, fail) = (probed.clone(), vfs.clone());
    e.set_checkpoint_step_probe(Some(Arc::new(move |e: &EngineInner| {
        if !p.swap(true, std::sync::atomic::Ordering::SeqCst) {
            e.checkpoint().unwrap();
            insert(e, t, 100_000..100_001); // the task's run is no no-op
            fail.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    })));
    e.maintain();
    assert!(probed.load(std::sync::atomic::Ordering::SeqCst));
    let stats = e.lsm_stats();
    assert_eq!(
        (stats.task_checkpoints, stats.task_checkpoint_failures),
        (0, 0),
        "the task saw the explicit checkpoint and ran nothing"
    );
    assert_eq!(vfs.failed(), 0);
    vfs.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    clock.advance(Duration::from_secs(1));
    for _ in 0..3 {
        e.maintain();
    }
    let stats = e.lsm_stats();
    assert_eq!(
        (stats.task_checkpoints, stats.task_checkpoint_failures),
        (0, 0),
        "no checkpoint below the threshold after the backoff"
    );
}

/// The checkpoint task re-evaluates its due
/// check under the checkpoint-run mutex. An explicit checkpoint that runs between the task's
/// first due check and its taking the mutex leaves less WAL than the threshold since, so the
/// task runs no checkpoint.
#[test]
fn an_explicit_checkpoint_before_the_task_takes_the_mutex_makes_it_undue() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.lsm.checkpoint_wal_bytes = 4_096;
    let e = Engine::create(Arc::new(SimVfs::new(28)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let start = e.wal_appended_bytes();
    let mut k = 0;
    while e.wal_appended_bytes() - start <= 4_096 {
        insert(&e, t, k..k + 10); // the volume rule becomes due
        k += 10;
    }
    let probed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let p = probed.clone();
    e.set_checkpoint_step_probe(Some(Arc::new(move |e: &EngineInner| {
        if !p.swap(true, std::sync::atomic::Ordering::SeqCst) {
            e.checkpoint().unwrap();
            insert(e, t, 100_000..100_001); // a task checkpoint would be no no-op
        }
    })));
    e.maintain();
    assert!(probed.load(std::sync::atomic::Ordering::SeqCst));
    let stats = e.lsm_stats();
    assert_eq!(
        (stats.task_checkpoints, stats.task_checkpoint_failures),
        (0, 0),
        "no task checkpoint below the threshold"
    );
}

/// A failed explicit checkpoint restores the
/// WAL mark its capture moved, so the volume rule stays due and the task runs the checkpoint.
#[test]
fn a_failed_explicit_checkpoint_leaves_the_task_due() {
    let clock = SimClock::new();
    let vfs = Arc::new(FailRuns::failing(SimVfs::new(28), ".sys"));
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.lsm.checkpoint_wal_bytes = 4_096;
    let e = Engine::create(vfs.clone(), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let start = e.wal_appended_bytes();
    let mut k = 0;
    while e.wal_appended_bytes() - start <= 4_096 {
        insert(&e, t, k..k + 10); // the volume rule becomes due
        k += 10;
    }
    vfs.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(e.checkpoint().is_err());
    assert!(vfs.failed() > 0);
    vfs.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    e.maintain();
    let stats = e.lsm_stats();
    assert_eq!(
        (stats.task_checkpoints, stats.task_checkpoint_failures),
        (1, 0),
        "the task runs the checkpoint the failed one did not"
    );
}

/// Missing test of the review: the budget rule's help is cross-table: a commit to a small
/// table stalled by another table's memtable (all memtables above the write buffer) freezes
/// and flushes that other table, then commits.
#[test]
fn budget_help_flushes_the_largest_other_table() {
    let mut cfg = config(1 << 20);
    cfg.lsm.memory_budget = 64 << 10; // write buffer 16 KiB
    let e = Engine::create(Arc::new(SimVfs::new(24)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    insert(&e, u, 0..400);
    assert!(e.lsm_status(u).unwrap().memtable_bytes > 16 << 10);
    insert(&e, t, 0..1);
    let stats = e.lsm_stats();
    assert!(stats.stalls >= 1 && stats.help_calls >= 1, "{stats:?}");
    assert!(e.lsm_status(u).unwrap().flushes >= 1, "u was flushed");
    assert_eq!(e.lsm_status(t).unwrap().flushes, 0);
    assert_eq!(keys_of(&e, t), vec![0]);
    assert_eq!(keys_of(&e, u).len(), 400);
}

/// A `Vfs` whose run-file creations (or those of another suffix) fail while armed (a flush's
/// I/O error), counting them.
struct FailRuns {
    inner: SimVfs,
    suffix: &'static str,
    armed: std::sync::atomic::AtomicBool,
    failed: std::sync::atomic::AtomicUsize,
}

impl FailRuns {
    fn new(inner: SimVfs) -> Self {
        Self::failing(inner, ".run")
    }

    fn failing(inner: SimVfs, suffix: &'static str) -> Self {
        Self {
            inner,
            suffix,
            armed: std::sync::atomic::AtomicBool::new(false),
            failed: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn failed(&self) -> usize {
        self.failed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Vfs for FailRuns {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        if name.ends_with(self.suffix) && self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            self.failed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(Error::Io {
                op: "create",
                file: name.to_owned(),
                message: "injected".to_owned(),
            });
        }
        self.inner.create(name)
    }
    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        self.inner.open(name)
    }
    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsReadFile>> {
        self.inner.open_read(name)
    }
    fn list(&self) -> rizzdb_core::Result<Vec<String>> {
        self.inner.list()
    }
    fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
        self.inner.remove(name)
    }
    fn sync_dir(&self) -> rizzdb_core::Result<()> {
        self.inner.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }
    fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
        self.inner.lock()
    }
    fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
        self.inner.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn rizzdb_log::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        self.inner.export(name, len, dest, to)
    }
}

/// Finding 8 and a missing test of the review: without an executor a stalled committer whose
/// help flush fails waits the failure out (no `Io` from `commit()`), and with a `SimClock` it
/// fails with `WriteStalled` once the clock passes `stall_timeout`, its reason naming the
/// failed flush's `Io` (p25-analytics-50m-1 reported only the stall rule); after the fault
/// clears the next commit helps and succeeds.
#[test]
fn a_failing_help_flush_is_waited_out_until_the_timeout() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    let vfs = Arc::new(FailRuns::new(SimVfs::new(25)));
    let e = Arc::new(Engine::create(vfs.clone(), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    for k in 0..2 {
        insert(&e, t, k * 4..k * 4 + 4);
        assert!(e.lsm_freeze(t).unwrap());
    }
    vfs.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let visible = e.visible_ts();
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, row(-1)).unwrap();
        tx.commit()
    });
    // The retry waits for the backoff (clock seam): one failure until the clock moves.
    while e.lsm_stats().help_failures < 1 {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!committer.is_finished(), "the failure is waited out");
    clock.advance(Duration::from_secs(61));
    let err = committer.join().unwrap().unwrap_err();
    let Error::WriteStalled {
        table,
        reason,
        cause,
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!(*table, t);
    // Without a task the cause is the last failed help step's error.
    assert!(
        matches!(cause.as_deref(), Some(Error::Io { .. })),
        "{cause:?}"
    );
    assert!(
        reason.starts_with(&format!("table {t} has the maximum of frozen memtables")),
        "{reason}"
    );
    // The injected `Io` of the run file's creation (`I/O error in create on "<run>": injected`).
    assert!(
        reason.contains("; last help error: I/O error in create on ")
            && reason.ends_with(".run\": injected"),
        "{reason}"
    );
    assert_eq!(e.visible_ts(), visible, "nothing was written");
    assert_eq!(e.lsm_stats().stall_timeouts, 1);
    vfs.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    insert(&e, t, 100..101);
    assert_eq!(keys_of(&e, t).len(), 9);
}

/// A stalled commit of a poisoned engine fails with `Poisoned` at once instead of waiting
/// `stall_timeout` for storage progress (its commit section would fail it with `Poisoned`
/// anyway): with the device halted, a commit to another table poisons the engine; a commit to
/// a table with `max_frozen` frozen memtables, whose help flush fails, then returns without
/// the clock moving. (`representations_load_after_crash` waited 60 s per commit after its
/// halt.)
#[test]
fn a_stalled_commit_of_a_poisoned_engine_fails_at_once() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    let vfs = SimVfs::new(26);
    let e = Arc::new(Engine::create(Arc::new(vfs.clone()), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    for k in 0..2 {
        insert(&e, t, k * 4..k * 4 + 4);
        assert!(e.lsm_freeze(t).unwrap());
    }
    vfs.halt_after(0);
    let mut tx = e.begin();
    tx.insert(u, row(0)).unwrap();
    assert!(tx.commit().is_err(), "the halted device fails the commit");
    assert!(e.poisoned(), "a failed commit poisons the engine");
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, row(-1)).unwrap();
        tx.commit()
    });
    let start = std::time::Instant::now();
    while !committer.is_finished() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let prompt = committer.is_finished();
    clock.advance(Duration::from_secs(61)); // ends a wait for the stall (before the fix)
    let err = committer.join().unwrap().unwrap_err();
    assert!(prompt, "the commit did not wait for the stall: {err:?}");
    assert!(matches!(err, Error::Poisoned), "{err:?}");
    assert_eq!(e.lsm_stats().stall_timeouts, 0);
}

/// Waits (real time, at most 10 s) until `f` holds.
fn eventually(what: &str, f: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Agent code review of item 7 (M2): a stalled committer whose help flush fails helps again
/// only after the flush's backoff (`rebuild_backoff × 2^(k−1)`, clock seam), not at every
/// 10 ms wait slice; once the fault clears, the next help succeeds and the commit proceeds.
#[test]
fn a_failing_help_flush_is_retried_only_after_its_backoff() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.rebuild_backoff = Duration::from_millis(10);
    let vfs = Arc::new(FailRuns::new(SimVfs::new(27)));
    let e = Arc::new(Engine::create(vfs.clone(), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    for k in 0..2 {
        insert(&e, t, k * 4..k * 4 + 4);
        assert!(e.lsm_freeze(t).unwrap());
    }
    vfs.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, row(-1)).unwrap();
        tx.commit()
    });
    let quiet = |n: usize, what: &str| {
        // Ten wait slices: a retry per slice would show here.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(vfs.failed(), n, "{what}");
    };
    // The clock moves only once the committer counted the failure, which
    // it does after the flush set its `retry_at` from the clock; the `Vfs`'s own count comes
    // before that, so an advance right after it could move the backoff's base.
    let engine = &e;
    let failures = |n: u64| move || engine.lsm_stats().help_failures == n;
    eventually("the first help flush", failures(1));
    quiet(1, "no retry before the first backoff (10 ms)");
    clock.advance(Duration::from_millis(10));
    eventually("the second attempt", failures(2));
    quiet(2, "no retry before the second backoff");
    clock.advance(Duration::from_millis(10));
    quiet(2, "the second delay is 20 ms");
    clock.advance(Duration::from_millis(10));
    eventually("the third attempt", failures(3));
    assert_eq!(vfs.failed(), 3);
    vfs.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    clock.advance(Duration::from_millis(40));
    assert!(committer.join().unwrap().is_ok(), "the commit proceeds");
    assert_eq!(vfs.failed(), 3);
    assert_eq!(keys_of(&e, t).len(), 9);
}

/// Agent code review of item 7 (LM1): a commit inside a running checkpoint (its hook) that
/// stalls and helps an entry-less table to `l0_stop` uninstalled runs skips the helper
/// checkpoint (the checkpoint-run mutex is held, by its own thread) instead of waiting for
/// itself; the next checkpoint names the runs.
#[test]
fn a_helping_commit_inside_a_checkpoint_skips_the_helper_checkpoint() {
    let mut cfg = config(1_024);
    cfg.lsm.l0_stop = 2;
    let e = Engine::create(Arc::new(SimVfs::new(28)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if !f.swap(true, std::sync::atomic::Ordering::SeqCst) {
            for k in 0..100 {
                insert(inner, t, k * 3..k * 3 + 3);
            }
        }
    })));
    e.checkpoint().unwrap();
    assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    let s = e.lsm_stats();
    assert!(s.stalls > 0 && s.help_calls > 0, "{s:?}");
    assert_eq!(
        s.help_checkpoints, 0,
        "skipped while the checkpoint runs: {s:?}"
    );
    e.set_checkpoint_hook(None);
    insert(&e, t, 1_000..1_003);
    e.checkpoint().unwrap();
    assert!(e.lsm_status(t).unwrap().has_entry);
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 0);
    assert_eq!(keys_of(&e, t).len(), 303);
}

/// Agent code review of item 7 (L7): a checkpoint task that panics is marked dead, and the
/// storage tasks run the due checkpoints instead, so an entry-less table still gets its runs
/// named (its entry created) and its WAL released.
#[test]
fn a_panicked_checkpoint_task_hands_its_checkpoints_to_the_storage_tasks() {
    let x = rizzdb_txn::WorkerPool::new(2);
    let mut cfg = config(1_024);
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(x.clone());
    let e = Engine::create(Arc::new(SimVfs::new(29)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |_: &EngineInner| {
        assert!(
            f.swap(true, std::sync::atomic::Ordering::SeqCst),
            "injected checkpoint task panic"
        );
    })));
    let mut rows = 0;
    for k in 0..100 {
        insert(&e, t, k * 3..k * 3 + 3);
        rows += 3;
        if fired.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
    }
    eventually("the checkpoint task panicked", || {
        e.lsm_stats().checkpoint_task_dead
    });
    // The task marks itself dead before it resumes the panic, so the executor records the
    // panic a moment later (a race found in work item 9's definition-of-done run).
    eventually("the executor recorded the panic", || x.panics().len() == 1);
    let panics = x.panics();
    assert_eq!(panics.len(), 1, "{panics:?}");
    assert!(panics[0].contains("injected"), "{panics:?}");
    // No assertion that the table is still entry-less here: a storage task may already have
    // run the due checkpoint the dead task left (the hand-over under test), which would race
    // with such an assertion under tiny settings.
    for k in 100..200 {
        insert(&e, t, k * 3..k * 3 + 3);
    }
    eventually("a storage task checkpointed the entry-less table", || {
        e.lsm_status(t).unwrap().has_entry
    });
    // The hand-over itself (code review of items 2a, 2b and 8, L4): the checkpoints after the
    // panic were run by storage tasks, counted apart from the checkpoint task's own.
    // The counter is bumped after the checkpoint returns, so after the entry appears.
    eventually("a storage task counted its checkpoint", || {
        e.lsm_stats().storage_task_checkpoints >= 1
    });
    assert_eq!(keys_of(&e, t).len(), rows + 300);
    assert_eq!(x.panics().len(), 1);
}

/// Item 8's read measurements: `Txn::scan_chunk` reads bounded `RowId` ranges (and refuses a
/// table the transaction wrote), and point reads count Bloom probes, negatives and false
/// positives in the block cache's counters; the status reports run metadata and run bytes.
#[test]
fn scan_chunk_and_bloom_counters() {
    let engine = Engine::create(Arc::new(SimVfs::new(1)), config(4_096)).unwrap();
    let (t, _) = engine.create_table(table("t")).unwrap();
    for batch in 0..4 {
        let mut tx = engine.begin();
        for k in 0..100 {
            tx.insert(t, row(batch * 1_000 + k * 2)).unwrap();
        }
        tx.commit().unwrap();
        engine.checkpoint().unwrap(); // one flushed run per batch
    }
    let status = engine.lsm_status(t).unwrap();
    assert!(
        status.metadata_bytes > 0 && status.run_bytes > 0,
        "{status:?}"
    );
    let before = engine.lsm_cache_stats();
    let tx = engine.begin_read_only();
    for k in 0..200 {
        // Even keys of the first batch exist, odd ones fall in its run's key range only.
        let got = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap();
        assert_eq!(got.is_some(), k % 2 == 0);
    }
    let after = engine.lsm_cache_stats();
    let probes = after.filter_probes - before.filter_probes;
    let negatives = after.filter_negatives - before.filter_negatives;
    let fps = after.filter_false_positives - before.filter_false_positives;
    assert!(
        probes >= 199,
        "every key in a run's range probes its filter: {probes}"
    );
    assert!(
        negatives + fps >= 99,
        "absent keys: {negatives} negatives, {fps} false positives"
    );
    let mut after_id = None;
    let mut rows = 0;
    loop {
        let chunk = tx.scan_chunk(t, after_id, 7).unwrap();
        assert!(chunk.rows.len() <= 7);
        rows += chunk.rows.len();
        match chunk.resume_after {
            None => break,
            next => after_id = next,
        }
    }
    assert_eq!(rows, 400);
    drop(tx);
    let mut tx = engine.begin();
    tx.insert(t, row(1)).unwrap();
    assert!(matches!(
        tx.scan_chunk(t, None, 10),
        Err(Error::Unsupported { .. })
    ));
}

/// Code review of item 9 (M2): the harness's level-0 drain empties level 0 of both trees, also
/// when a level-0 compaction installs more than once or a score-picked one could interleave.
#[test]
fn the_level_zero_drain_empties_level_zero_of_both_trees() {
    let e = Engine::create(Arc::new(SimVfs::new(31)), config(1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // the table's entry
    // Three flushes (no executor: no compaction), interleaved keys: three runs per tree.
    for round in 0..3 {
        let mut tx = e.begin();
        for i in 0..20 {
            tx.insert(t, row(i * 3 + round)).unwrap();
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
    }
    let before = e.lsm_status(t).unwrap();
    assert_eq!(
        (before.row_runs[0], before.key_runs[0]),
        (3, 3),
        "{before:?}"
    );
    assert!(e.lsm_drain_level0(t).unwrap());
    let after = e.lsm_status(t).unwrap();
    assert_eq!((after.row_runs[0], after.key_runs[0]), (0, 0), "{after:?}");
    assert!(after.row_runs[1] > 0 && after.key_runs[1] > 0, "{after:?}");
    assert!(!e.lsm_drain_level0(t).unwrap(), "nothing left to drain");
    assert_eq!(keys_of(&e, t).len(), 60);
}

/// Slowdown stage before `WriteStalled` (ADR-0014): L0 runs in `[l0_slowdown, l0_stop)`,
/// `frozen + 1 == max_frozen` with a half-full active memtable, and engine-wide memtable bytes
/// above `3 / 4` of the write buffer all trigger proportional slowdown without stalling; under
/// `WorkerPool` + `SimClock`, a slowed writer paces for the proportional delay on `SimClock` and
/// wakes early as soon as background flush progress clears the pressure.
#[test]
fn slowdown_paces_before_stall_and_wakes_early_on_progress() {
    // 1. L0 slowdown trigger (`l0_runs` in `[l0_slowdown, l0_stop)`) and write-buffer `> 3/4`
    //    slowdown trigger without hitting `stalls`.
    {
        let mut cfg = config(64 << 10);
        cfg.lsm.l0_trigger = 2;
        cfg.lsm.l0_slowdown = 3;
        cfg.lsm.l0_stop = 6;
        let e = Engine::create(Arc::new(SimVfs::new(51)), cfg).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        for round in 0..3 {
            insert(&e, t, round * 10..round * 10 + 5);
            assert!(e.lsm_freeze(t).unwrap());
            assert!(e.lsm_flush(t).unwrap());
        }
        assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 3);
        let before = e.lsm_stats().slowdowns;
        insert(&e, t, 100..101);
        let stats = e.lsm_stats();
        assert_eq!((stats.slowdowns - before, stats.stalls), (1, 0));
    }
    {
        // `memory_budget = 512 KiB` => `effective_write_buffer_bytes = 128 KiB`, `3/4 = 96 KiB`.
        let mut cfg = config(256 << 10);
        cfg.lsm.memory_budget = 512 << 10;
        let e = Engine::create(Arc::new(SimVfs::new(52)), cfg).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let mut k = 0;
        while e.lsm_status(t).unwrap().active_bytes <= 98 << 10 {
            insert(&e, t, k..k + 10);
            k += 10;
        }
        assert!(e.lsm_status(t).unwrap().active_bytes < 124 << 10);
        let before = e.lsm_stats().slowdowns;
        insert(&e, t, k..k + 1);
        let stats = e.lsm_stats();
        assert_eq!((stats.slowdowns - before, stats.stalls), (1, 0));
    }

    // 2. Frozen-memtable slowdown (`frozen + 1 == max_frozen` with `active_bytes >= memtable / 2`)
    //    under `Maintenance::Background` + `SimClock`: test exact simulated delay pacing AND early
    //    wake on flush completion. Use `256 KiB` memtables (`memory_budget = 4 MiB`) so arena
    //    chunk growth lands cleanly inside `[128 KiB, 256 KiB)` without prematurely freezing a
    //    second memtable.
    let clock = SimClock::new();
    let mut cfg = config(256 << 10);
    cfg.durable.segment_size = 1 << 20;
    cfg.lsm.memory_budget = 4 << 20;
    cfg.clock = clock.clone();
    cfg.lsm.max_frozen = 2;
    cfg.lsm.slowdown_max_delay = Duration::from_secs(5);
    cfg.lsm.checkpoint_wal_bytes = u64::MAX;
    cfg.maintenance_tick = Duration::from_secs(60);
    cfg.maintenance = rizzdb_txn::Maintenance::Background { workers: 1 };
    let e = Arc::new(Engine::create(Arc::new(SimVfs::new(53)), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();

    // Gate the worker inside the flush of the first frozen memtable; always release on unwind so
    // `Engine::drop` never blocks joining a gated worker if an assertion fails.
    type FlushGate = (std::sync::Mutex<(bool, bool)>, std::sync::Condvar);
    struct ReleaseGate(Arc<FlushGate>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            if let Ok(mut st) = lock.lock() {
                st.1 = true;
                cv.notify_all();
            }
        }
    }
    let gate: Arc<FlushGate> = Arc::new((
        std::sync::Mutex::new((false, false)),
        std::sync::Condvar::new(),
    ));
    let _release_on_drop = ReleaseGate(gate.clone());
    let g = gate.clone();
    e.set_lsm_flush_hook(
        t,
        Some(Arc::new(move || {
            let (lock, cv) = &*g;
            let mut st = lock.lock().unwrap();
            st.0 = true;
            cv.notify_all();
            while !st.1 {
                st = cv.wait(st).unwrap();
            }
        })),
    )
    .unwrap();

    // Insert past `256 KiB` so `apply` freezes the first memtable and wakes the background worker
    // into the flush hook (`frozen == 1`).
    let mut next_k = 0i64;
    while e.lsm_status(t).unwrap().frozen == 0 {
        insert(&e, t, next_k..next_k + 50);
        next_k += 50;
    }
    {
        let (lock, cv) = &*gate;
        let mut st = lock.lock().unwrap();
        while !st.0 {
            st = cv.wait(st).unwrap();
        }
    }
    // Grow the active memtable into `[128 KiB, 256 KiB)` while `frozen == 1`. Use zero
    // `slowdown_max_delay` behavior indirectly? Here `active_bytes` crosses `128 KiB` on the final
    // iteration, so only `writer1` and `writer2` enter the multi-second slowdown wait.
    while e.lsm_status(t).unwrap().active_bytes < 128 << 10 {
        insert(&e, t, next_k..next_k + 25);
        next_k += 25;
    }
    assert_eq!(e.lsm_status(t).unwrap().frozen, 1);
    assert!(e.lsm_status(t).unwrap().active_bytes >= 128 << 10);
    assert!(e.lsm_status(t).unwrap().active_bytes < 240 << 10);

    // First slowed commit: advancing `SimClock` satisfies the proportional slowdown delay.
    let before_slow = e.lsm_stats().slowdowns;
    let nanos_before1 = e.lsm_stats().slowdown_nanos;
    let e1 = e.clone();
    let k1 = next_k;
    next_k += 1;
    let writer1 = std::thread::spawn(move || {
        insert(&e1, t, k1..k1 + 1);
    });
    eventually("writer1 enters slowdown", || {
        e.lsm_stats().slowdowns > before_slow
    });
    clock.advance(Duration::from_secs(5));
    writer1.join().unwrap();
    let after1 = e.lsm_stats();
    assert_eq!(after1.stalls, 0);
    assert!(
        after1.slowdown_nanos > nanos_before1,
        "simulated slowdown delay recorded: {after1:?}"
    );

    // Second slowed commit: releasing the background flush wakes the writer early via
    // `StorageProgress` without advancing `SimClock`.
    let nanos_before2 = after1.slowdown_nanos;
    let slow_before2 = after1.slowdowns;
    let e2 = e.clone();
    let k2 = next_k;
    let writer2 = std::thread::spawn(move || {
        insert(&e2, t, k2..k2 + 1);
    });
    eventually("writer2 enters slowdown", || {
        e.lsm_stats().slowdowns > slow_before2
    });
    {
        let (lock, cv) = &*gate;
        let mut st = lock.lock().unwrap();
        st.1 = true;
        cv.notify_all();
    }
    writer2.join().unwrap();
    e.set_lsm_flush_hook(t, None).unwrap();
    let after2 = e.lsm_stats();
    assert_eq!(after2.stalls, 0);
    assert_eq!(
        after2.slowdown_nanos, nanos_before2,
        "early wake on flush progress did not advance SimClock"
    );
}

/// Stalled or slowed secondary trees (`Tree::Index`) take compaction priority over a lower-L0
/// `Tree::Rows` compaction (`compaction_trees`, ADR-0014).
#[test]
fn compaction_prioritizes_pressured_secondary_tree_ahead_of_rows_l1() {
    let mut cfg = config(64 << 10);
    cfg.lsm.l0_trigger = 2;
    cfg.lsm.l0_slowdown = 3;
    cfg.lsm.l0_stop = 4;
    let e = Arc::new(Engine::create(Arc::new(SimVfs::new(54)), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();

    insert(&e, t, 0..30);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    assert!(e.lsm_drain_level0(t).unwrap());

    let (idx, _) = e
        .create_ordered_index("t_v", t, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(idx, Duration::from_secs(10)).unwrap();

    // Flush 2 updates, then compact ONLY the first tree in natural order (`Tree::Rows`) via
    // `lsm_compact(t)`, leaving `Tree::Index` with 2 L0 runs and `Tree::Rows` with < 2.
    for round in 0..2i64 {
        let mut tx = e.begin();
        let rid = tx.get_by_pk(t, &[Value::Int64(round)]).unwrap().unwrap().0;
        tx.update(
            t,
            rid,
            Row::new(vec![
                Value::Int64(round),
                Value::text(&format!("updated-a-{round}")),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    assert!(e.lsm_compact(t).unwrap());
    let rows_mid = e.lsm_status(t).unwrap().row_runs[0];
    assert!(rows_mid < 2, "Tree::Rows L0 compacted: {rows_mid}");
    assert_eq!(lsm_entry(&e, t).indexes[0].tree.levels[0].len(), 2);

    // Flush 2 more updates so `Tree::Index` reaches `l0_stop = 4` while `Tree::Rows` has
    // `rows_mid + 2` (`>= l0_trigger = 2` and `< l0_stop = 4`), so BOTH trees have eligible L0
    // compactions.
    for round in 2..4i64 {
        let mut tx = e.begin();
        let rid = tx.get_by_pk(t, &[Value::Int64(round)]).unwrap().unwrap().0;
        tx.update(
            t,
            rid,
            Row::new(vec![
                Value::Int64(round),
                Value::text(&format!("updated-b-{round}")),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    let before = e.lsm_status(t).unwrap();
    let rows_before = before.row_runs[0];
    let idx_runs_before = before.index_runs;
    assert!((2..4).contains(&rows_before), "rows_before={rows_before}");
    assert_eq!(lsm_entry(&e, t).indexes[0].tree.levels[0].len(), 4);

    // Record `(row_runs[0], index_runs)` just before each compaction install's root swap:
    // before install #1 (`Tree::Index`) swaps, status shows `(rows_before, idx_runs_before)`;
    // before install #2 (`Tree::Rows`) swaps, status shows install #1's result — `index_runs`
    // already reduced while `row_runs[0]` is STILL `rows_before`.
    let snapshots = Arc::new(std::sync::Mutex::new(Vec::new()));
    let snap_ref = snapshots.clone();
    let engine_ref = e.clone();
    e.set_lsm_install_hook(
        t,
        Some(Arc::new(move || {
            let st = engine_ref.lsm_status(t).unwrap();
            snap_ref
                .lock()
                .unwrap()
                .push((st.row_runs[0], st.index_runs));
        })),
    )
    .unwrap();
    assert!(e.maintain_storage_for(t));
    e.set_lsm_install_hook(t, None).unwrap();

    let snaps = snapshots.lock().unwrap().clone();
    assert!(
        snaps.len() >= 2,
        "expected both Tree::Index and Tree::Rows compactions to install, got {snaps:?}"
    );
    assert_eq!(snaps[0], (rows_before, idx_runs_before));
    assert_eq!(
        snaps[1].0, rows_before,
        "first compaction install must leave Tree::Rows L0 untouched while compacting Tree::Index: {snaps:?}"
    );
    assert!(
        snaps[1].1 < idx_runs_before,
        "first compaction install must reduce Tree::Index runs: {snaps:?}"
    );
}
