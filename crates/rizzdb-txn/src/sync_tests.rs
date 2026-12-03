//! The engine tests of the synchronous framework and of the lifecycle handover (Phase 29c, I3:
//! they need an `Engine`, so they stay in `rizzdb-txn` when the framework moves to
//! `rizzdb-index`; formerly the `tests` modules of `synchronous.rs` and `handover.rs`).

/// The synchronous apply step and its failure semantics (formerly `synchronous::tests`).
#[allow(clippy::unwrap_used)]
mod synchronous {
    use std::sync::atomic::AtomicUsize;

    use rizzdb_core::{
        ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Timestamp, Value,
    };

    use crate::repr::RepId;
    use crate::{Engine, EngineConfig, EngineInner};
    use rizzdb_base::locks::in_commit_section;
    use rizzdb_base::sync::Ordering;
    use rizzdb_index::rep::{Lifecycle, Root};
    use rizzdb_index::sync_rep::SyncWriter;
    use rizzdb_index::testing::{LogShared, LogWriter, quiet_injected_panics, shared};

    const A: TableId = TableId::ZERO;
    const B: TableId = TableId::new(1);

    fn table(name: &str) -> TableDefInput {
        TableDefInput {
            name: name.to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
        }
    }

    fn engine(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(rizzdb_log::SimVfs::new(1)), config).unwrap();
        e.create_table(table("a")).unwrap();
        e.create_table(table("b")).unwrap();
        e
    }

    fn rep(n: u32) -> RepId {
        RepId::Index(rizzdb_core::IndexId::new(100 + n))
    }

    /// Attaches a fresh test writer on `table` at `visible_ts` (the handover's attach step,
    /// without a build: nothing is committed to the table before).
    fn attach(e: &EngineInner, rep: RepId, table: TableId) -> std::sync::Arc<LogShared> {
        attach_with(e, rep, table, |_| {})
    }

    fn attach_with(
        e: &EngineInner,
        rep: RepId,
        table: TableId,
        f: impl FnOnce(&mut LogWriter),
    ) -> std::sync::Arc<LogShared> {
        let shared = shared();
        let mut writer = LogWriter::new(rep, table, shared.clone(), e.visible_ts());
        f(&mut writer);
        let mut section = e.commit_section().unwrap();
        let visible = e.visible_ts();
        let section = &mut *section;
        writer.attach(&e.locks, &mut section.sync.retired, visible);
        section.sync.insert(Box::new(writer));
        shared
    }

    fn put(e: &Engine, t: TableId, k: i64) -> Timestamp {
        let mut tx = e.begin();
        tx.insert(t, Row::new(vec![Value::Int64(k)])).unwrap();
        tx.commit().unwrap().unwrap()
    }

    /// Writes rows `ks` to `t` in one commit.
    fn put_many(e: &Engine, t: TableId, ks: &[i64]) -> Timestamp {
        let mut tx = e.begin();
        for k in ks {
            tx.insert(t, Row::new(vec![Value::Int64(*k)])).unwrap();
        }
        tx.commit().unwrap().unwrap()
    }

    fn entries(e: &EngineInner, s: &LogShared, ts: Timestamp) -> Vec<(Timestamp, u64)> {
        s.covered(&e.locks, ts).unwrap().at(ts)
    }

    /// Applies in commit order; `applied` rises only with the commits that touch its table
    /// (Phase 21 P1a: no dense advance for unrelated commits and DDL); every fresh snapshot is
    /// covered without waiting.
    #[test]
    fn applies_in_commit_order_and_advances_only_with_its_table() {
        let e = engine(EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let s = attach(&e, rep(0), A);
        let attached = s.applied();
        let mut expected = Vec::new();
        let mut last = attached;
        for i in 0..6 {
            if i % 2 == 0 {
                let ts = put(&e, A, i);
                expected.push((ts, u64::try_from(i / 2).unwrap()));
                last = ts;
            } else {
                put(&e, B, i);
            }
            assert_eq!(s.applied(), last, "raised only by commits to its table");
            let snapshot = e.begin_read_only().snapshot().read_ts;
            assert_eq!(
                entries(&e, &s, snapshot),
                expected,
                "fresh snapshot covered"
            );
        }
        e.create_table(table("c")).unwrap();
        let (_, ddl) = e.create_index("i", B, ColumnId::ZERO).unwrap();
        assert_eq!(s.applied(), last, "DDL applies no writer");
        let snapshot = e.begin_read_only().snapshot().read_ts;
        assert_eq!(snapshot, ddl);
        assert_eq!(
            entries(&e, &s, ddl),
            expected,
            "fresh snapshot after DDL covered"
        );
        assert_eq!(s.lifecycle(), Lifecycle::Attached);
        // An older snapshot sees exactly the commits at or below it.
        assert_eq!(entries(&e, &s, expected[1].0), expected[..2].to_vec());
        // Below the lower bound nothing is covered.
        let lower = s.covered(&e.locks, ddl).unwrap().lower;
        if lower > Timestamp::ZERO {
            assert_eq!(
                s.covered(&e.locks, Timestamp::new(lower.get() - 1)).err(),
                Some(Some(rizzdb_core::SnapshotInterval {
                    lower,
                    upper: last.max(lower)
                })),
                "a snapshot below the lower bound is not covered"
            );
        }
    }

    /// A panic in one writer's apply disconnects only it: the commit is durable and visible,
    /// the engine not poisoned, the other writer exact; the failed one is `Disconnected` with
    /// an empty root, its coverage stays below the failed commit, and its old root is freed
    /// once the last reader drops it.
    #[test]
    fn a_panic_in_apply_disconnects_only_that_writer() {
        quiet_injected_panics();
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                inject_rep_panic: Some((rep(0), Timestamp::new(4))),
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let failing = attach(&e, rep(0), A);
        let other = attach(&e, rep(1), A);
        let before = put(&e, A, 1);
        assert_eq!(before, Timestamp::new(3));
        let reader = failing.covered(&e.locks, before).unwrap();
        let old = std::sync::Arc::downgrade(reader.arc());
        let ts = put_many(&e, A, &[2, 3]);
        assert_eq!(ts, Timestamp::new(4));
        assert!(!e.poisoned());
        assert_eq!(e.visible_ts(), ts);
        assert_eq!(
            e.sync_stats()
                .disconnects
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        // The failed representation.
        assert_eq!(failing.lifecycle(), Lifecycle::Disconnected);
        assert_eq!(
            failing.applied(),
            before,
            "coverage never includes the failed commit"
        );
        assert_eq!(failing.rebuilds(), 1);
        assert!(failing.covered(&e.locks, ts).is_err());
        assert!(failing.covered(&e.locks, before).is_err(), "empty root");
        assert!(matches!(&*failing.root.load(&e.locks), Root::Empty));
        assert_eq!(
            reader.at(before),
            vec![(before, 0)],
            "a reader finishes on its root"
        );
        assert!(old.upgrade().is_some());
        drop(reader);
        assert!(
            old.upgrade().is_none(),
            "old generation freed with its last reader"
        );
        // The other writer and the authority are exact.
        assert_eq!(entries(&e, &other, ts), vec![(before, 0), (ts, 1), (ts, 2)]);
        assert_eq!(e.begin_read_only().scan(A).unwrap().len(), 3);
        // Later commits keep working; the failed writer no longer advances.
        let later = put(&e, A, 4);
        assert_eq!(other.applied(), later);
        assert_eq!(failing.applied(), before);
    }

    /// Old roots retired during a section are dropped after the commit mutex is released.
    #[test]
    fn retired_roots_are_dropped_after_the_commit_mutex() {
        let e = engine(EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let weak = std::sync::Arc::downgrade(&e.inner);
        let dropped = std::sync::Arc::new(AtomicUsize::new(0));
        let d = dropped.clone();
        attach_with(&e, rep(0), A, |w| {
            w.probe = Some(std::sync::Arc::new(move || {
                let e = weak.upgrade().unwrap();
                assert!(
                    !matches!(
                        e.commit.section.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ),
                    "a retired root dropped under the commit mutex"
                );
                assert!(!in_commit_section());
                d.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }));
        });
        for k in 0..3 {
            put(&e, A, k);
            assert_eq!(
                dropped.load(std::sync::atomic::Ordering::Relaxed),
                k as usize + 1
            );
        }
        put(&e, B, 9); // touches nothing: no new root
        assert_eq!(dropped.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    /// A panic in the authority apply poisons the engine: the commit panics, `poisoned()` is
    /// true and every later commit fails with `Poisoned`.
    #[test]
    fn an_authority_panic_poisons() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                inject_authority_panic: Some(Timestamp::new(3)),
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let s = attach(&e, rep(0), A);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&e, A, 1)));
        assert!(caught.is_err());
        assert!(e.poisoned());
        assert!(
            e.poisoned.load(Ordering::Acquire),
            "the flag, not only the mutex"
        );
        let mut tx = e.begin();
        tx.insert(A, Row::new(vec![Value::Int64(2)])).unwrap();
        assert_eq!(tx.commit(), Err(rizzdb_core::Error::Poisoned));
        assert_eq!(s.lifecycle(), Lifecycle::Attached);
        assert!(
            s.applied() < Timestamp::new(3),
            "never covers the failed commit"
        );
    }
}

