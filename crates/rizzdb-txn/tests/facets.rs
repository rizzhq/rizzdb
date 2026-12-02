//! Phase 24 (ADR 0032): filtered facet counts through the engine, on the reference, LSM and
//! column-primary storages.
//!
//! The oracle is independent of the engine's bitmap path: it scans the snapshot through
//! `Txn::scan` (the overlaid view, own writes included) and counts each column under the
//! filters and the selections on the other columns with plain loops.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, RowId, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, FacetCounts, FacetRequest, FacetSelect, RowStorage, Txn};

thread_local! {
    static STORAGE: std::cell::Cell<RowStorage> = const { std::cell::Cell::new(RowStorage::Reference) };
}

fn storage() -> RowStorage {
    STORAGE.with(std::cell::Cell::get)
}

/// Each test runs on the reference storage, LSM (row-primary) and column-primary tables.
macro_rules! on_storages {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            fn run(s: rizzdb_txn::RowStorage) {
                super::STORAGE.with(|c| c.set(s));
                super::$name();
            }
            #[test]
            fn reference() {
                run(rizzdb_txn::RowStorage::Reference);
            }
            #[test]
            fn lsm() {
                run(rizzdb_txn::RowStorage::Lsm);
            }
            #[test]
            fn column() {
                run(rizzdb_txn::RowStorage::Column);
            }
        }
    )*};
}

/// The indexed columns `a`, `b` (Text), `c`, `d` and their value domains; `e` is unindexed.
const COLUMNS: [(usize, i64); 4] = [(1, 4), (2, 4), (3, 3), (4, 2)];
const E: ColumnId = ColumnId::new(5);

fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("id", DataType::Int64),
            col("a", DataType::Int64),
            col("b", DataType::Text),
            col("c", DataType::Int64),
            col("d", DataType::Int64),
            col("e", DataType::Int64),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// The value `v` of indexed column slot `c` (`b` is Text).
fn value(c: usize, v: i64) -> Value {
    if c == 2 {
        Value::text(&format!("x{v}"))
    } else {
        Value::Int64(v)
    }
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    for (c, n) in COLUMNS {
        values.push(value(c, rng.random_range(0..n)));
    }
    values.push(Value::Int64(rng.random_range(0..100)));
    Row::new(values)
}

/// An engine with `t` and a bitmap index on each of `a`, `b`, `c`, `d` (index ids in column
/// order), attached.
fn engine(seed: u64) -> (Engine, TableId, [IndexId; 4]) {
    let e = Engine::create(Arc::new(SimVfs::new(seed)), config()).unwrap();
    let (t, indexes) = create(&e, 4);
    (e, t, indexes.try_into().unwrap())
}

fn config() -> EngineConfig {
    EngineConfig {
        row_storage: storage(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

/// Creates `t` and the bitmap indexes on its first `n` indexed columns, attached.
fn create(e: &Engine, n: usize) -> (TableId, Vec<IndexId>) {
    let (t, _) = e.create_table(table()).unwrap();
    let indexes: Vec<IndexId> = COLUMNS[..n]
        .iter()
        .map(|(c, _)| index_on(e, t, *c))
        .collect();
    (t, indexes)
}

/// A bitmap index on slot `c` of `t`, attached. Under a concurrent writer (the online build)
/// the build's snapshot can be newer than the `visible_ts()` sampled when `create_index`
/// returns, and `wait_for_index` returns `false` at once for a snapshot below the index's
/// coverage: each retry waits for a fresh `visible_ts()`.
fn index_on(e: &Engine, t: TableId, c: usize) -> IndexId {
    let (i, _) = e
        .create_index(
            &format!("i{c}"),
            t,
            ColumnId::new(u16::try_from(c).unwrap()),
        )
        .unwrap();
    assert!((0..10).any(|_| e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60))));
    i
}

/// A request in column terms: (column slot, values) per filter and selection; counted slots.
#[derive(Clone, Debug)]
struct Req {
    filters: Vec<(usize, Vec<i64>)>,
    selections: Vec<(usize, Vec<i64>)>,
    counts: Vec<usize>,
}

impl Req {
    fn to_request(&self, t: TableId, indexes: &[IndexId; 4]) -> FacetRequest {
        let select = |(c, vs): &(usize, Vec<i64>)| FacetSelect {
            index: indexes[c - 1],
            position: 0,
            values: vs.iter().map(|v| value(*c, *v)).collect(),
        };
        FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: self.filters.iter().map(select).collect(),
            selections: self.selections.iter().map(select).collect(),
            counts: self.counts.iter().map(|c| indexes[c - 1].into()).collect(),
        }
    }

    fn random(rng: &mut ChaCha8Rng) -> Self {
        let values = |rng: &mut ChaCha8Rng, c: usize| {
            let n = COLUMNS[c - 1].1;
            // 1–3 values, possibly one outside the domain (no row holds it).
            (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..=n))
                .collect::<Vec<_>>()
        };
        let mut filters = Vec::new();
        for _ in 0..rng.random_range(0..=2) {
            let c = rng.random_range(1..=4);
            filters.push((c, values(rng, c)));
        }
        // 0–4 selections on distinct columns.
        let mut slots: Vec<usize> = vec![1, 2, 3, 4];
        slots.shuffle(rng);
        slots.truncate(rng.random_range(0..=4));
        slots.sort_unstable();
        let selections: Vec<(usize, Vec<i64>)> =
            slots.into_iter().map(|c| (c, values(rng, c))).collect();
        let mut counts: Vec<usize> = (1..=4).filter(|_| rng.random_bool(0.6)).collect();
        if filters.is_empty() && selections.is_empty() && counts.is_empty() {
            // A request naming no index is refused (`invalid_requests_are_refused`).
            counts.push(rng.random_range(1..=4));
        }
        Self {
            filters,
            selections,
            counts,
        }
    }
}

