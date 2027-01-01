//! Facet index cross-check: on random histories, a seven-position index
//! with two banded positions (the post e-shop's shape) and seven single-column indexes over
//! client-maintained derived band columns (the pre shape) give equal counts and equal
//! per-position dirty sets after every commit, on the reference, LSM and column-primary
//! storages. The client computes the derived bands with its own bound search.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, FacetRequest, FacetSelect, IndexColumn, RowStorage, Txn};

/// `brand`, `category`, `color`, `size`, `material` (slots 1–5, value domains), `price`
/// (`Decimal(14, 2)`, slot 6), `stock` (slot 7), `price_band` and `stock_band` (slots 8–9,
/// maintained by the client).
const PLAIN: [i64; 5] = [4, 3, 5, 3, 3];
const PRICE: usize = 6;
const STOCK: usize = 7;
const PRICE_BAND: usize = 8;
const STOCK_BAND: usize = 9;
/// Price bounds in cents.
const PRICE_BOUNDS: [i64; 6] = [1_000, 2_000, 5_000, 10_000, 20_000, 50_000];
const STOCK_BOUNDS: [i64; 1] = [1];

fn band(bounds: &[i64], v: i64) -> i64 {
    let mut n = 0;
    for b in bounds {
        if *b <= v {
            n += 1;
        }
    }
    n
}

fn money() -> DataType {
    DataType::decimal(14, 2).unwrap()
}

fn slot(c: usize) -> ColumnId {
    ColumnId::new(u16::try_from(c).unwrap())
}

fn table() -> TableDefInput {
    let names = [
        "id",
        "brand",
        "category",
        "color",
        "size",
        "material",
        "price",
        "stock",
        "price_band",
        "stock_band",
    ];
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("products"),
        columns: names
            .iter()
            .enumerate()
            .map(|(c, n)| ColumnDef {
                name: (*n).to_owned(),
                data_type: if c == PRICE { money() } else { DataType::Int64 },
                nullable: false,
            })
            .collect(),
        primary_key: vec![ColumnId::ZERO],
    }
}

/// A row with its derived bands.
fn row(k: i64, plain: [i64; 5], cents: i64, stock: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    values.extend(plain.iter().map(|v| Value::Int64(*v)));
    values.push(Value::decimal(i128::from(cents), 2).unwrap());
    values.push(Value::Int64(stock));
    values.push(Value::Int64(band(&PRICE_BOUNDS, cents)));
    values.push(Value::Int64(band(&STOCK_BOUNDS, stock)));
    Row::new(values)
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let plain = std::array::from_fn(|c| rng.random_range(0..PLAIN[c]));
    row(
        k,
        plain,
        rng.random_range(0..60_000),
        rng.random_range(0..4),
    )
}

/// One write of key `k`: an insert if absent, else a delete, a full update, a price patch
/// (with `price_band`), a stock patch (with `stock_band`) or a patch of one plain column.
fn write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() else {
        tx.insert(t, random_row(rng, k)).unwrap();
        return;
    };
    match rng.random_range(0..10) {
        0 => tx.delete(t, id).unwrap(),
        1 => tx.update(t, id, random_row(rng, k)).unwrap(),
        2..=4 => {
            let cents: i64 = rng.random_range(0..60_000);
            tx.update_columns(
                t,
                id,
                &[
                    (slot(PRICE), Value::decimal(i128::from(cents), 2).unwrap()),
                    (slot(PRICE_BAND), Value::Int64(band(&PRICE_BOUNDS, cents))),
                ],
            )
            .unwrap();
        }
        5..=7 => {
            let stock = rng.random_range(0..4);
            tx.update_columns(
                t,
                id,
                &[
                    (slot(STOCK), Value::Int64(stock)),
                    (slot(STOCK_BAND), Value::Int64(band(&STOCK_BOUNDS, stock))),
                ],
            )
            .unwrap();
        }
        _ => {
            let c = rng.random_range(0..5);
            let v = rng.random_range(0..PLAIN[c]);
            tx.update_columns(t, id, &[(slot(c + 1), Value::Int64(v))])
                .unwrap();
        }
    }
}

