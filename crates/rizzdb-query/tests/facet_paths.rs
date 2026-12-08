//! Phase 24 (item 9, exit 3): `rizzdb_query::facets` and its three paths. Every path answers a
//! facet query like counting the rows the forced row path's filter returns (Invariant 1), on
//! the reference, LSM and column-primary storages, with own writes and at pinned snapshots;
//! a filter on a counted column is never excluded; a counted or selected column without a
//! bitmap index makes the automatic choice `Scan`; `NotCovered` on the automatic `Bitmap`
//! path falls back to `Scan`; `explain_facets` names the path. Review of items 9–10 (L1): the
//! table has two nullable columns, and the oracle evaluates the filter with its own
//! three-valued evaluator over a plain scan. A bitmap index on a nullable column is refused
//! by the schema ("indexed column must be NOT NULL", checked here), so both are unindexed:
//! `g` is selected and counted (its NULLs are a counted value, on the `Scan` path), `h` is
//! filtered.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{CmpOp, Expr, col, lit};
use rizzdb_query::{FacetPath, FacetQuery, explain_facets, facets};
use rizzdb_txn::{Engine, EngineConfig, RowStorage, Txn};

/// `t(id Int64 PK, a Int64, b Text, c Date, e Int64, g Int64 NULL, h Int64 NULL)`; bitmap
/// indexes on `a`, `b`, `c`; `e` and the nullable `g` and `h` are unindexed.
fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: matches!(name, "g" | "h"),
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("id", DataType::Int64),
            col("a", DataType::Int64),
            col("b", DataType::Text),
            col("c", DataType::Date),
            col("e", DataType::Int64),
            col("g", DataType::Int64),
            col("h", DataType::Int64),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

const NAMES: [&str; 7] = ["id", "a", "b", "c", "e", "g", "h"];

/// The indexed slots.
const INDEXED: [usize; 3] = [1, 2, 3];

/// The value `v` of slot `c` (`a`–`h`, values `0..5`).
fn value(c: usize, v: i64) -> Value {
    match c {
        2 => Value::text(&format!("x{v}")),
        3 => Value::date_days(i32::try_from(v).unwrap()).unwrap(),
        _ => Value::Int64(v),
    }
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    for c in 1..=6 {
        values.push(random_value(rng, c));
    }
    Row::new(values)
}

/// A random value of slot `c`: NULL in a fifth of the draws on the nullable `g` and `h`.
fn random_value(rng: &mut ChaCha8Rng, c: usize) -> Value {
    if c >= 5 && rng.random_bool(0.2) {
        Value::Null
    } else {
        value(c, rng.random_range(0..5))
    }
}

fn engine(storage: RowStorage, seed: u64, test: rizzdb_txn::TestHooks) -> (Engine, TableId) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            test,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let indexes: Vec<IndexId> = INDEXED
        .into_iter()
        .map(|c| {
            e.create_index(&format!("t_{}", NAMES[c]), t, ColumnId::new(c as u16))
                .unwrap()
                .0
        })
        .collect();
    for i in &indexes {
        assert!(e.wait_for_index(*i, e.visible_ts(), Duration::from_secs(60)));
    }
    assert!(matches!(
        e.create_index("t_g", t, ColumnId::new(5)),
        Err(Error::InvalidSchema { .. })
    ));
    (e, t)
}

/// Phase 66 (ISS-0035): ordered indexes on `e`, `(a, e)` and the nullable `h` of the empty table
/// (ready at once), so the automatic path answers their range conjuncts as row sets (none on
/// the reference storage).
fn add_ordered(e: &Engine, t: TableId) {
    for (name, cols) in [("t_oe", vec![4]), ("t_oae", vec![1, 4]), ("t_oh", vec![6])] {
        let cols = cols.into_iter().map(ColumnId::new).collect();
        match e.create_ordered_index_empty(name, t, cols, false) {
            Ok((i, _)) => assert!(e.begin_read_only().index_readable(i)),
            Err(Error::Unsupported { .. }) => {}
            Err(err) => panic!("{err:?}"),
        }
    }
}

