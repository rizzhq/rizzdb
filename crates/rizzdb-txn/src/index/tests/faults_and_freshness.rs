use super::*;

/// A panic in a prune install (after it removed a bit from its private root) disconnects
/// the index like a failed apply: the engine is not poisoned, the index has an empty root
/// and its task rebuilds it exactly.
/// An authority read error in the keep-set capture ends the prune pass
/// (`prune_read_errors`): nothing is installed, the index stays attached and exact, the
/// engine is not poisoned, GC runs; the next pass after the fault prunes as usual.
#[test]
fn a_read_error_ends_an_index_prune_pass() {
    let faults = crate::testing::ReadFaults::new("t");
    let e = engine_with(EngineConfig {
        stream_capacity: 8,
        test: crate::TestHooks {
            read_faults: Some(faults.clone()),
            ..crate::TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    put(&e, 1, 0);
    attach(&e);
    put(&e, 1, 1); // dirty: bits 0 and 1
    put(&e, 2, 2);
    let dirty = e.index_dirty_len(I).unwrap();
    assert!(dirty >= 1);
    faults.fail_reads(true);
    prune_pass(&e, e.visible_ts(), || {});
    assert_eq!(e.reps.index_stats.prune_read_errors.load(StdRelaxed), 1);
    assert_eq!(e.index_dirty_len(I), Some(dirty), "nothing installed");
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
    e.gc();
    assert!(!e.poisoned());
    faults.fail_reads(false);
    check_superset(&e, e.visible_ts());
    prune_pass(&e, e.visible_ts(), || {});
    assert_eq!(e.index_dirty_len(I), Some(0), "settled rows left D");
    check_superset(&e, e.visible_ts());
    check_writer(&e);
}

#[test]
fn a_panic_in_a_prune_install_disconnects_the_index() {
    quiet_injected_panics();
    let e = engine(1_024);
    put(&e, 1, 0);
    attach(&e);
    put(&e, 1, 1); // dirty: bits 0 and 1
    with_writer(&e, |w| w.set_install_panic(true));
    e.gc();
    assert!(!e.poisoned());
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
    assert!(matches!(&*shared(&e).rep.root.load(&e.locks), Root::Empty));
    assert_eq!(e.reps.sync_stats.disconnects.load(StdRelaxed), 1);
    // Review of item 2, finding 2: the step retired the writer, so the next commit applies to
    // no writer of the index and its root stays empty.
    assert!(
        e.commit_section()
            .unwrap()
            .sync
            .get(RepId::Index(I))
            .is_none(),
        "the disconnected writer left the synchronous set"
    );
    put(&e, 2, 2); // commits keep working
    assert!(matches!(&*shared(&e).rep.root.load(&e.locks), Root::Empty));
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
    assert_eq!(e.maintain(), crate::Step::Progress); // schedules the rebuild
    while shared(&e).rep.lifecycle() != Lifecycle::Attached {
        std::thread::yield_now(); // the 10 ms backoff on the system clock
        e.maintain();
    }
    check_superset(&e, e.visible_ts());
    check_writer(&e);
}

/// Panic injection on an index: a panic injected after the first path copy of an
/// index apply leaves the commit durable and visible, the engine not poisoned, the authority
/// exact; the index is `Disconnected` with an empty root (its old root freed once the last
/// reader drops it), forced queries wait `reattach_wait` (`SimClock`) and then return
/// `NotCovered`, the scan path answers; it is rebuilt after the backoff and answers exactly.
#[test]
#[allow(clippy::disallowed_methods)] // ADR-0011: a real thread blocks in the forced wait
fn panic_injection_disconnects_and_rebuilds_the_index() {
    quiet_injected_panics();
    let clock = crate::SimClock::new();
    let e = engine_with(EngineConfig {
        clock: clock.clone(),
        test: crate::TestHooks {
            inject_rep_panic: Some((RepId::Index(I), Timestamp::new(6))),
            ..crate::TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    put(&e, 1, 0);
    put(&e, 2, 1);
    attach(&e);
    let before = put(&e, 3, 1);
    let reader = shared(&e).rep.covered(&e.locks, before).unwrap();
    let old = std::sync::Arc::downgrade(reader.arc());
    let ts = {
        let mut tx = e.begin();
        for k in [4, 5] {
            tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(2)]))
                .unwrap();
        }
        tx.commit().unwrap().unwrap()
    };
    assert_eq!(ts, Timestamp::new(6), "the hooked commit");
    assert!(!e.poisoned());
    assert_eq!(e.visible_ts(), ts);
    assert_eq!(
        e.begin().scan(T).unwrap().len(),
        5,
        "the authority is exact"
    );
    let s = shared(&e);
    assert_eq!(s.rep.lifecycle(), Lifecycle::Disconnected);
    assert_eq!(
        s.rep.applied(),
        before,
        "coverage never includes the failed commit"
    );
    assert!(matches!(&*s.rep.root.load(&e.locks), Root::Empty));
    assert!(
        reader
            .position(0)
            .bitmaps
            .get(&Value::Int64(1))
            .unwrap()
            .contains(2)
    );
    assert!(old.upgrade().is_some(), "a reader finishes on its root");
    drop(reader);
    assert!(
        old.upgrade().is_none(),
        "the old root is freed with its last reader"
    );
    // A forced query waits for the re-attach until `reattach_wait` passes on the clock.
    let forced = std::thread::scope(|scope| {
        let query = scope.spawn(|| e.begin_read_only().index_lookup(I, &Value::Int64(2)));
        while !query.is_finished() {
            clock.advance(std::time::Duration::from_millis(50));
            s.rep.notify();
            std::thread::yield_now();
        }
        query.join().unwrap()
    });
    assert!(matches!(
        forced,
        Err(Error::NotCovered { coverage: None, .. })
    ));
    // The automatic planner's variants do not wait (the clock is not advanced here: a
    // wait would never end; code review of items 6 and 7, finding 5).
    let tx = e.begin_read_only();
    assert!(matches!(
        tx.try_index_lookup(I, &Value::Int64(2)),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    // The scan's no-wait path (the deleted `Txn::try_index_scan` had no production caller;
    // review of items 4-6).
    assert!(matches!(
        tx.index_scan_unguarded(I, &Value::Int64(2), &[ColumnId::ZERO], false),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    assert_eq!(tx.lookup_by_scan(I, &Value::Int64(2)).unwrap().len(), 2);
    drop(tx);
    // The task schedules the rebuild after the backoff (10 ms), then rebuilds.
    assert_eq!(e.maintain(), crate::Step::Progress);
    assert_eq!(s.rep.lifecycle(), Lifecycle::Registered);
    // `maintain()` also steps LSM storage, which may have work of its own:
    // settle it first.
    e.maintain_storage();
    assert_eq!(e.maintain(), crate::Step::Idle, "backing off");
    clock.advance(std::time::Duration::from_millis(10));
    attach(&e);
    let tx = e.begin_read_only();
    for v in 0..3 {
        let v = Value::Int64(v);
        assert_eq!(
            tx.index_lookup(I, &v).unwrap(),
            tx.lookup_by_scan(I, &v).unwrap()
        );
    }
    assert_eq!(tx.facet_counts(I).unwrap(), tx.facets_by_scan(I).unwrap());
    drop(tx);
    check_writer(&e);
    assert_eq!(e.reps.index_stats.builds.load(StdRelaxed), 2);
}

/// A reader holding an index root does not delay 10 000
/// commits and GC prunes (no lock is held while it reads); its root still answers its
/// snapshot, and the `Index` lock class records root-cell holds only (no work).
#[test]
fn slow_a_parked_reader_does_not_delay_commits_or_prunes() {
    let e = engine_with(EngineConfig {
        lock_stats: true,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    for k in 0..10 {
        put(&e, k, k % 3);
    }
    attach(&e);
    let pin = e.begin_read_only();
    let at = pin.snapshot().read_ts;
    let parked = shared(&e).rep.covered(&e.locks, at).unwrap();
    let expected: Vec<(Value, u64)> = parked
        .position(0)
        .bitmaps
        .iter()
        .map(|(v, b)| (v.clone(), b.len()))
        .collect();
    drop(pin);
    for i in 0..10_000 {
        put(&e, i % 10, i % 7);
        if i % 1_000 == 0 {
            e.gc();
        }
    }
    e.gc();
    assert!(
        e.reps.sync_stats.prune_installs.load(StdRelaxed) > 0,
        "prunes installed"
    );
    let now: Vec<(Value, u64)> = parked
        .position(0)
        .bitmaps
        .iter()
        .map(|(v, b)| (v.clone(), b.len()))
        .collect();
    assert_eq!(now, expected, "the parked root is immutable");
    drop(parked);
    let index = e
        .lock_stats()
        .into_iter()
        .find(|(c, _)| *c == LockClass::Index)
        .unwrap()
        .1;
    assert!(index.count > 10_000, "root-cell holds: {}", index.count);
    assert_eq!(index.max_work, 0, "root-cell holds report no work");
}

/// The global bit count (code review of item 4, L4): in an index with more values than
/// the per-row check walks ([`ROW_CHECK_VALUES`]), an extra bit of one row is caught when
/// any later row is touched.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "total bits")]
fn the_global_bit_count_catches_an_extra_bit_in_a_large_index() {
    let e = engine(64);
    attach(&e);
    let values = i64::try_from(ROW_CHECK_VALUES).unwrap() + 44;
    for key in 0..values {
        put(&e, key, key);
    }
    let ts = put(&e, 1, 1_000);
    with_writer(&e, |w| {
        assert!(w.root().positions[0].bitmaps.len() > ROW_CHECK_VALUES);
        assert_eq!(w.positions()[0].bits(), w.positions()[0].expected_bits());
        // Row 0 (clean, value 0) gains a bit for value 5 behind the writer's back, counted.
        w.insert_stray_bit(0, &Value::Int64(5), 0, true);
        // Touching row 1 (its row check alone cannot see row 0) trips the global count.
        let m = RowMutation {
            table: T,
            row_id: RowId::new(1),
            op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::Int64(7)])),
        };
        w.apply_mutation(ts.next(), &m, put_row(&m));
    });
}

/// Verifies that the crash loop's freshness check can fail. An index attached by a build
/// over existing rows (D empty, as the check requires) equals a fresh build and passes; after
/// one bit of its root is flipped behind the writer's back (row 0, clean with value 0, gains
/// the bit of value 2), the check reports the position.
#[test]
fn the_freshness_check_reports_a_flipped_bit() {
    let e = engine(64);
    for key in 0..8 {
        put(&e, key, key % 3);
    }
    attach(&e);
    assert_eq!(e.check_bitmap_index_fresh(I), Ok(()));
    with_writer(&e, |w| w.insert_stray_bit(0, &Value::Int64(2), 0, false));
    let err = e.check_bitmap_index_fresh(I).unwrap_err();
    assert!(err.contains("index 0 position 0"), "{err}");
    assert!(err.contains("differs from a fresh build"), "{err}");
}

/// Review of 29c item 3, finding 3: `compare_with_fresh`'s counter branch. Row 0's bit of
/// value 0 is set already, so the stray insert changes no bitmap (the writer's image is
/// unchanged) and raises only the writer's bit count: the check reports the counts.
#[test]
fn the_freshness_check_reports_a_bit_count_that_differs() {
    let e = engine(64);
    for key in 0..8 {
        put(&e, key, key % 3);
    }
    attach(&e);
    assert_eq!(e.check_bitmap_index_fresh(I), Ok(()));
    let image = with_writer(&e, |w| w.image(8));
    let bits = with_writer(&e, |w| w.positions()[0].bits());
    with_writer(&e, |w| w.insert_stray_bit(0, &Value::Int64(0), 0, true));
    assert_eq!(with_writer(&e, |w| w.image(8)), image, "no bitmap changed");
    assert_eq!(with_writer(&e, |w| w.positions()[0].bits()), bits + 1);
    let err = e.check_bitmap_index_fresh(I).unwrap_err();
    assert!(err.contains("index 0 position 0"), "{err}");
    assert!(
        err.contains(&format!("(bits ({}, ", bits + 1)),
        "the writer's count: {err}"
    );
    assert!(
        err.contains(&format!("(bits ({bits}, ")),
        "the fresh build's count: {err}"
    );
}

/// Saturation test for bitmap index attach and prune installs. W = 16 unpaced writers commit
/// 100-row updates of `t` and one writer 300-row updates (more than `work_batch` = 64 entries per
/// commit), on the reference authority (with tiny LSM memtables the writers would mostly
/// wait in the write stall). Under that load an index on `t.k` and one on `u.g` attach
/// through the handover. Two churn writers then change `g` of 100 rows of `u` on every commit
/// while another 50 rows of `u` dirtied once before churn stay at a fixed `dirty_ts`, so GC's
/// prune install is guaranteed to become eligible once in-flight transactions roll past that
/// timestamp (without relying on scheduler preemption of the faster `u` writers), running under
/// full 19-writer saturation with committers yielding to the waiting install (maintenance
/// priority).
///
/// The progress bound counts real work rounds per phase, not wall-clock polls: at most 10 000
/// real handover attempts (`maintain_one` returning `Step::Progress`; `Step::Idle` polls during
/// `rebuild_backoff` after an attach overflow do not count) to each attach, and at most 10 000
/// `gc()` rounds to the first prune install, one round per newly visible commit. A 60-s wall
/// clock stays only as a hang guard.
#[test]
#[allow(clippy::disallowed_methods)] // ADR-0011: real threads and a hang guard in a test
fn slow_prune_installs_under_saturation() {
    const KEYS: i64 = 16 * 100 + 300;
    const ROUNDS: u32 = 10_000;
    const HANG: std::time::Duration = std::time::Duration::from_secs(60);
    let started = std::time::Instant::now();
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: crate::RowStorage::Reference,
            test: crate::TestHooks {
                work_batch: 64,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let int = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let table = |name: &str, value: &str| {
        e.create_table(TableDefInput {
            name: name.to_owned(),
            columns: vec![int("k"), int(value)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap()
        .0
    };
    let (t, u) = (table("t", "v"), table("u", "g"));
    let pair = |a: i64, b: i64| Row::new(vec![Value::Int64(a), Value::Int64(b)]);
    let mut tx = e.begin();
    for k in 0..KEYS {
        tx.insert(t, pair(k, 0)).unwrap();
    }
    // 100 rows churned continuously by two writers + 50 rows dirtied once before churn so
    // `select_batch` always has rows at `dirty_ts <= horizon` once in-flight transactions end.
    let u_ids: Vec<RowId> = (0..150)
        .map(|k| tx.insert(u, pair(k, 0)).unwrap())
        .collect();
    tx.commit().unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut writers: Vec<_> = (0..17i64)
        .map(|w| {
            let (inner, done) = (e.inner.clone(), done.clone());
            std::thread::spawn(move || {
                let keys = if w < 16 {
                    w * 100..(w + 1) * 100
                } else {
                    1_600..KEYS
                };
                let mut v = 0;
                while !done.load(StdRelaxed) {
                    let mut tx = inner.begin();
                    for k in keys.clone() {
                        if let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                            tx.update(t, id, pair(k, v)).unwrap();
                        }
                    }
                    let _ = tx.commit();
                    v += 1;
                }
            })
        })
        .collect();
    while e.visible_ts().get() < 200 {
        assert!(
            started.elapsed() < HANG,
            "hang guard: the writers did not start"
        );
        std::thread::yield_now();
    }
    let mut rounds = Vec::new();
    // Drive one target index until attached, counting only actual handover attempts
    // (`Step::Progress`). `Step::Idle` while waiting out `rebuild_backoff` after an attach
    // overflow does not consume the attempt budget and sleeps briefly instead of spinning a core.
    let mut attach_index = |what: &'static str, idx: rizzdb_core::IndexId| {
        let mut attempts = 0u32;
        loop {
            match e.inner.maintain_one(crate::RepId::Index(idx)) {
                crate::Step::Progress => {
                    if e.index_lifecycle(idx) == Some(Lifecycle::Attached) {
                        rounds.push((what, attempts));
                        return;
                    }
                    attempts += 1;
                    assert!(
                        attempts <= ROUNDS,
                        "{what}: no progress in {ROUNDS} handover attempts under saturation"
                    );
                }
                crate::Step::Idle => {
                    let lc = e.index_lifecycle(idx);
                    if lc == Some(Lifecycle::Attached) {
                        rounds.push((what, attempts));
                        return;
                    }
                    assert_ne!(
                        lc,
                        Some(Lifecycle::Failed),
                        "{what}: index entered Failed lifecycle"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                crate::Step::Done => {
                    panic!("{what}: maintain_one returned Done before attach");
                }
            }
            assert!(
                started.elapsed() < HANG,
                "hang guard: {what} after {attempts} handover attempts"
            );
        }
    };
    let (i, _) = e.create_index("i", t, ColumnId::ZERO).unwrap();
    attach_index("attach of i", i);
    let (iu, _) = e.create_index("iu", u, ColumnId::new(1)).unwrap();
    attach_index("attach of iu", iu);
    // Dirty all 150 rows of `u` once so `u_ids[100..150]` retain a fixed `dirty_ts` that
    // `horizon` is guaranteed to overtake regardless of how fast the two churn writers commit
    // relative to the 300-row `t` writer.
    let mut tx = e.begin();
    for id in &u_ids {
        tx.update_columns(u, *id, &[(ColumnId::new(1), Value::Int64(1))])
            .unwrap();
    }
    tx.commit().unwrap();
    let churn_ready = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for w in 0..2_usize {
        let (inner, done, churn_ready) = (e.inner.clone(), done.clone(), churn_ready.clone());
        let ids = u_ids[w * 50..(w + 1) * 50].to_vec();
        writers.push(std::thread::spawn(move || {
            let mut g = 0;
            let mut signaled = false;
            while !done.load(StdRelaxed) {
                g += 1;
                let mut tx = inner.begin();
                for id in &ids {
                    tx.update_columns(u, *id, &[(ColumnId::new(1), Value::Int64(g % 7))])
                        .unwrap();
                }
                if tx.commit().is_ok() && !signaled {
                    signaled = true;
                    churn_ready.fetch_add(1, StdRelaxed);
                }
            }
        }));
    }
    while churn_ready.load(StdRelaxed) < 2 {
        assert!(
            started.elapsed() < HANG,
            "hang guard: the churn writers did not start"
        );
        std::thread::yield_now();
    }
    let skipped = e.reps.index_stats.prune_rows_skipped.load(StdRelaxed);
    let installs = e.reps.sync_stats.prune_installs.load(StdRelaxed);
    {
        let mut n = 0u32;
        loop {
            // One round per newly visible commit: the count measures progress in the
            // writers' commits, not in how fast this thread can call `gc()`.
            let seen = e.visible_ts();
            e.gc();
            if e.reps.sync_stats.prune_installs.load(StdRelaxed) > installs {
                rounds.push(("first prune install", n));
                break;
            }
            n += 1;
            assert!(
                n <= ROUNDS,
                "first prune install: no progress in {ROUNDS} rounds under saturation"
            );
            assert!(
                started.elapsed() < HANG,
                "hang guard: first prune install after {n} rounds"
            );
            while e.visible_ts() == seen && started.elapsed() < HANG {
                std::thread::yield_now();
            }
        }
    }
    done.store(true, StdRelaxed);
    for w in writers {
        w.join().unwrap();
    }
    let st = &e.reps.sync_stats;
    let stat = |c: &std::sync::atomic::AtomicU64| c.load(StdRelaxed);
    eprintln!(
        "rounds {rounds:?}; attaches {}, attach retries {}, attach overflows {}, forced attaches \
         {} (max {} mutations), priority waits {}, prune installs {}, prune rows skipped under \
         the churn {}; {:?}",
        stat(&st.attaches),
        stat(&st.attach_retries),
        stat(&st.attach_overflows),
        stat(&st.forced_attaches),
        stat(&st.max_forced_attach_mutations),
        stat(&st.priority_waits),
        stat(&st.prune_installs),
        e.reps.index_stats.prune_rows_skipped.load(StdRelaxed) - skipped,
        started.elapsed(),
    );
    assert!(stat(&st.attaches) >= 2, "both indexes attached");
    assert_eq!(stat(&st.disconnects), 0);
    // A forced attach applies at most 4 N mutations under the commit section.
    assert!(stat(&st.max_forced_attach_mutations) <= 4 * 64);
    let tx = e.begin_read_only();
    for (index, value) in [(i, 7), (i, KEYS - 1), (iu, 3), (iu, 1), (iu, 0)] {
        assert_eq!(
            tx.index_lookup(index, &Value::Int64(value)).unwrap(),
            tx.lookup_by_scan(index, &Value::Int64(value)).unwrap(),
            "index {index:?} at {value}"
        );
    }
}

/// An ordered definition has no bitmap
/// positions, so bitmap-only code given one would build an index of no position; debug builds
/// refuse it loudly in `IndexShared::new`, `IndexShared::of` and
/// `IndexFileHeader::positions_of` (`IndexWriter::new` takes an `IndexShared`, so it checks
/// what these built).
#[test]
#[cfg(debug_assertions)]
fn bitmap_only_constructors_refuse_an_ordered_definition() {
    use rizzdb_core::{IndexDef, IndexId, IndexKind, TableDef, TableId};
    let def = IndexDef {
        id: IndexId::ZERO,
        name: "o".to_owned(),
        table: TableId::ZERO,
        kind: IndexKind::Ordered {
            columns: vec![ColumnId::ZERO],
            desc: vec![false],
            unique: false,
        },
    };
    let table = TableDef {
        id: TableId::ZERO,
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "k".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
        storage: rizzdb_core::TableStorage::default(),
        evolution: rizzdb_core::Evolution::default(),
        constraints: Default::default(),
    };
    let refused = |f: &dyn Fn()| {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_err();
        let message = panic.downcast_ref::<&str>().copied().unwrap_or_default();
        assert!(message.contains("a bitmap index"), "{message:?}");
    };
    refused(&|| drop(IndexShared::new(def.clone(), Vec::new())));
    refused(&|| drop(IndexShared::of(def.clone(), &table)));
    refused(&|| {
        drop(rizzdb_index::file::IndexFileHeader::positions_of(
            &def, &table,
        ))
    });
}
