use super::*;

/// A root's heap bytes are the sum of its positions', a position's
/// count its maps as one index's did, and a published root shares its positions with
/// the writer until the writer's next write copies them (the published one unchanged).
#[test]
fn root_heap_bytes_are_counted_per_position() {
    let e = engine(4);
    for k in 0..50 {
        put(&e, k, k % 5);
    }
    attach(&e);
    let pin = e.begin_read_only();
    put(&e, 1, 4);
    let root = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
    let one = root.position(0).heap_bytes();
    assert!(one > 0);
    let slot = std::mem::size_of::<PositionRoot>();
    assert_eq!(root.heap_bytes(), slot + one);
    let two = IndexRoot {
        positions: vec![root.position(0).clone(), PositionRoot::default()].into(),
        lower: root.lower,
        rows: root.rows,
    };
    assert_eq!(
        two.heap_bytes(),
        2 * slot + one + PositionRoot::default().heap_bytes()
    );
    assert_eq!(IndexRoot::empty(3, Timestamp::ZERO).positions.len(), 3);
    // The published root keeps its bits after the writer's next commit.
    let before: Vec<u64> = root
        .position(0)
        .bitmaps
        .get(&Value::Int64(4))
        .unwrap()
        .iter()
        .collect();
    put(&e, 2, 4);
    let after: Vec<u64> = root
        .position(0)
        .bitmaps
        .get(&Value::Int64(4))
        .unwrap()
        .iter()
        .collect();
    assert_eq!(before, after, "a published root is never written");
    let now = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
    assert!(
        now.position(0)
            .bitmaps
            .get(&Value::Int64(4))
            .unwrap()
            .contains(2)
    );
    drop(pin);
}

