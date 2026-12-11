use super::*;

/// ADR-0031, on the reference, LSM and column-primary storages: random
/// full-row updates and patches that keep or change `cat`, patches of another column,
/// deletes, re-inserts, commits of one to three rows, read-only transactions pinned at
/// past snapshots, and complete prune passes at the oldest pin. After every commit D,
/// `dirty_inserts` and `unchanged_skips` equal a model of the rule (a row enters D only
/// when its value changes, or on an insert or a delete; a row in D stays applied as
/// before; a prune keeps the rows changed after its horizon and, with no pin, empties
/// D), `check_writer` (with the full `check_rules`) passes, and at the visible snapshot
/// and every pinned one the root covers the superset check passes and each value's
/// lookup equals a filtered scan (review of items 1–2, M1). Seeds through
/// `for_each_seed`, not proptest (spec note 4).
#[test]
fn slow_dirty_on_change_matches_a_model_on_every_storage() {
    use crate::RowStorage;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        rizzdb_seed::for_each_seed(4, |seed| {
            dirty_on_change_history(storage, seed, false);
        });
    }
}

/// Banded dirty-on-change (`apply_mutation`, `unchanged`, the build, the prune's keep-sets):
/// the same model with the index **banded** at `[1]` (`cat` 0 is band 0, `cat` 1 and 2
/// band 1, computed by the model's own comparison), created through `create_bitmap_index`
/// (logged). A put or patch that keeps the band is skipped and counted even when `cat`
/// changes; a crossing enters D; lookups by band equal a filtered scan.
#[test]
fn slow_dirty_on_change_by_band_matches_a_model_on_every_storage() {
    use crate::RowStorage;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        rizzdb_seed::for_each_seed(4, |seed| {
            dirty_on_change_history(storage, seed, true);
        });
    }
}

