//! Facet reads over positions of multi-column and banded bitmap
//! indexes, on the reference, LSM and column-primary storages.
//!
//! The oracle is independent of the engine: it scans the snapshot through `Txn::scan` (own
//! writes included) and computes a banded position's band with its own bound search
//! ([`band`]), never `Bands::band_of`.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, Error, IndexId, Row, RowId, TableDefInput,
    TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{
    BitmapScan, Engine, EngineConfig, FacetRequest, FacetSelect, IndexColumn, RowStorage, Txn,
};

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

/// The table's columns after `id` (slot 1..=7): name and value domain `0..n`.
const COLUMNS: [(&str, i64); 7] = [
    ("a", 4),
    ("c", 3),
    ("w", 20),
    ("x", 50),
    ("y", 8),
    ("s", 6),
    ("u", 5),
];

/// Bounds of the banded columns (slot → bounds).
fn bounds_of(slot: usize) -> Option<&'static [i64]> {
    match slot {
        3 => Some(&[5, 12]),
        4 => Some(&[10, 25, 40]),
        5 => Some(&[3]),
        _ => None,
    }
}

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

fn config() -> EngineConfig {
    EngineConfig {
        row_storage: storage(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn table() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let mut columns = vec![col("id")];
    columns.extend(COLUMNS.iter().map(|(n, _)| col(n)));
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("p"),
        columns,
        primary_key: vec![ColumnId::ZERO],
    }
}

fn slot(c: usize) -> ColumnId {
    ColumnId::new(u16::try_from(c).unwrap())
}

/// Position `slot` of a bitmap index: banded where [`bounds_of`] says.
fn position(c: usize) -> BitmapColumn {
    BitmapColumn {
        column: slot(c),
        bands: bounds_of(c).map(|b| {
            Bands::new(
                DataType::Int64,
                b.iter().map(|v| Value::Int64(*v)).collect(),
            )
            .unwrap()
        }),
    }
}

/// A bitmap index over `slots` (in this order), attached.
fn index(e: &Engine, t: TableId, name: &str, slots: &[usize]) -> IndexId {
    let positions: Vec<BitmapColumn> = slots.iter().map(|c| position(*c)).collect();
    let (i, _) = e.create_bitmap_index(name, t, &positions).unwrap();
    assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    i
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    values.extend(
        COLUMNS
            .iter()
            .map(|(_, n)| Value::Int64(rng.random_range(0..*n))),
    );
    Row::new(values)
}

/// One write of key `k` in `tx`: an insert if absent, else a full update, a patch of one
/// column (a banded column's patch may or may not cross a bound), or a delete.
fn own_write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..10) {
            0..=1 => tx.delete(t, id).unwrap(),
            2..=3 => tx.update(t, id, random_row(rng, k)).unwrap(),
            _ => {
                let c = rng.random_range(1..=COLUMNS.len());
                let v = rng.random_range(0..COLUMNS[c - 1].1);
                tx.update_columns(t, id, &[(slot(c), Value::Int64(v))])
                    .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng, keys: i64) {
    let mut tx = e.begin();
    let mut touched = BTreeSet::new();
    for _ in 0..rng.random_range(1..=6) {
        let k = rng.random_range(0..keys);
        if touched.insert(k) {
            own_write(&mut tx, t, rng, k);
        }
    }
    tx.commit().unwrap();
}

/// The positions the property tests address: `(index slot, position, column slot)`. Index 0 is
/// `[a, w banded, x banded]`, index 1 `[c, y banded]`; each column through one position.
const POSITIONS: [(usize, u8, usize); 5] = [(0, 0, 1), (0, 1, 3), (0, 2, 4), (1, 0, 2), (1, 1, 5)];

/// A request in column terms: per filter and selection a `POSITIONS` entry and its codes
/// (values, or band numbers at a banded position); counted entries.
#[derive(Clone, Debug)]
struct Req {
    filters: Vec<(usize, Vec<i64>)>,
    selections: Vec<(usize, Vec<i64>)>,
    counts: Vec<usize>,
}

/// The codes a condition on `POSITIONS[p]` draws from: band numbers `0..=len` at a banded
/// position, values `0..=n` (one past the domain: no row holds it) otherwise.
fn codes(p: usize) -> i64 {
    let c = POSITIONS[p].2;
    bounds_of(c).map_or(COLUMNS[c - 1].1, |b| i64::try_from(b.len()).unwrap())
}

impl Req {
    fn random(rng: &mut ChaCha8Rng) -> Self {
        let values = |rng: &mut ChaCha8Rng, p: usize| {
            (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..=codes(p)))
                .collect::<Vec<_>>()
        };
        let mut filters = Vec::new();
        for _ in 0..rng.random_range(0..=2) {
            let p = rng.random_range(0..POSITIONS.len());
            filters.push((p, values(rng, p)));
        }
        let mut ps: Vec<usize> = (0..POSITIONS.len()).collect();
        ps.shuffle(rng);
        ps.truncate(rng.random_range(0..=3));
        ps.sort_unstable();
        let selections = ps.into_iter().map(|p| (p, values(rng, p))).collect();
        let mut counts: Vec<usize> = (0..POSITIONS.len())
            .filter(|_| rng.random_bool(0.5))
            .collect();
        counts.shuffle(rng);
        if counts.is_empty() {
            counts.push(rng.random_range(0..POSITIONS.len()));
        }
        Self {
            filters,
            selections,
            counts,
        }
    }

    fn at(p: usize, indexes: &[IndexId; 2]) -> IndexColumn {
        let (i, position, _) = POSITIONS[p];
        IndexColumn::new(indexes[i], position)
    }

    fn select(p: usize, vs: &[i64], indexes: &[IndexId; 2]) -> FacetSelect {
        let at = Self::at(p, indexes);
        FacetSelect::new(
            at.index,
            at.position,
            vs.iter().map(|v| Value::Int64(*v)).collect(),
        )
    }

    fn to_request(&self, t: TableId, indexes: &[IndexId; 2]) -> FacetRequest {
        FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: self
                .filters
                .iter()
                .map(|(p, vs)| Self::select(*p, vs, indexes))
                .collect(),
            selections: self
                .selections
                .iter()
                .map(|(p, vs)| Self::select(*p, vs, indexes))
                .collect(),
            counts: self.counts.iter().map(|p| Self::at(*p, indexes)).collect(),
        }
    }
}

