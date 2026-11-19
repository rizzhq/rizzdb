//! The lock-hold invariant in CI (ADR 0019; Phase 10 spec, exit criterion 9; Phase 11 spec,
//! exit criterion 8): over a workload that exercises every bounded operation on a table larger
//! than 3 N rows, no hold outside the commit section reports more than N = 1 024 work items,
//! for every lock class but `Commit`, and every commit-section install of the synchronous
//! representations (handover tail, follower tail, tail seal, run-merge install, prune
//! install) handles at most N items, each exercised. No executor; one phase commits from a
//! second thread so handovers and swaps meet concurrent commits (ADR 0011: real threads in
//! tests).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, RowId, TableDefInput, TableId, Value};
use nexdb_log::SimVfs;
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, LockClass, LockStatsSnapshot, Step, TestHooks};

const N: usize = nexdb_txn::locks::WORK_BOUND;
const ROWS: i64 = 3 * N as i64 + 17;
const T: TableId = TableId::ZERO;

fn items() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![col("k"), col("cat"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, round: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64((k + round) % 5),
        Value::Int64(round),
    ])
}

fn maintain(e: &Engine) {
    while e.maintain() == Step::Progress {}
}

/// Every read path at the transaction's snapshot.
fn read_everything(tx: &nexdb_txn::Txn<'_>) {
    let p = nexdb_core::ProjectionId::ZERO;
    let i = nexdb_core::IndexId::ZERO;
    assert!(!tx.scan(T).unwrap().is_empty());
    let all = nexdb_core::KeyRange::all();
    tx.scan_range(T, &all).unwrap();
    tx.get_by_pk(T, &[Value::Int64(5)]).unwrap();
    tx.scan_projection(p, None).unwrap();
    tx.scan_projected(p, None).unwrap();
    tx.index_lookup(i, &Value::Int64(1)).unwrap();
    tx.facet_counts(i).unwrap();
}

/// The `SyncStats` maxima of commit-section installs (Phase 11 spec, "Lock-hold invariant").
#[derive(Debug, Default, Clone, Copy)]
struct Installs {
    attach_records: u64,
    follower_tail: u64,
    seal: u64,
    run_install: u64,
    prune_codes: u64,
    prune_containers: u64,
    /// Forced (more than N) registrations and attaches (code review of items 6 and 7,
    /// finding 2): expected 0 at this pace.
    forced: u64,
}

impl Installs {
    fn of(e: &Engine) -> Self {
        let s = e.sync_stats();
        let l = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
        Self {
            attach_records: l(&s.max_attach_records),
            follower_tail: l(&s.max_follower_tail),
            seal: l(&s.max_seal),
            run_install: l(&s.max_run_install),
            prune_codes: l(&s.max_prune_install),
            prune_containers: l(&s.max_prune_containers),
            forced: l(&s.forced_registrations) + l(&s.forced_attaches),
        }
    }

    fn max(self, o: Self) -> Self {
        Self {
            attach_records: self.attach_records.max(o.attach_records),
            follower_tail: self.follower_tail.max(o.follower_tail),
            seal: self.seal.max(o.seal),
            run_install: self.run_install.max(o.run_install),
            prune_codes: self.prune_codes.max(o.prune_codes),
            prune_containers: self.prune_containers.max(o.prune_containers),
            forced: self.forced + o.forced,
        }
    }

    /// Every maximum is in `1..=bound` (containers: `1..=64`) and nothing was forced.
    fn assert_bounded(&self, bound: u64) {
        for (name, v) in [
            ("attach records", self.attach_records),
            ("follower tail", self.follower_tail),
            ("seal", self.seal),
            ("run-merge install", self.run_install),
            ("prune install codes", self.prune_codes),
        ] {
            assert!((1..=bound).contains(&v), "{name}: {v} (bound {bound})");
        }
        assert!(
            (1..=64).contains(&self.prune_containers),
            "prune install containers: {}",
            self.prune_containers
        );
        assert_eq!(self.forced, 0, "forced registrations or attaches");
    }
}

/// Runs maintenance steps until `done` holds (at most 10 000 steps).
fn maintain_until(e: &Engine, mut done: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if done() {
            return;
        }
        e.maintain();
    }
    panic!("maintenance did not get there");
}

