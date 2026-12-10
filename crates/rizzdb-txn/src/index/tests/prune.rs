use super::*;

/// With `work_batch` 1–3, the superset invariant and exactness outside D hold after every
/// commit and every prune install, at every pinned snapshot; after complete passes without
/// concurrent commits D equals P0's rule (rows last touched at or below the horizon that
/// are reclaimed or settled leave it); the writer's `latest` and `dirty_values` agree with
/// the authority. Some seeds commit to batch rows between batch selection and keep-set
/// capture (the prune hook): rows changed after their batch are pruned only of bits no
/// retained version needs, and stay dirty.
#[test]
fn slow_per_row_prune_matches_p0_dirty_set() {
    let (mut passes, mut raced, mut kept, mut skipped) = (0, 0, 0, 0);
    for seed in 0..60 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let e = engine(rng.random_range(1..=3));
        let races = seed % 3 == 0;
        if races {
            let mut hook_rng = ChaCha8Rng::seed_from_u64(seed + 1_000);
            e.set_index_prune_hook(
                I,
                Some(Box::new(move |e, batch| {
                    if hook_rng.random_bool(0.3) {
                        let seq = batch[hook_rng.random_range(0..batch.len())];
                        let mut tx = e.begin();
                        let rid = RowId::new(seq);
                        if let Some(row) = tx.get(T, rid).unwrap() {
                            let key = row.values()[0].clone();
                            let cat = Value::Int64(hook_rng.random_range(0..4));
                            tx.update(T, rid, Row::new(vec![key, cat])).unwrap();
                            tx.commit().unwrap();
                        }
                    }
                })),
            );
        }
        let mut pins: Vec<ReadTxn<'_>> = Vec::new();
        let mut next_id = 0_i64;
        attach(&e);
        for _ in 0..60 {
            match rng.random_range(0..10) {
                0..=5 => {
                    let key = rng.random_range(0..next_id.max(1));
                    let cat = rng.random_range(0..3);
                    if rng.random_bool(0.3) {
                        put(&e, next_id, cat);
                        next_id += 1;
                    } else if rng.random_bool(0.2) {
                        delete(&e, key);
                    } else {
                        put(&e, key, cat);
                    }
                    check_superset(&e, e.visible_ts());
                }
                6 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                7 if !pins.is_empty() => {
                    pins.swap_remove(rng.random_range(0..pins.len()));
                }
                _ => {
                    let horizon = e.horizons().version;
                    let before: BTreeMap<u64, Timestamp> =
                        with_writer(&e, |w| w.positions()[0].dirty_since().clone());
                    let visible = e.visible_ts();
                    prune_pass(&e, horizon, || {
                        for pin in &pins {
                            assert!(check_superset(&e, pin.snapshot().read_ts));
                        }
                        assert!(check_superset(&e, e.visible_ts()));
                    });
                    check_writer(&e);
                    if e.visible_ts() != visible {
                        raced += 1;
                        continue; // the hook committed: P0's rule needs a quiet pass
                    }
                    // P0's rule over the whole dirty set, with keep-sets of every row.
                    let all: Vec<u64> = before.keys().copied().collect();
                    let keeps = retained_keeps(&e, &shared(&e), horizon, &all, usize::MAX);
                    let expected: BTreeMap<u64, Timestamp> = before
                        .into_iter()
                        .filter(|(seq, since)| {
                            !(*since <= horizon
                                && keeps
                                    .rows
                                    .get(seq)
                                    .is_none_or(|k| k.as_ref().is_some_and(|k| k.settled)))
                        })
                        .collect();
                    assert_eq!(
                        with_writer(&e, |w| w.positions()[0].dirty_since().clone()),
                        expected,
                        "seed {seed}"
                    );
                    passes += 1;
                }
            }
        }
        let st = &e.reps.index_stats;
        kept += st.bits_kept_for_older.load(StdRelaxed);
        skipped += st.prune_rows_skipped.load(StdRelaxed);
    }
    eprintln!("passes {passes}, raced {raced}, kept for older {kept}, rows skipped {skipped}");
    assert!(passes > 200, "complete passes checked: {passes}");
    assert!(
        raced > 20,
        "passes with commits between batch and keep-sets: {raced}"
    );
    assert!(kept > 5, "bits kept for an older retained version: {kept}");
}