/// The oracle: from the overlaid scan of `tx`, every counted column's counts under every
/// filter and every selection on another column, and `matched` under all of them.
fn oracle(tx: &Txn<'_>, t: TableId, r: &Req) -> (usize, Vec<Vec<(Value, usize)>>) {
    let values = |conds: &[(usize, Vec<i64>)]| -> Vec<(usize, Vec<Value>)> {
        conds
            .iter()
            .map(|(c, vs)| (*c, vs.iter().map(|v| value(*c, *v)).collect()))
            .collect()
    };
    oracle_of(
        tx,
        t,
        &values(&r.filters),
        &values(&r.selections),
        &r.counts,
    )
}

/// The oracle over conditions given as values (any slot, any type).
fn oracle_of(
    tx: &Txn<'_>,
    t: TableId,
    filters: &[(usize, Vec<Value>)],
    selections: &[(usize, Vec<Value>)],
    counts: &[usize],
) -> (usize, Vec<Vec<(Value, usize)>>) {
    let r = ReqV {
        filters,
        selections,
        counts,
    };
    let rows: Vec<(RowId, Row)> = tx.scan(t).unwrap();
    let holds = |row: &Row, (c, vs): &(usize, Vec<Value>)| vs.contains(&row.values()[*c]);
    let mut matched = 0;
    for (_, row) in &rows {
        if r.filters.iter().all(|f| holds(row, f)) && r.selections.iter().all(|s| holds(row, s)) {
            matched += 1;
        }
    }
    let columns = r
        .counts
        .iter()
        .map(|&c| {
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for (_, row) in &rows {
                let filtered = r.filters.iter().all(|f| holds(row, f));
                let others = r
                    .selections
                    .iter()
                    .filter(|s| s.0 != c)
                    .all(|s| holds(row, s));
                if filtered && others {
                    *counts.entry(row.values()[c].clone()).or_default() += 1;
                }
            }
            counts.into_iter().collect()
        })
        .collect();
    (matched, columns)
}

/// [`oracle_of`]'s request.
struct ReqV<'a> {
    filters: &'a [(usize, Vec<Value>)],
    selections: &'a [(usize, Vec<Value>)],
    counts: &'a [usize],
}

fn check(tx: &Txn<'_>, t: TableId, indexes: &[IndexId; 4], r: &Req, what: &str) -> FacetCounts {
    let got = tx.facet_counts_filtered(&r.to_request(t, indexes)).unwrap();
    let (matched, columns) = oracle(tx, t, r);
    assert_eq!(
        (got.matched, &got.columns),
        (matched, &columns),
        "{:?} {what}: {r:?}",
        storage()
    );
    let tried = tx
        .try_facet_counts_filtered(&r.to_request(t, indexes))
        .unwrap();
    // The counts, not `rows_fetched`: a commit between the two calls (the capture hook) can
    // leave more rows to recheck in the second.
    assert_eq!(
        (tried.matched, &tried.columns),
        (got.matched, &got.columns),
        "{what}: the try_ form"
    );
    got
}

/// Random committed writes (inserts, full updates, patches of an indexed column or of `e`,
/// deletes) over keys `0..keys`.
fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng, keys: i64) {
    let mut tx = e.begin();
    let mut touched = std::collections::BTreeSet::new();
    for _ in 0..rng.random_range(1..=6) {
        let k = rng.random_range(0..keys);
        if !touched.insert(k) {
            continue;
        }
        own_write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

/// One write of key `k` in `tx`: an insert if absent, else a full update, a patch of an
/// indexed column, a patch of `e`, or a delete.
fn own_write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..10) {
            0..=1 => tx.delete(t, id).unwrap(),
            2..=4 => tx.update(t, id, random_row(rng, k)).unwrap(),
            5..=7 => {
                let (c, n) = COLUMNS[rng.random_range(0..4)];
                let col = ColumnId::new(u16::try_from(c).unwrap());
                tx.update_columns(t, id, &[(col, value(c, rng.random_range(0..n)))])
                    .unwrap();
            }
            _ => tx
                .update_columns(t, id, &[(E, Value::Int64(rng.random_range(0..100)))])
                .unwrap(),
        },
    }
}