fn dirty_on_change_history(storage: crate::RowStorage, seed: u64, banded: bool) {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(seed)),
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
        columns: vec![col("id"), col("cat"), col("w")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    if banded {
        let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[rizzdb_core::BitmapColumn {
                column: ColumnId::new(1),
                bands: Some(bands),
            }],
        )
        .unwrap();
    } else {
        e.create_index("i", T, ColumnId::new(1)).unwrap();
    }
    attach(&e);
    // The model's code of a `cat`: the value, or its band (its own comparison).
    let code = |cat: i64| if banded { i64::from(cat >= 1) } else { cat };
    let codes = if banded { 0..2 } else { 0..3 };
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    // The model: key -> (RowId, cat) of live rows; D as sequence -> the timestamp of the
    // row's newest applied mutation; the counters.
    let mut live: BTreeMap<i64, (RowId, i64)> = BTreeMap::new();
    let mut d: BTreeMap<u64, Timestamp> = BTreeMap::new();
    let (mut inserts, mut skips) = (0_u64, 0_u64);
    let (inserts0, skips0) = (
        e.index_dirty_inserts(I).unwrap(),
        e.index_unchanged_skips(I).unwrap(),
    );
    let row = |k: i64, cat: i64, w: i64| {
        Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
    };
    // Review of items 1–2 (M1): read-only transactions pinned at past snapshots, held
    // across commits and prunes; every snapshot the root still covers is checked.
    let mut pins: Vec<crate::Txn<'_>> = Vec::new();
    let (mut kept, mut changed, mut other, mut multi, mut checked_pins) = (0, 0, 0, 0, 0);
    for _ in 0..200 {
        let mut tx = e.begin();
        // One to three distinct keys per commit.
        let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
            .map(|_| rng.random_range(0..24_i64))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        multi += usize::from(keys.len() > 1);
        let mut applied: Vec<u64> = Vec::new();
        for k in keys {
            let cat = rng.random_range(0..3_i64);
            match (live.get(&k).copied(), rng.random_range(0..10)) {
                (None, _) => {
                    let id = tx.insert(T, row(k, cat, 0)).unwrap();
                    live.insert(k, (id, cat));
                    applied.push(id.sequence);
                }
                (Some((id, _)), 0) => {
                    tx.delete(T, id).unwrap();
                    live.remove(&k);
                    applied.push(id.sequence);
                }
                (Some((id, _)), 1..=2) => {
                    // A patch of another column: never a change, never a counted skip.
                    tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(cat))])
                        .unwrap();
                    other += 1;
                }
                (Some((id, old)), n) => {
                    if n < 6 {
                        tx.update(T, id, row(k, cat, n)).unwrap();
                    } else {
                        tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                            .unwrap();
                    }
                    live.insert(k, (id, cat));
                    if d.contains_key(&id.sequence) {
                        applied.push(id.sequence); // a row in D is applied as before
                    } else if code(old) == code(cat) {
                        skips += 1;
                        kept += 1;
                    } else {
                        applied.push(id.sequence);
                        changed += 1;
                    }
                }
            }
        }
        let ts = tx.commit().unwrap().unwrap();
        for seq in applied {
            if d.insert(seq, ts).is_none() {
                inserts += 1;
            }
        }
        if pins.len() < 3 && rng.random_bool(0.1) {
            pins.push(e.begin_read_only());
        }
        if !pins.is_empty() && rng.random_bool(0.25) {
            pins.swap_remove(rng.random_range(0..pins.len()));
        }
        if rng.random_bool(0.2) {
            // A complete prune at the oldest pinned snapshot (the visible one without a
            // pin): D keeps every row changed after the horizon and only rows of the
            // model's D; with no pin it empties.
            let horizon = pins
                .iter()
                .map(|p| p.snapshot().read_ts)
                .min()
                .unwrap_or_else(|| e.visible_ts());
            prune_pass(&e, horizon, || {});
            let after: BTreeSet<u64> = with_writer(&e, |w| {
                w.positions()[0].dirty_values().keys().copied().collect()
            });
            assert!(
                after.iter().all(|seq| d.contains_key(seq)),
                "{storage:?} seed {seed}: D after the prune within the model's"
            );
            assert!(
                d.iter()
                    .filter(|(_, t)| **t > horizon)
                    .all(|(seq, _)| after.contains(seq)),
                "{storage:?} seed {seed}: rows changed after the horizon stay in D"
            );
            if pins.is_empty() {
                assert!(after.is_empty(), "{storage:?} seed {seed}: D empties");
            }
            d.retain(|seq, _| after.contains(seq));
        }
        let dirty: BTreeSet<u64> = with_writer(&e, |w| {
            w.positions()[0].dirty_values().keys().copied().collect()
        });
        assert_eq!(
            dirty,
            d.keys().copied().collect::<BTreeSet<_>>(),
            "{storage:?} seed {seed}: D"
        );
        assert_eq!(
            e.index_dirty_inserts(I).unwrap() - inserts0,
            inserts,
            "{storage:?} seed {seed}: dirty_inserts"
        );
        assert_eq!(
            e.index_unchanged_skips(I).unwrap() - skips0,
            skips,
            "{storage:?} seed {seed}: unchanged skips"
        );
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        // Every pinned snapshot the root covers: superset and exactness outside D, and
        // each value's lookup equals a filtered scan at that snapshot.
        for pin in &pins {
            let at = pin.snapshot().read_ts;
            if !check_superset(&e, at) {
                continue;
            }
            checked_pins += 1;
            let rows = pin.scan(T).unwrap();
            for v in codes.clone() {
                let got: Vec<RowId> = pin
                    .index_lookup(I, &Value::Int64(v))
                    .unwrap()
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let want: Vec<RowId> = rows
                    .iter()
                    .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if code(c) == v))
                    .map(|(id, _)| *id)
                    .collect();
                assert_eq!(got, want, "{storage:?} seed {seed}: cat {v} at {at}");
            }
        }
    }
    assert!(
        kept >= 10 && changed >= 10 && other >= 10 && multi >= 50 && checked_pins >= 5,
        "{storage:?} seed {seed}: {kept} kept, {changed} changed, {other} other-column \
         patches, {multi} multi-row commits, {checked_pins} pinned checks"
    );
}

/// A two-position index (`cat` banded at `[1]`, then `w`
/// unbanded) against a model with one D per position, on every storage: each position
/// applies only when its own code changes (a put, a patch naming its column, an insert or
/// a delete); a patch of the other position's column leaves it untouched with nothing
/// counted (review round 1 H2); the per-position dirty-insert and skip counters equal the
/// model's; one apply per commit; `check_writer` and the superset rule hold per position,
/// at the visible snapshot and at pins. Item 4c: each prune pass prunes every position,
/// keeping in `D_p` exactly the rows the model allows (those changed after the horizon
/// stay), and with no pin it empties every D.
#[test]
fn slow_two_positions_match_a_model_of_one_dirty_set_each() {
    use crate::RowStorage;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        rizzdb_seed::for_each_seed(4, |seed| two_position_history(storage, seed));
    }
}