/// The RFC 8.4 per-row rule: a row changed after its keep-set was captured (`dirty_since
/// > C`) is skipped by the install: it stays dirty and keeps every bit, including the one
/// its newer version set (fails with the `dirty_since ≤ C` check removed).
#[test]
fn a_row_changed_after_its_keep_set_is_skipped() {
    let e = engine(1_024);
    put(&e, 1, 0);
    attach(&e);
    put(&e, 1, 1); // dirty: bits 0 and 1
    let horizon = e.visible_ts();
    let s = shared(&e);
    let root = s.rep.covered(&e.locks, horizon).unwrap();
    let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
    drop(root);
    assert_eq!(batch.len(), 1);
    let seqs: Vec<u64> = batch.iter().map(|(_, s)| *s).collect();
    let keeps = retained_keeps(&e, &s, horizon, &seqs, 8);
    put(&e, 1, 2); // after C, applied before the install
    let (_, done) = with_writer(&e, |w| {
        w.install_prune(
            0,
            horizon,
            &batch,
            &keeps,
            PruneCursor::default(),
            8,
            PRUNE_INSTALL_CONTAINERS,
        )
    });
    assert_eq!(done.codes, 0, "skipped: no code handled");
    assert_eq!(e.reps.index_stats.prune_rows_skipped.load(StdRelaxed), 1);
    with_writer(&e, |w| {
        assert!(w.root().positions[0].dirty.contains(seqs[0]), "still dirty");
        for cat in 0..3 {
            assert!(
                w.root()
                    .position(0)
                    .bitmaps
                    .get(&Value::Int64(cat))
                    .is_some_and(|b| b.contains(seqs[0])),
                "bit {cat} kept"
            );
        }
    });
    // Without a newer change, the next pass prunes the old bits and cleans the row.
    e.gc();
    let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
    assert!(!root.position(0).dirty.contains(seqs[0]));
    assert_eq!(
        root.position(0).bitmaps.len(),
        1,
        "only the latest value's bit"
    );
    drop(root);
    check_superset(&e, e.visible_ts());
    check_writer(&e);
}

/// Code review of items 6 and 7, finding 1: a row whose codes are split across two
/// installs of one pass (one code per install) keeps code `11` in the first install; if the
/// second install's keep-set no longer keeps `11` (here a crafted keep-set that reports the
/// row reclaimed), the row must stay in D with its bit, for a later pass to judge the code
/// again (fails without the "every remaining code is kept" check). Through the protocol
/// the keep-set of an unchanged row cannot shrink between installs (see the review log),
/// so this drives `install_prune` directly.
#[test]
fn a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code() {
    let e = engine(1);
    attach(&e);
    put(&e, 1, 11); // code 0
    put(&e, 1, 10); // code 1
    put(&e, 1, 11); // codes {0, 1}, latest 11
    let horizon = e.visible_ts();
    let s = shared(&e);
    let root = s.rep.covered(&e.locks, horizon).unwrap();
    let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
    drop(root);
    let seq = batch[0].1;
    let keeps = retained_keeps(&e, &s, horizon, &[seq], 8);
    let (cursor, done) = with_writer(&e, |w| {
        w.install_prune(0, horizon, &batch, &keeps, PruneCursor::default(), 1, 64)
    });
    assert_eq!(done.codes, 1, "code 0 (11) kept");
    assert!(cursor.in_row(), "split inside the row");
    let reclaimed = Keeps {
        captured: keeps.captured,
        pruned_at: keeps.pruned_at,
        examined: 1,
        rows: BTreeMap::new(),
    };
    let (_, done) = with_writer(&e, |w| {
        w.install_prune(0, horizon, &batch, &reclaimed, cursor, 1, 64)
    });
    assert_eq!(done.codes, 1, "code 1 (10) removed");
    with_writer(&e, |w| {
        assert!(
            w.root().positions[0].dirty.contains(seq),
            "11 is not in the last keep-set"
        );
        assert!(
            w.root()
                .position(0)
                .bitmaps
                .get(&Value::Int64(11))
                .is_some_and(|b| b.contains(seq))
        );
        assert!(
            w.root().positions[0]
                .bitmaps
                .get(&Value::Int64(10))
                .is_none()
        );
    });
    // The next pass, with the real keep-sets, settles the row.
    prune_pass(&e, e.visible_ts(), || {});
    assert!(check_superset(&e, e.visible_ts()));
    check_writer(&e);
    let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
    assert!(!root.position(0).dirty.contains(seq));
}