/// While a second thread commits single-row updates: index rebuilds (handover attach with a
/// tail), compactions and forced rewrites (follower registrations with a tail), and GC, until
/// both tails were nonempty at least once.
fn under_commits(e: &Engine, ids: &[RowId]) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut round = 10;
            while !stop.load(Relaxed) {
                for (k, id) in ids
                    .iter()
                    .enumerate()
                    .step_by(7)
                    .filter(|(k, _)| k % 3 != 0)
                {
                    if stop.load(Relaxed) {
                        break;
                    }
                    let mut tx = e.begin();
                    // Phase 22: every other write is a patch (one read of the row).
                    if round % 2 == 0 {
                        tx.update(T, *id, row(k as i64, round)).unwrap();
                    } else {
                        let slot = ColumnId::new(1);
                        tx.update_columns(
                            T,
                            *id,
                            &[(slot, row(k as i64, round).values()[1].clone())],
                        )
                        .unwrap();
                    }
                    tx.commit().unwrap();
                }
                round += 1;
            }
        });
        let p = nexdb_core::ProjectionId::ZERO;
        let i = nexdb_core::IndexId::ZERO;
        let attached = |e: &Engine| e.index_lifecycle(i) == Some(nexdb_txn::Lifecycle::Attached);
        for _ in 0..200 {
            let s = Installs::of(e);
            if s.attach_records > 0 && s.follower_tail > 0 {
                break;
            }
            e.rebuild_index(i);
            maintain_until(e, || attached(e));
            let before = e.projection_stats().compactions.load(Relaxed);
            e.compact(p);
            maintain_until(e, || {
                e.projection_stats().compactions.load(Relaxed) > before
            });
            e.gc();
            assert!(e.rewrite_projection(p), "a forced rewrite installs");
        }
        stop.store(true, Relaxed);
    });
    let s = Installs::of(e);
    assert!(s.attach_records > 0 && s.follower_tail > 0, "{s:?}");
}