/// Exit 2's property test: random histories (with GC and maintenance passes, so D grows and
/// shrinks), then at a read-only snapshot pinned before later commits, at the current
/// snapshot, and in a read-write transaction with own inserts, updates moving rows into and
/// out of selections, patches and deletes, every random request's counts and `matched` equal
/// the scan oracle's.
fn filtered_counts_equal_a_scan_oracle() {
    rizzdb_model::seed::for_each_seed(6, |seed| {
        let (e, t, indexes) = engine(seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let keys = 60;
        for _ in 0..30 {
            commit_random(&e, t, &mut rng, keys);
        }
        let (mut checked, mut fetched, mut nonzero, mut with_own) = (0, 0, 0, 0);
        for round in 0..8 {
            let pinned = e.begin_read_only();
            for _ in 0..10 {
                commit_random(&e, t, &mut rng, keys);
            }
            if rng.random_bool(0.3) {
                e.gc();
                e.maintain();
            }
            let mut tx = e.begin();
            // 1–11 own writes (the current read-only snapshot is the case without any).
            let writes = rng.random_range(1..12);
            with_own += 1;
            for _ in 0..writes {
                let k = rng.random_range(0..keys + 10);
                own_write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..12 {
                let r = Req::random(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("seed {seed} round {round} q {q} {what}");
                    let got = check(txn, t, &indexes, &r, &what);
                    fetched += usize::from(got.rows_fetched > 0);
                    nonzero += usize::from(got.matched > 0);
                    checked += 1;
                }
            }
            drop(tx);
        }
        // Not vacuous: rechecks ran, requests matched rows, and transactions had own writes.
        assert!(
            fetched > 10 && nonzero > 50 && with_own == 8,
            "seed {seed}: {checked} checks, {fetched} with rechecks, {nonzero} non-empty, \
             {with_own} rounds with own writes"
        );
    });
}

/// Spec review round 1, M2: a filter on a counted column is never excluded: `filters: [a = 1]`
/// with `counts: [a]` counts only `a = 1`; a selection on `a` instead is excluded.
fn a_filter_on_a_counted_column_applies_to_its_counts() {
    let (e, t, indexes) = engine(3);
    let mut tx = e.begin();
    for k in 0..12_i64 {
        let mut row = vec![Value::Int64(k)];
        row.extend([value(1, k % 4), value(2, 0), value(3, 0), value(4, 0)]);
        row.push(Value::Int64(0));
        tx.insert(t, Row::new(row)).unwrap();
    }
    tx.commit().unwrap();
    let tx = e.begin_read_only();
    let filtered = Req {
        filters: vec![(1, vec![1])],
        selections: vec![],
        counts: vec![1],
    };
    let got = check(&tx, t, &indexes, &filtered, "filter");
    assert_eq!(got.columns, vec![vec![(Value::Int64(1), 3)]]);
    assert_eq!(got.matched, 3);
    let selected = Req {
        filters: vec![],
        selections: vec![(1, vec![1])],
        counts: vec![1],
    };
    let got = check(&tx, t, &indexes, &selected, "selection");
    assert_eq!(
        got.columns[0].len(),
        4,
        "the own selection is excluded: {got:?}"
    );
    assert_eq!(got.matched, 3);
}

/// Exit 2, rows fetched: `|R − W|`. Over clean indexes a request fetches nothing, whatever its
/// own writes (they are evaluated from their images); with `k` committed dirty rows inside the
/// candidate set it fetches exactly `k`, and dirty rows outside it are not read.
fn rows_fetched_counts_only_committed_dirty_candidates() {
    let (e, t, indexes) = engine(5);
    let row = |k: i64, a: i64, d: i64| {
        Row::new(vec![
            Value::Int64(k),
            value(1, a),
            value(2, 0),
            value(3, 0),
            value(4, d),
            Value::Int64(0),
        ])
    };
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..20)
        .map(|k| tx.insert(t, row(k, k % 2, 0)).unwrap())
        .collect();
    tx.commit().unwrap();
    // Clean: a complete GC prune (no pin).
    e.gc();
    while e.maintain() != rizzdb_txn::Step::Idle {}
    for i in indexes {
        assert_eq!(e.index_dirty_len(i), Some(0), "clean");
    }
    let req = Req {
        filters: vec![(1, vec![1])],
        selections: vec![(4, vec![0])],
        counts: vec![4, 3],
    };
    let mut tx = e.begin();
    tx.insert(t, row(100, 1, 1)).unwrap(); // an own insert inside the filter
    tx.update(t, ids[0], row(0, 1, 0)).unwrap(); // an own update into the filter
    tx.delete(t, ids[1]).unwrap(); // an own delete of a filtered row
    let got = check(&tx, t, &indexes, &req, "clean with own writes");
    assert_eq!(got.rows_fetched, 0);
    drop(tx);
    // Three committed changes inside the filter (a = 1) and two outside (a = 0): only the
    // three are read.
    let mut tx = e.begin();
    for k in [3_usize, 5, 7] {
        tx.update_columns(t, ids[k], &[(ColumnId::new(4), value(4, 1))])
            .unwrap();
    }
    for k in [2_usize, 4] {
        tx.update_columns(t, ids[k], &[(ColumnId::new(4), value(4, 1))])
            .unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(e.index_dirty_len(indexes[3]), Some(5));
    let tx = e.begin_read_only();
    let got = check(&tx, t, &indexes, &req, "three dirty candidates");
    assert_eq!(got.rows_fetched, 3);
    // No condition at all: every committed dirty row is a candidate.
    let all = Req {
        filters: vec![],
        selections: vec![],
        counts: vec![4],
    };
    assert_eq!(
        check(&tx, t, &indexes, &all, "no condition").rows_fetched,
        5
    );
}

/// Spec "Errors": an ordered index, an index of another table, a value the column's type does
/// not admit, two selections on one index, two indexes on one column and an empty request are
/// `InvalidQuery`.
fn invalid_requests_are_refused() {
    let (e, t, indexes) = engine(7);
    let (other, _) = e
        .create_table(TableDefInput {
            name: "u".to_owned(),
            ..table()
        })
        .unwrap();
    let (other_index, _) = e.create_index("ua", other, ColumnId::new(1)).unwrap();
    let (ordered, _) = e
        .create_ordered_index("t_ac", t, vec![ColumnId::new(1), ColumnId::new(3)], false)
        .unwrap();
    e.wait_index_ready(ordered, Duration::from_secs(60))
        .unwrap();
    let (second, _) = e.create_index("ia2", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_index(second, e.visible_ts(), Duration::from_secs(60)));
    let tx = e.begin_read_only();
    let sel = |index, values: Vec<Value>| FacetSelect::new(index, 0, values);
    let base = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![indexes[0].into()],
    };
    let refused = |r: FacetRequest, what: &str| {
        let got = tx.facet_counts_filtered(&r);
        assert!(
            matches!(got, Err(Error::InvalidQuery { .. })),
            "{what}: {got:?}"
        );
    };
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            counts: vec![ordered.into()],
            ..base.clone()
        },
        "ordered index",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            counts: vec![other_index.into()],
            ..base.clone()
        },
        "another table's index",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            filters: vec![sel(indexes[1], vec![Value::Int64(1)])],
            ..base.clone()
        },
        "an Int64 value for the Text column",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            selections: vec![
                sel(indexes[0], vec![Value::Int64(1)]),
                sel(indexes[0], vec![Value::Int64(2)]),
            ],
            ..base.clone()
        },
        "two selections on one index",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            counts: vec![indexes[0].into(), second.into()],
            ..base.clone()
        },
        "two indexes on one column",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            counts: vec![],
            ..base.clone()
        },
        "no index",
    );
    // An empty value list selects nothing; it is not an error.
    let none = tx
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            selections: vec![sel(indexes[2], vec![])],
            ..base.clone()
        })
        .unwrap();
    assert_eq!(none.matched, 0);
}