/// A row's code at `POSITIONS[p]`: the value, or the oracle's band.
fn code(row: &Row, p: usize) -> i64 {
    let c = POSITIONS[p].2;
    let Value::Int64(v) = row.values()[c] else {
        panic!("an Int64 column")
    };
    bounds_of(c).map_or(v, |b| band(b, v))
}

fn holds(row: &Row, (p, vs): &(usize, Vec<i64>)) -> bool {
    vs.contains(&code(row, *p))
}

/// The oracle: `matched` and per counted position its `(code, rows)` under every filter and
/// the selections on other positions.
fn oracle(rows: &[(RowId, Row)], r: &Req) -> (usize, Vec<Vec<(Value, usize)>>) {
    let matched = rows
        .iter()
        .filter(|(_, row)| {
            r.filters.iter().all(|f| holds(row, f)) && r.selections.iter().all(|s| holds(row, s))
        })
        .count();
    let columns = r
        .counts
        .iter()
        .map(|&p| {
            let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
            for (_, row) in rows {
                if r.filters.iter().all(|f| holds(row, f))
                    && r.selections
                        .iter()
                        .filter(|s| s.0 != p)
                        .all(|s| holds(row, s))
                {
                    *counts.entry(code(row, p)).or_default() += 1;
                }
            }
            counts
                .into_iter()
                .map(|(v, n)| (Value::Int64(v), n))
                .collect()
        })
        .collect();
    (matched, columns)
}