/// A banded index `i` on `cat` at `bounds` through `create_bitmap_index` (logged), attached.
fn banded_engine(storage: crate::RowStorage, bounds: &[i64]) -> Engine {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(5)),
        EngineConfig {
            row_storage: storage,
            stream_capacity: 8,
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![col("id"), col("cat")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let bands = rizzdb_core::Bands::new(
        DataType::Int64,
        bounds.iter().map(|b| Value::Int64(*b)).collect(),
    )
    .unwrap();
    let (i, _) = e
        .create_bitmap_index(
            "i",
            T,
            &[rizzdb_core::BitmapColumn {
                column: ColumnId::new(1),
                bands: Some(bands),
            }],
        )
        .unwrap();
    assert_eq!(i, I);
    e
}

/// Every read site of a banded index takes the band. The build
/// equals a band oracle (the test's own bound search); a dirty row is rechecked by band
/// (`dirty_matches`), an own image is matched by band (`own_matches`), the facet counts
/// and the scan paths (`lookup_by_scan`, `facets_by_scan`) count bands; a value that is
/// not a band number of the index is `TypeMismatch`; a prune keeps exactly the bits of
/// the bands its keep-sets hold (`keeps_of`), on every storage.
#[test]
fn banded_reads_and_prunes_take_the_band() {
    use crate::RowStorage;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let e = banded_engine(storage, &[3, 7]);
        // The oracle: the number of bounds ≤ cat.
        let band = |cat: i64| [3, 7].iter().filter(|b| **b <= cat).count() as i64;
        for k in 0..12 {
            put(&e, k, k);
        }
        attach(&e);
        let oracle = |rows: &[(RowId, Row)]| {
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for (_, r) in rows {
                let Value::Int64(c) = r.values()[1] else {
                    unreachable!()
                };
                *counts.entry(Value::Int64(band(c))).or_default() += 1;
            }
            counts.into_iter().collect::<Vec<_>>()
        };
        let image = with_writer(&e, |w| w.image(64));
        for (v, seqs) in &image.bitmaps {
            let Value::Int64(b) = v else { unreachable!() };
            assert_eq!(
                seqs.iter().map(|s| band(*s as i64)).collect::<Vec<_>>(),
                vec![*b; seqs.len()],
                "{storage:?}: the build by band"
            );
        }
        assert_eq!(image.bitmaps.len(), 3, "{storage:?}");
        check_writer(&e);
        // A crossing (key 1: band 0 → 2) and an in-band change (key 4: 4 → 6, band 1).
        let pin = e.begin_read_only();
        put(&e, 1, 9);
        put(&e, 4, 6);
        assert_eq!(
            e.index_dirty_len(I),
            Some(1),
            "{storage:?}: only the crossing"
        );
        assert_eq!(e.index_unchanged_skips(I), Some(1), "{storage:?}");
        let tx = e.begin();
        let ids = |rows: Vec<(RowId, Row)>| rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        let scan = tx.scan(T).unwrap();
        for b in 0..3 {
            let want: Vec<RowId> = scan
                .iter()
                .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if band(c) == b))
                .map(|(id, _)| *id)
                .collect();
            // Key 1 is dirty with bits for bands 0 and 2: the recheck keeps it in band 2.
            assert_eq!(
                ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                want,
                "{storage:?} band {b}"
            );
            assert_eq!(
                ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                want,
                "{storage:?}"
            );
        }
        assert_eq!(tx.facet_counts(I).unwrap(), oracle(&scan), "{storage:?}");
        drop(tx);
        // Own images: key 2 moves to band 2, key 11 to band 0, key 20 is new in band 1.
        let mut tx = e.begin();
        for (k, cat) in [(2, 8), (11, 0), (20, 5)] {
            match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                Some((rid, _)) => tx
                    .update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                    .unwrap(),
                None => {
                    tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                        .unwrap();
                }
            }
        }
        let scan = tx.scan(T).unwrap();
        assert_eq!(
            tx.facet_counts(I).unwrap(),
            oracle(&scan),
            "{storage:?}: own"
        );
        assert_eq!(
            tx.facets_by_scan(I).unwrap(),
            oracle(&scan),
            "{storage:?}: own scan"
        );
        for b in 0..3 {
            assert_eq!(
                ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                "{storage:?}: own band {b}"
            );
        }
        // Not a band number of the index.
        for bad in [Value::Int64(3), Value::Int64(-1), Value::text("x")] {
            assert!(
                matches!(tx.index_lookup(I, &bad), Err(Error::TypeMismatch { .. })),
                "{storage:?}: {bad:?}"
            );
        }
        drop(tx);
        // The prune: under the pin, key 1's band-0 bit is kept (its retained version is
        // in band 0); after the pin, it goes and key 1 leaves D.
        prune_pass(&e, pin.snapshot().read_ts, || {});
        let bits_of_1 = |e: &Engine| {
            with_writer(e, |w| {
                w.image(64)
                    .bitmaps
                    .iter()
                    .filter(|(_, s)| s.contains(&1))
                    .map(|(v, _)| v.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            bits_of_1(&e),
            [Value::Int64(0), Value::Int64(2)],
            "{storage:?}"
        );
        drop(pin);
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(bits_of_1(&e), [Value::Int64(2)], "{storage:?}");
        assert_eq!(e.index_dirty_len(I), Some(0), "{storage:?}");
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
    }
}

/// `IndexShared::default`: a column added with a default and then
/// banded gives the rows stored before the `ADD` (short rows) the default's band.
#[test]
fn short_rows_take_the_default_s_band() {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(6)),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![col("id")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    for k in 0..4 {
        let mut tx = e.begin();
        tx.insert(T, Row::new(vec![Value::Int64(k)])).unwrap();
        tx.commit().unwrap();
    }
    let (n, _) = e.add_column(T, col("n"), Value::Int64(7)).unwrap();
    let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(5)]).unwrap();
    e.create_bitmap_index(
        "i",
        T,
        &[rizzdb_core::BitmapColumn {
            column: n,
            bands: Some(bands),
        }],
    )
    .unwrap();
    assert_eq!(
        shared(&e).default_codes[0],
        Value::Int64(1),
        "7 is in band 1"
    );
    attach(&e);
    let mut tx = e.begin();
    tx.insert(T, Row::new(vec![Value::Int64(9), Value::Int64(2)]))
        .unwrap();
    tx.commit().unwrap();
    let tx = e.begin_read_only();
    let count = |b: i64| tx.index_lookup(I, &Value::Int64(b)).unwrap().len();
    assert_eq!((count(0), count(1)), (1, 4));
    assert_eq!(
        tx.facet_counts(I).unwrap(),
        [(Value::Int64(0), 1), (Value::Int64(1), 4)]
    );
}