/// The rows of `batch` as `(RowId, values)`.
fn batch_rows(batch: &rizzdb_core::Batch) -> Vec<(RowId, Vec<Value>)> {
    (0..batch.row_ids.len())
        .map(|j| {
            (
                batch.row_ids[j],
                batch.columns.iter().map(|c| c.get(j)).collect(),
            )
        })
        .collect()
}

/// Random columns to fetch: a non-empty subset of the table's slots, in random order.
fn random_columns(rng: &mut ChaCha8Rng) -> Vec<ColumnId> {
    let mut slots: Vec<u16> = (0..6).collect();
    slots.shuffle(rng);
    slots.truncate(rng.random_range(1..=6));
    slots.into_iter().map(ColumnId::new).collect()
}

/// Item 6c: at a pinned snapshot, the current one and in a transaction with own writes,
/// `bitmap_scan` (and `try_bitmap_scan`) of 1–3 random conditions equals the scan's rows that
/// meet every condition, projected to random columns; `bitmap_estimate` is at least that
/// row count; `facet_candidates` of a random request holds each visible row at most once,
/// every row the scan oracle could count (every filter holds, and every selection holds or
/// the one that fails is on a counted column) with the scan's values, and no row the scan
/// lacks; `facet_candidates_estimate` is at least
/// its row count. `IndexStats::estimate_captures` counts the estimates' roots.
fn bitmap_scans_and_candidates_equal_a_scan_oracle() {
    rizzdb_model::seed::for_each_seed(4, |seed| {
        let (e, t, indexes) = engine(seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let keys = 60;
        for _ in 0..30 {
            commit_random(&e, t, &mut rng, keys);
        }
        let (mut scanned, mut candidates) = (0, 0);
        for round in 0..6 {
            let pinned = e.begin_read_only();
            for _ in 0..10 {
                commit_random(&e, t, &mut rng, keys);
            }
            if rng.random_bool(0.3) {
                e.gc();
                e.maintain();
            }
            let mut tx = e.begin();
            for _ in 0..rng.random_range(0..12) {
                let k = rng.random_range(0..keys + 10);
                own_write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..10 {
                let mut conds: Vec<(usize, Vec<i64>)> = Vec::new();
                for _ in 0..rng.random_range(1..=3) {
                    let c = rng.random_range(1..=4);
                    let n = COLUMNS[c - 1].1;
                    let values = (0..rng.random_range(1..=3))
                        .map(|_| rng.random_range(0..=n))
                        .collect();
                    conds.push((c, values));
                }
                let scan = rizzdb_txn::BitmapScan {
                    table: t,
                    conds: conds
                        .iter()
                        .map(|(c, vs)| FacetSelect {
                            index: indexes[c - 1],
                            position: 0,
                            values: vs.iter().map(|v| value(*c, *v)).collect(),
                        })
                        .collect(),
                };
                let columns = random_columns(&mut rng);
                let r = Req::random(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("{:?} seed {seed} round {round} q {q} {what}", storage());
                    let rows = txn.scan(t).unwrap();
                    let holds = |row: &Row, (c, vs): &(usize, Vec<i64>)| {
                        vs.iter().any(|v| row.values()[*c] == value(*c, *v))
                    };
                    let project = |id: RowId, row: &Row| {
                        (
                            id,
                            columns
                                .iter()
                                .map(|c| row.values()[c.index()].clone())
                                .collect(),
                        )
                    };
                    // bitmap_scan against the filtered scan.
                    let want: Vec<(RowId, Vec<Value>)> = rows
                        .iter()
                        .filter(|(_, row)| conds.iter().all(|c| holds(row, c)))
                        .map(|(id, row)| project(*id, row))
                        .collect();
                    let roots = || {
                        e.index_stats()
                            .facet_root_captures
                            .load(std::sync::atomic::Ordering::Relaxed)
                    };
                    let roots_before = roots();
                    let got = batch_rows(&txn.bitmap_scan(&scan, &columns).unwrap());
                    assert_eq!(got, want, "{what}: bitmap_scan {conds:?}");
                    let tried = batch_rows(&txn.try_bitmap_scan(&scan, &columns).unwrap());
                    assert_eq!(tried, want, "{what}: try_bitmap_scan");
                    // Phase 24b item 0: one root capture per involved index and call.
                    let involved: std::collections::BTreeSet<usize> =
                        conds.iter().map(|(c, _)| *c).collect();
                    assert_eq!(
                        roots() - roots_before,
                        2 * involved.len(),
                        "{what}: facet_root_captures of two bitmap scans"
                    );
                    let captures = e
                        .index_stats()
                        .estimate_captures
                        .load(std::sync::atomic::Ordering::Relaxed);
                    let estimate = txn.bitmap_estimate(&scan).unwrap().candidates;
                    assert!(estimate >= want.len() as u64, "{what}: estimate {estimate}");
                    let distinct: std::collections::BTreeSet<usize> =
                        conds.iter().map(|(c, _)| *c).collect();
                    assert_eq!(
                        e.index_stats()
                            .estimate_captures
                            .load(std::sync::atomic::Ordering::Relaxed)
                            - captures,
                        distinct.len(),
                        "{what}: one capture per involved index"
                    );
                    scanned += usize::from(!want.is_empty());
                    // facet_candidates against the rows the request can count.
                    let request = r.to_request(t, &indexes);
                    // The caller evaluates the conditions, so their columns are fetched too.
                    let mut wanted = columns.clone();
                    for (c, _) in r.filters.iter().chain(&r.selections) {
                        let c = ColumnId::new(u16::try_from(*c).unwrap());
                        if !wanted.contains(&c) {
                            wanted.push(c);
                        }
                    }
                    let involved: std::collections::BTreeSet<usize> = r
                        .filters
                        .iter()
                        .chain(&r.selections)
                        .map(|(c, _)| *c)
                        .chain(r.counts.iter().copied())
                        .collect();
                    let roots_before = roots();
                    txn.facet_counts_filtered(&request).unwrap();
                    assert_eq!(
                        roots() - roots_before,
                        involved.len(),
                        "{what}: facet_root_captures of a facet request {r:?}"
                    );
                    let fetched = batch_rows(&txn.facet_candidates(&request, &wanted).unwrap());
                    let tried = batch_rows(&txn.try_facet_candidates(&request, &wanted).unwrap());
                    assert_eq!(tried, fetched, "{what}: try_facet_candidates");
                    let ids: Vec<RowId> = fetched.iter().map(|(id, _)| *id).collect();
                    let mut sorted = ids.clone();
                    sorted.dedup();
                    assert_eq!(sorted, ids, "{what}: candidates once each, RowId order");
                    let by_id: BTreeMap<RowId, &Row> =
                        rows.iter().map(|(id, row)| (*id, row)).collect();
                    for (id, values) in &fetched {
                        let row = by_id.get(id).unwrap_or_else(|| {
                            panic!("{what}: candidate {id:?} is not a visible row")
                        });
                        let want: Vec<Value> = wanted
                            .iter()
                            .map(|c| row.values()[c.index()].clone())
                            .collect();
                        assert_eq!(&want, values, "{what}: values of {id:?}");
                    }
                    let counted: Vec<RowId> = rows
                        .iter()
                        .filter(|(_, row)| {
                            // Counts somewhere: every filter holds, and every selection holds
                            // or the one that fails is on a counted column (its own counts).
                            let failed: Vec<usize> = r
                                .selections
                                .iter()
                                .filter(|s| !holds(row, s))
                                .map(|s| s.0)
                                .collect();
                            r.filters.iter().all(|f| holds(row, f))
                                && (failed.is_empty()
                                    || (failed.len() == 1 && r.counts.contains(&failed[0])))
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    for id in &counted {
                        assert!(ids.binary_search(id).is_ok(), "{what}: {id:?} missing");
                    }
                    let estimate = txn.facet_candidates_estimate(&request).unwrap().candidates;
                    assert!(
                        estimate >= fetched.len() as u64,
                        "{what}: candidates estimate {estimate} < {}",
                        fetched.len()
                    );
                    candidates += usize::from(!counted.is_empty());
                }
            }
            drop(tx);
        }
        assert!(
            scanned > 20 && candidates > 20,
            "seed {seed}: {scanned} scans, {candidates} candidate sets with rows"
        );
    });
}

/// Item 6c: an estimate does not wait and is `None` once an involved index no longer covers
/// the snapshot (here dropped); the forced reads are `NotCovered`.
fn estimates_are_none_for_an_uncovered_index() {
    let (e, t, indexes) = engine(9);
    let mut rng = ChaCha8Rng::seed_from_u64(9);
    for _ in 0..10 {
        commit_random(&e, t, &mut rng, 30);
    }
    let scan = rizzdb_txn::BitmapScan {
        table: t,
        conds: vec![FacetSelect {
            index: indexes[0],
            position: 0,
            values: vec![Value::Int64(1)],
        }],
    };
    let request = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![indexes[0].into()],
    };
    // A snapshot from before the drop still lists the index, which no longer has a root.
    let tx = e.begin_read_only();
    assert!(tx.bitmap_estimate(&scan).is_some());
    assert!(tx.facet_candidates_estimate(&request).is_some());
    e.drop_index(indexes[0]).unwrap();
    assert_eq!(tx.bitmap_estimate(&scan), None);
    assert_eq!(tx.facet_candidates_estimate(&request), None);
    assert!(matches!(
        tx.try_bitmap_scan(&scan, &[ColumnId::ZERO]),
        Err(Error::NotCovered { .. })
    ));
    assert!(matches!(
        tx.try_facet_counts_filtered(&request),
        Err(Error::NotCovered { .. })
    ));
    assert!(matches!(
        tx.try_facet_candidates(&request, &[ColumnId::ZERO]),
        Err(Error::NotCovered { .. })
    ));
}

/// Review of items 6a–6c (L1): one involved index is built online over existing data while a
/// writer commits; once it attaches, requests over all four indexes at fresh snapshots (the
/// writer still running) equal the oracle. Phase 30a batch D review, finding 6: the index is
/// rebuilt until its attach tail applied at least one of the writer's records, each of which
/// inserts a key no write deletes (so a catch-up or tail that drops records fails the oracle on
/// `d`'s counts), and the requests start after a commit that began after the attach.
#[allow(clippy::disallowed_methods)] // ADR 0011: a real writer thread in a test
fn filtered_counts_over_an_index_built_online() {
    rizzdb_model::seed::for_each_seed(2, |seed| {
        let e = Engine::create(Arc::new(SimVfs::new(seed)), config()).unwrap();
        let (t, first) = create(&e, 3);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..40 {
            commit_random(&e, t, &mut rng, 80);
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        // Stops the writer when the closure ends, a panic included (a failed `wait_for_index`
        // fails the test instead of leaving the writer running and the scope waiting).
        struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let committed = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            let guard = StopOnDrop(&stop);
            let writer = s.spawn(|| {
                let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 1);
                let mut commits = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // Each commit also inserts a key no write deletes, so every record the
                    // build's catch-up or tail drops leaves `d`'s counts wrong for good.
                    let mut tx = e.begin();
                    let k = rng.random_range(0..80);
                    own_write(&mut tx, t, &mut rng, k);
                    let fresh = 1_000 + i64::try_from(commits).unwrap();
                    tx.insert(t, random_row(&mut rng, fresh)).unwrap();
                    tx.commit().unwrap();
                    commits += 1;
                    committed.store(commits, std::sync::atomic::Ordering::Release);
                }
                commits
            });
            // Phase 30a item 22: events, not time. The build starts once the writer runs
            // (under load the build and every query could end before its first commit), and
            // the requests start once it committed after the attach.
            let commits_beyond = |n: usize| {
                let deadline = std::time::Instant::now() + Duration::from_secs(120);
                while committed.load(std::sync::atomic::Ordering::Acquire) <= n {
                    assert!(!writer.is_finished(), "the writer stopped");
                    assert!(
                        std::time::Instant::now() < deadline,
                        "no commit beyond {n} within 120 s"
                    );
                    std::thread::yield_now();
                }
            };
            commits_beyond(0);
            // Batch D review, finding 6: the build ran under commits only if its attach tail
            // applied a record (the tail and the catch-up both apply through `catch_up`); the
            // most records an attach applied, reset before each build, shows it. Otherwise the
            // index is rebuilt once the writer committed again (a starved writer lets a build
            // attach between two of its commits: under 8 busy loops on 4 cores up to about 100
            // builds were needed), at most 1 000 builds.
            let stats = e.sync_stats();
            let tail = || {
                let load =
                    |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
                load(&stats.max_attach_records).max(load(&stats.max_forced_attach_records))
            };
            stats.reset_maxima();
            let d = index_on(&e, t, 4);
            let mut builds = 1;
            while tail() == 0 {
                assert!(
                    builds < 1_000,
                    "no attach tail applied a record in {builds} builds"
                );
                commits_beyond(committed.load(std::sync::atomic::Ordering::Acquire));
                stats.reset_maxima();
                e.rebuild_index(d);
                assert!((0..10).any(|_| e.wait_for_index(
                    d,
                    e.visible_ts(),
                    Duration::from_secs(60)
                )));
                builds += 1;
            }
            // A commit that began after the attach: the one in flight at the attach may have
            // begun before it, the next one began after that one ended.
            commits_beyond(committed.load(std::sync::atomic::Ordering::Acquire) + 1);
            let indexes = [first[0], first[1], first[2], d];
            let all_of_d = Req {
                filters: Vec::new(),
                selections: Vec::new(),
                counts: vec![4],
            };
            let what = format!("seed {seed} d's counts after {builds} builds");
            check(&e.begin_read_only(), t, &indexes, &all_of_d, &what);
            for q in 0..30 {
                let tx = e.begin_read_only();
                let r = Req::random(&mut rng);
                check(&tx, t, &indexes, &r, &format!("seed {seed} q {q} online"));
            }
            drop(guard);
            writer.join().unwrap();
        });
    });
}