#[allow(clippy::needless_range_loop)] // `p` indexes the model and the writer alike
fn two_position_history(storage: crate::RowStorage, seed: u64) {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(seed)),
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
        columns: vec![col("id"), col("cat"), col("w")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
    e.create_bitmap_index(
        "i",
        T,
        &[
            rizzdb_core::BitmapColumn {
                column: ColumnId::new(1),
                bands: Some(bands),
            },
            rizzdb_core::BitmapColumn::plain(ColumnId::new(2)),
        ],
    )
    .unwrap();
    attach(&e);
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    // The model: key -> (RowId, [cat band, w]); per position D (sequence -> ts) and the
    // counters.
    let band = |cat: i64| i64::from(cat >= 1);
    let mut live: BTreeMap<i64, (RowId, [i64; 2])> = BTreeMap::new();
    let mut d: [BTreeMap<u64, Timestamp>; 2] = Default::default();
    let (mut inserts, mut skips) = ([0_u64; 2], [0_u64; 2]);
    let by_position = |e: &Engine| {
        let v = |x: Vec<u64>| [x[0], x[1]];
        (
            v(e.index_dirty_inserts_by_position(I).unwrap()),
            v(e.index_unchanged_skips_by_position(I).unwrap()),
        )
    };
    let (inserts0, skips0) = by_position(&e);
    let row = |k: i64, cat: i64, w: i64| {
        Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
    };
    let mut pins: Vec<crate::Txn<'_>> = Vec::new();
    let (mut one_named, mut both, mut checked_pins, mut pruned) = (0, 0, 0, 0);
    for _ in 0..200 {
        let applies0 = e.reps.index_stats.apply_commits.load(StdRelaxed);
        let mut tx = e.begin();
        let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
            .map(|_| rng.random_range(0..24_i64))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        // Per position, the rows the commit applies.
        let mut applied: [Vec<u64>; 2] = Default::default();
        for k in keys {
            let (cat, w) = (rng.random_range(0..3_i64), rng.random_range(0..3_i64));
            match (live.get(&k).copied(), rng.random_range(0..10)) {
                (None, _) => {
                    let id = tx.insert(T, row(k, cat, w)).unwrap();
                    live.insert(k, (id, [band(cat), w]));
                    applied[0].push(id.sequence);
                    applied[1].push(id.sequence);
                }
                (Some((id, _)), 0) => {
                    tx.delete(T, id).unwrap();
                    live.remove(&k);
                    applied[0].push(id.sequence);
                    applied[1].push(id.sequence);
                }
                (Some((id, old)), n) => {
                    // 1–3: patch `cat` only; 4–6: patch `w` only; 7–9: a full put.
                    let new = match n {
                        1..=3 => {
                            tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                                .unwrap();
                            one_named += 1;
                            [Some(band(cat)), None]
                        }
                        4..=6 => {
                            tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(w))])
                                .unwrap();
                            one_named += 1;
                            [None, Some(w)]
                        }
                        _ => {
                            tx.update(T, id, row(k, cat, w)).unwrap();
                            both += 1;
                            [Some(band(cat)), Some(w)]
                        }
                    };
                    let mut codes = old;
                    for p in 0..2 {
                        let Some(code) = new[p] else {
                            continue; // not named: untouched, nothing counted
                        };
                        codes[p] = code;
                        if d[p].contains_key(&id.sequence) || old[p] != code {
                            applied[p].push(id.sequence);
                        } else {
                            skips[p] += 1;
                        }
                    }
                    live.insert(k, (id, codes));
                }
            }
        }
        let ts = tx.commit().unwrap().unwrap();
        assert_eq!(
            e.reps.index_stats.apply_commits.load(StdRelaxed) - applies0,
            1,
            "{storage:?} seed {seed}: one apply per commit"
        );
        for p in 0..2 {
            for seq in &applied[p] {
                if d[p].insert(*seq, ts).is_none() {
                    inserts[p] += 1;
                }
            }
        }
        if pins.len() < 3 && rng.random_bool(0.1) {
            pins.push(e.begin_read_only());
        }
        if !pins.is_empty() && rng.random_bool(0.25) {
            pins.swap_remove(rng.random_range(0..pins.len()));
        }
        if rng.random_bool(0.2) {
            let horizon = pins
                .iter()
                .map(|p| p.snapshot().read_ts)
                .min()
                .unwrap_or_else(|| e.visible_ts());
            prune_pass(&e, horizon, || {});
            // Item 4c: every position is pruned, each by its own batch and keep-sets.
            for p in 0..2 {
                let after: BTreeSet<u64> = with_writer(&e, |w| {
                    w.positions()[p].dirty_values().keys().copied().collect()
                });
                assert!(
                    after.iter().all(|seq| d[p].contains_key(seq)),
                    "{storage:?} seed {seed}: D_{p} after the prune within the model's"
                );
                assert!(
                    d[p].iter()
                        .filter(|(_, t)| **t > horizon)
                        .all(|(seq, _)| after.contains(seq)),
                    "{storage:?} seed {seed}: rows changed after the horizon stay in D_{p}"
                );
                if pins.is_empty() {
                    assert!(after.is_empty(), "{storage:?} seed {seed}: D_{p} empties");
                }
                d[p].retain(|seq, _| after.contains(seq));
            }
            pruned += 1;
        }
        for p in 0..2 {
            let dirty: BTreeSet<u64> = with_writer(&e, |w| {
                w.positions()[p].dirty_values().keys().copied().collect()
            });
            assert_eq!(
                dirty,
                d[p].keys().copied().collect::<BTreeSet<_>>(),
                "{storage:?} seed {seed}: D_{p}"
            );
            // D_p's order: each row at its newest applied change.
            let since: BTreeMap<u64, Timestamp> =
                with_writer(&e, |w| w.positions()[p].dirty_since().clone());
            assert_eq!(since, d[p], "{storage:?} seed {seed}: dirty_since of D_{p}");
        }
        let (ins, sk) = by_position(&e);
        for p in 0..2 {
            assert_eq!(
                ins[p] - inserts0[p],
                inserts[p],
                "{storage:?} seed {seed}: inserts {p}"
            );
            assert_eq!(
                sk[p] - skips0[p],
                skips[p],
                "{storage:?} seed {seed}: skips {p}"
            );
        }
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        for pin in &pins {
            checked_pins += usize::from(check_superset(&e, pin.snapshot().read_ts));
        }
    }
    assert!(
        one_named >= 30 && both >= 20 && checked_pins >= 5 && pruned >= 10,
        "{storage:?} seed {seed}: {one_named} one-column patches, {both} puts, \
         {checked_pins} pinned checks"
    );
}

