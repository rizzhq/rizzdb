//! Unit tests of synchronous projections (Phase 11 spec, item 6): swaps with deterministic
//! interleavings (hooks), follower registration, failure injection, asynchronous compaction
//! cancellation, the rewrite trigger, reclamation, a parked reader and saturation.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR 0011: real threads in tests

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use nexdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};

use super::*;
use crate::clock::SimClock;
use crate::synchronous::testing::quiet_injected_panics;
use crate::{Engine, EngineConfig, PinPolicy, RetentionBudget};

const T: TableId = TableId::ZERO;
const P: ProjectionId = ProjectionId::ZERO;

fn engine(config: EngineConfig) -> Engine {
    let e = Engine::create(std::sync::Arc::new(nexdb_log::SimVfs::new(1)), config).unwrap();
    e.create_table(TableDefInput {
        name: "t".to_owned(),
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
    })
    .unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    e
}

fn row(k: i64, v: i64) -> Row {
    // Text values, some outside every segment dictionary (overflow codes).
    Row::new(vec![Value::Int64(k), Value::text(&format!("v{v}"))])
}

/// Upserts key `k` with value `v`; returns the commit timestamp.
fn put(e: &EngineInner, k: i64, v: i64) -> Timestamp {
    let mut tx = e.begin();
    match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
        Some((id, _)) => tx.update(T, id, row(k, v)).unwrap(),
        None => {
            tx.insert(T, row(k, v)).unwrap();
        }
    }
    tx.commit().unwrap().unwrap()
}

fn shared(e: &EngineInner) -> std::sync::Arc<ProjectionShared> {
    e.projection_state(P).unwrap()
}

fn attach(e: &EngineInner) {
    assert!(e.wait_for_coverage(P, e.visible_ts(), Duration::from_secs(5)));
}

fn stat(s: &std::sync::atomic::AtomicU64) -> u64 {
    s.load(Relaxed)
}

/// The column path equals the row path at `ts`.
fn assert_exact_at(e: &EngineInner, ts: Timestamp) {
    let view = e.read_at(ts).unwrap();
    assert_eq!(
        view.scan_projection(P, None).unwrap(),
        view.scan_projected(P, None).unwrap(),
        "at {ts}"
    );
}

/// Commits under hooks at every interleaving point of a swap: between catch-up rounds, before
/// the registration and between registration and install. The follower holds every append
/// made while registered, its tail is at most N, no live pin loses coverage, the new lower
/// bound is `max(T', old lower)`, and the old generation is freed once its last reader drops
/// it.
#[test]
fn swaps_with_commits_at_every_step() {
    for compact in [true, false] {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 4,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        for k in 0..6 {
            put(&e, k, k);
        }
        attach(&e);
        let s = shared(&e);
        let pin = e.begin_read_only();
        let pinned = pin.snapshot().read_ts;
        for v in 0..20 {
            put(&e, v % 3, 100 + v);
        }
        let mut rounds = 0;
        *s.hooks.after_round.lock().unwrap() = Some(Box::new(move |e| {
            rounds += 1;
            if rounds <= 2 {
                for v in 0..6 {
                    put(e, v, 200 + v); // more than N: another round
                }
            }
        }));
        *s.hooks.before_register.lock().unwrap() = Some(Box::new(|e| {
            put(e, 9, 300); // ≤ N behind: copied by the registration
        }));
        *s.hooks.before_install.lock().unwrap() = Some(Box::new(|e| {
            for v in 0..3 {
                put(e, 10 + v, 400 + v); // appended to both generations
            }
        }));
        let reader = s.rep.covered(&e.locks, pinned).unwrap();
        let old = std::sync::Arc::downgrade(reader.arc());
        let old_generation = reader.delta.generation;
        let old_lower = reader.lower;
        let request = if compact {
            SwapRequest::Compact { requested: true }
        } else {
            e.gc(); // pinned: nothing to rewrite at the horizon
            SwapRequest::Rewrite(pinned)
        };
        assert!(e.swap_projection(&s, request), "compact {compact}");
        let st = e.sync_stats();
        assert_eq!(stat(&st.swaps), 1);
        assert!(stat(&st.max_follower_tail) <= 4);
        assert!(stat(&st.max_follower_tail) >= 1, "the registration copied");
        assert!(stat(&st.max_swap_rounds) >= 3);
        let root = s.rep.attached_root(&e.locks).unwrap();
        assert_ne!(root.delta.generation, old_generation);
        assert_eq!(root.lower, pinned.max(old_lower), "max(T', old lower)");
        drop(root);
        // The pinned snapshot is still covered and exact, on both roots.
        assert_exact_at(&e, pinned);
        assert_eq!(
            reader
                .delta
                .merge_scan(pinned, &[0, 1], None, &Overlay::new())
                .0,
            e.read_at(pinned).unwrap().scan_projected(P, None).unwrap()
        );
        for t in pinned.get()..=e.visible_ts().get() {
            assert_exact_at(&e, Timestamp::new(t));
        }
        drop(reader);
        assert!(
            old.upgrade().is_none(),
            "old generation freed with its reader"
        );
        drop(pin);
        // Synchronous after the swap.
        let ts = put(&e, 1, 999);
        assert_exact_at(&e, ts);
    }
}