/// The lifecycle handover (formerly `handover::tests`).
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR-0011: real committer threads
mod handover {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    use rizzdb_core::{
        ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Timestamp, Value,
    };

    use crate::EngineInner;
    use crate::clock::{Clock, SimClock};
    use crate::executor::Step;
    use crate::handover::testing::LogBuild;
    use crate::repr::RepId;
    use crate::{Engine, EngineConfig};
    use rizzdb_index::rep::Lifecycle;
    use rizzdb_index::rep::Root;
    use rizzdb_index::testing::quiet_injected_panics;

    const A: TableId = TableId::ZERO;

    fn engine(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(rizzdb_log::SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "a".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        e
    }

    fn rep() -> RepId {
        RepId::Index(rizzdb_core::IndexId::new(100))
    }

    fn put(e: &EngineInner, k: i64) -> Timestamp {
        let mut tx = e.begin();
        tx.insert(A, Row::new(vec![Value::Int64(k)])).unwrap();
        tx.commit().unwrap().unwrap()
    }

    /// Steps until attached (at most `limit` steps).
    fn attach(e: &EngineInner, b: &LogBuild, limit: usize) {
        for _ in 0..limit {
            e.handover_step(b);
            if b.shared.lifecycle() == Lifecycle::Attached {
                return;
            }
        }
        panic!("not attached: {:?}", b.shared.lifecycle());
    }

    /// The representation equals the authority at every snapshot from its lower bound to
    /// `visible_ts`.
    fn assert_exact(e: &EngineInner, b: &LogBuild) {
        let visible = e.visible_ts();
        let lower = b.shared.covered(&e.locks, visible).unwrap().lower;
        for t in lower.get()..=visible.get() {
            let ts = Timestamp::new(t);
            let root = b.shared.covered(&e.locks, ts).unwrap();
            let expected: Vec<(u64, i64)> = e
                .read_at(ts)
                .unwrap()
                .scan(A)
                .unwrap()
                .into_iter()
                .map(|(id, row)| match row.values()[0] {
                    Value::Int64(v) => (id.sequence, v),
                    _ => unreachable!(),
                })
                .collect();
            assert_eq!(root.rows(ts), expected, "at {ts}");
        }
    }

    fn stat(s: &std::sync::atomic::AtomicU64) -> u64 {
        s.load(Relaxed)
    }

    /// Commits on 3 threads during a build with `work_batch = 3`: none is lost or applied
    /// twice, the attach applies at most 3 records, and the representation is exact and covers
    /// every fresh snapshot afterwards.
    #[test]
    fn concurrent_commits_during_a_build_are_neither_lost_nor_doubled() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        for k in 0..10 {
            put(&e, k);
        }
        let b = LogBuild::new(rep(), A);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..3)
            .map(|w| {
                let (inner, done) = (e.inner.clone(), done.clone());
                std::thread::spawn(move || {
                    // Distinct keys per writer: 100 + w, 103 + w, ...; at least 50 each.
                    let mut i = 0;
                    while !done.load(Relaxed) || i < 50 {
                        put(&inner, 100 + w + 3 * i);
                        i += 1;
                    }
                })
            })
            .collect();
        // The build waits until the writers committed 20 records past `Tb`.
        *b.during_build.lock().unwrap() = Some(Box::new(|e, tb| {
            while e.visible_ts().get() < tb.get() + 20 {
                std::thread::yield_now();
            }
        }));
        attach(&e, &b, 1_000);
        done.store(true, Relaxed);
        for w in writers {
            w.join().unwrap();
        }
        let s = e.sync_stats();
        assert_eq!(stat(&s.attaches), 1);
        assert!(stat(&s.max_attach_records) <= 3);
        assert_eq!(
            b.shared.applied(),
            e.visible_ts(),
            "synchronous after the attach"
        );
        assert_exact(&e, &b);
        assert_eq!(
            e.subscription_count(),
            0,
            "the handover's subscription is gone"
        );
        put(&e, 1_000_000);
        let fresh = e.begin_read_only().snapshot().read_ts;
        assert!(b.shared.covered(&e.locks, fresh).is_ok());
    }

    /// Deterministic: commits during the build are caught up outside the section; an attach
    /// that finds more than N queued records is retried; the attach tail stays ≤ N.
    #[test]
    fn an_attach_with_a_long_queue_is_retried() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        *b.during_build.lock().unwrap() = Some(Box::new(|e, _| {
            for k in 10..17 {
                put(e, k); // 7 records: caught up outside the section
            }
        }));
        let mut first = true;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                for k in 20..24 {
                    put(e, k); // 4 > N queued: the attach is retried
                }
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 1);
        assert!(stat(&s.max_attach_records) <= 3);
        assert_exact(&e, &b);
        assert_eq!(
            b.shared
                .covered(&e.locks, e.visible_ts())
                .unwrap()
                .rows(e.visible_ts())
                .len(),
            12
        );
    }

    /// Commits `rows` single-column rows (keys from `k`) in one transaction.
    fn put_many(e: &EngineInner, k: i64, rows: i64) {
        let mut tx = e.begin();
        for i in 0..rows {
            tx.insert(A, Row::new(vec![Value::Int64(k + i)])).unwrap();
        }
        tx.commit().unwrap();
    }

    /// Code review of item 8, finding 1: three attach attempts each find more than N records
    /// queued (the hook commits before every attempt); the third applies the whole queue under
    /// the section because it holds at most 4 N mutations. The representation is exact.
    #[test]
    fn the_third_attach_attempt_applies_a_queue_within_the_cap() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut next = 100;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            for _ in 0..4 {
                put(e, next); // 4 records > N = 3, 4 mutations ≤ 4 N
                next += 1;
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.forced_attaches), 1);
        assert_eq!(stat(&s.max_forced_attach_records), 4);
        assert_eq!(stat(&s.max_forced_attach_mutations), 4);
        assert_eq!(stat(&s.attach_overflows), 0);
        assert_exact(&e, &b);
    }

    /// Code review of item 8, finding 1: when the third attempt finds more than 4 N mutations
    /// queued, the handover does not force them through the section: it restarts after
    /// `rebuild_backoff` (not counted as a failure), and then attaches exactly.
    #[test]
    fn an_attach_queue_over_the_cap_restarts_the_handover() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut next = 100;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            for _ in 0..4 {
                put_many(e, next, 4); // 4 records > N, 16 mutations > 4 N = 12
                next += 4;
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.attach_overflows), 1);
        assert_eq!(stat(&s.forced_attaches), 0);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0, "not a failed attempt");
        assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
        *b.before_attach.lock().unwrap() = None;
        clock.advance(std::time::Duration::from_millis(10));
        attach(&e, &b, 10);
        assert_eq!(stat(&s.attaches), 1);
        assert_exact(&e, &b);
    }

    /// Phase 30a item 12: one queued record (≤ N = 3) of 13 mutations (> 4 N = 12) is not
    /// applied under the section: the first attempt retries, the catch-up applies it outside,
    /// and the next attempt attaches with nothing queued.
    #[test]
    fn one_large_commit_is_caught_up_outside_the_section() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut first = true;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                put_many(e, 100, 13); // 1 record ≤ N, 13 mutations > 4 N
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        let s = e.sync_stats();
        let mutations = stat(&s.max_attach_mutations);
        assert!(
            mutations <= 12,
            "attached under the section with {mutations} mutations"
        );
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        assert_eq!(stat(&s.attach_retries), 1);
        assert_eq!(stat(&s.forced_attaches), 0);
        assert_eq!(stat(&s.attach_overflows), 0);
        assert_exact(&e, &b);
    }

    /// Phase 30a item 12: a record of 13 mutations queued before every attempt: the first two
    /// retry, the last restarts the handover (`Overflow`) instead of applying it.
    #[test]
    fn a_large_commit_before_the_last_attempt_restarts_the_handover() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut next = 100;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            put_many(e, next, 13);
            next += 13;
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        let s = e.sync_stats();
        assert_eq!(stat(&s.max_attach_mutations), 0, "nothing attached");
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.attach_overflows), 1);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
    }

    /// Phase 30a item 17: after an attach overflow (`restart_after_overflow`: `retry_at` set,
    /// no rebuild counted) `wait_for_index` without an executor waits for the backoff (clock
    /// seam) and covers, instead of counting three idle steps and panicking. The real index
    /// build has no `before_attach` hook, so the overflow's restart is called on the index's
    /// control directly.
    #[test]
    fn wait_for_index_waits_out_the_backoff_of_an_attach_overflow() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            rebuild_backoff: Duration::from_secs(10),
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        for k in 0..5 {
            put(&e, k);
        }
        let (i, _) = e.create_index("by_k", A, ColumnId::ZERO).unwrap();
        let state = e.index_state(i).unwrap();
        let ctl = state.rep.control();
        assert_eq!(ctl.lifecycle(), Lifecycle::Registered);
        e.restart_after_overflow(ctl, ctl.epoch());
        assert_eq!(ctl.rebuilds(), 0, "an overflow is not a failed attempt");
        assert!(clock.now() < ctl.retry_at(), "backing off");
        // The backoff passes on the clock seam while the caller waits (10 000 ticks).
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = {
            let (clock, done) = (clock.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Relaxed) {
                    clock.advance(Duration::from_millis(1));
                    std::thread::yield_now();
                }
            })
        };
        // A deadline of 600 s on the clock seam (60 times the backoff): a regression that
        // keeps backing off fails within about 600 000 ticks instead of spinning for a day's.
        let covered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            e.wait_for_index(i, e.visible_ts(), Duration::from_secs(600))
        }));
        done.store(true, Relaxed);
        ticker.join().unwrap();
        assert!(covered.unwrap(), "covered after the backoff");
        assert_eq!(ctl.lifecycle(), Lifecycle::Attached);
    }

    /// Phase 30a item 17 (batch C review, finding 8): `backing_off` is true only while a
    /// registered index's `retry_at` is in the future: not before an overflow (`retry_at` in
    /// the past), not at `retry_at` itself, not for an index in another lifecycle, not for an
    /// unknown index.
    #[test]
    fn backing_off_holds_only_while_a_registered_index_waits() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            rebuild_backoff: Duration::from_secs(10),
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        put(&e, 1);
        let (i, _) = e.create_index("by_k", A, ColumnId::ZERO).unwrap();
        let rep = crate::RepId::Index(i);
        let state = e.index_state(i).unwrap();
        let ctl = state.rep.control();
        assert_eq!(ctl.lifecycle(), Lifecycle::Registered);
        clock.advance(Duration::from_secs(1));
        assert!(clock.now() > ctl.retry_at());
        assert!(!e.backing_off(rep), "retry_at in the past");
        e.restart_after_overflow(ctl, ctl.epoch());
        assert!(e.backing_off(rep), "retry_at in the future");
        clock.advance(Duration::from_secs(10) - Duration::from_nanos(1));
        assert!(e.backing_off(rep), "1 ns before retry_at");
        clock.advance(Duration::from_nanos(1));
        assert_eq!(clock.now(), ctl.retry_at());
        assert!(!e.backing_off(rep), "at retry_at");
        e.restart_after_overflow(ctl, ctl.epoch());
        assert!(e.backing_off(rep));
        for lifecycle in [
            Lifecycle::Failed,
            Lifecycle::Attached,
            Lifecycle::Disconnected,
        ] {
            ctl.set_lifecycle(lifecycle);
            assert!(clock.now() < ctl.retry_at());
            assert!(!e.backing_off(rep), "{lifecycle:?}: not registered");
        }
        ctl.set_lifecycle(Lifecycle::Registered);
        assert!(e.backing_off(rep));
        let unknown = rizzdb_core::IndexId::new(i.get() + 1);
        assert!(e.index_state(unknown).is_none());
        assert!(
            !e.backing_off(crate::RepId::Index(unknown)),
            "no such index"
        );
    }

    /// A subscription that overflows during the build restarts it.
    #[test]
    fn a_subscription_overflow_restarts_the_build() {
        let e = engine(EngineConfig {
            stream_capacity: 2,
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        let b = LogBuild::new(rep(), A);
        let mut first = true;
        *b.during_build.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                for k in 0..5 {
                    put(e, k);
                }
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(stat(&e.sync_stats().build_restarts), 1);
        attach(&e, &b, 2);
        assert_exact(&e, &b);
    }

    /// A rebuild request during the catch-up aborts the attach; the next attempt attaches.
    #[test]
    fn a_rebuild_request_during_catch_up_aborts_the_attach() {
        let e = engine(EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        let mut first = true;
        let shared = b.shared.clone();
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                e.request_sync_rebuild(rep(), &shared).unwrap();
            }
        }));
        assert_eq!(e.handover_step(&*b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(stat(&e.sync_stats().attaches), 0);
        assert_eq!(stat(&e.sync_stats().build_restarts), 1);
        assert_eq!(
            e.subscription_count(),
            0,
            "the aborted subscription is gone"
        );
        attach(&e, &b, 1);
        assert_exact(&e, &b);
        // A request on an attached representation retires its writer: no longer applied.
        e.request_sync_rebuild(rep(), &b.shared).unwrap();
        let before = b.shared.applied();
        put(&e, 2);
        assert_eq!(b.shared.applied(), before);
        assert!(b.shared.covered(&e.locks, before).is_err(), "empty root");
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// A build that panics on every attempt backs off 10, 20, 40 and 80 ms on the clock seam
    /// and is `Failed` after 5 attempts; forced queries on it return at once; a rebuild request
    /// clears it.
    #[test]
    fn failing_builds_back_off_then_fail() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        b.panics.store(u32::MAX, Relaxed);
        for k in 1..=4u32 {
            assert_eq!(e.handover_step(&b), Step::Progress);
            assert_eq!(b.shared.rebuilds(), k);
            assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
            let backoff = Duration::from_millis(10 << (k - 1));
            assert_eq!(
                b.shared.retry_at().saturating_since(clock.now()),
                backoff,
                "attempt {k}"
            );
            assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
            clock.advance(backoff - Duration::from_nanos(1));
            assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
            clock.advance(Duration::from_nanos(1));
        }
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Failed);
        assert_eq!(stat(&e.sync_stats().failed), 1);
        assert_eq!(stat(&e.sync_stats().build_failures), 5);
        assert_eq!(e.handover_step(&b), Step::Idle, "terminal");
        // Forced queries on `Failed` do not wait.
        let ts = e.visible_ts();
        let waited =
            b.shared
                .covered_or_wait(&e.locks, ts, &*clock, Duration::from_secs(3_600), &|| false);
        assert!(waited.is_err());
        // A rebuild request clears it.
        b.panics.store(0, Relaxed);
        e.request_sync_rebuild(rep(), &b.shared).unwrap();
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// Forced queries during a rebuild after a disconnect wait for the re-attach up to
    /// `reattach_wait` (clock seam), then return `NotCovered`; a never-attached representation
    /// answers at once.
    #[test]
    fn forced_queries_wait_for_a_reattach_within_the_bound() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                inject_rep_panic: Some((rep(), Timestamp::new(3))),
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        let wait = e.config.reattach_wait;
        assert!(
            b.shared
                .covered_or_wait(&e.locks, e.visible_ts(), &*clock, wait, &|| false)
                .is_err(),
            "never attached: at once"
        );
        put(&e, 1);
        attach(&e, &b, 1);
        let failed = put(&e, 2); // the injected panic disconnects it
        assert_eq!(failed, Timestamp::new(3));
        assert_eq!(b.shared.lifecycle(), Lifecycle::Disconnected);
        // 1. Times out: the clock passes the deadline while nobody rebuilds.
        let (inner, s, c) = (e.inner.clone(), b.shared.clone(), clock.clone());
        let waiter = std::thread::spawn(move || {
            s.covered_or_wait(&inner.locks, failed, &*c, wait, &|| false)
                .err()
        });
        while !waiter.is_finished() {
            clock.advance(Duration::from_millis(10));
            b.shared.notify();
            std::thread::yield_now();
        }
        assert_eq!(
            waiter.join().unwrap(),
            Some(None),
            "NotCovered after the wait"
        );
        // 2. Re-attached within the wait: the waiter gets the rebuilt root.
        let start = clock.now();
        let (inner, s, c) = (e.inner.clone(), b.shared.clone(), clock.clone());
        let waiter = std::thread::spawn(move || {
            s.covered_or_wait(&inner.locks, failed, &*c, wait, &|| false)
                .map(|r| r.rows(failed))
                .ok()
        });
        assert_eq!(e.handover_step(&*b), Step::Progress); // schedules the retry
        clock.advance(e.config.rebuild_backoff);
        attach(&e, &b, 1);
        let rows = waiter.join().unwrap().expect("covered after the re-attach");
        assert_eq!(rows.len(), 2);
        assert!(clock.now().saturating_since(start) < wait);
        assert_exact(&e, &b);
    }

    /// A rebuild request racing a failing build attempt is not lost: the failure is not
    /// counted and the lifecycle stays `Registered` (code review of items 1–5b, finding 2).
    #[test]
    fn a_rebuild_request_during_a_failing_build_is_kept() {
        quiet_injected_panics();
        let e = engine(EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        b.panics.store(1, Relaxed);
        let shared = b.shared.clone();
        let mut first = true;
        *b.during_build.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                e.request_sync_rebuild(rep(), &shared).unwrap();
            }
        }));
        assert_eq!(e.handover_step(&*b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0, "not counted as a failure");
        assert_eq!(b.shared.retry_at(), crate::clock::MonoTime(0), "no backoff");
        let s = e.sync_stats();
        assert_eq!(stat(&s.build_failures), 0);
        assert_eq!(stat(&s.build_restarts), 1);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// A panic in the attach itself (after its root was published) disconnects the
    /// representation instead of poisoning the engine; it is rebuilt after the backoff
    /// (code review of items 1–5b, finding 4).
    #[test]
    fn a_panic_in_the_attach_disconnects_instead_of_poisoning() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        b.attach_panics.store(true, Relaxed);
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert!(!e.poisoned());
        assert_eq!(b.shared.lifecycle(), Lifecycle::Disconnected);
        assert!(matches!(&*b.shared.root.load(&e.locks), Root::Empty));
        assert!(b.shared.covered(&e.locks, e.visible_ts()).is_err());
        assert_eq!(b.shared.rebuilds(), 1);
        let s = e.sync_stats();
        assert_eq!(stat(&s.build_failures), 1);
        assert_eq!(stat(&s.disconnects), 1);
        put(&e, 2); // commits keep working; the failed writer is not attached
        assert_eq!(e.handover_step(&b), Step::Progress); // schedules the retry
        assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
        clock.advance(e.config.rebuild_backoff);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// An engine whose committers pass a raised priority gate at once (the hooks below commit
    /// on the handover's own thread).
    fn saturated(clock: &std::sync::Arc<SimClock>) -> Engine {
        engine(EngineConfig {
            clock: clock.clone(),
            maintenance_priority_wait: Duration::ZERO,
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        })
    }

    /// Phase 69: commits that arrive twice as fast as the catch-up applies them. After the
    /// build's backlog the catch-up slows committers (the priority gate stays raised) and
    /// goes on until at most N records are behind; the attach is an ordinary one, and the
    /// gate is lowered when the attempt ends.
    #[test]
    fn a_catch_up_behind_its_writers_slows_them_and_attaches() {
        let clock = SimClock::new();
        let e = saturated(&clock);
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        *b.during_build.lock().unwrap() = Some(Box::new(|e, _| {
            for k in 10..13 {
                put(e, k); // the build's backlog: one batch
            }
        }));
        let (mut calls, mut next) = (0, 100);
        *b.after_catch_up.lock().unwrap() = Some(Box::new(move |e, _| {
            calls += 1;
            if calls <= 5 {
                for _ in 0..6 {
                    put(e, next); // two batches arrive per batch applied
                    next += 1;
                }
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        let s = e.sync_stats();
        assert_eq!(stat(&s.catch_up_slowdowns), 1);
        assert_eq!(stat(&s.catch_up_timeouts), 0);
        // The first six commits came before the gate was raised; the other 24 waited at it.
        assert_eq!(stat(&s.priority_waits), 24);
        assert_eq!(stat(&s.attach_retries), 0);
        assert_eq!(stat(&s.forced_attaches), 0);
        assert!(stat(&s.max_attach_records) <= 3);
        assert_eq!(e.commit.maintenance_waiting.load(Relaxed), 0);
        assert_exact(&e, &b);
        // A catch-up that keeps up does not slow anyone.
        e.request_sync_rebuild(rep(), &b.shared).unwrap();
        *b.after_catch_up.lock().unwrap() = None;
        *b.during_build.lock().unwrap() = None;
        attach(&e, &b, 4);
        assert_eq!(stat(&s.catch_up_slowdowns), 1);
        assert_exact(&e, &b);
    }

    /// Phase 69: under commits that never let the catch-up close the gap, the slowed catch-up
    /// ends at `catch_up_slowdown`: the handover step returns (three attach attempts, each
    /// after one round of what was queued; then the restart after a backoff), and attaches
    /// once the writers let it.
    #[test]
    fn a_slowed_catch_up_ends_at_its_deadline() {
        let clock = SimClock::new();
        let e = saturated(&clock);
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        *b.during_build.lock().unwrap() = Some(Box::new(|e, _| {
            for k in 10..13 {
                put(e, k); // the build's backlog: one batch
            }
        }));
        let (mut calls, mut next) = (0u32, 100);
        let hook_clock = clock.clone();
        let slowdown = e.config.catch_up_slowdown;
        let batches = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = batches.clone();
        *b.after_catch_up.lock().unwrap() = Some(Box::new(move |e, _| {
            calls += 1;
            counted.fetch_add(1, Relaxed);
            for _ in 0..6 {
                put(e, next);
                next += 1;
            }
            if calls == 4 {
                hook_clock.advance(slowdown);
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        let s = e.sync_stats();
        assert_eq!(stat(&s.catch_up_slowdowns), 1);
        assert_eq!(
            stat(&s.catch_up_timeouts),
            3,
            "once before each attach attempt"
        );
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.attach_overflows), 1);
        assert_eq!(stat(&s.forced_attaches), 0);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0, "not a failed attempt");
        assert_eq!(e.commit.maintenance_waiting.load(Relaxed), 0);
        // 1 + 3 batches to the deadline, then two rounds of the 15 and 30 records queued.
        assert_eq!(batches.load(Relaxed), 4 + 5 + 10);
        *b.during_build.lock().unwrap() = None;
        *b.after_catch_up.lock().unwrap() = None;
        clock.advance(e.config.rebuild_backoff);
        attach(&e, &b, 10);
        assert_exact(&e, &b);
    }

    /// Maintenance priority: while an install waits for the commit mutex, a committer waits
    /// for it, at most `maintenance_priority_wait` on the clock seam.
    #[test]
    fn committers_yield_to_a_waiting_install_within_the_bound() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        // An install signals that it waits (as `maintenance_section` does).
        e.commit.maintenance_waiting.fetch_add(1, Relaxed);
        let inner = e.inner.clone();
        let committer = std::thread::spawn(move || put(&inner, 1));
        while stat(&e.sync_stats().priority_waits) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(!committer.is_finished(), "waits while the install waits");
        clock.advance(e.config.maintenance_priority_wait);
        e.notify_priority_gate();
        committer.join().unwrap();
        // The install got the mutex: committers are woken at once.
        let inner = e.inner.clone();
        let committer = std::thread::spawn(move || put(&inner, 2));
        while stat(&e.sync_stats().priority_waits) < 2 {
            std::thread::yield_now();
        }
        e.commit.maintenance_waiting.fetch_sub(1, Relaxed);
        e.notify_priority_gate();
        committer.join().unwrap();
        assert_eq!(e.visible_ts(), Timestamp::new(3));
    }
}