/// An engine whose facet reads run `hook` after each index root they capture.
fn hooked(seed: u64) -> (Arc<Engine>, Arc<rizzdb_txn::testing::FacetCaptureHook>) {
    let hook = rizzdb_txn::testing::FacetCaptureHook::new();
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            test: rizzdb_txn::TestHooks {
                facet_capture: Some(hook.clone()),
                ..rizzdb_txn::TestHooks::default()
            },
            ..config()
        },
    )
    .unwrap();
    (Arc::new(e), hook)
}

/// Review of items 6a–6c (L1): a commit lands between the per-index captures of every request
/// (after the first index's root): the later roots hold it, the snapshot does not, and the
/// counts at pinned and current snapshots and with own writes still equal the oracle.
fn a_commit_between_per_index_captures_keeps_counts_exact() {
    rizzdb_model::seed::for_each_seed(2, |seed| {
        let (e, hook) = hooked(seed);
        let (t, indexes) = create(&e, 4);
        let indexes: [IndexId; 4] = indexes.try_into().unwrap();
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..30 {
            commit_random(&e, t, &mut rng, 50);
        }
        let weak = Arc::downgrade(&e);
        let hook_rng = std::sync::Mutex::new(ChaCha8Rng::seed_from_u64(seed ^ 2));
        let between = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = between.clone();
        let lowest = *indexes.iter().min().unwrap();
        hook.set(Some(Arc::new(move |i, phase| {
            if i == lowest && phase == rizzdb_txn::testing::FacetCapture::After {
                let e = weak.upgrade().expect("the engine");
                commit_random(&e, t, &mut hook_rng.lock().unwrap(), 50);
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        })));
        for round in 0..4 {
            let pinned = e.begin_read_only();
            for _ in 0..5 {
                commit_random(&e, t, &mut rng, 50);
            }
            let mut tx = e.begin();
            for _ in 0..rng.random_range(1..8) {
                let k = rng.random_range(0..60);
                own_write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..8 {
                // Every index involved, so the hook's index is captured first of several.
                let mut r = Req::random(&mut rng);
                r.counts = vec![1, 2, 3, 4];
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("seed {seed} round {round} q {q} {what}");
                    check(txn, t, &indexes, &r, &what);
                }
            }
        }
        hook.set(None);
        assert!(
            between.load(std::sync::atomic::Ordering::Relaxed) > 50,
            "commits between captures"
        );
    });
}

/// Review of items 6a–6c (L1): mid-request, after the first index's root is captured, the
/// second index is dropped, so the snapshot is covered for one involved index and not for
/// the other: both forms are `NotCovered`, never a partial answer.
fn a_request_covered_for_one_index_only_is_not_covered() {
    let (e, hook) = hooked(11);
    let (t, indexes) = create(&e, 2);
    let mut rng = ChaCha8Rng::seed_from_u64(11);
    for _ in 0..10 {
        commit_random(&e, t, &mut rng, 30);
    }
    let (first, second) = (indexes[0].min(indexes[1]), indexes[0].max(indexes[1]));
    let weak = Arc::downgrade(&e);
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = dropped.clone();
    hook.set(Some(Arc::new(move |i, phase| {
        if i == first
            && phase == rizzdb_txn::testing::FacetCapture::After
            && !flag.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            weak.upgrade()
                .expect("the engine")
                .drop_index(second)
                .unwrap();
        }
    })));
    let tx = e.begin_read_only();
    let request = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![first.into(), second.into()],
    };
    assert!(matches!(
        tx.facet_counts_filtered(&request),
        Err(Error::NotCovered { .. })
    ));
    assert!(dropped.load(std::sync::atomic::Ordering::Relaxed));
    assert!(matches!(
        tx.try_facet_counts_filtered(&request),
        Err(Error::NotCovered { .. })
    ));
    hook.set(None);
}