/// The seven-position index and the seven single-column indexes (position `p`'s column, or
/// its derived band column for `price` and `stock`).
fn engine(storage: RowStorage, seed: u64) -> (Engine, TableId, IndexId, [IndexId; 7]) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let bands = |ty, b: &[i64], money: bool| {
        Bands::new(
            ty,
            b.iter()
                .map(|v| {
                    if money {
                        Value::decimal(i128::from(*v), 2).unwrap()
                    } else {
                        Value::Int64(*v)
                    }
                })
                .collect(),
        )
        .unwrap()
    };
    let mut positions: Vec<BitmapColumn> = (1..=5).map(|c| BitmapColumn::plain(slot(c))).collect();
    positions.push(BitmapColumn {
        column: slot(PRICE),
        bands: Some(bands(money(), &PRICE_BOUNDS, true)),
    });
    positions.push(BitmapColumn {
        column: slot(STOCK),
        bands: Some(bands(DataType::Int64, &STOCK_BOUNDS, false)),
    });
    let (facets, _) = e.create_bitmap_index("facets", t, &positions).unwrap();
    let singles: [IndexId; 7] = std::array::from_fn(|p| {
        let c = if p < 5 { p + 1 } else { PRICE_BAND + p - 5 };
        e.create_index(&format!("f{p}"), t, slot(c)).unwrap().0
    });
    for i in std::iter::once(facets).chain(singles) {
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t, facets, singles)
}

/// A random request over positions (`(p, codes)` per filter and selection, counted
/// positions), as the same request on the facet index and on the single-column indexes.
fn requests(
    rng: &mut ChaCha8Rng,
    t: TableId,
    facets: IndexId,
    singles: &[IndexId; 7],
) -> [FacetRequest; 2] {
    let codes = |rng: &mut ChaCha8Rng, p: usize| -> Vec<Value> {
        let n = match p {
            5 => 6,
            6 => 1,
            _ => PLAIN[p] - 1,
        };
        (0..rng.random_range(1..=2))
            .map(|_| Value::Int64(rng.random_range(0..=n)))
            .collect()
    };
    let filters: Vec<(usize, Vec<Value>)> = (0..rng.random_range(0..=2))
        .map(|_| {
            let p = rng.random_range(0..7);
            (p, codes(rng, p))
        })
        .collect();
    let mut selections: Vec<(usize, Vec<Value>)> = Vec::new();
    for p in 0..7 {
        if rng.random_bool(0.3) {
            let vs = codes(rng, p);
            selections.push((p, vs));
        }
    }
    let mut counts: Vec<usize> = (0..7).filter(|_| rng.random_bool(0.5)).collect();
    if counts.is_empty() {
        counts.push(rng.random_range(0..7));
    }
    let request = |at: &dyn Fn(usize) -> IndexColumn| FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: filters
            .iter()
            .map(|(p, vs)| FacetSelect::new(at(*p).index, at(*p).position, vs.clone()))
            .collect(),
        selections: selections
            .iter()
            .map(|(p, vs)| FacetSelect::new(at(*p).index, at(*p).position, vs.clone()))
            .collect(),
        counts: counts.iter().map(|p| at(*p)).collect(),
    };
    [
        request(&|p| IndexColumn::new(facets, u8::try_from(p).unwrap())),
        request(&|p| singles[p].into()),
    ]
}

macro_rules! on_storages {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[test]
            fn reference() {
                super::$name(rizzdb_txn::RowStorage::Reference);
            }
            #[test]
            fn lsm() {
                super::$name(rizzdb_txn::RowStorage::Lsm);
            }
            #[test]
            fn column() {
                super::$name(rizzdb_txn::RowStorage::Column);
            }
        }
    )*};
}