fn engine(seed: u64) -> (Engine, TableId, [IndexId; 2]) {
    let e = Engine::create(Arc::new(SimVfs::new(seed)), config()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let indexes = [index(&e, t, "awx", &[1, 3, 4]), index(&e, t, "cy", &[2, 5])];
    (e, t, indexes)
}

fn captures(e: &Engine) -> usize {
    e.index_stats().facet_root_captures.load(Ordering::Relaxed)
}

/// Exit 3's property test: random histories of inserts, updates, patches that cross bands or
/// stay within one, and deletes (with GC and maintenance passes, so the positions' D grow and
/// shrink), then at a pinned snapshot, the current one and in a transaction with own writes:
/// every random request over positions of two indexes (banded and unbanded) equals the oracle
/// (counts by band where banded, `matched`, `FacetCounts::bands`), with one root capture per
/// involved index; `bitmap_scan` equals the filtered scan, `facet_candidates` holds every row
/// the request can count, and both estimates bound their reads.
fn reads_over_positions_equal_a_band_oracle() {
    rizzdb_model::seed::for_each_seed(4, |seed| {
        let (e, t, indexes) = engine(seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let keys = 60;
        for _ in 0..30 {
            commit_random(&e, t, &mut rng, keys);
        }
        let (mut fetched, mut nonzero, mut scanned) = (0, 0, 0);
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
            for _ in 0..rng.random_range(1..12) {
                let k = rng.random_range(0..keys + 10);
                own_write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..10 {
                let r = Req::random(&mut rng);
                let request = r.to_request(t, &indexes);
                let involved: BTreeSet<usize> = r
                    .filters
                    .iter()
                    .chain(&r.selections)
                    .map(|(p, _)| *p)
                    .chain(r.counts.iter().copied())
                    .map(|p| POSITIONS[p].0)
                    .collect();
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("{:?} seed {seed} round {round} q {q} {what}", storage());
                    let rows = txn.scan(t).unwrap();
                    let before = captures(&e);
                    let got = txn.facet_counts_filtered(&request).unwrap();
                    assert_eq!(captures(&e) - before, involved.len(), "{what}: captures");
                    let (matched, columns) = oracle(&rows, &r);
                    assert_eq!(
                        (got.matched, &got.columns),
                        (matched, &columns),
                        "{what}: {r:?}"
                    );
                    let bands: Vec<Option<Vec<Value>>> = got
                        .bands
                        .iter()
                        .map(|b| b.as_ref().map(|b| b.bounds().to_vec()))
                        .collect();
                    let want: Vec<Option<Vec<Value>>> = r
                        .counts
                        .iter()
                        .map(|p| {
                            bounds_of(POSITIONS[*p].2)
                                .map(|b| b.iter().map(|v| Value::Int64(*v)).collect())
                        })
                        .collect();
                    assert_eq!(bands, want, "{what}: FacetCounts::bands");
                    let tried = txn.try_facet_counts_filtered(&request).unwrap();
                    assert_eq!((tried.matched, &tried.columns), (matched, &columns));
                    fetched += usize::from(got.rows_fetched > 0);
                    nonzero += usize::from(got.matched > 0);
                    // The bitmap scan of the filters and selections, ANDed.
                    let conds: Vec<(usize, Vec<i64>)> =
                        r.filters.iter().chain(&r.selections).cloned().collect();
                    if !conds.is_empty() {
                        let scan = BitmapScan {
                            table: t,
                            conds: conds
                                .iter()
                                .map(|(p, vs)| Req::select(*p, vs, &indexes))
                                .collect(),
                        };
                        let columns: Vec<ColumnId> = (0..=COLUMNS.len()).map(slot).collect();
                        let got = txn.bitmap_scan(&scan, &columns).unwrap();
                        let want: Vec<RowId> = rows
                            .iter()
                            .filter(|(_, row)| conds.iter().all(|c| holds(row, c)))
                            .map(|(id, _)| *id)
                            .collect();
                        assert_eq!(got.row_ids, want, "{what}: bitmap_scan {conds:?}");
                        let estimate = txn.bitmap_estimate(&scan).unwrap();
                        assert!(estimate.candidates >= want.len() as u64, "{what}");
                        assert!(estimate.rows >= rows.len() as u64, "{what}: rows bound");
                        scanned += usize::from(!want.is_empty());
                    }
                    // The candidates hold every row the request can count, values included.
                    let columns: Vec<ColumnId> = (0..=COLUMNS.len()).map(slot).collect();
                    let batch = txn.facet_candidates(&request, &columns).unwrap();
                    let ids: BTreeSet<RowId> = batch.row_ids.iter().copied().collect();
                    for (id, row) in &rows {
                        let failed: Vec<usize> = r
                            .selections
                            .iter()
                            .filter(|s| !holds(row, s))
                            .map(|s| s.0)
                            .collect();
                        let counts = r.filters.iter().all(|f| holds(row, f))
                            && (failed.is_empty()
                                || (failed.len() == 1 && r.counts.contains(&failed[0])));
                        if counts {
                            assert!(ids.contains(id), "{what}: candidate {id:?} missing");
                        }
                    }
                    let estimate = txn.facet_candidates_estimate(&request).unwrap();
                    assert!(estimate.candidates >= ids.len() as u64, "{what}");
                }
            }
            drop(tx);
        }
        assert!(
            fetched > 10 && nonzero > 50 && scanned > 10,
            "seed {seed}: {fetched} with rechecks, {nonzero} non-empty, {scanned} scans"
        );
    });
}

/// Exit 2's rows-fetched case through the facet request: a patch of `w` that crosses a band
/// dirties the `w` position only, so a request that counts `a` and filters on `c` fetches no
/// row, while one that counts `w` rechecks the patched rows (and counts them in their new
/// bands).
fn a_band_crossing_fetches_only_for_its_position() {
    let e = Engine::create(Arc::new(SimVfs::new(3)), config()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let i = index(&e, t, "acw", &[1, 2, 3]);
    let mut tx = e.begin();
    let mut ids = Vec::new();
    for k in 0..20_i64 {
        let row = Row::new(vec![
            Value::Int64(k),
            Value::Int64(k % 4),
            Value::Int64(k % 3),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(0),
        ]);
        ids.push(tx.insert(t, row).unwrap());
    }
    tx.commit().unwrap();
    // Clean: a complete GC prune (no pin).
    e.gc();
    while e.maintain() != rizzdb_txn::Step::Idle {}
    let before = e.index_dirty_inserts_by_position(i).unwrap();
    // Pin a historical snapshot before the band crossings so we can verify per-position dirty
    // recheck isolation on older snapshots alongside zero-fetch exact reads on fresh snapshots.
    let hist = e.begin_read_only();
    // `w` 0 → 7 (band 0 → 1) for 5 rows and 0 → 3 (band 0 kept) for 5 more, in one commit;
    // nothing prunes D before the reads.
    let mut tx = e.begin();
    for (j, id) in ids[..10].iter().enumerate() {
        let w = if j < 5 { 7 } else { 3 };
        tx.update_columns(t, *id, &[(slot(3), Value::Int64(w))])
            .unwrap();
    }
    tx.commit().unwrap();
    let after = e.index_dirty_inserts_by_position(i).unwrap();
    let entered: Vec<u64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
    assert_eq!(
        entered,
        [0, 0, 5],
        "only the crossings enter D, at w's position only"
    );
    // Fresh snapshot: signed deltas are exact without storage fetches.
    let tx = e.begin_read_only();
    let colors = tx
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![FacetSelect::new(i, 1, vec![Value::Int64(0)])],
            selections: vec![],
            counts: vec![IndexColumn::new(i, 0)],
        })
        .unwrap();
    assert_eq!(colors.rows_fetched, 0, "{colors:?}");
    assert_eq!(colors.matched, 7, "c = 0: keys 0, 3, …, 18");
    let bands = tx
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![],
            selections: vec![],
            counts: vec![IndexColumn::new(i, 2)],
        })
        .unwrap();
    assert_eq!(bands.rows_fetched, 0, "fresh snapshot exact: {bands:?}");
    assert_eq!(
        bands.columns[0],
        vec![(Value::Int64(0), 15), (Value::Int64(1), 5)]
    );
    assert_eq!(
        bands.bands[0].as_ref().map(Bands::bounds),
        Some(&[Value::Int64(5), Value::Int64(12)][..])
    );
    // Historical snapshot: position 1 (`c`) still fetches 0 rows, while position 2 (`w`) fetches
    // exactly the 5 band-crossing rows.
    let hist_colors = hist
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![FacetSelect::new(i, 1, vec![Value::Int64(0)])],
            selections: vec![],
            counts: vec![IndexColumn::new(i, 0)],
        })
        .unwrap();
    assert_eq!(hist_colors.rows_fetched, 0, "{hist_colors:?}");
    let hist_bands = hist
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![],
            selections: vec![],
            counts: vec![IndexColumn::new(i, 2)],
        })
        .unwrap();
    assert_eq!(hist_bands.rows_fetched, 5, "{hist_bands:?}");
    assert_eq!(hist_bands.columns[0], vec![(Value::Int64(0), 20)]);
}