/// Dirty-on-change cases one by one (reference storage): a put keeping the
/// value leaves D, the codes and `dirty_inserts` alone and counts a skip; a value change
/// enters D; a put keeping the value of a row already in D is applied as before (no
/// skip, the row moves in D's order); a delete and a re-insert enter D.
#[test]
fn unchanged_puts_leave_the_dirty_set_alone() {
    let e = engine_with(EngineConfig {
        row_storage: crate::RowStorage::Reference,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    put(&e, 1, 5);
    put(&e, 2, 6);
    attach(&e);
    let counts = |e: &Engine| {
        (
            e.index_dirty_len(I).unwrap(),
            e.index_dirty_inserts(I).unwrap(),
            e.index_unchanged_skips(I).unwrap(),
        )
    };
    let (d0, i0, s0) = counts(&e);
    assert_eq!(d0, 0, "built clean");
    put(&e, 1, 5); // same value, outside D
    assert_eq!(counts(&e), (0, i0, s0 + 1));
    check_writer(&e);
    put(&e, 1, 7); // changes
    assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
    let since = |e: &Engine| {
        with_writer(e, |w| {
            w.positions()[0]
                .dirty_since()
                .values()
                .copied()
                .collect::<Vec<_>>()
        })
    };
    let before = since(&e);
    let ts = put(&e, 1, 7); // same value, already in D: applied as before
    assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
    assert_eq!(since(&e), vec![ts], "moved to its newest change");
    assert_ne!(before, vec![ts]);
    delete(&e, 2);
    assert_eq!(counts(&e), (2, i0 + 2, s0 + 1));
    put(&e, 2, 6); // a re-insert (a new row) always changes
    assert_eq!(counts(&e), (3, i0 + 3, s0 + 1));
    check_writer(&e);
    assert!(check_superset(&e, e.visible_ts()));
    assert_eq!(e.index_unchanged_skips(IndexId::new(9)), None);
}

/// Review of item 2, finding 3: an install that changes the root leaves the old root in the
/// synchronous set's retired list (the commit guard frees it after the mutex, ADR-0016
/// amendment 6); the step never drops a `Retired` itself.
#[test]
fn the_install_step_leaves_the_old_root_in_the_set() {
    let e = engine(1_024);
    put(&e, 1, 0);
    attach(&e);
    put(&e, 1, 1); // dirty: bits 0 and 1
    let s = shared(&e);
    let horizon = e.visible_ts();
    for t in e.tables() {
        while t.gc.prune(horizon, 2).more {}
    }
    let batch = {
        let root = s.rep.root.load(&e.locks);
        let Root::Live(root) = &*root else {
            panic!("attached");
        };
        select_batch(root, 0, horizon, &PruneCursor::default(), 8)
    };
    let seqs: Vec<u64> = batch.iter().map(|(_, seq)| *seq).collect();
    let keeps = retained_keeps(&e, &s, horizon, &seqs, 8);
    let mut guard = e.commit_section().unwrap();
    assert!(guard.sync.retired.is_empty(), "a fresh section");
    let outcome = install_step(
        &mut guard.sync,
        RepId::Index(I),
        s.rep.epoch(),
        &s,
        0,
        horizon,
        &batch[..keeps.examined],
        &keeps,
        PruneCursor::default(),
        8,
        &e.locks,
        &e.reps.sync_stats,
    );
    let InstallOutcome::Installed { done, .. } = outcome else {
        panic!("installed: {outcome:?}");
    };
    assert!(done.changed && done.pruned, "{done:?}");
    assert!(
        !guard.sync.retired.is_empty(),
        "the old root waits in the set for the guard"
    );
    drop(guard);
    assert_eq!(e.index_dirty_len(I), Some(0), "the settled row left D");
}

/// Review of item 2, finding 4: a rebuild requested between the batch selection and the
/// install (from the prune hook) makes the install step find no writer of the index: the
/// install is skipped (`prunes_skipped`), nothing is installed or counted as an install, and
/// the pass returns at once.
#[test]
fn a_rebuild_before_the_install_skips_it() {
    let e = engine(1_024);
    put(&e, 1, 0);
    attach(&e);
    put(&e, 1, 1); // dirty: bits 0 and 1
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    e.set_index_prune_hook(
        I,
        Some(Box::new(move |e: &EngineInner, _: &[u64]| {
            c.fetch_add(1, StdRelaxed);
            e.request_rebuild(I);
        })),
    );
    let installs = e.reps.sync_stats.prune_installs.load(StdRelaxed);
    let mut between = 0;
    let pruned = {
        let horizon = e.visible_ts();
        for t in e.tables() {
            while t.gc.prune(horizon, 2).more {}
        }
        e.prune_index(&shared(&e), horizon, &mut || between += 1)
    };
    assert!(!pruned);
    assert_eq!(
        calls.load(StdRelaxed),
        1,
        "one batch, then the pass returned"
    );
    assert_eq!(e.reps.index_stats.prunes_skipped.load(StdRelaxed), 1);
    assert_eq!(between, 0, "no install");
    assert_eq!(e.reps.sync_stats.prune_installs.load(StdRelaxed), installs);
    assert_eq!(shared(&e).prune_installs[0].load(StdRelaxed), 0);
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Registered));
    e.set_index_prune_hook(I, None);
    attach(&e); // rebuilt through the handover
    check_superset(&e, e.visible_ts());
    check_writer(&e);
}