/// The workload of the spec's CI assertion; returns the lock statistics and the
/// commit-section install maxima.
fn workload(work_batch: usize) -> (BTreeMap<LockClass, LockStatsSnapshot>, Installs) {
    let vfs = SimVfs::new(9);
    let config = EngineConfig {
        lock_stats: true,
        test: TestHooks {
            work_batch,
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    let validator = ShadowValidator::attach(&e).unwrap();
    e.create_table(items()).unwrap();
    // An idle table: written by the first checkpoint, carried forward by the second
    // (Phase 13a: carried and dirty tables in one checkpoint).
    let (idle, _) = e
        .create_table(TableDefInput {
            name: "idle".to_owned(),
            ..items()
        })
        .unwrap();
    let mut tx = e.begin();
    for k in 0..10 {
        tx.insert(idle, row(k, 0)).unwrap();
    }
    tx.commit().unwrap();
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..ROWS)
        .map(|k| tx.insert(T, row(k, 0)).unwrap())
        .collect();
    tx.commit().unwrap();
    e.create_projection(
        "p",
        T,
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
    )
    .unwrap();
    e.create_index("i", T, ColumnId::new(1)).unwrap();
    maintain(&e); // builds (chunked reads at a pin)
    let old = e.begin_read_only();
    // Two update rounds over every row (one row per commit for the second, so the
    // projection and index pumps see many records), and deletes of a third.
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate() {
        tx.update(T, *id, row(k as i64, 1)).unwrap();
    }
    tx.commit().unwrap();
    for (k, id) in ids.iter().enumerate() {
        let mut tx = e.begin();
        tx.update(T, *id, row(k as i64, 2)).unwrap();
        tx.commit().unwrap();
    }
    let middle = e.begin_read_only();
    let mut tx = e.begin();
    for id in ids.iter().step_by(3) {
        tx.delete(T, *id).unwrap();
    }
    tx.commit().unwrap();
    maintain(&e); // pumps
    // Read-only and read-write reads on every path, at old and new snapshots.
    read_everything(&middle);
    read_everything(&e.begin_read_only());
    read_everything(&e.begin());
    // GC with pins held, then released: multi-batch passes of authority, delta and index.
    e.gc();
    drop(old);
    e.gc();
    read_everything(&middle);
    drop(middle);
    e.gc();
    // A compaction (one task step), more GC.
    e.compact(nexdb_core::ProjectionId::ZERO);
    maintain(&e);
    e.gc();
    read_everything(&e.begin_read_only());
    // Handovers, swaps and rewrites under concurrent commits (tails), then a final GC.
    under_commits(&e, &ids);
    maintain(&e);
    e.gc();
    read_everything(&e.begin_read_only());
    e.checkpoint().unwrap();
    // Phase 14 exit criterion 8 (CI part): the capture decided the attached projection and
    // index in the commit section, one step per table and representation (the count of
    // decisions; that a step's cost does not depend on the data is checked by allocation
    // counts in `nexdb-bench/tests/capture_bound.rs`, code review of item 5a, L1), with no
    // row work (`Commit` holds report none:
    // `checkpoint_rows_are_read_outside_the_commit_section`), and their files were written
    // outside it (`checkpoint.rs`: the test hook commits before each file write). Both are
    // persisted (written by this checkpoint or, with tiny LSM settings, by an earlier helper
    // or task checkpoint and kept since).
    assert_eq!(
        e.checkpoint_capture_steps(),
        2 + 2,
        "two tables, two representations"
    );
    let m = e.current_manifest();
    assert!(
        m.derived.values().all(|d| d.persisted().is_some()),
        "both persisted: {:?}",
        m.derived
    );
    drop(validator);
    let mut stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
    let mut installs = Installs::of(&e);
    drop(e);
    // Reopen and a second checkpoint.
    let e = Engine::open(Arc::new(vfs), config).unwrap();
    maintain(&e);
    read_everything(&e.begin_read_only());
    let mut tx = e.begin();
    tx.update(T, ids[1], row(1, 3)).unwrap();
    tx.commit().unwrap();
    let carried = e.current_manifest().tables[&idle].clone();
    e.checkpoint().unwrap();
    let after = e.current_manifest();
    assert_eq!(
        after.tables[&idle].files().collect::<Vec<_>>(),
        carried.files().collect::<Vec<_>>(),
        "the idle table is carried forward"
    );
    for (class, s) in e.lock_stats() {
        let entry = stats.entry(class).or_default();
        entry.max_work = entry.max_work.max(s.max_work);
        entry.count += s.count;
    }
    installs = installs.max(Installs::of(&e));
    (stats, installs)
}

/// Exit criterion 9 (ADR 0019): at most N items per hold for every class but `Commit`; the
/// authority's batches were full (the test exercises the bound).
#[test]
fn every_hold_outside_the_commit_section_is_bounded() {
    let (stats, installs) = workload(N);
    eprintln!("{installs:?}");
    installs.assert_bounded(N as u64);
    for (class, s) in &stats {
        eprintln!("{class:?}: holds {}, max work {}", s.count, s.max_work);
        if *class != LockClass::Commit {
            assert!(
                s.max_work <= N as u64,
                "{class:?}: {} items in one hold",
                s.max_work
            );
        }
    }
    // Non-vacuity: the bounded operations of these classes ran with full batches (review of
    // items 6b–10, finding 6). `Catalog` reports 0 (asserted below): its holds are root-cell
    // loads and swaps. `Registry` work comes only from exclusions and revocations, which this workload
    // does not trigger: `registry_exclusions_report_full_batches` covers it. `Projection`
    // and `Index` report 0 since Phase 11 (items 6 and 7): their holds are root-cell clones
    // and swaps (O(1)); their commit-section installs are the `Installs` asserted above and
    // in `hot_row_index_prune_is_bounded`.
    for class in [LockClass::Authority, LockClass::Subscription] {
        assert!(
            stats[&class].max_work >= N as u64,
            "{class:?}: full batches expected, max work {}",
            stats[&class].max_work
        );
    }
    // Phase 20 (ADR 0023 decision 8): the durability leader's state is a leaf class with O(1)
    // holds (the sync point cell and the in-progress flag; the sync runs with no lock held):
    // listed, taken by every commit, and reporting no work.
    let durability = &stats[&LockClass::Durability];
    assert!(durability.count > 0, "the leader state was taken");
    assert_eq!(durability.max_work, 0);
    // Phase 21 (exit 4): the catalog root cell replaces the store lock; loaded by every
    // transaction and engine accessor, it reports no work.
    let catalog = &stats[&LockClass::Catalog];
    assert!(catalog.count > 0, "the catalog cell was loaded");
    assert_eq!(catalog.max_work, 0);
    assert_eq!(
        LockClass::ALL.len(),
        9,
        "the ADR 0019 class list (Store replaced by Catalog in Phase 21)"
    );
}

/// With `work_batch = 7` every bounded operation of the authority, the projection and the
/// index uses batches of at most 7 items, and every commit-section install handles at most 7.
#[test]
fn a_lower_work_batch_bounds_every_batch() {
    let (stats, installs) = workload(7);
    eprintln!("{installs:?}");
    installs.assert_bounded(7);
    for class in [
        LockClass::Authority,
        LockClass::Projection,
        LockClass::Index,
    ] {
        assert!(
            stats[&class].max_work <= 7,
            "{class:?}: {} items in one hold",
            stats[&class].max_work
        );
    }
}

/// Phase 11 exit criterion 8 (index prune installs): one row updated through 50 000 distinct
/// indexed values under an old pin (every value also held by another row of the same 2^16
/// chunk), then the pin released and GC run: every prune install handles at most N codes and
/// copies at most `PRUNE_INSTALL_CONTAINERS` (64) containers, so the row is pruned across about
/// 50 000 / 64 installs, and it leaves D at the end.
#[test]
fn hot_row_index_prune_is_bounded() {
    const VALUES: i64 = 50_000;
    let e = Engine::create(Arc::new(SimVfs::new(5)), EngineConfig::default()).unwrap();
    e.create_table(items()).unwrap();
    for chunk in 0..VALUES / 5_000 {
        let mut tx = e.begin();
        for v in chunk * 5_000..(chunk + 1) * 5_000 {
            tx.insert(
                T,
                Row::new(vec![
                    Value::Int64(v + 1),
                    Value::Int64(v + 1),
                    Value::Int64(0),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let mut tx = e.begin();
    let hot = tx.insert(T, row(0, 0)).unwrap();
    tx.commit().unwrap();
    e.create_index("i", T, ColumnId::new(1)).unwrap();
    maintain(&e);
    let pin = e.begin_read_only();
    for v in 1..=VALUES {
        let mut tx = e.begin();
        tx.update(
            T,
            hot,
            Row::new(vec![Value::Int64(0), Value::Int64(v), Value::Int64(0)]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    drop(pin);
    e.gc();
    let relaxed = std::sync::atomic::Ordering::Relaxed;
    let st = e.sync_stats();
    let (installs, codes, containers) = (
        st.prune_installs.load(relaxed),
        st.max_prune_install.load(relaxed),
        st.max_prune_containers.load(relaxed),
    );
    eprintln!("prune installs {installs}, max codes {codes}, max containers {containers}");
    assert!(
        (1..=N as u64).contains(&codes),
        "codes per install: {codes}"
    );
    assert!(
        (1..=64).contains(&containers),
        "containers per install: {containers}"
    );
    assert!(installs >= VALUES as u64 / 64, "installs: {installs}");
    let i = nexdb_core::IndexId::ZERO;
    let rechecked = e
        .index_stats()
        .rechecked
        .load(std::sync::atomic::Ordering::Relaxed);
    let tx = e.begin_read_only();
    assert_eq!(tx.index_lookup(i, &Value::Int64(VALUES)).unwrap().len(), 2);
    assert_eq!(tx.index_lookup(i, &Value::Int64(1)).unwrap().len(), 1);
    assert_eq!(
        e.index_stats()
            .rechecked
            .load(std::sync::atomic::Ordering::Relaxed),
        rechecked,
        "the hot row left D"
    );
}

/// Non-vacuity of the `Registry` class: GC excluding more than N expired read-write pins does
/// so in registry holds of exactly N (ADR 0019), with the clock seam.
#[test]
fn registry_exclusions_report_full_batches() {
    let clock = nexdb_txn::SimClock::new();
    let config = EngineConfig {
        lock_stats: true,
        clock: clock.clone(),
        pin_policy: nexdb_txn::PinPolicy {
            read_write_limit: std::time::Duration::from_secs(1),
            ..nexdb_txn::PinPolicy::default()
        },
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(3)), config).unwrap();
    e.create_table(items()).unwrap();
    let txns: Vec<_> = (0..N + 5).map(|_| e.begin()).collect();
    clock.advance(std::time::Duration::from_secs(2));
    e.gc();
    let stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
    assert_eq!(stats[&LockClass::Registry].max_work, N as u64);
    assert_eq!(e.retention().expirations, (N + 5) as u64);
    drop(txns);
}

/// Code review of Phase 13b item 8 (M1, M2): `Txn::scan_chunk` with a `max` above the engine's
/// `work_batch` walks at most `work_batch` chains under one `Authority` hold on the reference
/// authority (ADR 0019), so a chunk may stop early with `resume_after` set; the chunks still
/// cover the table. `max == 0` is refused (its `resume_after` would read as the end of the
/// table).
#[test]
fn scan_chunk_is_clamped_to_the_work_batch() {
    for work_batch in [N, 7] {
        let config = EngineConfig {
            lock_stats: true,
            row_storage: nexdb_txn::RowStorage::Reference,
            test: TestHooks {
                work_batch,
                ..TestHooks::default()
            },
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(4)), config).unwrap();
        e.create_table(items()).unwrap();
        let mut tx = e.begin();
        for k in 0..ROWS {
            tx.insert(T, row(k, 0)).unwrap();
        }
        tx.commit().unwrap();
        e.reset_maxima();
        let tx = e.begin_read_only();
        let first = tx.scan_chunk(T, None, 10 * N).unwrap();
        assert_eq!(first.rows.len(), work_batch, "clamped to the work batch");
        assert!(first.resume_after.is_some(), "not the end of the table");
        let (mut rows, mut after) = (first.rows.len(), first.resume_after);
        while let Some(id) = after {
            let chunk = tx.scan_chunk(T, Some(id), usize::MAX).unwrap();
            assert!(chunk.rows.len() <= work_batch);
            rows += chunk.rows.len();
            after = chunk.resume_after;
        }
        assert_eq!(rows, ROWS as usize);
        let stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
        assert_eq!(
            stats[&LockClass::Authority].max_work,
            work_batch as u64,
            "one hold walks at most work_batch chains"
        );
        assert!(matches!(
            tx.scan_chunk(T, None, 0),
            Err(nexdb_core::Error::Unsupported { .. })
        ));
    }
}

/// Phase 21 item 5 (work bound for the new reads): on reference storage with `work_batch = 7`,
/// a `get_many` of 5 000 ids, a key-range read and a projected, filtered `RowId` scan each walk
/// at most 7 items per hold of the table's lock, and return the exact rows.
#[test]
fn multi_get_and_cursors_are_bounded() {
    let config = EngineConfig {
        lock_stats: true,
        row_storage: nexdb_txn::RowStorage::Reference,
        test: TestHooks {
            work_batch: 7,
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(4)), config).unwrap();
    e.create_table(items()).unwrap();
    let mut ids = Vec::new();
    let mut tx = e.begin();
    for k in 0..5_000 {
        ids.push(tx.insert(T, row(k, 0)).unwrap());
    }
    tx.commit().unwrap();
    e.reset_maxima();
    let tx = e.begin_read_only();
    assert_eq!(tx.get_many(T, &ids).unwrap().len(), 5_000);
    let batch = tx
        .get_many_columns(T, &ids, &[nexdb_core::ColumnId::ZERO])
        .unwrap();
    assert_eq!(batch.row_ids, ids);
    let range = nexdb_model::history::value_range(
        &tx.table_def(T).unwrap(),
        std::ops::Bound::Included(nexdb_core::Value::Int64(100)),
        std::ops::Bound::Excluded(nexdb_core::Value::Int64(200)),
    );
    assert_eq!(tx.scan_range(T, &range).unwrap().len(), 100);
    assert_eq!(tx.scan(T).unwrap().len(), 5_000);
    let stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
    assert_eq!(
        stats[&LockClass::Authority].max_work,
        7,
        "one hold walks at most work_batch ids, keys or chains"
    );
}

/// Phase 13b exit criterion 6 (item 6): with LSM tables (tiny memtables, so freezes, flushes,
/// memtable run merges and compactions run constantly, help included), checkpoints and a
/// reopen, every hold outside the commit section reports at most N items for every class but
/// `Commit`, and the `Lsm` class (the `install` mutex) records holds within the bound.
#[test]
fn lsm_holds_are_bounded() {
    lsm_holds_bounded_with(true, nexdb_txn::RowStorage::Lsm);
}

/// Phase 15 exit criterion 6: the same with a column-primary table (column blocks of at most 16
/// entries), columnar scans included.
#[test]
fn column_table_holds_are_bounded() {
    lsm_holds_bounded_with(true, nexdb_txn::RowStorage::Column);
}

/// Agent code review of item 6 (finding 5): the same with the block cache disabled, so every
/// block read reaches the `Vfs` and `CheckedVfs` would flag any read inside the commit
/// section.
#[test]
fn lsm_holds_are_bounded_without_the_block_cache() {
    lsm_holds_bounded_with(false, nexdb_txn::RowStorage::Lsm);
}

fn lsm_holds_bounded_with(block_cache: bool, storage: nexdb_txn::RowStorage) {
    use nexdb_txn::LsmConfig;
    let config = EngineConfig {
        lock_stats: true,
        row_storage: storage,
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 512,
            run_target_bytes: 8 << 10,
            level_base_bytes: 16 << 10,
            l0_trigger: 2,
            memtable_bytes: Some(16 << 10),
            block_cache,
            group_entries: [16, 16],
            group_bytes: [512, 512],
            ..LsmConfig::default()
        },
        ..EngineConfig::default()
    };
    let vfs = SimVfs::new(9);
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    e.create_table(items()).unwrap();
    let mut ids = Vec::new();
    for chunk in 0..ROWS / 100 + 1 {
        let mut tx = e.begin();
        for k in chunk * 100..((chunk + 1) * 100).min(ROWS) {
            ids.push(tx.insert(T, row(k, 0)).unwrap());
        }
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();
    for round in 1..4 {
        for (c, batch) in ids.chunks(200).enumerate() {
            let mut tx = e.begin();
            for (i, id) in batch.iter().enumerate() {
                let k = i64::try_from(c * 200 + i).unwrap();
                tx.update(T, *id, row(k, round)).unwrap();
            }
            tx.commit().unwrap();
        }
        e.maintain_storage();
        e.gc();
        e.checkpoint().unwrap();
    }
    read_everything_lsm(&e);
    assert_lsm_bounded(&e, true);
    drop(e);
    let e = Engine::open(Arc::new(vfs), config).unwrap();
    read_everything_lsm(&e);
    e.maintain_storage();
    assert_lsm_bounded(&e, false);
}

fn assert_lsm_bounded(e: &Engine, worked: bool) {
    let stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
    for (class, s) in &stats {
        eprintln!("{class:?}: holds {}, max work {}", s.count, s.max_work);
        if *class != LockClass::Commit {
            assert!(s.max_work <= N as u64, "{class:?}: {} items", s.max_work);
        }
    }
    assert!(
        stats[&LockClass::Lsm].count > 0,
        "the install mutex was taken"
    );
    if worked {
        let l = e.lsm_stats();
        assert!(l.flushes > 0 && l.compactions > 0 && l.stalls > 0, "{l:?}");
    }
    assert_eq!(e.lsm_stats().section_io, 0);
}

fn read_everything_lsm(e: &Engine) {
    let tx = e.begin_read_only();
    assert_eq!(tx.scan(T).unwrap().len(), ROWS as usize);
    let all = nexdb_core::KeyRange::all();
    assert_eq!(tx.scan_range(T, &all).unwrap().len(), ROWS as usize);
    assert!(tx.get_by_pk(T, &[Value::Int64(5)]).unwrap().is_some());
    // Phase 15: a columnar scan (the column merge on column tables, chunks on others).
    let columns = tx
        .scan_table_columns(T, &[nexdb_core::ColumnId::ZERO], None)
        .unwrap();
    assert_eq!(columns.len(), ROWS as usize);
}

/// Phase 16 exit criterion 7: DDL between commits of an LSM and a column table (`ADD COLUMN`
/// freezing a non-empty memtable into a new generation, `DROP COLUMN`, a rename), with
/// flushes, compactions, checkpoints and a reopen: every hold but `Commit` stays within N.
#[test]
fn ddl_holds_are_bounded() {
    use nexdb_txn::{LsmConfig, RowStorage};
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let config = EngineConfig {
            lock_stats: true,
            row_storage: storage,
            lsm: LsmConfig {
                memory_budget: 1 << 20,
                block_bytes: 512,
                run_target_bytes: 8 << 10,
                level_base_bytes: 16 << 10,
                l0_trigger: 2,
                memtable_bytes: Some(16 << 10),
                group_entries: [16, 16],
                group_bytes: [512, 512],
                ..LsmConfig::default()
            },
            ..EngineConfig::default()
        };
        let vfs = SimVfs::new(10);
        let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
        e.create_table(items()).unwrap();
        let mut ids = Vec::new();
        for chunk in 0..ROWS / 100 + 1 {
            let mut tx = e.begin();
            for k in chunk * 100..((chunk + 1) * 100).min(ROWS) {
                ids.push(tx.insert(T, row(k, 0)).unwrap());
            }
            tx.commit().unwrap();
        }
        e.add_column(
            T,
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Int64,
                nullable: true,
            },
            Value::Int64(1),
        )
        .unwrap();
        e.rename_column(T, ColumnId::new(1), "category").unwrap();
        for (c, batch) in ids.chunks(200).enumerate() {
            let mut tx = e.begin();
            for (i, id) in batch.iter().enumerate() {
                let k = i64::try_from(c * 200 + i).unwrap();
                let mut values = row(k, 1).values().to_vec();
                values.push(Value::Int64(k));
                tx.update(T, *id, Row::new(values)).unwrap();
            }
            tx.commit().unwrap();
        }
        e.maintain_storage();
        e.drop_column(T, ColumnId::new(2)).unwrap();
        e.checkpoint().unwrap();
        e.maintain_storage();
        e.gc();
        e.checkpoint().unwrap();
        assert_eq!(e.begin_read_only().scan(T).unwrap().len(), ROWS as usize);
        assert_lsm_bounded(&e, true);
        drop(e);
        let e = Engine::open(Arc::new(vfs), config).unwrap();
        assert_eq!(e.begin_read_only().scan(T).unwrap().len(), ROWS as usize);
        e.maintain_storage();
        assert_lsm_bounded(&e, false);
    }
}

/// Phase 22 (test plan, "Work bound"): `update_columns` reads its row once — one hold of the
/// table's lock walking one item — however many slots it changes, and a second call on the
/// same row reads the transaction's own write (no hold); on all three storages, an LSM read
/// counted as its one root load (code review
/// of items 8c and 8d, L5).
#[test]
fn update_columns_reads_once_per_call() {
    for storage in [
        nexdb_txn::RowStorage::Reference,
        nexdb_txn::RowStorage::Lsm,
        nexdb_txn::RowStorage::Column,
    ] {
        let config = EngineConfig {
            lock_stats: true,
            row_storage: storage,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(5)), config).unwrap();
        e.create_table(items()).unwrap();
        let mut tx = e.begin();
        let ids: Vec<RowId> = (0..100).map(|k| tx.insert(T, row(k, 0)).unwrap()).collect();
        tx.commit().unwrap();
        // A reference read holds the authority's lock; an LSM (or column-primary) read loads
        // the root once (the `Lsm` class, no work).
        let class = if storage == nexdb_txn::RowStorage::Reference {
            LockClass::Authority
        } else {
            LockClass::Lsm
        };
        let authority = |e: &Engine| {
            let stats: BTreeMap<LockClass, LockStatsSnapshot> =
                e.lock_stats().into_iter().collect();
            stats[&class].clone()
        };
        let mut tx = e.begin();
        e.reset_maxima();
        let before = authority(&e).count;
        let changes = [
            (ColumnId::new(1), Value::Int64(3)),
            (ColumnId::new(2), Value::Int64(4)),
        ];
        tx.update_columns(T, ids[50], &changes).unwrap();
        let after = authority(&e);
        assert_eq!(after.count - before, 1, "{storage:?}: one read of the row");
        if storage == nexdb_txn::RowStorage::Reference {
            assert_eq!(after.max_work, 1, "of one item");
        }
        tx.update_columns(T, ids[50], &changes[..1]).unwrap();
        assert_eq!(
            authority(&e).count,
            after.count,
            "{storage:?}: the own write is read without a hold"
        );
        tx.commit().unwrap();
    }
}
