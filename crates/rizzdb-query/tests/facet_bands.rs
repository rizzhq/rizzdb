//! Phase 24b item 8 (exit 3): the query layer over positions and bands. A column resolves to
//! the lowest `(index, position)` that holds it unbanded, and a banded position never answers a
//! raw predicate. `select_bands` and `count_bands` resolve to the lowest banded position and
//! give equal counts on the `Bitmap`, `Fetch` and `Scan` paths, which equal an oracle with its
//! own bound search, filters on counted columns included. `FacetCounts::bands` carries the
//! bounds, and `explain` and `explain_facets` name positions and bands.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput,
    TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{AccessPath, Expr, Query, col, lit};
use rizzdb_query::{
    FacetBy, FacetPath, FacetQuery, Scan, execute, explain, explain_facets, facets,
};
use rizzdb_txn::{Engine, EngineConfig, RowStorage, Txn};

/// `p(id, a, price, stock, cat, e)`, all `Int64`, NOT NULL.
const NAMES: [&str; 6] = ["id", "a", "price", "stock", "cat", "e"];
/// Value domains `0..n` per slot (`id` unused).
const DOMAIN: [i64; 6] = [0, 4, 100, 20, 5, 6];
const PRICE_BOUNDS: [i64; 3] = [20, 50, 80];
const STOCK_BOUNDS: [i64; 1] = [1];

/// The oracle's band: the number of bounds at or below `v`, by a linear search.
fn band(bounds: &[i64], v: i64) -> i64 {
    let mut n = 0;
    for b in bounds {
        if *b <= v {
            n += 1;
        }
    }
    n
}

fn bounds(name: &str) -> Option<&'static [i64]> {
    match name {
        "price" => Some(&PRICE_BOUNDS),
        "stock" => Some(&STOCK_BOUNDS),
        _ => None,
    }
}

fn slot(name: &str) -> usize {
    NAMES.iter().position(|n| *n == name).unwrap()
}

fn column(name: &str) -> ColumnId {
    ColumnId::new(u16::try_from(slot(name)).unwrap())
}

fn banded(name: &str) -> BitmapColumn {
    BitmapColumn {
        column: column(name),
        bands: Some(
            Bands::new(
                DataType::Int64,
                bounds(name)
                    .unwrap()
                    .iter()
                    .map(|v| Value::Int64(*v))
                    .collect(),
            )
            .unwrap(),
        ),
    }
}

fn plain(name: &str) -> BitmapColumn {
    BitmapColumn::plain(column(name))
}