/// More than N entries behind at the registration (commits while the task waited for the
/// commit mutex): the registration is retried after another catch-up round.
#[test]
fn a_registration_far_behind_is_retried() {
    let e = engine(EngineConfig {
        test: crate::TestHooks {
            work_batch: 4,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0);
    attach(&e);
    let s = shared(&e);
    let mut first = true;
    *s.hooks.before_register.lock().unwrap() = Some(Box::new(move |e| {
        if std::mem::take(&mut first) {
            for v in 0..9 {
                put(e, v, v);
            }
        }
    }));
    assert!(e.swap_projection(&s, SwapRequest::Compact { requested: true }));
    let st = e.sync_stats();
    assert_eq!(stat(&st.registration_retries), 1);
    assert!(stat(&st.max_follower_tail) <= 4);
    assert_exact_at(&e, e.visible_ts());
}

/// A panic in the follower's append drops only the follower: the commit, the live generation
/// and the engine are unaffected, the swap is abandoned (a requested compaction stays
/// requested) and the next attempt installs.
#[test]
fn a_follower_panic_drops_only_the_follower() {
    quiet_injected_panics();
    let e = engine(EngineConfig::default());
    put(&e, 0, 0);
    attach(&e);
    let s = shared(&e);
    *s.hooks.before_install.lock().unwrap() = Some(Box::new(|e| {
        let s = shared(e);
        s.hooks.follower_panic.store(true, Relaxed);
        put(e, 1, 1);
    }));
    assert!(!e.swap_projection(&s, SwapRequest::Compact { requested: true }));
    assert!(!e.poisoned());
    let st = e.sync_stats();
    assert_eq!(stat(&st.followers_dropped), 1);
    assert_eq!(stat(&st.swaps_abandoned), 1);
    assert_eq!(s.rep.lifecycle(), RepLifecycle::Attached);
    assert!(s.compact_requested.load(Relaxed), "requested again");
    assert_exact_at(&e, e.visible_ts());
    *s.hooks.before_install.lock().unwrap() = None;
    assert_eq!(e.maintain(), crate::Step::Progress);
    assert_eq!(e.projection_stats().compactions.load(Relaxed), 1);
    assert_exact_at(&e, e.visible_ts());
}

/// A rebuild request between registration and install drops the follower with the writer;
/// the swap is abandoned and the projection is rebuilt.
#[test]
fn a_rebuild_between_registration_and_install_abandons_the_swap() {
    let e = engine(EngineConfig::default());
    put(&e, 0, 0);
    attach(&e);
    let s = shared(&e);
    *s.hooks.before_install.lock().unwrap() = Some(Box::new(|e| e.rebuild_projection(P)));
    assert!(!e.swap_projection(&s, SwapRequest::Compact { requested: false }));
    assert_eq!(s.rep.lifecycle(), RepLifecycle::Registered);
    assert_eq!(stat(&e.sync_stats().swaps), 0);
    put(&e, 1, 1);
    attach(&e);
    assert_exact_at(&e, e.visible_ts());
}

/// A root loaded before 100 appends, seals, a run merge and a swap still answers as before.
#[test]
fn a_loaded_root_never_changes() {
    let e = engine(EngineConfig {
        test: crate::TestHooks {
            work_batch: 4,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    for k in 0..5 {
        put(&e, k, k);
    }
    attach(&e);
    put(&e, 0, 50);
    let s = shared(&e);
    let ts = e.visible_ts();
    let _pin = e.read_at(ts).unwrap();
    let root = s.rep.covered(&e.locks, ts).unwrap();
    let scan = |root: &ProjectionRoot| root.delta.merge_scan(ts, &[0, 1], None, &Overlay::new()).0;
    let before = scan(&root);
    for v in 0..100 {
        put(&e, v % 7, 1_000 + v);
    }
    assert!(e.maintain_projection(&s), "run merges");
    assert!(stat(&e.sync_stats().run_merges) > 0);
    assert!(e.swap_projection(&s, SwapRequest::Compact { requested: false }));
    assert_eq!(scan(&root), before);
    assert_eq!(
        before,
        e.read_at(ts).unwrap().scan_projected(P, None).unwrap()
    );
}

/// Run merges keep the run count within the tiered bound; the seal and install maxima stay
/// within N.
#[test]
fn run_merges_keep_the_tiered_bound() {
    let e = engine(EngineConfig {
        test: crate::TestHooks {
            work_batch: 2,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0);
    attach(&e);
    let s = shared(&e);
    for v in 0..400 {
        put(&e, v % 50, v);
        if v % 10 == 0 {
            e.maintain();
        }
    }
    e.maintain();
    let root = s.rep.attached_root(&e.locks).unwrap();
    let tiers = root.delta.run_tiers();
    let max_tier = tiers.iter().copied().max().unwrap_or(0) as usize;
    // F = 4: at most F − 1 runs per tier.
    assert!(tiers.len() <= 3 * (max_tier + 1), "{tiers:?}");
    assert!(root.delta.tail_len() <= 2);
    let st = e.sync_stats();
    assert!(stat(&st.max_seal) <= 2 && stat(&st.max_seal) >= 1);
    assert_eq!(stat(&st.max_run_install), 4);
    drop(root);
    assert_exact_at(&e, e.visible_ts());
}

/// The rewrite trigger counts what a rewrite would drop: a horizon creeping by one commit
/// per GC pass over a hot row rewrites about once per N entries, not on every pass (Phase 11
/// spec, implementation notes for items 2–3).
#[test]
fn a_creeping_horizon_does_not_rewrite_every_pass() {
    let e = engine(EngineConfig {
        test: crate::TestHooks {
            work_batch: 8,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0);
    attach(&e);
    for v in 0..200 {
        put(&e, 0, v);
        e.gc();
    }
    let rewrites = e.projection_stats().rewrites.load(Relaxed);
    assert!((1..=200 / 8).contains(&rewrites), "{rewrites} rewrites");
    assert!(e.projection_delta_len(P).unwrap() <= 8);
    assert_exact_at(&e, e.visible_ts());
}

/// A reader parked on a projection root does not delay commits, GC, a compaction or a
/// rewrite: they all complete on this thread while the root is held.
#[test]
fn a_parked_reader_delays_nothing() {
    let e = engine(EngineConfig {
        lock_stats: true,
        test: crate::TestHooks {
            work_batch: 64,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0);
    attach(&e);
    let s = shared(&e);
    let ts = e.visible_ts();
    let pin = e.read_at(ts).unwrap();
    let parked = s.rep.covered(&e.locks, ts).unwrap();
    for v in 0..10_000 {
        put(&e, v % 100, v);
    }
    drop(pin);
    e.gc();
    assert!(e.projection_stats().rewrites.load(Relaxed) >= 1);
    e.compact(P);
    e.maintain();
    assert_eq!(e.projection_stats().compactions.load(Relaxed), 1);
    assert_eq!(
        parked.delta.version_count(),
        0,
        "unchanged: the root at {ts}"
    );
    let projection = e
        .lock_stats()
        .into_iter()
        .find(|(c, _)| *c == crate::LockClass::Projection)
        .unwrap()
        .1;
    assert_eq!(projection.max_work, 0, "root-cell holds only");
    drop(parked);
    assert_exact_at(&e, e.visible_ts());
}

/// Exit criterion 5 (projection): a panic injected in the middle of a projection apply leaves
/// the commit durable and visible and the engine not poisoned; the projection is
/// `Disconnected` with an empty root (its old generation freed once its reader drops it); a
/// forced query waits `reattach_wait` (`SimClock`) then returns `NotCovered`, the automatic
/// path at once; the projection is rebuilt and exact.
#[test]
fn a_panic_in_the_apply_disconnects_only_it_projection() {
    quiet_injected_panics();
    let clock = SimClock::new();
    let e = engine(EngineConfig {
        clock: clock.clone(),
        test: crate::TestHooks {
            inject_rep_panic: Some((RepId::Projection(P), Timestamp::new(6))),
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    e.create_projection("q", T, vec![ColumnId::ZERO]).unwrap(); // the other projection
    let q = ProjectionId::new(1);
    put(&e, 0, 0);
    attach(&e);
    assert!(e.wait_for_coverage(q, e.visible_ts(), Duration::from_secs(5)));
    let before = put(&e, 1, 1);
    let s = shared(&e);
    let reader = s.rep.covered(&e.locks, before).unwrap();
    let old = std::sync::Arc::downgrade(reader.arc());
    let mut tx = e.begin();
    for k in 2..6 {
        tx.insert(T, row(k, k)).unwrap();
    }
    let failed = tx.commit().unwrap().unwrap();
    assert_eq!(failed, Timestamp::new(6));
    assert!(!e.poisoned());
    assert_eq!(e.visible_ts(), failed);
    assert_eq!(s.rep.lifecycle(), RepLifecycle::Disconnected);
    assert_eq!(s.rep.applied(), before, "never covers the failed commit");
    assert!(matches!(&*s.rep.root.load(&e.locks), Root::Empty));
    drop(reader);
    assert!(
        old.upgrade().is_none(),
        "old generation freed with its reader"
    );
    // The other projection and the authority are exact.
    let view = e.begin_read_only();
    assert_eq!(
        view.scan_projection(q, None).unwrap(),
        view.scan_projected(q, None).unwrap()
    );
    assert_eq!(view.scan(T).unwrap().len(), 6);
    // Automatic path: `NotCovered` at once.
    assert!(matches!(
        view.try_scan_projection_columns(P, &[ColumnId::ZERO], None),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    // Forced path: waits for the re-attach, then `NotCovered`.
    let inner = e.inner.clone();
    let waiter = std::thread::spawn(move || {
        let view = inner.begin_read_only();
        matches!(
            view.scan_projection(P, None),
            Err(Error::NotCovered { coverage: None, .. })
        )
    });
    std::thread::sleep(Duration::from_millis(20));
    assert!(!waiter.is_finished(), "waits on the clock seam");
    while !waiter.is_finished() {
        clock.advance(Duration::from_millis(10));
        s.rep.notify();
        std::thread::yield_now();
    }
    assert!(waiter.join().unwrap());
    // Rebuilt through the handover after the backoff, then exact.
    assert_eq!(e.maintain_one(RepId::Projection(P)), crate::Step::Progress);
    assert_eq!(
        e.maintain_one(RepId::Projection(P)),
        crate::Step::Idle,
        "backoff"
    );
    clock.advance(e.config.rebuild_backoff);
    attach(&e);
    assert_eq!(s.rep.lifecycle(), RepLifecycle::Attached);
    assert_exact_at(&e, e.visible_ts());
    assert_eq!(stat(&e.sync_stats().disconnects), 1);
}

/// Asynchronous compaction cancellation (Phase 11 spec, GC; ADR 0016 amendment 9): with a
/// compaction build parked at a chunk boundary, GC pass 1 sets the flag (counted once, the
/// horizon unchanged, GC returns without waiting); the build then cancels and drops its pin;
/// pass 2 advances the horizon; pass 3 does not count again; a later request compacts.
#[test]
fn compaction_builds_are_cancelled_asynchronously() {
    const HOUR: Duration = Duration::from_secs(3_600);
    for over_budget in [false, true] {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            pin_policy: PinPolicy {
                retention_budget: RetentionBudget::Fixed(if over_budget { 0 } else { u64::MAX }),
                ..PinPolicy::default()
            },
            ..EngineConfig::default()
        });
        for k in 0..4 {
            put(&e, k, 0);
        }
        attach(&e);
        let s = shared(&e);
        let (parked_tx, parked) = std::sync::mpsc::channel::<()>();
        let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
        let resume_rx = std::sync::Mutex::new(resume_rx);
        *s.hooks.compaction_chunk.lock().unwrap() = Some(Box::new(move |_| {
            parked_tx.send(()).unwrap();
            resume_rx.lock().unwrap().recv().unwrap();
        }));
        e.compact(P);
        let inner = e.inner.clone();
        let task = std::thread::spawn(move || inner.maintain_one(RepId::Projection(P)));
        parked.recv().unwrap();
        let pinned = e.visible_ts();
        assert_eq!(e.pin_ages().compaction.count, 1);
        for k in 0..4 {
            put(&e, k, 1); // versions retained by the compaction pin
        }
        if !over_budget {
            e.gc();
            assert_eq!(e.horizons().version, pinned, "held by the compaction pin");
            assert_eq!(e.retention().cancelled_compactions, 0);
            clock.advance(24 * HOUR + Duration::from_nanos(1));
        }
        e.gc(); // pass 1: returns while the build is parked
        assert_eq!(
            e.retention().cancelled_compactions,
            1,
            "over budget {over_budget}"
        );
        assert_eq!(
            e.horizons().version,
            pinned,
            "unchanged until the build cancels"
        );
        resume.send(()).unwrap();
        assert_eq!(task.join().unwrap(), crate::Step::Progress);
        assert_eq!(e.projection_stats().cancelled_builds.load(Relaxed), 1);
        assert_eq!(
            e.pin_ages().compaction.count,
            0,
            "the build dropped its pin"
        );
        e.gc(); // pass 2
        assert_eq!(e.horizons().version, e.visible_ts());
        assert_eq!(e.retention().cancelled_compactions, 1);
        e.gc(); // pass 3
        assert_eq!(e.retention().cancelled_compactions, 1, "counted once");
        assert_eq!(e.projection_stats().compactions.load(Relaxed), 0);
        *s.hooks.compaction_chunk.lock().unwrap() = None;
        e.compact(P);
        e.maintain();
        assert_eq!(
            e.projection_stats().compactions.load(Relaxed),
            1,
            "a later request compacts"
        );
        assert_exact_at(&e, e.visible_ts());
    }
}

/// Exit criterion 7 (saturation), strengthened by the code review of items 6 and 7 (finding
/// 2): W = 16 unpaced writers committing 100-row updates (N = 64 here, so every commit holds
/// more than N entries) plus one writer committing 300-row updates; a requested compaction
/// and a forced rewrite both install, each within `REGISTRATION_ATTEMPTS` (3) registration
/// attempts (the last copies the whole tail), with committers yielding to the waiting install
/// (maintenance priority). An index created under the same load attaches through the
/// handover, and GC's prune installs run against the writers.
#[test]
fn swaps_install_under_saturation() {
    const KEYS: i64 = 16 * 100 + 300;
    let e = engine(EngineConfig {
        // Commit-mutex saturation: with tiny LSM memtables (`NEXDB_LSM_TINY=1`) the writers
        // mostly wait in the write stall before the mutex, so the yield this test waits for
        // does not arise (Phase 13b item 7: pinned to the reference authority).
        row_storage: crate::RowStorage::Reference,
        test: crate::TestHooks {
            work_batch: 64,
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    let mut tx = e.begin();
    for k in 0..KEYS {
        tx.insert(T, row(k, 0)).unwrap();
    }
    tx.commit().unwrap();
    // Phase 24 (review of items 1–2, M2): a second table `u (k, g NOT NULL)` whose `g` the
    // churn writers below keep changing on the same rows, for an index whose prune installs
    // contend with commits of the rows they install.
    let int = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let (u, _) = e
        .create_table(TableDefInput {
            name: "u".to_owned(),
            columns: vec![int("k"), int("g")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut tx = e.begin();
    let u_ids: Vec<nexdb_core::RowId> = (0..100)
        .map(|k| {
            tx.insert(u, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                .unwrap()
        })
        .collect();
    tx.commit().unwrap();
    attach(&e);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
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
                while !done.load(Relaxed) {
                    let mut tx = inner.begin();
                    for k in keys.clone() {
                        if let Some((id, _)) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                            tx.update(T, id, row(k, v)).unwrap();
                        }
                    }
                    let _ = tx.commit();
                    v += 1;
                }
            })
        })
        .collect();
    while e.visible_ts().get() < 200 {
        std::thread::yield_now();
    }
    let s = shared(&e);
    let started = std::time::Instant::now();
    let deadline = |what: &str| {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{what} starved under saturation"
        );
    };
    // Compactions until a committer was seen yielding to a waiting install (the window is
    // short), then a forced rewrite; every swap installs.
    let mut compactions = 0;
    while compactions == 0 || stat(&e.sync_stats().priority_waits) == 0 {
        assert!(e.swap_projection(&s, SwapRequest::Compact { requested: true }));
        compactions += 1;
        deadline("compaction");
    }
    while e.projection_stats().rewrites.load(Relaxed) == 0 {
        e.gc(); // the rewrite rule fires once half the log is reclaimable
        deadline("rewrite");
        std::thread::yield_now();
    }
    // A forced registration on purpose: before every attempt the hook commits 100 inserts
    // (more than N = 64 entries behind), so the third attempt copies the whole tail.
    let forced_before = stat(&e.sync_stats().forced_registrations);
    let mut next = 100_000;
    *s.hooks.before_register.lock().unwrap() = Some(Box::new(move |e| {
        let mut tx = e.begin();
        for k in next..next + 100 {
            tx.insert(T, row(k, 0)).unwrap(); // new keys: no conflict with the writers
        }
        tx.commit().unwrap();
        next += 100;
    }));
    assert!(e.swap_projection(&s, SwapRequest::Compact { requested: true }));
    compactions += 1;
    *s.hooks.before_register.lock().unwrap() = None;
    assert!(
        stat(&e.sync_stats().forced_registrations) > forced_before,
        "the third attempt was forced"
    );
    deadline("forced compaction");
    // A handover attach under the same load, then GC prune installs.
    let (i, _) = e.create_index("i", T, ColumnId::ZERO).unwrap();
    while e.index_lifecycle(i) != Some(RepLifecycle::Attached) {
        e.maintain();
        deadline("index attach");
    }
    // Phase 24 (ADR 0031; review of items 1–2, M2): the writers above never change `k`, so
    // with the dirty-on-change rule their puts leave this index's D empty. The index on
    // `u.g`, attached under the same load, gets two churn writers that patch `g` of the same
    // 100 rows to a new value on every commit, so its prune installs run against commits
    // that change the very rows they install (`prune_rows_skipped` counts the rows changed
    // after their keep-set).
    let (iu, _) = e.create_index("iu", u, ColumnId::new(1)).unwrap();
    while e.index_lifecycle(iu) != Some(RepLifecycle::Attached) {
        e.maintain();
        deadline("index attach");
    }
    for w in 0..2_usize {
        let (inner, done) = (e.inner.clone(), done.clone());
        let ids = u_ids[w * 50..(w + 1) * 50].to_vec();
        writers.push(std::thread::spawn(move || {
            let mut g = 0;
            while !done.load(Relaxed) {
                g += 1;
                let mut tx = inner.begin();
                for id in &ids {
                    tx.update_columns(u, *id, &[(ColumnId::new(1), Value::Int64(g % 7))])
                        .unwrap();
                }
                let _ = tx.commit();
            }
        }));
    }
    let skipped = e.index_stats().prune_rows_skipped.load(Relaxed);
    while stat(&e.sync_stats().prune_installs) == 0 {
        e.gc();
        deadline("index prune");
        std::thread::yield_now();
    }
    eprintln!(
        "prune rows skipped (changed after their keep-set) under the churn: {}",
        e.index_stats().prune_rows_skipped.load(Relaxed) - skipped
    );
    done.store(true, Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    let st = e.sync_stats();
    // `maintain()` (for the index attach) may also run the forced compaction rule.
    let installed = e.projection_stats().compactions.load(Relaxed);
    assert!(installed >= compactions);
    assert_eq!(
        stat(&st.swaps),
        (installed + e.projection_stats().rewrites.load(Relaxed)) as u64
    );
    assert_eq!(stat(&st.swaps_abandoned), 0);
    assert!(
        stat(&st.max_registration_attempts) <= u64::from(REGISTRATION_ATTEMPTS),
        "at most 3 attempts per swap"
    );
    // A forced tail is what arrived during the last catch-up round and the wait for the
    // section: generously, four commits of every writer (17 writers, at most 300 rows each).
    let bound = 17 * 300 * 4;
    assert!(
        stat(&st.max_forced_tail) <= bound,
        "forced tail within {bound}"
    );
    assert!(stat(&st.max_follower_tail) <= bound);
    assert!(stat(&st.attaches) >= 2, "projection and index attached");
    eprintln!(
        "compactions {compactions}, retries {}, forced registrations {} (max tail {}), max rounds {}, priority waits {}, attach retries {}, prune installs {}",
        stat(&st.registration_retries),
        stat(&st.forced_registrations),
        stat(&st.max_forced_tail),
        stat(&st.max_swap_rounds),
        stat(&st.priority_waits),
        stat(&st.attach_retries),
        stat(&st.prune_installs),
    );
    assert_exact_at(&e, e.visible_ts());
    let tx = e.begin_read_only();
    assert_eq!(
        tx.index_lookup(i, &Value::Int64(7)).unwrap(),
        tx.lookup_by_scan(i, &Value::Int64(7)).unwrap()
    );
}

/// Without an executor, `wait_for_coverage` right after a disconnect waits out the rebuild
/// backoff (real clock) instead of asserting that idle maintenance cannot cover.
#[test]
fn waiting_after_a_disconnect_waits_out_the_backoff() {
    quiet_injected_panics();
    let e = engine(EngineConfig {
        test: crate::TestHooks {
            inject_rep_panic: Some((RepId::Projection(P), Timestamp::new(4))),
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0); // commit 3
    attach(&e);
    let failed = put(&e, 1, 1);
    assert_eq!(failed, Timestamp::new(4));
    assert_eq!(shared(&e).rep.lifecycle(), RepLifecycle::Disconnected);
    attach(&e);
    assert_exact_at(&e, e.visible_ts());
}

/// Code review of items 6 and 7, finding 4: waiting for coverage of a `Failed` projection
/// returns `false` (it is not rebuilt until requested) instead of panicking as if idle
/// maintenance could not cover; `rebuild_projection` makes it coverable again.
#[test]
fn waiting_for_a_failed_projection_returns_false() {
    quiet_injected_panics();
    let e = engine(EngineConfig {
        max_rebuilds: 1,
        test: crate::TestHooks {
            inject_rep_panic: Some((RepId::Projection(P), Timestamp::new(4))),
            ..crate::TestHooks::default()
        },
        ..EngineConfig::default()
    });
    put(&e, 0, 0); // commit 3
    attach(&e);
    assert_eq!(put(&e, 1, 1), Timestamp::new(4));
    while e.maintain() == crate::Step::Progress {}
    assert_eq!(shared(&e).rep.lifecycle(), RepLifecycle::Failed);
    assert!(!e.wait_for_coverage(P, e.visible_ts(), Duration::from_secs(5)));
    e.rebuild_projection(P);
    attach(&e);
    assert_exact_at(&e, e.visible_ts());
}