/// Review of item 2, finding 5 (B5): the pass reads its keep-sets with at most `work_batch`
/// versions walked in one authority hold. With `work_batch` 2, two dirty rows of one batch
/// each gain a newer version from the hook (between the batch and the read), so the read
/// examines only the first (2 versions) and the install handles it alone: one bit pruned, one
/// install counted for the position, and no authority hold above 2 items.
#[test]
fn the_keep_set_read_walks_at_most_work_batch_versions() {
    let e = engine_with(EngineConfig {
        lock_stats: true,
        row_storage: crate::RowStorage::Reference,
        test: crate::TestHooks {
            work_batch: 2,
            ..crate::TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    put(&e, 1, 0);
    put(&e, 2, 0);
    attach(&e);
    put(&e, 1, 1);
    put(&e, 2, 1); // both dirty: bits 0 and 1
    let horizon = e.visible_ts();
    for t in e.tables() {
        while t.gc.prune(horizon, 2).more {}
    }
    let once = Arc::new(AtomicUsize::new(0));
    let o = once.clone();
    e.set_index_prune_hook(
        I,
        Some(Box::new(move |e: &EngineInner, seqs: &[u64]| {
            assert_eq!(seqs.len(), 2, "one batch of both rows");
            if o.fetch_add(1, StdRelaxed) == 0 {
                put(e, 1, 2);
                put(e, 2, 2); // a newer version of each, above the horizon
            }
        })),
    );
    let pruned_bits = e.reps.index_stats.bits_pruned.load(StdRelaxed);
    assert!(e.prune_index(&shared(&e), horizon, &mut || {}));
    e.set_index_prune_hook(I, None);
    assert_eq!(once.load(StdRelaxed), 1);
    assert_eq!(
        e.reps.index_stats.bits_pruned.load(StdRelaxed) - pruned_bits,
        1,
        "only the first row was examined"
    );
    assert_eq!(shared(&e).prune_installs[0].load(StdRelaxed), 1);
    let authority = e
        .lock_stats()
        .into_iter()
        .find(|(class, _)| *class == LockClass::Authority)
        .unwrap()
        .1;
    assert!(
        authority.max_work <= 2,
        "{} versions in one authority hold",
        authority.max_work
    );
    check_superset(&e, e.visible_ts());
    check_writer(&e);
}