/// Exit 2's capture counter: a request over all seven positions of one index (filters,
/// selections and counts) captures its root once.
fn seven_positions_are_one_capture() {
    let e = Engine::create(Arc::new(SimVfs::new(4)), config()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let i = index(&e, t, "seven", &[1, 2, 3, 4, 5, 6, 7]);
    let mut rng = ChaCha8Rng::seed_from_u64(4);
    for _ in 0..10 {
        commit_random(&e, t, &mut rng, 40);
    }
    let tx = e.begin_read_only();
    let before = captures(&e);
    let got = tx
        .facet_counts_filtered(&FacetRequest {
            rows: None,
            rows_not: None,
            table: t,
            filters: vec![FacetSelect::new(
                i,
                0,
                vec![Value::Int64(0), Value::Int64(1)],
            )],
            selections: vec![
                FacetSelect::new(i, 2, vec![Value::Int64(0), Value::Int64(1)]),
                FacetSelect::new(i, 4, vec![Value::Int64(0)]),
            ],
            counts: (0..7).map(|p| IndexColumn::new(i, p)).collect(),
        })
        .unwrap();
    assert_eq!(captures(&e) - before, 1);
    assert_eq!(got.columns.len(), 7);
    assert_eq!(
        got.bands.iter().map(Option::is_some).collect::<Vec<_>>(),
        [false, false, true, true, true, false, false]
    );
}

/// Exit 3's errors: a position the index lacks, a band number above the band count (or not
/// an `Int64`), two selections on one position, and one column through positions of two
/// indexes are `InvalidQuery`; two selections on two positions of one index are not.
fn invalid_position_requests_are_refused() {
    let e = Engine::create(Arc::new(SimVfs::new(5)), config()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let i = index(&e, t, "aw", &[1, 3]);
    let other = index(&e, t, "wc", &[3, 2]);
    let tx = e.begin_read_only();
    let base = FacetRequest {
        rows: None,
        rows_not: None,
        table: t,
        filters: vec![],
        selections: vec![],
        counts: vec![IndexColumn::new(i, 0)],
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
            counts: vec![IndexColumn::new(i, 2)],
            ..base.clone()
        },
        "position out of range",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            filters: vec![FacetSelect::new(i, 1, vec![Value::Int64(3)])],
            ..base.clone()
        },
        "band above the band count",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            filters: vec![FacetSelect::new(i, 1, vec![Value::Int64(-1)])],
            ..base.clone()
        },
        "negative band",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            filters: vec![FacetSelect::new(i, 1, vec![Value::text("1")])],
            ..base.clone()
        },
        "a band that is not an Int64",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            selections: vec![
                FacetSelect::new(i, 1, vec![Value::Int64(0)]),
                FacetSelect::new(i, 1, vec![Value::Int64(1)]),
            ],
            ..base.clone()
        },
        "two selections on one position",
    );
    refused(
        FacetRequest {
            rows: None,
            rows_not: None,
            counts: vec![IndexColumn::new(i, 1), IndexColumn::new(other, 0)],
            ..base.clone()
        },
        "one column through positions of two indexes",
    );
    // The highest band and two selections on two positions of one index are valid.
    tx.facet_counts_filtered(&FacetRequest {
        rows: None,
        rows_not: None,
        selections: vec![
            FacetSelect::new(i, 0, vec![Value::Int64(1)]),
            FacetSelect::new(i, 1, vec![Value::Int64(2)]),
        ],
        ..base.clone()
    })
    .unwrap();
    let scan = BitmapScan {
        table: t,
        conds: vec![FacetSelect::new(other, 2, vec![Value::Int64(0)])],
    };
    assert!(matches!(
        tx.bitmap_scan(&scan, &[]),
        Err(Error::InvalidQuery { .. })
    ));
}

on_storages!(
    reads_over_positions_equal_a_band_oracle,
    a_band_crossing_fetches_only_for_its_position,
    seven_positions_are_one_capture,
    invalid_position_requests_are_refused,
);