/// The size trigger is per position, so the index task
/// prunes only a position whose D is large (`D_w` above 4 096 rows, `D_cat` of three rows
/// is left); a prune of a banded position under a pin keeps both bands of a row that
/// crossed (its retained version's band), and after the pin only the latest band; an
/// install raises the index-wide `lower`.
#[test]
fn slow_prunes_run_per_position_with_their_own_trigger() {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(8)),
        EngineConfig {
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
        columns: vec![col("id"), col("cat"), col("w")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let rows = 4_200_i64;
    let row = |k: i64, cat: i64, w: i64| {
        Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
    };
    for start in (0..rows).step_by(1_000) {
        let mut tx = e.begin();
        for k in start..(start + 1_000).min(rows) {
            tx.insert(T, row(k, 0, 0)).unwrap();
        }
        tx.commit().unwrap();
    }
    let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
    e.create_bitmap_index(
        "i",
        T,
        &[
            rizzdb_core::BitmapColumn::plain(ColumnId::new(1)),
            rizzdb_core::BitmapColumn {
                column: ColumnId::new(2),
                bands: Some(bands),
            },
        ],
    )
    .unwrap();
    attach(&e);
    let pin = e.begin_read_only();
    // Every row's `w` crosses (0 → 20: band 0 → 1); three rows' `cat` changes.
    for start in (0..rows).step_by(1_000) {
        let mut tx = e.begin();
        for k in start..(start + 1_000).min(rows) {
            let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
            let cat = i64::from(k < 3);
            tx.update(T, rid, row(k, cat, 20)).unwrap();
        }
        tx.commit().unwrap();
    }
    let lens = |e: &Engine| {
        with_writer(e, |w| {
            w.positions()
                .iter()
                .map(|p| p.dirty_values().len())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(lens(&e), [3, rows as usize]);
    let bits_of = |e: &Engine, seq: u64| {
        let root = shared(e).rep.covered(&e.locks, e.visible_ts()).unwrap();
        root.position(1)
            .bitmaps
            .iter()
            .filter(|(_, b)| b.contains(seq))
            .map(|(v, _)| v.clone())
            .collect::<Vec<_>>()
    };
    // Under the pin: the crossing rows keep the bits of both bands.
    prune_pass(&e, pin.snapshot().read_ts, || {});
    assert_eq!(bits_of(&e, 100), [Value::Int64(0), Value::Int64(1)]);
    assert_eq!(lens(&e), [3, rows as usize]);
    assert!(check_superset(&e, pin.snapshot().read_ts));
    drop(pin);
    // The index task at the version horizon: only `D_w` is above the trigger.
    let horizon = e.visible_ts();
    for t in e.tables() {
        while t.gc.prune(horizon, 2).more {}
    }
    e.snapshots.version_horizon.store(horizon.get(), StdRelaxed);
    let size_prunes = e.reps.index_stats.size_prunes.load(StdRelaxed);
    assert_eq!(
        e.maintain_one(rizzdb_index::rep::RepId::Index(shared(&e).def.id)),
        crate::Step::Progress
    );
    assert_eq!(
        e.reps.index_stats.size_prunes.load(StdRelaxed),
        size_prunes + 1
    );
    assert_eq!(
        lens(&e),
        [3, 0],
        "position w pruned, cat left (below its trigger)"
    );
    assert_eq!(bits_of(&e, 100), [Value::Int64(1)], "only the latest band");
    let root = shared(&e).rep.covered(&e.locks, horizon).unwrap();
    assert_eq!(
        root.lower, horizon,
        "the install raised the index-wide lower"
    );
    drop(root);
    check_writer(&e);
    assert!(check_superset(&e, e.visible_ts()));
    // GC's pass prunes every position.
    prune_pass(&e, horizon, || {});
    assert_eq!(lens(&e), [0, 0]);
    check_writer(&e);
}

/// A seven-position index (two banded) built by one scan
/// (`build_rows_read` equals the table's visible rows), one apply per commit, and the
/// per-position patch rule (review round 1 H2): a patch of `stock` on a row in `D_price`
/// leaves `D_price`, the row's `dirty_since` and `dirty_by_ts` key at `price` and the
/// `price` counters unchanged, live and through `replay_exact`.
#[test]
fn seven_positions_one_scan_one_apply_and_the_patch_rule() {
    let e = Engine::create(
        std::sync::Arc::new(SimVfs::new(7)),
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
    // id, brand, category, color, size, material, price, stock
    let names = [
        "id", "brand", "category", "color", "size", "material", "price", "stock",
    ];
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: names.iter().map(|n| col(n)).collect(),
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let bands = |b: &[i64]| {
        rizzdb_core::Bands::new(
            DataType::Int64,
            b.iter().map(|v| Value::Int64(*v)).collect(),
        )
        .unwrap()
    };
    let mut positions: Vec<rizzdb_core::BitmapColumn> = (1..=5)
        .map(|c| rizzdb_core::BitmapColumn::plain(ColumnId::new(c)))
        .collect();
    positions.push(rizzdb_core::BitmapColumn {
        column: ColumnId::new(6),
        bands: Some(bands(&[100, 200])),
    });
    positions.push(rizzdb_core::BitmapColumn {
        column: ColumnId::new(7),
        bands: Some(bands(&[1])),
    });
    let (price, stock) = (5, 6);
    let row = |k: i64, price: i64, stock: i64| {
        Row::new(
            [k, k % 3, k % 5, k % 7, k % 2, k % 4, price, stock]
                .map(Value::Int64)
                .to_vec(),
        )
    };
    for k in 0..40 {
        let mut tx = e.begin();
        tx.insert(T, row(k, 50 * k, k % 10)).unwrap();
        tx.commit().unwrap();
    }
    let read0 = e.reps.index_stats.build_rows_read.load(StdRelaxed);
    e.create_bitmap_index("facets", T, &positions).unwrap();
    attach(&e);
    assert_eq!(
        e.reps.index_stats.build_rows_read.load(StdRelaxed) - read0,
        40,
        "one build scan for seven positions"
    );
    check_writer(&e);
    // Key 1's price crosses (50 → 250: band 0 → 2) under a pin: D_price holds it.
    let pin = e.begin_read_only();
    let applies0 = e.reps.index_stats.apply_commits.load(StdRelaxed);
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
    tx.update_columns(T, rid, &[(ColumnId::new(6), Value::Int64(250))])
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        e.reps.index_stats.apply_commits.load(StdRelaxed) - applies0,
        1
    );
    let seq = rid.sequence;
    let at_price = |e: &Engine| {
        with_writer(e, |w| {
            (
                w.positions()[price].dirty_since().get(&seq).copied(),
                w.root().positions[price]
                    .dirty_by_ts
                    .iter()
                    .map(|(k, ())| *k)
                    .collect::<Vec<_>>(),
                w.positions()[price].dirty_values().get(&seq).cloned(),
            )
        })
    };
    let dirty_lens = |e: &Engine| {
        with_writer(e, |w| {
            w.positions()
                .iter()
                .map(|p| p.dirty_values().len())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0], "only D_price");
    let before = at_price(&e);
    let counters = |e: &Engine| {
        (
            e.index_dirty_inserts_by_position(I).unwrap(),
            e.index_unchanged_skips_by_position(I).unwrap(),
        )
    };
    let (ins0, sk0) = counters(&e);
    // A stock patch (1 → 8: the same band) on that row.
    let mut tx = e.begin();
    tx.update_columns(T, rid, &[(ColumnId::new(7), Value::Int64(8))])
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        at_price(&e),
        before,
        "D_price, dirty_since and dirty_by_ts unchanged"
    );
    let (ins1, sk1) = counters(&e);
    assert_eq!(ins1, ins0, "no row entered any D");
    assert_eq!(sk1[price], sk0[price], "no skip counted at price");
    assert_eq!(
        sk1[stock],
        sk0[stock] + 1,
        "the in-band stock patch skipped at stock"
    );
    assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0]);
    check_writer(&e);
    // The same rule in `replay_exact` (review of items 4a–4b): a stock patch replayed into
    // the attached writer leaves position price exactly as it was, by value (bitmaps, D,
    // dirty codes, latest values) and `dirty_since`, both for the row in `D_price` and for
    // a row outside it (key 2), while stock replays its crossing.
    let patch = |row_id: RowId, stock_value: i64| RowMutation {
        table: T,
        row_id,
        op: MutationOp::Patch {
            base_ts: e.visible_ts(),
            slots: vec![(ColumnId::new(7), Value::Int64(stock_value))],
        },
    };
    let (other, _) = e.begin().get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
    let record = CommitRecord {
        commit_ts: e.visible_ts().next(),
        txn_id: rizzdb_core::TxnId::new(999),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        mutations: vec![patch(rid, 0), patch(other, 0)],
    };
    with_writer(&e, |w| {
        let price_state = |w: &IndexWriter| {
            (
                w.image_at(price, 64),
                w.positions()[price].dirty_since().clone(),
            )
        };
        let before = price_state(w);
        assert!(before.0.dirty.contains(&seq) && !before.0.dirty.contains(&other.sequence));
        w.replay_exact(&record, &[None, None]).unwrap();
        assert_eq!(price_state(w), before, "replay: price untouched");
        // Stock crossed to band 0 for both rows in the replay.
        for s in [seq, other.sequence] {
            assert_eq!(
                w.image_at(stock, 64).latest.get(&s),
                Some(&Value::Int64(0)),
                "row {s}"
            );
        }
    });
    drop(pin);
}

/// A two-position writer (`cat` banded at `[1]`, `w`)
/// built at `Tb`, then `replay_exact` of every later commit (puts, deletes, inserts and
/// patches of either column, without images) and the settle, equals a fresh build at
/// `visible_ts` at both positions.
#[test]
fn two_positions_replay_and_settle_equal_a_fresh_build() {
    let vfs = std::sync::Arc::new(SimVfs::new(12));
    let e = Engine::create(
        vfs.clone(),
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
        columns: vec![col("id"), col("cat"), col("w")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let row = |k: i64, cat: i64, w: i64| {
        Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
    };
    for k in 0..10 {
        let mut tx = e.begin();
        tx.insert(T, row(k, k % 3, k % 4)).unwrap();
        tx.commit().unwrap();
    }
    let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
    e.create_bitmap_index(
        "i",
        T,
        &[
            rizzdb_core::BitmapColumn {
                column: ColumnId::new(1),
                bands: Some(bands),
            },
            rizzdb_core::BitmapColumn::plain(ColumnId::new(2)),
        ],
    )
    .unwrap();
    let build = |e: &Engine, at: Timestamp| {
        let mut w = IndexBuild {
            shared: shared(e),
            stats: e.reps.index_stats.clone(),
            limit: u32::MAX - 1,
        }
        .build(e, at)
        .unwrap();
        let w: &mut IndexWriter = w.index_writer().unwrap();
        std::mem::replace(
            w,
            IndexWriter::for_tests(shared(e), e.reps.index_stats.clone(), T, 1, at),
        )
    };
    let tb = e.visible_ts();
    let mut w = build(&e, tb);
    let mut rng = ChaCha8Rng::seed_from_u64(12);
    for _ in 0..60 {
        let mut tx = e.begin();
        let k = rng.random_range(0..14_i64);
        match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
            None => {
                tx.insert(T, row(k, rng.random_range(0..3), rng.random_range(0..4)))
                    .unwrap();
            }
            Some((rid, _)) => match rng.random_range(0..4) {
                0 => tx.delete(T, rid).unwrap(),
                1 => tx
                    .update_columns(
                        T,
                        rid,
                        &[(ColumnId::new(1), Value::Int64(rng.random_range(0..3)))],
                    )
                    .unwrap(),
                2 => tx
                    .update_columns(
                        T,
                        rid,
                        &[(ColumnId::new(2), Value::Int64(rng.random_range(0..4)))],
                    )
                    .unwrap(),
                _ => tx
                    .update(
                        T,
                        rid,
                        row(k, rng.random_range(0..3), rng.random_range(0..4)),
                    )
                    .unwrap(),
            },
        }
        tx.commit().unwrap();
    }
    let records = rizzdb_log::wal::read_wal(&*vfs, tb).unwrap().entries;
    for entry in &records {
        if let Record::Commit(c) = &entry.record {
            w.replay_exact(c, &vec![None; c.mutations.len()]).unwrap();
        }
    }
    let ts = e.visible_ts();
    let authority = e.table(T).unwrap().reader.clone();
    w.settle_loaded(&*authority, ts, 4, SettlePath::Auto)
        .unwrap();
    let fresh = build(&e, ts);
    for p in 0..2 {
        w.check_rules_at(p, 64);
        assert_eq!(w.image_at(p, 64), fresh.image_at(p, 64), "position {p}");
    }
}

/// A two-position index (`cat` banded at `[1]`, `w`) built through [`IndexBuild`] at
/// `visible_ts` with a work batch of 3 (the row loop reads several chunks) equals, at both
/// positions, a writer that replays the table's whole log from an empty state
/// (`replay_exact`, no images) and settles at the same point; the build counts one build
/// and one row read per live row. On every storage.
#[test]
fn a_handover_build_equals_a_replay_of_the_whole_log() {
    use crate::RowStorage;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = std::sync::Arc::new(SimVfs::new(29));
        let e = Engine::create(
            vfs.clone(),
            EngineConfig {
                row_storage: storage,
                test: crate::TestHooks {
                    work_batch: 3,
                    ..crate::TestHooks::default()
                },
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
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        let mut rng = ChaCha8Rng::seed_from_u64(29);
        for _ in 0..80 {
            let mut tx = e.begin();
            let k = rng.random_range(0..16_i64);
            match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                None => {
                    tx.insert(T, row(k, rng.random_range(0..3), rng.random_range(0..4)))
                        .unwrap();
                }
                Some((rid, _)) => match rng.random_range(0..4) {
                    0 => tx.delete(T, rid).unwrap(),
                    1 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(1), Value::Int64(rng.random_range(0..3)))],
                        )
                        .unwrap(),
                    2 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(2), Value::Int64(rng.random_range(0..4)))],
                        )
                        .unwrap(),
                    _ => tx
                        .update(
                            T,
                            rid,
                            row(k, rng.random_range(0..3), rng.random_range(0..4)),
                        )
                        .unwrap(),
                },
            }
            tx.commit().unwrap();
        }
        let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                rizzdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                },
                rizzdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
        let tb = e.visible_ts();
        let live = e.begin_read_only().scan(T).unwrap().len();
        let (builds, rows_read) = (
            e.reps.index_stats.builds.load(Ordering::Relaxed),
            e.reps.index_stats.build_rows_read.load(Ordering::Relaxed),
        );
        let mut built = IndexBuild {
            shared: shared(&e),
            stats: e.reps.index_stats.clone(),
            limit: u32::MAX - 1,
        }
        .build(&e, tb)
        .unwrap();
        let built: &mut IndexWriter = built.index_writer().unwrap();
        assert_eq!(
            e.reps.index_stats.builds.load(Ordering::Relaxed),
            builds + 1,
            "{storage:?}"
        );
        assert_eq!(
            e.reps.index_stats.build_rows_read.load(Ordering::Relaxed),
            rows_read + live,
            "{storage:?}: one row read per live row"
        );
        let mut replayed = IndexWriter::for_tests(
            shared(&e),
            e.reps.index_stats.clone(),
            T,
            u32::MAX - 1,
            Timestamp::ZERO,
        );
        for entry in &rizzdb_log::wal::read_wal(&*vfs, Timestamp::ZERO)
            .unwrap()
            .entries
        {
            if let Record::Commit(c) = &entry.record {
                replayed
                    .replay_exact(c, &vec![None; c.mutations.len()])
                    .unwrap();
            }
        }
        let authority = e.table(T).unwrap().reader.clone();
        replayed
            .settle_loaded(&*authority, tb, 3, SettlePath::Points)
            .unwrap();
        for p in 0..2 {
            built.check_rules_at(p, 64);
            replayed.check_rules_at(p, 64);
            assert_eq!(
                built.image_at(p, 64),
                replayed.image_at(p, 64),
                "{storage:?}: position {p}"
            );
        }
        assert_eq!(built.root().rows, live as u64, "{storage:?}");
    }
}