/// Filters, selections (slot, values) and counted slots of one request.
type Case = (
    Vec<(usize, Vec<Value>)>,
    Vec<(usize, Vec<Value>)>,
    Vec<usize>,
);

/// Review of items 6a–6c (L1): an index on a column added after rows were stored. The old
/// rows are short and read the column's default (7); some are patched to other values, new
/// rows hold any. Requests filtering, selecting and counting on it equal the oracle (whose
/// scan conforms the short rows).
fn an_index_on_a_column_added_later_reads_the_default() {
    let (e, t, indexes) = engine(13);
    let mut rng = ChaCha8Rng::seed_from_u64(13);
    for _ in 0..20 {
        commit_random(&e, t, &mut rng, 40);
    }
    let (f, _) = e
        .add_column(
            t,
            ColumnDef {
                name: "f".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            Value::Int64(7),
        )
        .unwrap();
    let mut tx = e.begin();
    let mut rows = tx.scan(t).unwrap();
    rows.truncate(10);
    for (id, _) in &rows {
        tx.update_columns(t, *id, &[(f, Value::Int64(rng.random_range(0..3)))])
            .unwrap();
    }
    for k in 100..110 {
        let mut values = random_row(&mut rng, k).values().to_vec();
        values.push(Value::Int64(rng.random_range(0..9)));
        tx.insert(t, Row::new(values)).unwrap();
    }
    tx.commit().unwrap();
    let fi = index_on(&e, t, f.index());
    let slot = f.index();
    let a = |vs: &[i64]| (1, vs.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>());
    let fv = |vs: &[i64]| {
        (
            slot,
            vs.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>(),
        )
    };
    let cases: Vec<Case> = vec![
        (vec![], vec![], vec![slot]),
        (vec![fv(&[7])], vec![], vec![slot, 1]),
        (vec![], vec![fv(&[7, 1])], vec![slot, 3]),
        (vec![a(&[0, 1])], vec![fv(&[7])], vec![slot]),
        (vec![fv(&[0, 2, 8])], vec![a(&[2])], vec![1, 2]),
    ];
    let index_of = |c: usize| if c == slot { fi } else { indexes[c - 1] };
    let mut tx = e.begin();
    for _ in 0..5 {
        let k = rng.random_range(0..40);
        if let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            tx.update_columns(t, id, &[(f, Value::Int64(rng.random_range(0..3)))])
                .unwrap();
        }
    }
    let read = e.begin_read_only();
    for (filters, selections, counts) in &cases {
        let request = FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: filters
                .iter()
                .map(|(c, vs)| FacetSelect {
                    index: index_of(*c),
                    position: 0,
                    values: vs.clone(),
                })
                .collect(),
            selections: selections
                .iter()
                .map(|(c, vs)| FacetSelect {
                    index: index_of(*c),
                    position: 0,
                    values: vs.clone(),
                })
                .collect(),
            counts: counts.iter().map(|c| index_of(*c).into()).collect(),
        };
        for (txn, what) in [(&read, "committed"), (&tx, "own")] {
            let got = txn.facet_counts_filtered(&request).unwrap();
            let (matched, columns) = oracle_of(txn, t, filters, selections, counts);
            assert_eq!(
                (got.matched, &got.columns),
                (matched, &columns),
                "{:?} {what}: {filters:?} {selections:?} {counts:?}",
                storage()
            );
        }
    }
    // The default is counted: the first case's counts hold 7 for the unpatched old rows.
    let all = read
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![],
            selections: vec![],
            counts: vec![fi.into()],
        })
        .unwrap();
    assert!(
        all.columns[0]
            .iter()
            .any(|(v, n)| *v == Value::Int64(7) && *n > 5),
        "{all:?}"
    );
}