/// Hot row: one row updated through `values` distinct indexed values under a pin, then the
/// pin released and GC run: every install handles at most `work_batch` codes and copies at
/// most `PRUNE_INSTALL_CONTAINERS` containers, the row stays in D until its last code is
/// handled, superset and exactness hold after every install, and at the end D is empty and
/// only the latest value's bit of the row is left (P0's rule). With `companions`, every
/// value is also held by another row of the same 2^16 chunk, so removing the hot row's bit
/// copies a container instead of dropping an emptied chunk. Returns the installs.
fn hot_row(work_batch: usize, values: i64, companions: bool) -> u64 {
    let e = engine(work_batch);
    put(&e, 0, 0);
    put(&e, 1, 0);
    if companions {
        let mut tx = e.begin();
        for v in 1..=values {
            tx.insert(
                T,
                Row::new(vec![Value::Int64(1_000_000 + v), Value::Int64(v)]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    attach(&e);
    let pin = e.begin_read_only();
    for v in 1..=values {
        put(&e, 0, v);
    }
    check_superset(&e, e.visible_ts());
    drop(pin);
    let horizon = e.horizons().version;
    let installs_before = e.reps.sync_stats.prune_installs.load(StdRelaxed);
    let mut installs = 0;
    let s = shared(&e);
    prune_pass(&e, horizon, || {
        installs += 1;
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        let left = with_writer(&e, |w| {
            w.positions()[0].dirty_values().get(&0).map(BTreeSet::len)
        });
        assert_eq!(
            root.position(0).dirty.contains(0),
            left.is_some(),
            "the row stays in D until its last code"
        );
        drop(root);
        assert!(check_superset(&e, e.visible_ts()));
    });
    let st = &e.reps.sync_stats;
    assert_eq!(
        st.prune_installs.load(StdRelaxed) - installs_before,
        installs
    );
    assert!(st.max_prune_install.load(StdRelaxed) <= work_batch as u64);
    assert!(st.max_prune_containers.load(StdRelaxed) <= PRUNE_INSTALL_CONTAINERS);
    let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
    assert!(
        root.position(0).dirty.is_empty(),
        "settled after the last code"
    );
    let holding: Vec<&Value> = root
        .position(0)
        .bitmaps
        .iter()
        .filter(|(_, b)| b.contains(0))
        .map(|(v, _)| v)
        .collect();
    assert_eq!(
        holding,
        vec![&Value::Int64(values)],
        "only the latest value"
    );
    drop(root);
    check_writer(&e);
    installs
}

/// The hot row with the code bound limiting (`work_batch = 7`).
#[test]
fn hot_row_prune_installs_are_bounded_in_codes() {
    for companions in [false, true] {
        let installs = hot_row(7, 300, companions);
        assert!(installs >= 301 / 7, "about values / 7 installs: {installs}");
    }
}

/// The hot row with the container bound limiting (`work_batch = 1 024`): each removal from
/// a distinct value's bitmap copies one container, so about values / 64 installs.
#[test]
fn slow_hot_row_prune_installs_are_bounded_in_containers() {
    let installs = hot_row(1_024, 2_000, true);
    assert!(
        installs >= 2_000 / PRUNE_INSTALL_CONTAINERS,
        "about values / 64 installs: {installs}"
    );
}

/// `ValueCodes` capacity: with a test cap of 4 codes the fifth distinct value fails the
/// apply, which disconnects the index (the commit succeeds, the engine is not poisoned).
#[test]
fn exhausted_value_codes_disconnect_the_index() {
    quiet_injected_panics();
    let e = engine_with(EngineConfig {
        test: crate::TestHooks {
            max_index_codes: 4,
            ..crate::TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    attach(&e);
    for v in 0..4 {
        put(&e, v, v);
    }
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&e, 9, 9)));
    assert!(caught.is_ok(), "the commit succeeds");
    assert!(!e.poisoned());
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
    assert_eq!(e.reps.index_stats.disconnects.load(StdRelaxed), 1);
    assert_eq!(
        e.begin()
            .get_by_pk(T, &[Value::Int64(9)])
            .unwrap()
            .unwrap()
            .1
            .values()[1],
        Value::Int64(9)
    );
}

/// The index task prunes a position when its D is large (`|D_p| > max(4 096, rows / 8)`
/// per position), at the version horizon GC last pruned the authorities at, loaded fresh at
/// every pass: here GC skipped
/// the index (its maintenance mutex was held) after publishing the horizon. Below the
/// trigger, and when nothing is prunable, the step is idle.
#[test]
fn slow_the_index_task_prunes_a_large_dirty_set_at_the_version_horizon() {
    let e = engine(1_024);
    let rows = 5_000;
    {
        let mut tx = e.begin();
        for k in 0..rows {
            tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    attach(&e);
    let update = |e: &Engine, keys: std::ops::Range<i64>, cat: i64| {
        let mut tx = e.begin();
        for k in keys {
            let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
            tx.update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                .unwrap();
        }
        tx.commit().unwrap();
    };
    let dirty = |e: &Engine| {
        shared(e)
            .rep
            .covered(&e.locks, e.visible_ts())
            .unwrap()
            .position(0)
            .dirty
            .len()
    };
    update(&e, 0..100, 1);
    let held = e.read_at(e.visible_ts()).unwrap();
    update(&e, 100..rows, 1);
    assert_eq!(dirty(&e), rows as u64);
    let gc_without_the_index = |e: &Engine| {
        let mutex = e.rep_mutex(RepId::Index(I)).unwrap();
        let _busy = mutex.lock().unwrap();
        e.gc(); // publishes the version horizon, skips the busy index
    };
    gc_without_the_index(&e);
    assert_eq!(e.reps.index_stats.prunes_busy.load(StdRelaxed), 1);
    assert_eq!(
        e.snapshots.version_horizon.load(Ordering::Acquire),
        held.snapshot().read_ts.get()
    );
    // Only the 100 rows changed at or below the held horizon are prunable.
    assert_eq!(e.maintain(), crate::Step::Progress);
    assert_eq!(dirty(&e), (rows - 100) as u64);
    // `maintain()` also steps LSM storage: settle it first.
    e.maintain_storage();
    assert_eq!(
        e.maintain(),
        crate::Step::Idle,
        "nothing more at this horizon"
    );
    assert!(check_superset(&e, held.snapshot().read_ts));
    drop(held);
    gc_without_the_index(&e);
    assert_eq!(e.maintain(), crate::Step::Progress, "the fresh horizon");
    assert_eq!(dirty(&e), 0);
    assert!(check_superset(&e, e.visible_ts()));
    check_writer(&e);
    // Below the trigger: no pass.
    update(&e, 0..100, 2);
    gc_without_the_index(&e);
    let passes = e.reps.index_stats.size_prunes.load(StdRelaxed);
    e.maintain_storage();
    assert_eq!(e.maintain(), crate::Step::Idle);
    assert_eq!(e.reps.index_stats.size_prunes.load(StdRelaxed), passes);
    assert_eq!(dirty(&e), 100);
}

/// `dirty_inserts` counts rows entering D, once per row until a prune
/// settles it; a row already in D adds nothing.
#[test]
fn dirty_inserts_count_rows_entering_d() {
    let e = engine(1_024);
    put(&e, 1, 0);
    put(&e, 2, 0);
    attach(&e);
    let start = e.index_dirty_inserts(I).unwrap();
    put(&e, 1, 1);
    put(&e, 1, 2); // already in D
    assert_eq!(e.index_dirty_inserts(I), Some(start + 1));
    put(&e, 2, 1);
    delete(&e, 2); // already in D
    assert_eq!(e.index_dirty_inserts(I), Some(start + 2));
    prune_pass(&e, e.visible_ts(), || {});
    assert_eq!(e.index_dirty_len(I), Some(0));
    put(&e, 1, 3); // left D, enters again
    assert_eq!(e.index_dirty_inserts(I), Some(start + 3));
    assert_eq!(e.index_dirty_inserts(IndexId::new(9)), None);
}
