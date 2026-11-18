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

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, RowId, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, FacetCounts, FacetRequest, FacetSelect, RowStorage, Txn};
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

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
            fn run(s: nexdb_txn::RowStorage) {
                super::STORAGE.with(|c| c.set(s));
                super::$name();
            }
            #[test]
            fn reference() {
                run(nexdb_txn::RowStorage::Reference);
            }
            #[test]
            fn lsm() {
                run(nexdb_txn::RowStorage::Lsm);
            }
            #[test]
            fn column() {
                run(nexdb_txn::RowStorage::Column);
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
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage(),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let names = ["ia", "ib", "ic", "id"];
    let indexes = COLUMNS.map(|(c, _)| {
        e.create_index(names[c - 1], t, ColumnId::new(u16::try_from(c).unwrap()))
            .unwrap()
            .0
    });
    for i in indexes {
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t, indexes)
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
            values: vs.iter().map(|v| value(*c, *v)).collect(),
        };
        FacetRequest {
            table: t,
            filters: self.filters.iter().map(select).collect(),
            selections: self.selections.iter().map(select).collect(),
            counts: self.counts.iter().map(|c| indexes[c - 1]).collect(),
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
    let rows: Vec<(RowId, Row)> = tx.scan(t).unwrap();
    let holds = |row: &Row, (c, vs): &(usize, Vec<i64>)| {
        vs.iter().any(|v| row.values()[*c] == value(*c, *v))
    };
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
    assert_eq!(tried, got, "{what}: the try_ form");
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
    nexdb_model::seed::for_each_seed(6, |seed| {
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
    while e.maintain() != nexdb_txn::Step::Idle {}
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
    let sel = |index, values: Vec<Value>| FacetSelect { index, values };
    let base = FacetRequest {
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![indexes[0]],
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
            counts: vec![ordered],
            ..base.clone()
        },
        "ordered index",
    );
    refused(
        FacetRequest {
            counts: vec![other_index],
            ..base.clone()
        },
        "another table's index",
    );
    refused(
        FacetRequest {
            filters: vec![sel(indexes[1], vec![Value::Int64(1)])],
            ..base.clone()
        },
        "an Int64 value for the Text column",
    );
    refused(
        FacetRequest {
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
            counts: vec![indexes[0], second],
            ..base.clone()
        },
        "two indexes on one column",
    );
    refused(
        FacetRequest {
            counts: vec![],
            ..base.clone()
        },
        "no index",
    );
    // An empty value list selects nothing; it is not an error.
    let none = tx
        .facet_counts_filtered(&FacetRequest {
            selections: vec![sel(indexes[2], vec![])],
            ..base.clone()
        })
        .unwrap();
    assert_eq!(none.matched, 0);
}

/// The rows of `batch` as `(RowId, values)`.
fn batch_rows(batch: &nexdb_core::Batch) -> Vec<(RowId, Vec<Value>)> {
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
    nexdb_model::seed::for_each_seed(4, |seed| {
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
                let scan = nexdb_txn::BitmapScan {
                    table: t,
                    conds: conds
                        .iter()
                        .map(|(c, vs)| FacetSelect {
                            index: indexes[c - 1],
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
                    let got = batch_rows(&txn.bitmap_scan(&scan, &columns).unwrap());
                    assert_eq!(got, want, "{what}: bitmap_scan {conds:?}");
                    let tried = batch_rows(&txn.try_bitmap_scan(&scan, &columns).unwrap());
                    assert_eq!(tried, want, "{what}: try_bitmap_scan");
                    let captures = e
                        .index_stats()
                        .estimate_captures
                        .load(std::sync::atomic::Ordering::Relaxed);
                    let estimate = txn.bitmap_estimate(&scan).unwrap();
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
                    let fetched = batch_rows(&txn.facet_candidates(&request, &columns).unwrap());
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
                        assert_eq!(&project(*id, row).1, values, "{what}: values of {id:?}");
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
                    let estimate = txn.facet_candidates_estimate(&request).unwrap();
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
    let scan = nexdb_txn::BitmapScan {
        table: t,
        conds: vec![FacetSelect {
            index: indexes[0],
            values: vec![Value::Int64(1)],
        }],
    };
    let request = FacetRequest {
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![indexes[0]],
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
}

on_storages!(
    filtered_counts_equal_a_scan_oracle,
    a_filter_on_a_counted_column_applies_to_its_counts,
    rows_fetched_counts_only_committed_dirty_candidates,
    invalid_requests_are_refused,
    bitmap_scans_and_candidates_equal_a_scan_oracle,
    estimates_are_none_for_an_uncovered_index,
);