/// Review of items 6a–6c (L1): after a checkpoint, more commits (a WAL tail replayed into the
/// loaded indexes) and a reopen, requests equal the oracle. The loaded writer's state before
/// its settle is internal to the open (it settles before the indexes attach), so the
/// unsettled writer's reads are not reachable here; item 7's crash loop covers recovery.
fn filtered_counts_after_a_reopen_equal_the_oracle() {
    let vfs = SimVfs::new(15);
    let e = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
    let (t, indexes) = create(&e, 4);
    let indexes: [IndexId; 4] = indexes.try_into().unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(15);
    for _ in 0..30 {
        commit_random(&e, t, &mut rng, 50);
    }
    e.checkpoint().unwrap();
    for _ in 0..20 {
        commit_random(&e, t, &mut rng, 50);
    }
    drop(e);
    let e = Engine::open(Arc::new(vfs.clone()), config()).unwrap();
    for i in indexes {
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    }
    let mut tx = e.begin();
    for _ in 0..6 {
        let k = rng.random_range(0..60);
        own_write(&mut tx, t, &mut rng, k);
    }
    let read = e.begin_read_only();
    for q in 0..40 {
        let r = Req::random(&mut rng);
        check(&read, t, &indexes, &r, &format!("q {q} reopened"));
        check(&tx, t, &indexes, &r, &format!("q {q} reopened, own writes"));
    }
}