/// The cross-check: after every commit of a random history (and right after complete GC
/// prunes, some with the snapshots below dropped, some with them kept), each position's D of
/// the seven-position index equals the D of the matching single-column index, and random
/// requests count the same on both shapes (bands against derived columns), at the current
/// snapshot, at one pinned before the commit and at an older one kept across commits.
fn a_banded_index_equals_single_indexes_over_derived_columns(storage: RowStorage) {
    rizzdb_model::seed::for_each_seed(3, |seed| {
        let (e, t, facets, singles) = engine(storage, seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let (mut dirty_seen, mut nonzero) = (BTreeMap::<usize, usize>::new(), 0);
        // An older snapshot, kept across several commits and some prunes (review of items
        // 9–10, L2).
        let mut older = Some(e.begin_read_only());
        let (mut pruned_with_pins, mut pruned_free) = (0, 0);
        for commit in 0..80 {
            let mut pinned = Some(e.begin_read_only());
            let mut tx = e.begin();
            for _ in 0..rng.random_range(1..=5) {
                let k = rng.random_range(0..40);
                write(&mut tx, t, &mut rng, k);
            }
            tx.commit().unwrap();
            // Both prune kinds are forced once if the random history has none by then (a
            // seed without a free prune failed the coverage check below about 1 run in 40).
            let force_pins = commit == 19 && pruned_with_pins == 0;
            let force_free = commit == 39 && pruned_free == 0;
            if rng.random_bool(0.15) || force_pins || force_free {
                // A complete GC prune, with the snapshots dropped (D can empty) or kept (the
                // horizon stays below them); the checks below run right after it.
                let free = if force_pins || force_free {
                    force_free
                } else {
                    rng.random_bool(0.5)
                };
                if free {
                    pinned = None;
                    older = None;
                    pruned_free += 1;
                } else {
                    pruned_with_pins += 1;
                }
                e.gc();
                while e.maintain() != rizzdb_txn::Step::Idle {}
            }
            if older.is_none() || rng.random_bool(0.1) {
                older = Some(e.begin_read_only());
            }
            for (p, single) in singles.iter().enumerate() {
                let d = e.index_dirty_rows(facets, p).unwrap();
                assert_eq!(
                    d,
                    e.index_dirty_rows(*single, 0).unwrap(),
                    "{storage:?} seed {seed} commit {commit}: D of position {p}"
                );
                *dirty_seen.entry(p).or_default() += usize::from(!d.is_empty());
            }
            let current = e.begin_read_only();
            for q in 0..4 {
                let [banded, derived] = requests(&mut rng, t, facets, &singles);
                let snapshots = [
                    Some((&current, "current")),
                    pinned.as_ref().map(|p| (p, "pinned")),
                    older.as_ref().map(|o| (o, "older")),
                ];
                for (txn, what) in snapshots.into_iter().flatten() {
                    let a = txn.facet_counts_filtered(&banded).unwrap();
                    let b = txn.facet_counts_filtered(&derived).unwrap();
                    assert_eq!(
                        (a.matched, &a.columns),
                        (b.matched, &b.columns),
                        "{storage:?} seed {seed} commit {commit} q {q} {what}: {banded:?}"
                    );
                    nonzero += usize::from(a.matched > 0);
                }
            }
        }
        assert!(
            pruned_with_pins > 0 && pruned_free > 0,
            "seed {seed}: prunes with snapshots kept {pruned_with_pins}, without {pruned_free}"
        );
        // Not vacuous (review of items 9–10, L1): every position had rows in D at some
        // commit, and requests matched.
        assert!(
            (0..7).all(|p| dirty_seen.get(&p).is_some_and(|n| *n > 0)) && nonzero > 50,
            "seed {seed}: positions with D {dirty_seen:?}, {nonzero} non-empty"
        );
    });
}

on_storages!(a_banded_index_equals_single_indexes_over_derived_columns);