/// A logged index of two positions (`cat` banded at `[1]`, `w`) and a banded one-position index
/// are persisted by a regular and a flushing checkpoint (kind 5 entries, `.idx` files),
/// with rows of D under a pin; a help checkpoint writes no file (keeps or releases them);
/// a crash reopen loads both from their files without a rebuild and replays the tail; the
/// loaded and settled writers equal the row store at every position.
#[test]
fn multi_column_and_banded_index_files_load_at_open() {
    use rizzdb_log::manifest::{DerivedState, RepKey};
    let vfs = SimVfs::new(14);
    let cfg = || EngineConfig {
        stream_capacity: 8,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(std::sync::Arc::new(vfs.clone()), cfg()).unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![col("id"), col("cat"), col("w")],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    for k in 0..20 {
        put3(&e, k, k % 3, k % 4);
    }
    let bands = || rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
    let (two, _) = e
        .create_bitmap_index(
            "two",
            T,
            &[
                rizzdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands()),
                },
                rizzdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
    assert_eq!(two, I);
    let (banded, _) = e
        .create_bitmap_index(
            "banded",
            T,
            &[rizzdb_core::BitmapColumn {
                column: ColumnId::new(2),
                bands: Some(bands()),
            }],
        )
        .unwrap();
    attach(&e);
    assert!(e.wait_for_index(banded, e.visible_ts(), std::time::Duration::from_secs(60)));
    let persisted = |e: &Engine, what: &str| {
        let m = e.current_manifest();
        for i in [two, banded] {
            assert!(
                m.derived[&RepKey::Index(i)].persisted().is_some(),
                "{what}: {i:?} {:?}",
                m.derived[&RepKey::Index(i)]
            );
        }
        m
    };
    e.checkpoint().unwrap();
    persisted(&e, "regular");
    let pin = e.begin_read_only();
    for k in 0..10 {
        put3(&e, k, (k + 1) % 3, (k + 2) % 4);
    }
    e.checkpoint_flushing().unwrap();
    let m = persisted(&e, "flushing");
    assert!(
        with_writer(&e, |w| w
            .positions()
            .iter()
            .all(|p| !p.dirty_values().is_empty())),
        "rows of D at both positions in the file"
    );
    drop(pin);
    // The help step documents the rule rather than tests it (code review of item 5): a
    // help checkpoint never writes a derived file, and the entry check below accepts
    // either outcome a checkpoint can leave (kept or released), so neither assertion of
    // this step can fail.
    let files = e.checkpoint_stats().index_bytes;
    for k in 10..15 {
        put3(&e, k, 0, 0);
    }
    assert!(
        e.try_checkpoint(|| true).unwrap().is_ok(),
        "a help checkpoint ran"
    );
    assert_eq!(
        e.checkpoint_stats().index_bytes,
        files,
        "help: no index file"
    );
    for i in [two, banded] {
        let now = &e.current_manifest().derived[&RepKey::Index(i)];
        assert!(
            *now == m.derived[&RepKey::Index(i)] || *now == DerivedState::RebuildRequired,
            "help: kept or released, {now:?}"
        );
    }
    e.checkpoint().unwrap();
    persisted(&e, "regular after help");
    for k in 15..30 {
        put3(&e, k, k % 3, 1);
    }
    drop(e);
    let e = Engine::open(std::sync::Arc::new(vfs.crash(2)), cfg()).unwrap();
    let r = e.recovery_report().clone();
    assert!(r.derived_rebuilt.is_empty(), "{:?}", r.derived_rebuilt);
    for i in [two, banded] {
        assert!(
            r.derived_loaded.contains(&RepKey::Index(i)),
            "{i:?}: {:?}",
            r.derived_loaded
        );
    }
    assert!(r.replayed > 0, "the tail replayed into the loaded writers");
    attach(&e);
    check_writer(&e);
    assert!(check_superset(&e, e.visible_ts()));
}