fn write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..6) {
            0 => tx.delete(t, id).unwrap(),
            1..=2 => tx.update(t, id, random_row(rng, k)).unwrap(),
            _ => {
                let c = rng.random_range(1..=6);
                let v = random_value(rng, c);
                tx.update_columns(t, id, &[(ColumnId::new(c as u16), v)])
                    .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng) {
    let mut tx = e.begin();
    for _ in 0..rng.random_range(1..=4) {
        let k = rng.random_range(0..40);
        write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

/// One random filter conjunct: an equality or an `OR` of equalities on an indexed column
/// (bitmap-answerable), or a residual one (on the unindexed `e` or nullable `h`, a range, an
/// `OR` across columns, a `NOT`, an `IS NULL`).
fn conjunct(rng: &mut ChaCha8Rng) -> Expr {
    let c = INDEXED[rng.random_range(0..INDEXED.len())];
    let v = |rng: &mut ChaCha8Rng| lit(value(c, rng.random_range(0..5)));
    let h = |rng: &mut ChaCha8Rng| lit(rng.random_range(0..5_i64));
    match rng.random_range(0..17) {
        // Phase 66: ranges an ordered index answers (`e`, `h`; with `a = v` a prefix).
        13 => col("e").ge(lit(rng.random_range(0..5_i64))),
        14 => col("e")
            .gt(lit(rng.random_range(0..3_i64)))
            .and(col("e").le(lit(rng.random_range(1..5_i64)))),
        15 => col("h").ge(h(rng)),
        16 => lit(rng.random_range(0..5_i64)).gt(col("e")),
        0..=3 => col(NAMES[c]).eq(v(rng)),
        4..=5 => col(NAMES[c]).eq(v(rng)).or(col(NAMES[c]).eq(v(rng))),
        6 => col("e").lt(lit(rng.random_range(1..5_i64))),
        7 => col(NAMES[c]).lt(v(rng)),
        8 => col(NAMES[c]).eq(v(rng)).or(col("e").eq(lit(1_i64))),
        9 => !col("e").eq(lit(rng.random_range(0..5_i64))),
        10 => col("h").lt(h(rng)).or(col(NAMES[c]).eq(v(rng))),
        11 => !col("h").eq(h(rng)),
        _ => col(if rng.random_bool(0.5) { "g" } else { "h" }).is_null(),
    }
}

fn random_facet_query(rng: &mut ChaCha8Rng) -> FacetQuery {
    let mut q = FacetQuery::table("t");
    for _ in 0..rng.random_range(0..=3) {
        q = q.filter(conjunct(rng));
    }
    // In a quarter of the queries also selections and counts on the unindexed `e` and the
    // nullable `g` (the automatic choice is then `Scan`; `g`'s NULLs are counted).
    let columns: &[usize] = if rng.random_bool(0.25) {
        &[1, 2, 3, 4, 5]
    } else {
        &INDEXED
    };
    for &c in columns {
        if rng.random_bool(0.4) {
            let values = (0..rng.random_range(1..=3))
                .map(|_| value(c, rng.random_range(0..6)))
                .collect();
            q = q.select(NAMES[c], values);
        }
    }
    for &c in columns {
        if rng.random_bool(0.6) {
            q = q.count(NAMES[c]);
        }
    }
    q
}

/// The slot of a column name.
fn slot(name: &str) -> usize {
    NAMES.iter().position(|n| *n == name).unwrap()
}

/// A value expression of the oracle's evaluator: a column's value in `row`, or a literal.
fn eval_value(e: &Expr, row: &[Value]) -> Value {
    match e {
        Expr::Column(name) => row[slot(name)].clone(),
        Expr::Literal(v) => v.clone(),
        other => panic!("not a value expression: {other:?}"),
    }
}

/// The oracle's three-valued evaluator (`None` is SQL NULL), written for the test: a
/// comparison with a NULL operand is NULL; `AND`, `OR` and `NOT` follow Kleene's logic.
fn eval(e: &Expr, row: &[Value]) -> Option<bool> {
    match e {
        Expr::Cmp(op, a, b) => {
            let (x, y) = (eval_value(a, row), eval_value(b, row));
            if x == Value::Null || y == Value::Null {
                return None;
            }
            let o = x.cmp(&y);
            Some(match op {
                CmpOp::Eq => o.is_eq(),
                CmpOp::Ne => o.is_ne(),
                CmpOp::Lt => o.is_lt(),
                CmpOp::Le => o.is_le(),
                CmpOp::Gt => o.is_gt(),
                CmpOp::Ge => o.is_ge(),
            })
        }
        Expr::And(a, b) => match (eval(a, row), eval(b, row)) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        },
        Expr::Or(a, b) => match (eval(a, row), eval(b, row)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        Expr::Not(a) => eval(a, row).map(|t| !t),
        Expr::IsNull(a) => Some(eval_value(a, row) == Value::Null),
        other => panic!("not a boolean expression: {other:?}"),
    }
}

/// The counts of `q` from a plain scan of the snapshot (own writes included) and the test's
/// own filter evaluator (an oracle that shares no code with `facets` or the planner): per
/// counted column, the rows meeting every selection on another column; `matched`, the rows
/// meeting all.
fn oracle(tx: &Txn<'_>, q: &FacetQuery) -> (usize, Vec<Vec<(Value, usize)>>) {
    let t = tx.table("t").unwrap();
    let rows: Vec<Vec<Value>> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, row)| {
            let mut values = row.values().to_vec();
            values.resize(NAMES.len(), Value::Null);
            values
        })
        .filter(|r| q.filter.as_ref().is_none_or(|f| eval(f, r) == Some(true)))
        .collect();
    let meets = |row: &[Value], skip: Option<&str>| {
        q.selections
            .iter()
            .filter(|(c, ..)| Some(c.as_str()) != skip)
            .all(|(c, values, _)| values.contains(&row[slot(c)]))
    };
    let matched = rows.iter().filter(|r| meets(r, None)).count();
    let columns = q
        .counts
        .iter()
        .map(|(c, _)| {
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for r in rows.iter().filter(|r| meets(r, Some(c))) {
                *counts.entry(r[slot(c)].clone()).or_default() += 1;
            }
            counts.into_iter().collect()
        })
        .collect();
    (matched, columns)
}

/// The top-level conjuncts of a filter.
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

/// Whether a conjunct is a bitmap condition: an equality or an `OR` of equalities on one
/// indexed column.
fn is_condition(e: &Expr) -> bool {
    fn equalities<'e>(e: &'e Expr, out: &mut Vec<&'e str>) -> bool {
        match e {
            Expr::Or(a, b) => equalities(a, out) && equalities(b, out),
            Expr::Cmp(CmpOp::Eq, a, b) => match (&**a, &**b) {
                (Expr::Column(c), Expr::Literal(v)) if *v != Value::Null => {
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
        && INDEXED.contains(&slot(columns[0]))
}

/// Whether forced `path` can answer `q` (the test's own rule, review of items 7–8, L2):
/// `Scan` always; `Fetch` when every selected and counted column is indexed and the request
/// names an index (a condition, selection or count); `Bitmap` when also no conjunct is
/// residual.
fn answerable(q: &FacetQuery, path: FacetPath) -> bool {
    let conds: Vec<&Expr> = q.filter.as_ref().map(conjuncts).unwrap_or_default();
    let indexed = q
        .selections
        .iter()
        .map(|(c, ..)| c)
        .chain(q.counts.iter().map(|(c, _)| c))
        .all(|c| INDEXED.contains(&slot(c)));
    let names_index =
        !q.selections.is_empty() || !q.counts.is_empty() || conds.iter().any(|e| is_condition(e));
    match path {
        FacetPath::Scan => true,
        FacetPath::Fetch => indexed && names_index,
        FacetPath::Bitmap => indexed && names_index && conds.iter().all(|e| is_condition(e)),
    }
}

/// Every path for `q` answers like the oracle, and a forced path refuses `q` exactly when
/// [`answerable`] says it cannot answer it; returns the automatic path.
fn check(tx: &Txn<'_>, q: &FacetQuery, what: &str) -> FacetPath {
    let want = oracle(tx, q);
    let (got, auto) = facets(tx, q).unwrap();
    assert_eq!(
        (got.matched, got.columns),
        want,
        "{what} auto {auto:?}: {q:?}"
    );
    for path in [FacetPath::Bitmap, FacetPath::Fetch, FacetPath::Scan] {
        match facets(tx, &q.clone().force(path)) {
            // A path that cannot answer `q` (a residual on `Bitmap`, a column without a
            // bitmap index, or no index at all) refuses it.
            Err(Error::InvalidQuery { .. }) if !answerable(q, path) => {}
            got => {
                assert!(answerable(q, path), "{what} {path:?} answered: {q:?}");
                let (got, answered) = got.unwrap();
                assert_eq!(answered, path, "{what}");
                assert_eq!((got.matched, got.columns), want, "{what} {path:?}: {q:?}");
            }
        }
    }
    auto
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

/// Master seed of the fixed set over which [`facet_paths_equal_the_oracle`] asserts automatic
/// path coverage (ADR-0011, ADR-0032).
const FACET_PATH_COVERAGE_MASTER: u64 = 0x24f0;

/// A seed whose random query batch on row-primary storages takes `FacetPath::Fetch` only 3 times
/// (1 query across 3 transactions), below a per-seed `>= 5` coverage threshold after the
/// row-primary cost model lowered the `Fetch` crossover. Kept as a correctness case, not counted.
const FEW_FETCH_PATHS_SEED: u64 = 12_612_751_031_677_238_408;

/// The path-equality property test (item 9, exit 3): random histories, then facet queries at a
/// pinned snapshot, the current one and in a transaction with own writes; every path equals
/// the oracle, and each automatic path occurs.
///
/// How often the automatic planner picks `Fetch` depends on the generated random queries (and
/// sits near the row-primary cost model's ~24 % crossover on small 5-value tables), so the path
/// counts are asserted over a fixed seed set only (ADR-0011). Random seeds and
/// [`FEW_FETCH_PATHS_SEED`] are checked against the oracle, not counted. With `RIZZDB_SEED` only
/// that seed runs (counted only if it is one of the fixed seeds).
fn facet_paths_equal_the_oracle(storage: RowStorage) {
    let fixed = rizzdb_model::seed::fixed_seeds(3, FACET_PATH_COVERAGE_MASTER);
    let counted: std::collections::BTreeSet<u64> = fixed.iter().copied().collect();
    let seeds = match rizzdb_model::seed::env_seed() {
        Some(s) => vec![s],
        None => fixed
            .into_iter()
            .chain(rizzdb_model::seed::history_seeds(2))
            .chain([FEW_FETCH_PATHS_SEED])
            .collect(),
    };
    rizzdb_model::seed::for_seeds(seeds, |seed| {
        let (e, t) = engine(storage, seed, rizzdb_txn::TestHooks::default());
        add_ordered(&e, t);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..40 {
            commit_random(&e, t, &mut rng);
        }
        let mut paths: BTreeMap<String, usize> = BTreeMap::new();
        for round in 0..4 {
            let pinned = e.begin_read_only();
            for _ in 0..8 {
                commit_random(&e, t, &mut rng);
            }
            if rng.random_bool(0.3) {
                e.gc();
                e.maintain();
            }
            let mut tx = e.begin();
            for _ in 0..rng.random_range(1..6) {
                let k = rng.random_range(0..45);
                write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..15 {
                let query = random_facet_query(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("{storage:?} seed {seed} round {round} q {q} {what}");
                    *paths
                        .entry(format!("{:?}", check(txn, &query, &what)))
                        .or_default() += 1;
                }
            }
        }
        if counted.contains(&seed) {
            // The column-primary table's cost model keeps the automatic `Fetch` to estimates near
            // zero on tables this small, so only `Bitmap` and `Scan` are required there.
            let required: &[&str] = if storage == RowStorage::Column {
                &["Bitmap", "Scan"]
            } else {
                &["Bitmap", "Fetch", "Scan"]
            };
            for p in required {
                assert!(
                    paths.get(*p).copied().unwrap_or(0) >= 5,
                    "{storage:?} fixed seed {seed} (master {FACET_PATH_COVERAGE_MASTER:#x}): \
                     automatic paths {paths:?}"
                );
            }
        }
    });
}

on_storages!(facet_paths_equal_the_oracle);

/// Ten rows `(id, a = id % 3, b = 'x' || id % 2, c = day id % 4, e = id % 5)`.
fn small(storage: RowStorage, test: rizzdb_txn::TestHooks) -> Engine {
    let (e, t) = engine(storage, 3, test);
    let mut tx = e.begin();
    for id in 0..10_i64 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                value(1, id % 3),
                value(2, id % 2),
                value(3, id % 4),
                value(4, id % 5),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    for i in e.begin().indexes_of(t) {
        assert!(e.wait_for_index(i.id, e.visible_ts(), Duration::from_secs(60)));
    }
    e
}

/// Exit 2's case on the three paths: a filter on a counted column is applied to that column's
/// counts (`a = 1` counts only `a = 1`), while a selection on it is not (disjunctive).
#[test]
fn a_filter_on_a_counted_column_is_never_excluded() {
    let e = small(RowStorage::Lsm, rizzdb_txn::TestHooks::default());
    let tx = e.begin();
    let filtered = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .count("a");
    let selected = FacetQuery::table("t")
        .select("a", vec![Value::Int64(1)])
        .count("a");
    // The residual `e < 4` keeps the `Fetch` path's filter non-trivial.
    let fetched = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .filter(col("e").lt(lit(4_i64)))
        .count("a");
    for path in [FacetPath::Bitmap, FacetPath::Fetch, FacetPath::Scan] {
        if path != FacetPath::Fetch {
            let (counts, _) = facets(&tx, &filtered.clone().force(path)).unwrap();
            assert_eq!(counts.columns, vec![vec![(Value::Int64(1), 3)]], "{path:?}");
            assert_eq!(counts.matched, 3);
            let (counts, _) = facets(&tx, &selected.clone().force(path)).unwrap();
            assert_eq!(
                counts.columns,
                vec![vec![
                    (Value::Int64(0), 4),
                    (Value::Int64(1), 3),
                    (Value::Int64(2), 3)
                ]],
                "{path:?}"
            );
            assert_eq!(counts.matched, 3);
        }
        if path != FacetPath::Bitmap {
            // `a = 1`: ids 1, 4, 7; `e < 4` drops 4.
            let (counts, _) = facets(&tx, &fetched.clone().force(path)).unwrap();
            assert_eq!(counts.columns, vec![vec![(Value::Int64(1), 2)]], "{path:?}");
        }
    }
}

/// A selected or counted column without a bitmap index: the automatic choice is `Scan`, the
/// forced `Bitmap` and `Fetch` refuse it; a residual refuses a forced `Bitmap`; two selections
/// on one column and a value its type does not admit are refused on every path.
#[test]
fn unindexed_columns_and_request_errors() {
    let e = small(RowStorage::Lsm, rizzdb_txn::TestHooks::default());
    let tx = e.begin();
    for q in [
        FacetQuery::table("t").count("e"),
        FacetQuery::table("t")
            .select("e", vec![Value::Int64(1)])
            .count("a"),
    ] {
        let (counts, path) = facets(&tx, &q).unwrap();
        assert_eq!(path, FacetPath::Scan);
        assert_eq!(counts.rows_fetched, 10, "the scan's rows");
        for forced in [FacetPath::Bitmap, FacetPath::Fetch] {
            assert!(matches!(
                facets(&tx, &q.clone().force(forced)),
                Err(Error::InvalidQuery { .. })
            ));
        }
    }
    let residual = FacetQuery::table("t")
        .filter(col("e").lt(lit(2_i64)))
        .count("a");
    assert!(matches!(
        facets(&tx, &residual.force(FacetPath::Bitmap)),
        Err(Error::InvalidQuery { .. })
    ));
    let twice = FacetQuery::table("t")
        .select("a", vec![Value::Int64(1)])
        .select("a", vec![Value::Int64(2)])
        .count("b");
    let inadmissible = FacetQuery::table("t")
        .select("a", vec![Value::text("x")])
        .count("b");
    for path in [None, Some(FacetPath::Bitmap), Some(FacetPath::Scan)] {
        for q in [&twice, &inadmissible] {
            let mut q = q.clone();
            q.force = path;
            assert!(
                matches!(facets(&tx, &q), Err(Error::InvalidQuery { .. })),
                "{path:?}"
            );
        }
    }
    assert!(matches!(
        facets(&tx, &FacetQuery::table("t").count("zz")),
        Err(Error::UnknownColumnName { .. })
    ));
}

/// `NotCovered` on the automatic `Bitmap` path (the index rebuilt just before the call's
/// capture) falls back to `Scan`, with the same counts; on the automatic `Fetch` path too.
#[test]
fn not_covered_on_an_automatic_bitmap_path_falls_back_to_scan() {
    let hook = rizzdb_txn::testing::FacetCaptureHook::new();
    let e = Arc::new(small(
        RowStorage::Lsm,
        rizzdb_txn::TestHooks {
            facet_capture: Some(hook.clone()),
            ..rizzdb_txn::TestHooks::default()
        },
    ));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (weak, flag) = (Arc::downgrade(&e), armed.clone());
    hook.set(Some(Arc::new(move |i, phase| {
        if phase == rizzdb_txn::testing::FacetCapture::Before
            && flag.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            weak.upgrade().expect("the engine").rebuild_index(i);
        }
    })));
    let bitmap = FacetQuery::table("t")
        .filter(col("b").eq(lit("x0")))
        .select("c", vec![value(3, 1), value(3, 2)])
        .count("a")
        .count("c");
    // 2 candidates of 10 rows (`c = day 2`, 20 %), within the row-primary Fetch crossover (~25 %).
    let fetch = FacetQuery::table("t")
        .filter(col("c").eq(lit(value(3, 2))))
        .filter(col("e").lt(lit(4_i64)))
        .count("a")
        .count("b");
    for (q, planned) in [(bitmap, FacetPath::Bitmap), (fetch, FacetPath::Fetch)] {
        let tx = e.begin_read_only();
        assert_eq!(facets(&tx, &q).unwrap().1, planned, "{q:?}");
        let want = facets(&tx, &q.clone().force(FacetPath::Scan)).unwrap().0;
        armed.store(true, std::sync::atomic::Ordering::Relaxed);
        let (got, path) = facets(&tx, &q).unwrap();
        assert!(
            !armed.load(std::sync::atomic::Ordering::Relaxed),
            "the hook fired"
        );
        assert_eq!(path, FacetPath::Scan, "{planned:?} fell back");
        assert_eq!((got.matched, got.columns), (want.matched, want.columns));
        drop(tx);
        while e.maintain() != rizzdb_txn::Step::Idle {}
        let ts = e.visible_ts();
        let tx = e.begin();
        for i in tx.indexes_of(tx.table("t").unwrap()) {
            assert!(e.wait_for_index(i.id, ts, Duration::from_secs(60)));
        }
    }
}

/// `explain_facets` goldens: the path, the conditions, the selections and the filter the path
/// evaluates.
#[test]
fn explain_facets_names_the_path() {
    let e = small(RowStorage::Lsm, rizzdb_txn::TestHooks::default());
    let tx = e.begin();
    let base = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)).or(col("a").eq(lit(2_i64))))
        .select("b", vec![Value::text("x0")])
        .count("b")
        .count("c");
    assert_eq!(
        explain_facets(&tx, &base).unwrap(),
        "Facets Bitmap t counts=[b, c]\n  Conditions t_a in (1, 2)\n  Selections b in ('x0')\n"
    );
    // `c = day 2` holds 2 of the 10 rows (20 %), within the row-primary Fetch crossover (~25 %).
    let fetch = FacetQuery::table("t")
        .filter(col("c").eq(lit(value(3, 2))))
        .filter(col("e").lt(lit(3_i64)))
        .count("a")
        .count("b");
    assert_eq!(
        explain_facets(&tx, &fetch).unwrap(),
        "Facets Fetch t counts=[a, b] est=2\n  Conditions t_c in (date'1970-01-03')\n  Filter (e < 3)\n"
    );
    // With the selection on `b`, `E_b` (6 rows) and `E_all` (at most 5) are two terms, 11
    // capped at the table's 10 rows: beyond the row fraction, so `Scan`.
    let residual = base.clone().filter(col("e").lt(lit(3_i64)));
    assert_eq!(
        explain_facets(&tx, &residual).unwrap(),
        "Facets Scan t counts=[b, c] est=10\n  Selections b in ('x0')\n  Filter ((a IN (1, 2)) AND (e < 3))\n"
    );
    assert_eq!(
        explain_facets(&tx, &residual.force(FacetPath::Scan)).unwrap(),
        "Facets Scan t counts=[b, c] (forced)\n  Selections b in ('x0')\n  Filter ((a IN (1, 2)) AND (e < 3))\n"
    );
    assert_eq!(
        explain_facets(&tx, &FacetQuery::table("t").count("e")).unwrap(),
        "Facets Scan t counts=[e]\n"
    );
}

/// Review of items 9–10 (L2): the automatic `Fetch` path on a column-primary table, whose
/// fraction is 0.35 since Phase 25a item A10c. 60 rows with `a = id % 6` (10 rows a value): a
/// residual query on one value of `a` with a selection on the counted `b` estimates 20
/// candidates, within 0.35 × 60 = 21, and takes `Fetch`; one on
/// three values, or with own writes (whose rows add to the estimate), the `Scan`; every path
/// equals the oracle.
#[test]
fn a_column_primary_table_takes_the_automatic_fetch() {
    let (e, t) = engine(RowStorage::Column, 11, rizzdb_txn::TestHooks::default());
    for start in (0..60_i64).step_by(12) {
        let mut tx = e.begin();
        for id in start..start + 12 {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(id % 6),
                    value(2, id % 5),
                    value(3, (id / 7) % 5),
                    value(4, (id / 3) % 5),
                    if id % 6 == 0 {
                        Value::Null
                    } else {
                        Value::Int64(id % 4)
                    },
                    if id % 4 == 0 {
                        Value::Null
                    } else {
                        Value::Int64(id % 3)
                    },
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let ts = e.visible_ts();
    for i in e.begin().indexes_of(t) {
        assert!(e.wait_for_index(i.id, ts, Duration::from_secs(60)));
    }
    let mut rng = ChaCha8Rng::seed_from_u64(11);
    let mut paths: BTreeMap<String, usize> = BTreeMap::new();
    for round in 0..4 {
        let current = e.begin_read_only();
        let mut own = e.begin();
        for _ in 0..3 {
            let k = rng.random_range(0..60);
            write(&mut own, t, &mut rng, k);
        }
        for q in 0..10 {
            let values: Vec<i64> = (0..if q % 2 == 0 { 1 } else { 3 })
                .map(|_| rng.random_range(0..6))
                .collect();
            let filter = values
                .iter()
                .map(|v| col("a").eq(lit(*v)))
                .reduce(Expr::or)
                .unwrap();
            let query = FacetQuery::table("t")
                .filter(filter)
                .filter(col("e").lt(lit(rng.random_range(1..5_i64))))
                .select("b", vec![value(2, rng.random_range(0..5))])
                .count("b")
                .count("c");
            for (txn, what) in [(&current, "current"), (&own, "own")] {
                let what = format!("round {round} q {q} {what}");
                *paths
                    .entry(format!("{:?}", check(txn, &query, &what)))
                    .or_default() += 1;
            }
        }
    }
    // 20 one-value queries at the current snapshot estimate 10 + 10 = 20 candidates (`E_b`, the
    // selected column's, and `E_all`), within the fraction's 21: `Fetch`; with own writes, 3
    // more rows exceed it, and three-value queries estimate 40 or 60: `Scan`.
    assert!(
        paths.get("Fetch").copied().unwrap_or(0) >= FETCH_ON_COLUMN_TABLES
            && paths.get("Scan").copied().unwrap_or(0) >= 40,
        "automatic paths {paths:?}"
    );
}

/// Automatic `Fetch` answers in [`a_column_primary_table_takes_the_automatic_fetch`] (20 in
/// local runs).
const FETCH_ON_COLUMN_TABLES: usize = 15;

/// Phase 66 (ISS-0035): a range holding most of an ordered index's entries (by the storage's
/// estimate, so on committed runs) is answered by the entries outside it, left out; the counts
/// equal the oracle's, with own writes too.
fn wide_ranges_equal_the_oracle(storage: RowStorage) {
    let (e, t) = engine(storage, 9, rizzdb_txn::TestHooks::default());
    add_ordered(&e, t);
    let mut rng = ChaCha8Rng::seed_from_u64(9);
    for chunk in 0..6 {
        let mut tx = e.begin();
        for k in chunk * 500..(chunk + 1) * 500 {
            tx.insert(t, random_row(&mut rng, k)).unwrap();
        }
        tx.commit().unwrap();
    }
    e.maintain();
    e.checkpoint().unwrap();
    let queries = [
        FacetQuery::table("t").filter(col("e").ge(lit(1_i64))),
        FacetQuery::table("t")
            .filter(col("e").gt(lit(0_i64)).and(col("e").le(lit(3_i64))))
            .select("b", vec![value(2, 1)]),
        FacetQuery::table("t")
            .filter(col("a").eq(lit(2_i64)).and(col("e").lt(lit(4_i64))))
            .count("b"),
        FacetQuery::table("t").filter(col("h").ge(lit(1_i64))),
        FacetQuery::table("t")
            .filter(col("e").ge(lit(1_i64)).and(col("b").eq(lit(value(2, 3)))))
            .select("a", vec![Value::Int64(1), Value::Int64(4)]),
    ];
    let mut tx = e.begin();
    for _ in 0..20 {
        let k = rng.random_range(0..3_100);
        write(&mut tx, t, &mut rng, k);
    }
    let current = e.begin_read_only();
    for (n, q) in queries.iter().enumerate() {
        let q = q.clone().count("a").count("c");
        for (txn, what) in [(&current, "current"), (&tx, "own")] {
            let auto = check(txn, &q, &format!("{storage:?} q {n} {what}"));
            assert_eq!(auto, FacetPath::Bitmap, "{storage:?} q {n} {what}");
        }
    }
}

mod wide_ranges {
    #[test]
    fn lsm() {
        super::wide_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Lsm);
    }
    #[test]
    fn column() {
        super::wide_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Column);
    }
}

/// ADR-0044: a range on a column a banded position holds (`e` in bands `{0} {1, 2} {3, 4}`) is
/// a condition on the bands it touches, its edge bands' rows outside it left out; the counts
/// equal the oracle's on every path, with rows changed since the index's install (rechecked)
/// and with own writes (the edge rows' set is refused: the range stays residual). With
/// `ordered` (ordered indexes on `e`, `(a, e)`, `h`, `(id, a)`), the edge rows outside the range are the
/// edge rows less the ordered index's entries: no row is fetched.
fn banded_ranges_equal_the_oracle(storage: RowStorage, ordered: bool) {
    use rizzdb_core::{Bands, BitmapColumn};
    let (e, t) = engine(storage, 13, rizzdb_txn::TestHooks::default());
    if ordered {
        add_ordered(&e, t);
        e.create_ordered_index_empty("t_oid", t, vec![ColumnId::ZERO, ColumnId::new(1)], false)
            .unwrap();
    }
    let bands = Bands::new(DataType::Int64, vec![Value::Int64(1), Value::Int64(3)]).unwrap();
    let id_bands = Bands::new(
        DataType::Int64,
        [400, 800, 1_200].into_iter().map(Value::Int64).collect(),
    )
    .unwrap();
    let (i, _) = e
        .create_bitmap_index(
            "t_eb",
            t,
            &[
                BitmapColumn {
                    column: ColumnId::new(4),
                    bands: Some(bands),
                },
                BitmapColumn {
                    column: ColumnId::ZERO,
                    bands: Some(id_bands),
                },
            ],
        )
        .unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(13);
    for chunk in 0..4 {
        let mut tx = e.begin();
        for k in chunk * 400..(chunk + 1) * 400 {
            tx.insert(t, random_row(&mut rng, k)).unwrap();
        }
        tx.commit().unwrap();
    }
    assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    e.maintain();
    e.checkpoint().unwrap();
    // Committed after the install: rows the bitmaps answer by recheck.
    for _ in 0..3 {
        commit_random(&e, t, &mut rng);
    }
    let int = |v: i64| lit(v);
    let queries = [
        FacetQuery::table("t").filter(col("e").ge(int(1))),
        FacetQuery::table("t").filter(col("e").gt(int(1))),
        FacetQuery::table("t").filter(col("e").lt(int(4))),
        FacetQuery::table("t").filter(col("e").gt(int(0)).and(col("e").lt(int(3)))),
        FacetQuery::table("t").filter(col("e").ge(int(1)).and(col("e").le(int(2)))),
        FacetQuery::table("t")
            .filter(col("e").ge(int(3)))
            .select("b", vec![value(2, 1)]),
        FacetQuery::table("t").filter(col("e").gt(int(10))),
        FacetQuery::table("t").filter(col("e").lt(int(0))),
        FacetQuery::table("t")
            .filter(col("e").ge(int(1)).and(col("a").eq(int(2))))
            .select("c", vec![value(3, 0), value(3, 4)]),
    ];
    // Edge bands holding more than half the rows (`{0}` and `{1, 2}`): not by bands.
    let wide_edges = FacetQuery::table("t")
        .filter(col("e").gt(int(0)).and(col("e").le(int(2))))
        .count("a");
    let mut own = e.begin();
    for _ in 0..10 {
        let k = rng.random_range(0..1_700);
        write(&mut own, t, &mut rng, k);
    }
    let current = e.begin_read_only();
    check(&current, &wide_edges, "wide edges");
    let plan = explain_facets(&current, &wide_edges).unwrap();
    assert!(!plan.contains("bands("), "{plan}");
    let mut banded = 0;
    for (n, q) in queries.iter().enumerate() {
        let q = q.clone().count("a").count("b");
        for (txn, what) in [(&current, "current"), (&own, "own")] {
            let what = format!("{storage:?} q {n} {what}");
            let auto = check(txn, &q, &what);
            if what.ends_with("current") {
                assert_eq!(auto, FacetPath::Bitmap, "{what}");
                let plan = explain_facets(txn, &q).unwrap();
                assert!(plan.contains("e bands(3) in ("), "{what}: {plan}");
                banded += 1;
            }
        }
    }
    assert_eq!(banded, queries.len());
    // Two edge bands, `[0, 400)` and `[800, 1 200)`, each partly in the range.
    let two_edges = FacetQuery::table("t")
        .filter(col("id").gt(int(300)).and(col("id").lt(int(900))))
        .count("a");
    check(&current, &two_edges, "two edges");
    let plan = explain_facets(&current, &two_edges).unwrap();
    assert!(plan.contains("id bands(4) in ("), "{plan}");
    // The edge band's rows are read only where the request's equalities keep them: `e ≥ 2`
    // reads band 1 (`e` in {1, 2}, about two fifths of the rows), with `a = 2` a fifth of them.
    let fetched = |q: FacetQuery| {
        let q = q.count("b");
        check(&current, &q, "edge rows");
        let (_, profile) = rizzdb_core::profile::capture(|| facets(&current, &q).unwrap());
        profile.counter(rizzdb_core::profile::Counter::RowsFetched)
    };
    let all = fetched(FacetQuery::table("t").filter(col("e").ge(int(2))));
    let kept = fetched(FacetQuery::table("t").filter(col("e").ge(int(2)).and(col("a").eq(int(2)))));
    if ordered {
        assert_eq!(
            (all, kept),
            (0, 0),
            "edge rows read beside an ordered index on e"
        );
    } else {
        assert!(
            all > 0 && kept * 3 < all,
            "edge rows read: {kept} with a = 2, {all} without"
        );
    }
}

mod banded_ranges {
    #[test]
    fn lsm() {
        super::banded_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Lsm, false);
    }
    #[test]
    fn column() {
        super::banded_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Column, false);
    }
    #[test]
    fn lsm_ordered() {
        super::banded_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Lsm, true);
    }
    #[test]
    fn column_ordered() {
        super::banded_ranges_equal_the_oracle(rizzdb_txn::RowStorage::Column, true);
    }
}