/// Review of 29c item 3, findings 2 and 4: what the reads report to the index scan counters
/// (`IndexStats::{index_scans, candidates, rechecked, false_positives}`) and the estimates'
/// own rows. Six clean rows, `a = k % 3`; then row 0 moves from `a = 0` to 3 and row 1 from 1
/// to 0, both dirty. A scan of `a = 0` has three committed candidates (rows 0, 1 and 3), two
/// of them dirty and rechecked, one of which (row 0) fails: it counts 3, 2 and 1 and returns
/// rows 1 and 3. The counts without a condition recheck the two dirty rows; the candidates
/// count their six rows. With three own writes (an insert, an update, a delete) both
/// estimates add 3 to the table's rows bound and to their candidates.
fn index_scans_count_candidates_rechecks_and_false_positives() {
    use std::sync::atomic::Ordering::Relaxed;
    let (e, t, indexes) = engine(11);
    let row = |k: i64, a: i64| {
        Row::new(vec![
            Value::Int64(k),
            value(1, a),
            value(2, 0),
            value(3, 0),
            value(4, 0),
            Value::Int64(0),
        ])
    };
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..6)
        .map(|k| tx.insert(t, row(k, k % 3)).unwrap())
        .collect();
    tx.commit().unwrap();
    e.gc();
    while e.maintain() != rizzdb_txn::Step::Idle {}
    assert_eq!(e.index_dirty_len(indexes[0]), Some(0), "clean");
    let mut tx = e.begin();
    tx.update(t, ids[0], row(0, 3)).unwrap();
    tx.update(t, ids[1], row(1, 0)).unwrap();
    tx.commit().unwrap();
    assert_eq!(e.index_dirty_len(indexes[0]), Some(2));
    let stats = || {
        let st = e.index_stats();
        [
            st.index_scans.load(Relaxed),
            st.candidates.load(Relaxed),
            st.rechecked.load(Relaxed),
            st.false_positives.load(Relaxed),
        ]
    };
    let delta = |before: [usize; 4]| {
        let now = stats();
        [0, 1, 2, 3].map(|n| now[n] - before[n])
    };
    let scan = rizzdb_txn::BitmapScan {
        table: t,
        conds: vec![FacetSelect {
            index: indexes[0],
            position: 0,
            values: vec![value(1, 0)],
        }],
    };
    let counts = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![indexes[0].into()],
    };
    let tx = e.begin_read_only();
    let before = stats();
    let got = tx.bitmap_scan(&scan, &[ColumnId::ZERO]).unwrap();
    assert_eq!(got.row_ids, vec![ids[1], ids[3]]);
    assert_eq!(
        delta(before),
        [1, 3, 2, 1],
        "scan: one scan, 3 candidates, 2 rechecked, 1 false"
    );
    let before = stats();
    assert_eq!(tx.facet_counts_filtered(&counts).unwrap().rows_fetched, 2);
    assert_eq!(
        delta(before),
        [1, 0, 2, 0],
        "counts: the two dirty rows rechecked"
    );
    let before = stats();
    let got = tx.facet_candidates(&counts, &[ColumnId::new(1)]).unwrap();
    assert_eq!(got.row_ids, ids);
    assert_eq!(delta(before), [1, 6, 0, 0], "candidates: every row");
    drop(tx);
    // Estimates with a write set: the table's rows are the smallest total of a captured
    // position's bitmaps (8 at `a`, the only index captured: the two dirty rows have two bits
    // each), plus the three own rows; the scan's candidates are `a = 0`'s three bits plus 3,
    // the counts' (no condition) the rows bound.
    let mut tx = e.begin();
    tx.insert(t, row(10, 1)).unwrap();
    tx.update(t, ids[2], row(2, 1)).unwrap();
    tx.delete(t, ids[4]).unwrap();
    assert_eq!(
        tx.bitmap_estimate(&scan),
        Some(rizzdb_txn::Estimate {
            candidates: 3 + 3,
            rows: 8 + 3
        })
    );
    assert_eq!(
        tx.facet_candidates_estimate(&counts),
        Some(rizzdb_txn::Estimate {
            candidates: 8 + 3,
            rows: 8 + 3
        })
    );
}

/// Review of 29c item 3, finding 4: the debug assertions B13 moved into `FacetPlan` still
/// fire (debug builds). `facet_candidates` without the column of a condition:
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "facet_candidates without a condition column")]
fn candidates_without_a_condition_column_panic_in_debug_builds() {
    let (e, t, indexes) = engine(12);
    let request = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![FacetSelect {
            index: indexes[0],
            position: 0,
            values: vec![value(1, 0)],
        }],
        selections: vec![],
        counts: vec![indexes[1].into()],
    };
    let _ = e
        .begin_read_only()
        .facet_candidates(&request, &[ColumnId::ZERO]);
}

/// The planner's estimates of an invalid request (here naming no index):
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "bitmap_estimate of an invalid scan")]
fn a_bitmap_estimate_of_an_invalid_scan_panics_in_debug_builds() {
    let (e, t, _) = engine(13);
    let scan = rizzdb_txn::BitmapScan {
        table: t,
        conds: vec![],
    };
    let _ = e.begin_read_only().bitmap_estimate(&scan);
}

/// The same for the candidates' estimate.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "facet_candidates_estimate of an invalid request")]
fn a_candidates_estimate_of_an_invalid_request_panics_in_debug_builds() {
    let (e, t, _) = engine(14);
    let request = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![],
    };
    let _ = e.begin_read_only().facet_candidates_estimate(&request);
}

on_storages!(
    filtered_counts_equal_a_scan_oracle,
    a_filter_on_a_counted_column_applies_to_its_counts,
    rows_fetched_counts_only_committed_dirty_candidates,
    invalid_requests_are_refused,
    bitmap_scans_and_candidates_equal_a_scan_oracle,
    estimates_are_none_for_an_uncovered_index,
    filtered_counts_over_an_index_built_online,
    a_commit_between_per_index_captures_keeps_counts_exact,
    a_request_covered_for_one_index_only_is_not_covered,
    an_index_on_a_column_added_later_reads_the_default,
    filtered_counts_after_a_reopen_equal_the_oracle,
    index_scans_count_candidates_rechecks_and_false_positives,
);