/// The table and, in id order: `f = [a, price banded, stock banded]`, `g = [e, cat]`, `cat_i
/// = [cat]` and `price_i = [price]`. So `cat` resolves to `g`'s position 1 (lower id than
/// `cat_i`), raw `price` to `price_i`, price and stock bands to `f`'s positions 1 and 2, and
/// raw `stock` to no position.
fn engine(storage: RowStorage, seed: u64) -> (Engine, TableId) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: "p".to_owned(),
            columns: NAMES
                .iter()
                .map(|n| ColumnDef {
                    name: (*n).to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let indexes: Vec<IndexId> = [
        ("f", vec![plain("a"), banded("price"), banded("stock")]),
        ("g", vec![plain("e"), plain("cat")]),
        ("cat_i", vec![plain("cat")]),
        ("price_i", vec![plain("price")]),
    ]
    .into_iter()
    .map(|(name, positions)| e.create_bitmap_index(name, t, &positions).unwrap().0)
    .collect();
    for i in indexes {
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t)
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    values.extend(
        DOMAIN[1..]
            .iter()
            .map(|n| Value::Int64(rng.random_range(0..*n))),
    );
    Row::new(values)
}

fn write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..6) {
            0 => tx.delete(t, id).unwrap(),
            1 => tx.update(t, id, random_row(rng, k)).unwrap(),
            _ => {
                let c = rng.random_range(1..NAMES.len());
                let v = Value::Int64(rng.random_range(0..DOMAIN[c]));
                tx.update_columns(t, id, &[(ColumnId::new(u16::try_from(c).unwrap()), v)])
                    .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng) {
    let mut tx = e.begin();
    for _ in 0..rng.random_range(1..=4) {
        let k = rng.random_range(0..50);
        write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

/// A random raw filter conjunct: an equality or `OR` of equalities on any column (on `price`
/// and `stock` too, counted by band in some queries), or a range on `price` or `e`.
fn conjunct(rng: &mut ChaCha8Rng) -> Expr {
    let c = rng.random_range(1..NAMES.len());
    let v = |rng: &mut ChaCha8Rng| lit(rng.random_range(0..DOMAIN[c]));
    match rng.random_range(0..6) {
        0..=2 => col(NAMES[c]).eq(v(rng)),
        3 => col(NAMES[c]).eq(v(rng)).or(col(NAMES[c]).eq(v(rng))),
        4 => col("price").lt(lit(rng.random_range(0..100_i64))),
        _ => col("e").ge(lit(rng.random_range(0..6_i64))),
    }
}

/// A random query: `price` and `stock` each addressed by band or by value (one mode per column
/// and query), selections and counts on any column.
fn random_query(rng: &mut ChaCha8Rng) -> FacetQuery {
    let mut q = FacetQuery::table("p");
    for _ in 0..rng.random_range(0..=2) {
        q = q.filter(conjunct(rng));
    }
    for name in &NAMES[1..] {
        let by_band = bounds(name).is_some() && rng.random_bool(0.6);
        if rng.random_bool(0.4) {
            q = if by_band {
                let n = u8::try_from(bounds(name).unwrap().len()).unwrap();
                let bands = (0..rng.random_range(1..=2))
                    .map(|_| rng.random_range(0..=n))
                    .collect();
                q.select_bands(name, bands)
            } else {
                let values = (0..rng.random_range(1..=3))
                    .map(|_| Value::Int64(rng.random_range(0..=DOMAIN[slot(name)])))
                    .collect();
                q.select(name, values)
            };
        }
        if rng.random_bool(0.5) {
            q = if by_band {
                q.count_bands(name)
            } else {
                q.count(name)
            };
        }
    }
    if q.counts.is_empty() {
        q = q.count("a");
    }
    q
}

/// A row's value of `name` as `q` compares it: its band (the oracle's search) if `q`
/// addresses `name` by band.
fn code(q: &FacetQuery, row: &[Value], name: &str) -> Value {
    let v = row[slot(name)].clone();
    match (q.banded().contains(&name), &v) {
        (true, Value::Int64(n)) => Value::Int64(band(bounds(name).unwrap(), *n)),
        _ => v,
    }
}

/// A raw filter conjunct, evaluated by the test (NOT NULL columns: two-valued).
fn eval(e: &Expr, row: &[Value]) -> bool {
    let value = |e: &Expr| match e {
        Expr::Column(name) => row[slot(name)].clone(),
        Expr::Literal(v) => v.clone(),
        other => panic!("not a value: {other:?}"),
    };
    match e {
        Expr::Cmp(op, a, b) => {
            let o = value(a).cmp(&value(b));
            match op {
                rizzdb_query::CmpOp::Eq => o.is_eq(),
                rizzdb_query::CmpOp::Ne => o.is_ne(),
                rizzdb_query::CmpOp::Lt => o.is_lt(),
                rizzdb_query::CmpOp::Le => o.is_le(),
                rizzdb_query::CmpOp::Gt => o.is_gt(),
                rizzdb_query::CmpOp::Ge => o.is_ge(),
            }
        }
        Expr::And(a, b) => eval(a, row) && eval(b, row),
        Expr::Or(a, b) => eval(a, row) || eval(b, row),
        other => panic!("not a conjunct: {other:?}"),
    }
}

/// `matched`, the per-column counts and the bands, comparable across paths and the oracle.
type Answer = (usize, Vec<Vec<(Value, usize)>>, Vec<Option<Vec<Value>>>);

/// The oracle: `matched`, the per-column counts (by band where `q` says) and the bands.
fn oracle(tx: &Txn<'_>, q: &FacetQuery) -> Answer {
    let t = tx.table("p").unwrap();
    let rows: Vec<Vec<Value>> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, row)| row.values().to_vec())
        .filter(|r| q.filter.as_ref().is_none_or(|f| eval(f, r)))
        .collect();
    let meets = |row: &[Value], skip: Option<&str>| {
        q.selections
            .iter()
            .filter(|(c, ..)| Some(c.as_str()) != skip)
            .all(|(c, values, _)| values.contains(&code(q, row, c)))
    };
    let matched = rows.iter().filter(|r| meets(r, None)).count();
    let columns = q
        .counts
        .iter()
        .map(|(c, _)| {
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for r in rows.iter().filter(|r| meets(r, Some(c))) {
                *counts.entry(code(q, r, c)).or_default() += 1;
            }
            counts.into_iter().collect()
        })
        .collect();
    let bands = q
        .counts
        .iter()
        .map(|(c, by)| {
            (*by == FacetBy::Band).then(|| {
                bounds(c)
                    .unwrap()
                    .iter()
                    .map(|v| Value::Int64(*v))
                    .collect()
            })
        })
        .collect();
    (matched, columns, bands)
}

fn answer(got: rizzdb_txn::FacetCounts) -> Answer {
    let bands = got
        .bands
        .iter()
        .map(|b| b.as_ref().map(|b| b.bounds().to_vec()))
        .collect();
    (got.matched, got.columns, bands)
}

/// Whether a column has a bitmap index position for `by` in [`engine`]'s indexes: every
/// column but `stock` unbanded, `price` and `stock` banded.
fn has_position(name: &str, by: FacetBy) -> bool {
    match by {
        FacetBy::Value => name != "stock",
        FacetBy::Band => bounds(name).is_some(),
    }
}

/// Whether a top-level filter conjunct is a bitmap condition: an equality or an `OR` of
/// equalities on one column with an unbanded position that `q` does not use by band.
fn is_condition(q: &FacetQuery, e: &Expr) -> bool {
    fn equalities<'e>(e: &'e Expr, out: &mut Vec<&'e str>) -> bool {
        match e {
            Expr::Or(a, b) => equalities(a, out) && equalities(b, out),
            Expr::Cmp(rizzdb_query::CmpOp::Eq, a, b) => match (&**a, &**b) {
                (Expr::Column(c), Expr::Literal(_)) => {
                    out.push(c);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }
    let mut columns = Vec::new();
    equalities(e, &mut columns)
        && columns.windows(2).all(|w| w[0] == w[1])
        && has_position(columns[0], FacetBy::Value)
        && !q.banded().contains(&columns[0])
}

/// The top-level conjuncts of `q`'s filter.
fn conjuncts(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::And(a, b) => {
            let mut out = conjuncts(a);
            out.extend(conjuncts(b));
            out
        }
        e => vec![e],
    }
}

/// Whether forced `path` can answer `q` (the test's own rule): `Scan` always; `Fetch` when
/// every selection and count has a position; `Bitmap` when also every filter conjunct is a
/// bitmap condition (no residual).
fn answerable(q: &FacetQuery, path: FacetPath) -> bool {
    let positions = q
        .selections
        .iter()
        .map(|(c, _, by)| (c, *by))
        .chain(q.counts.iter().map(|(c, by)| (c, *by)))
        .all(|(c, by)| has_position(c, by));
    match path {
        FacetPath::Scan => true,
        FacetPath::Fetch => positions,
        FacetPath::Bitmap => {
            positions
                && q.filter
                    .as_ref()
                    .is_none_or(|f| conjuncts(f).into_iter().all(|e| is_condition(q, e)))
        }
    }
}

/// Every path for `q` answers like the oracle, and a forced path refuses `q` exactly when the
/// test's rule says it cannot answer it (review of items 7–8, L2); returns the automatic path
/// and the forced paths that answered.
fn check(tx: &Txn<'_>, q: &FacetQuery, what: &str) -> (FacetPath, Vec<FacetPath>) {
    let want = oracle(tx, q);
    let (got, auto) = facets(tx, q).unwrap();
    assert_eq!(answer(got), want, "{what} auto {auto:?}: {q:?}");
    let mut answered = Vec::new();
    for path in [FacetPath::Bitmap, FacetPath::Fetch, FacetPath::Scan] {
        match facets(tx, &q.clone().force(path)) {
            Err(Error::InvalidQuery { .. }) if !answerable(q, path) => {}
            got => {
                assert!(answerable(q, path), "{what} {path:?} answered: {q:?}");
                let (got, by) = got.unwrap();
                assert_eq!(by, path, "{what}");
                assert_eq!(answer(got), want, "{what} {path:?}: {q:?}");
                answered.push(path);
            }
        }
    }
    (auto, answered)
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

/// Phase 26a item 3: the master seed of the fixed set over which
/// `band_queries_equal_the_oracle_on_every_path` counts band queries answered on every path
/// (any constant).
const BAND_COVERAGE_MASTER: u64 = 0x24b8;

/// Phase 26a item 3: a seed whose history has only 4 band queries answered on every path (2
/// queries, each at two snapshots; the other band queries have a residual filter or a raw
/// `stock`, which `Bitmap` refuses by design). It failed the coverage count when that was
/// asserted per random seed; it stays as a correctness case, not counted.
const FEW_BAND_QUERIES_SEED: u64 = 6_110_734_199_245_701_133;

/// The property test: random histories, then random band and value queries at a pinned
/// snapshot, the current one and with own writes; every path equals the oracle, and band
/// queries are answered by all three paths.
///
/// Phase 26a item 3: how many band queries all three paths answer depends on the generated
/// queries (2,000 seeds: 6 to 52 per seed, one seed 4), so it is asserted over a fixed seed
/// set only (as Phase 24 item 1's coverage), the same on every run. Random seeds and
/// [`FEW_BAND_QUERIES_SEED`] are checked against the oracle, not counted. With `RIZZDB_SEED`
/// only that seed runs, without the count.
fn band_queries_equal_the_oracle_on_every_path(storage: RowStorage) {
    let fixed = rizzdb_model::seed::fixed_seeds(3, BAND_COVERAGE_MASTER);
    let counted: std::collections::BTreeSet<u64> = fixed.iter().copied().collect();
    let seeds = match rizzdb_model::seed::env_seed() {
        Some(s) => vec![s],
        None => fixed
            .into_iter()
            .chain(rizzdb_model::seed::history_seeds(3))
            .chain([FEW_BAND_QUERIES_SEED])
            .collect(),
    };
    rizzdb_model::seed::for_seeds(seeds, |seed| {
        let (e, t) = engine(storage, seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..40 {
            commit_random(&e, t, &mut rng);
        }
        let mut banded_on_all = 0;
        for round in 0..4 {
            let pinned = e.begin_read_only();
            for _ in 0..8 {
                commit_random(&e, t, &mut rng);
            }
            let mut tx = e.begin();
            for _ in 0..rng.random_range(0..5) {
                let k = rng.random_range(0..60);
                write(&mut tx, t, &mut rng, k);
            }
            for q in 0..12 {
                let query = random_query(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&tx, "own")] {
                    let what = format!("{storage:?} seed {seed} round {round} q {q} {what}");
                    let (_, answered) = check(txn, &query, &what);
                    if !query.banded().is_empty() && answered.len() == 3 {
                        banded_on_all += 1;
                    }
                }
            }
        }
        if counted.contains(&seed) {
            assert!(
                banded_on_all > 5,
                "fixed seed {seed} (master {BAND_COVERAGE_MASTER:#x}): {banded_on_all} band \
                 queries on every path"
            );
        }
    });
}

on_storages!(band_queries_equal_the_oracle_on_every_path);

/// Resolution: `cat` resolves to the lowest `(index, position)` holding it unbanded, `g[1]`
/// (not the one-column `cat_i` of a higher id); raw `price` to `price_i`, never to `f`'s
/// banded position; a raw `stock` predicate has no unbanded position and is no bitmap scan.
/// The bitmap scans return the filtered rows.
#[test]
fn a_column_resolves_to_the_lowest_unbanded_position() {
    let (e, t) = engine(RowStorage::Reference, 1);
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for _ in 0..30 {
        commit_random(&e, t, &mut rng);
    }
    let tx = e.begin();
    let text = |q: &Query| explain(&tx, q).unwrap().to_string();
    let forced = |name: &str, v: i64| {
        Query::table("p")
            .filter(col(name).eq(lit(v)))
            .select(["id"])
            .force_access_path(AccessPath::Index)
    };
    assert_eq!(
        text(&forced("cat", 1)),
        "Project [id]\n  BitmapScan g[1] cat in (1) (forced)\n"
    );
    assert_eq!(
        text(&forced("price", 30)),
        "Project [id]\n  BitmapScan price_i in (30) (forced)\n"
    );
    assert!(
        matches!(
            explain(&tx, &forced("stock", 0)),
            Err(Error::AccessPathUnavailable { .. })
        ),
        "a forced index path on the banded-only stock"
    );
    let auto = explain(&tx, &Query::table("p").filter(col("stock").eq(lit(0_i64)))).unwrap();
    assert!(!matches!(auto.scan, Scan::Bitmap { .. }), "{auto}");
    let rows = tx.scan(t).unwrap();
    for (name, v) in [("cat", 1), ("price", 30), ("stock", 0), ("e", 2)] {
        let q = if name == "stock" {
            Query::table("p")
                .filter(col(name).eq(lit(v)))
                .select(["id"])
        } else {
            forced(name, v)
        };
        let got = execute(&tx, &q).unwrap().to_rows();
        let want: Vec<Vec<Value>> = rows
            .iter()
            .filter(|(_, r)| r.values()[slot(name)] == Value::Int64(v))
            .map(|(_, r)| vec![r.values()[0].clone()])
            .collect();
        assert_eq!(got, want, "{name} = {v}");
    }
}

/// `count_bands` and `select_bands` on a column no position bands, and a band above the
/// band count, are `InvalidQuery` on every path (automatic and forced).
#[test]
fn band_queries_without_a_banded_position_are_refused() {
    let (e, _) = engine(RowStorage::Lsm, 2);
    let tx = e.begin();
    for q in [
        FacetQuery::table("p").count_bands("a"),
        FacetQuery::table("p")
            .select_bands("cat", vec![0])
            .count("a"),
        FacetQuery::table("p")
            .select_bands("price", vec![4])
            .count("a"),
    ] {
        for force in [
            None,
            Some(FacetPath::Bitmap),
            Some(FacetPath::Fetch),
            Some(FacetPath::Scan),
        ] {
            let q = match force {
                Some(p) => q.clone().force(p),
                None => q.clone(),
            };
            assert!(
                matches!(facets(&tx, &q), Err(Error::InvalidQuery { .. })),
                "{q:?}"
            );
        }
    }
    // The highest band of `price` is 3.
    facets(
        &tx,
        &FacetQuery::table("p")
            .select_bands("price", vec![3])
            .count("a"),
    )
    .unwrap();
}

/// `explain_facets` with positions: the golden for a non-first position
/// (`products_facets[5] price bands(9)`), band selections and counts, and a raw condition
/// resolved to a multi-column index's position.
#[test]
fn explain_facets_names_positions_and_bands() {
    let e = Engine::create(
        Arc::new(SimVfs::new(3)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let names = [
        "id", "brand", "category", "color", "size", "material", "price", "stock",
    ];
    let (t, _) = e
        .create_table(TableDefInput {
            name: "products".to_owned(),
            columns: names
                .iter()
                .map(|n| ColumnDef {
                    name: (*n).to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let bands = |b: &[i64]| {
        Bands::new(
            DataType::Int64,
            b.iter().map(|v| Value::Int64(*v)).collect(),
        )
        .unwrap()
    };
    let mut positions: Vec<BitmapColumn> = (1..=5)
        .map(|c| BitmapColumn::plain(ColumnId::new(c)))
        .collect();
    positions.push(BitmapColumn {
        column: ColumnId::new(6),
        bands: Some(bands(&[10, 20, 50, 100, 200, 500, 1_000, 2_000])),
    });
    positions.push(BitmapColumn {
        column: ColumnId::new(7),
        bands: Some(bands(&[1])),
    });
    let (i, _) = e
        .create_bitmap_index("products_facets", t, &positions)
        .unwrap();
    assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    let tx = e.begin();
    let q = FacetQuery::table("products")
        .filter(col("category").eq(lit(3_i64)))
        .select_bands("stock", vec![1])
        .select("color", vec![Value::Int64(2)])
        .count_bands("price")
        .count("brand");
    assert_eq!(
        explain_facets(&tx, &q).unwrap(),
        "Facets Bitmap products counts=[price bands, brand]\n  \
         Conditions products_facets[1] category in (3)\n  \
         Selections stock bands in (1) ∧ color in (2)\n  \
         Positions products_facets[6] stock bands(2), products_facets[2] color, \
         products_facets[5] price bands(9), products_facets[0] brand\n"
    );
    let (got, path) = facets(&tx, &q).unwrap();
    assert_eq!(path, FacetPath::Bitmap);
    assert_eq!(got.bands.len(), 2);
    assert_eq!(got.bands[0].as_ref().map(|b| b.bounds().len()), Some(8));
    assert!(got.bands[1].is_none());
    // A raw predicate on the banded `price` is a residual, not a condition (the empty table's
    // estimate, 0, takes `Fetch`).
    let raw = FacetQuery::table("products")
        .filter(col("price").eq(lit(10_i64)))
        .count("brand");
    assert_eq!(
        explain_facets(&tx, &raw).unwrap(),
        "Facets Fetch products counts=[brand] est=0\n  Positions products_facets[0] brand\n  Filter (price = 10)\n"
    );
}

/// Review of items 7–8 (M1): one query uses a column by value or by band, never both. A raw
/// selection with a band count, a raw count with a band selection, and a raw and a band count
/// of one column are `InvalidQuery` on every path (before, the first read the value 1 as band
/// 1, the second counted bands for a raw count, the third counted twice).
#[test]
fn a_column_used_by_value_and_by_band_is_refused() {
    let (e, _) = engine(RowStorage::Reference, 4);
    let tx = e.begin();
    for q in [
        FacetQuery::table("p")
            .select("stock", vec![Value::Int64(1)])
            .count("a")
            .count_bands("stock"),
        FacetQuery::table("p")
            .count("price")
            .select_bands("price", vec![0]),
        FacetQuery::table("p").count_bands("price").count("price"),
    ] {
        for force in [
            None,
            Some(FacetPath::Bitmap),
            Some(FacetPath::Fetch),
            Some(FacetPath::Scan),
        ] {
            let q = match force {
                Some(p) => q.clone().force(p),
                None => q.clone(),
            };
            match facets(&tx, &q) {
                Err(Error::InvalidQuery { message }) => {
                    assert!(message.contains("both by value and by band"), "{message}");
                }
                other => panic!("{q:?}: {other:?}"),
            }
        }
    }
    // One way per column is fine, also when a raw filter names the band-counted column.
    let q = FacetQuery::table("p")
        .filter(col("price").lt(lit(50_i64)))
        .select_bands("stock", vec![1])
        .count_bands("price");
    assert_eq!(answer(facets(&tx, &q).unwrap().0), oracle(&tx, &q));
    assert_eq!(
        explain_facets(&tx, &q.force(FacetPath::Scan)).unwrap(),
        "Facets Scan p counts=[price bands] (forced)\n  Selections stock bands in (1)\n  \
         Bands f[1] price bands(4), f[2] stock bands(2)\n  Filter (price < 50)\n"
    );
}
