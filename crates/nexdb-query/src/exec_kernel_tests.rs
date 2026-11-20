//! Phase 25a item A9: the per-batch typed aggregation kernel against today's per-row fold (the
//! oracle: the same `Aggregator` with the kernel off), with the key counter, overflowing sums
//! across lanes and batches, NULLs, filters, empty batches and the typed array's span bound.

use super::*;
use nexdb_core::query::{Query, avg, count, count_star, max, min, sum};
use nexdb_core::{ColumnDef, ColumnId, TableDef, TableId};
use proptest::prelude::*;

use crate::kernels::{MAX_SPAN, group_key_values, kernel_rows};

/// `k` (the key), `v` and `w` (`Int64`), `d` (`Decimal(18, 2)`), `t` (`Text`), all nullable.
fn table() -> TableDef {
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: true,
    };
    TableDef {
        id: TableId::ZERO,
        name: "t".to_owned(),
        columns: vec![
            c("k", DataType::Int64),
            c("v", DataType::Int64),
            c("w", DataType::Int64),
            c("d", DataType::decimal(18, 2).unwrap()),
            c("t", DataType::Text),
        ],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    }
}

const ALL: [ColumnId; 5] = [
    ColumnId::ZERO,
    ColumnId::new(1),
    ColumnId::new(2),
    ColumnId::new(3),
    ColumnId::new(4),
];

/// One row: `k`, `v`, `w`, `d` (units), `t`; `None` is NULL.
type R = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn batch_of(rows: &[R]) -> Batch {
    let ints = |f: &dyn Fn(&R) -> Option<i64>, t: DataType| {
        let mut col = Column::with_capacity(t, rows.len());
        for r in rows {
            col.push(&f(r).map_or(Value::Null, |x| {
                Value::from_physical(t, nexdb_core::Physical::I64(x))
            }));
        }
        col
    };
    let mut text = Column::empty(DataType::Text);
    for r in rows {
        text.push(&r.4.map_or(Value::Null, |x| Value::text(&format!("s{x}"))));
    }
    Batch {
        row_ids: (0..rows.len()).map(|i| RowId::new(i as u64)).collect(),
        columns: vec![
            ints(&|r| r.0, DataType::Int64),
            ints(&|r| r.1, DataType::Int64),
            ints(&|r| r.2, DataType::Int64),
            ints(&|r| r.3, DataType::decimal(18, 2).unwrap()),
            text,
        ],
    }
}

/// The query's result folded over `batches` (each with its selected rows), by the kernel or
/// (`oracle`) by today's per-row fold; and the rows the kernel folded.
fn run(q: &Query, batches: &[(Batch, Vec<usize>)], oracle: bool) -> (Vec<Vec<Value>>, u64) {
    let def = table();
    let bq = q.bind(&def).unwrap();
    let layout = Layout(&ALL);
    let mut a = Aggregator::new(&bq);
    if oracle {
        a.kernel = None;
    }
    let before = kernel_rows();
    for (b, rows) in batches {
        a.fold(&layout, b, rows);
    }
    let folded = kernel_rows() - before;
    (rows_of(a.finish().unwrap().0), folded)
}

/// The aggregates every query computes (no MIN/MAX: those keep today's path).
fn kernel_aggs(q: Query) -> Query {
    q.agg(count_star())
        .agg(count("v"))
        .agg(sum("v"))
        .agg(avg("v"))
        .agg(sum("w"))
        .agg(sum("d"))
        .agg(count("t"))
}

fn queries() -> Vec<Query> {
    vec![
        kernel_aggs(Query::table("t")),
        kernel_aggs(Query::table("t").group_by(["k"])),
        // Not the kernel's shape: MIN/MAX, a text key, two keys.
        kernel_aggs(
            Query::table("t")
                .group_by(["k"])
                .agg(min("v"))
                .agg(max("w")),
        ),
        kernel_aggs(Query::table("t").group_by(["t"])),
        kernel_aggs(Query::table("t").group_by(["k", "t"])),
    ]
}

/// A value of `mode`: small, near the `i64` extremes (sums overflow across lanes and
/// batches), or anything.
fn value(mode: u8, seed: u64) -> i64 {
    match mode {
        0 => (seed % 1_000) as i64 - 500,
        1 => i64::MAX - (seed % 7) as i64,
        2 => i64::MIN + (seed % 7) as i64,
        _ => seed as i64,
    }
}

fn rows_strategy() -> impl Strategy<Value = Vec<(Vec<R>, Option<Vec<bool>>)>> {
    // Per test: the key span (small, around 65 536, beyond it, extremes), the value mode and
    // NULL rate; then 1–4 batches of 0–8 192 rows, each optionally filtered.
    (0u8..4, 0u8..4, 0u8..3, 1usize..5).prop_flat_map(|(keys, vals, nulls, n)| {
        proptest::collection::vec(
            (
                prop_oneof![0usize..20, 0usize..8_193, Just(1usize), Just(8_192usize)],
                any::<u64>(),
                any::<bool>(),
            ),
            n,
        )
        .prop_map(move |specs| {
            specs
                .into_iter()
                .map(|(len, seed, filtered)| {
                    let mut x = seed;
                    let mut next = move || {
                        x = x
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        x >> 11
                    };
                    let null = |r: u64| nulls > 0 && r.is_multiple_of([1, 50, 4][nulls as usize]);
                    let rows: Vec<R> = (0..len)
                        .map(|_| {
                            let r = next();
                            let k = match keys {
                                0 => (r % 40) as i64,
                                1 => (r % 65_600) as i64 - 30,
                                2 => (r % 200_000) as i64 - 100_000,
                                _ => [i64::MIN, i64::MAX, 0, -1][(r % 4) as usize],
                            };
                            let v = value(vals, next());
                            let w = value(vals, next());
                            let d = (next() % 2_000_000_000_000) as i64 - 1_000_000_000_000;
                            let opt = |x: i64, r: u64| (!null(r)).then_some(x);
                            (
                                opt(k, next()),
                                opt(v, next()),
                                opt(w, next()),
                                opt(d, next()),
                                opt((r % 9) as i64, next()),
                            )
                        })
                        .collect();
                    let sel = filtered.then(|| (0..len).map(|_| next() % 3 != 0).collect());
                    (rows, sel)
                })
                .collect()
        })
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        ..nexdb_model::seed::proptest_config()
    })]

    /// Exit 3, item A9: the typed kernel equals today's per-row fold for every shape: keys of
    /// any span, NULL patterns, filters, batch sizes 1–8 192 and `Int64` sums that overflow
    /// `i64` across lanes and batches (`SUM` of `Int64` is exact in `i128`; a result beyond
    /// `i64` is an error in both).
    #[test]
    fn typed_kernel_equals_value_fold(batches in rows_strategy()) {
        let batches: Vec<(Batch, Vec<usize>)> = batches
            .into_iter()
            .map(|(rows, sel)| {
                let b = batch_of(&rows);
                let sel = match sel {
                    None => (0..rows.len()).collect(),
                    Some(keep) => (0..rows.len()).filter(|i| keep[*i]).collect(),
                };
                (b, sel)
            })
            .collect();
        for q in queries() {
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&q, &batches, false).0));
            let want = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&q, &batches, true).0));
            prop_assert_eq!(got.is_ok(), want.is_ok());
            if let (Ok(g), Ok(w)) = (got, want) {
                prop_assert_eq!(g, w, "{:?}", q);
            }
        }
    }
}

/// The two kernel shapes' queries (no key; one `Int64` key) with `SUM(v)` and `COUNT(*)`.
fn summed(grouped: bool) -> Query {
    let q = Query::table("t");
    let q = if grouped { q.group_by(["k"]) } else { q };
    q.agg(sum("v")).agg(count_star())
}

fn all(rows: Vec<R>) -> (Batch, Vec<usize>) {
    let sel = (0..rows.len()).collect();
    (batch_of(&rows), sel)
}

fn r(k: i64, v: i64) -> R {
    (Some(k), Some(v), Some(0), Some(0), Some(0))
}

/// The result's rows as values.
fn rows_of(out: Option<ResultBatch>) -> Vec<Vec<Value>> {
    let Some(b) = out else {
        return Vec::new();
    };
    (0..b.len())
        .map(|i| b.columns().iter().map(|c| c.get(i)).collect())
        .collect()
}

/// Overflow (mutation-checked): sums near `i64::MAX` overflow a lane within a batch and
/// across batches, in each lane, without and with a key; the exact `i128` total is kept, and a
/// total beyond `i64` is the same error as today's.
#[test]
fn kernel_sums_overflow_exactly_across_lanes_and_batches() {
    let near = i64::MAX / 2 + 1;
    for grouped in [false, true] {
        // Every lane adds `near` twice in a row (an overflow), then `-near` twice, over three
        // batches whose signs alternate (lanes carry across batches); 2 groups when grouped.
        let mut batches = Vec::new();
        let mut want_total = 0i128;
        for b in 0..3 {
            let rows: Vec<R> = (0..64)
                .map(|i| {
                    let sign = if (i / 16 + b) % 2 == 0 { 1 } else { -1 };
                    want_total += i128::from(sign * near);
                    r(i64::from(i % 2 == 0), sign * near)
                })
                .collect();
            batches.push(all(rows));
        }
        want_total += 64 * i128::from(i64::MAX) + 64 * i128::from(i64::MIN);
        // And a batch whose every value is `i64::MAX`: each lane overflows on its second add.
        batches.push(all((0..64)
            .map(|i| r(i64::from(i % 2 == 0), i64::MAX))
            .collect()));
        batches.push(all((0..64)
            .map(|i| r(i64::from(i % 2 == 0), i64::MIN))
            .collect()));
        let q = summed(grouped);
        let (got, folded) = run(&q, &batches, false);
        let (want, _) = run(&q, &batches, true);
        assert_eq!(folded, 3 * 64 + 128, "every row by the kernel");
        assert_eq!(got.clone(), want, "grouped {grouped}");
        let total: i128 = got
            .iter()
            .map(|row| match row[usize::from(grouped)] {
                Value::Int64(x) => i128::from(x),
                ref v => panic!("{v:?}"),
            })
            .sum();
        assert_eq!(total, want_total);
    }
    // A total beyond `i64`: the same error as today's fold.
    let batches = vec![all((0..16).map(|_| r(0, i64::MAX)).collect())];
    for grouped in [false, true] {
        let q = summed(grouped);
        let def = table();
        let bq = q.bind(&def).unwrap();
        let fold = |oracle: bool| {
            let mut a = Aggregator::new(&bq);
            if oracle {
                a.kernel = None;
            }
            for (b, rows) in &batches {
                a.fold(&Layout(&ALL), b, rows);
            }
            a.finish().map(|(o, _)| o)
        };
        assert_eq!(fold(false).unwrap_err(), fold(true).unwrap_err());
    }
}

/// The NULL rule, filters and empty batches: a batch with a NULL in the key or an aggregated
/// column, or with rows left out by the filter, takes today's path; an empty batch folds
/// nothing; the results equal the oracle's.
#[test]
fn nulls_filters_and_empty_batches_take_todays_path() {
    for grouped in [false, true] {
        let q = summed(grouped).agg(count("v"));
        let null_key = vec![(None, Some(1), Some(0), Some(0), Some(0)), r(1, 2)];
        let null_v = vec![(Some(1), None, Some(0), Some(0), Some(0)), r(1, 2)];
        let clean = (0..10).map(|i| r(i % 3, i)).collect::<Vec<_>>();
        let filtered = (batch_of(&clean), vec![0, 2, 5]);
        #[allow(clippy::type_complexity)]
        let cases: Vec<(Vec<(Batch, Vec<usize>)>, u64)> = vec![
            (vec![all(null_key)], if grouped { 0 } else { 2 }),
            (vec![all(null_v)], 0),
            (vec![filtered], 0),
            (vec![all(Vec::new())], 0),
            (
                vec![all(Vec::new()), all(clean.clone()), all(Vec::new())],
                10,
            ),
        ];
        for (batches, kernel) in cases {
            let (got, folded) = run(&q, &batches, false);
            let (want, _) = run(&q, &batches, true);
            assert_eq!(folded, kernel, "grouped {grouped}");
            assert_eq!(got, want, "grouped {grouped}");
        }
    }
}

/// The typed array's bound (mutation-checked): keys spanning exactly 65 536 values are
/// folded by the kernel; a key that widens the span to 65 537 stops the kernel at its row
/// (the rest of the batch takes today's path), and later batches inside the span use it
/// again. Keys at the `i64` extremes are not a wrapped slot.
#[test]
fn the_typed_array_spans_at_most_65_536_keys() {
    let q = summed(true);
    let top = i64::try_from(MAX_SPAN).unwrap() - 1;
    let wide = vec![
        all(vec![r(0, 1), r(top, 2), r(5, 3)]),
        all(vec![r(7, 1), r(top + 1, 2), r(3, 3), r(-1, 4)]),
        all(vec![r(9, 1), r(top, 1)]),
    ];
    let (got, folded) = run(&q, &wide, false);
    let (want, _) = run(&q, &wide, true);
    assert_eq!(got, want);
    assert_eq!(
        folded,
        3 + 1 + 2,
        "the second batch stops at its second row"
    );
    let below = vec![all(vec![r(-5, 1), r(top - 5, 1), r(-6, 1)])];
    let (got, folded) = run(&q, &below, false);
    assert_eq!(folded, 2, "growing down stops at 65 537 values too");
    assert_eq!(got, run(&q, &below, true).0);
    let extremes = vec![
        all(vec![r(i64::MAX, 1), r(i64::MAX - 1, 2)]),
        all(vec![r(i64::MIN, 3), r(i64::MAX, 4)]),
    ];
    let (got, folded) = run(&q, &extremes, false);
    assert_eq!(got, run(&q, &extremes, true).0);
    assert_eq!(folded, 2, "the extremes span the whole of i64");
}

/// Finding M12 (fails before: today's fold built one key per local group of each batch): a
/// typed key builds its `Vec<Value>` once per group, at the merge.
#[test]
fn typed_keys_build_one_value_key_per_group() {
    let batches: Vec<(Batch, Vec<usize>)> = (0..100)
        .map(|b| all((0..1_000).map(|i| r((i + b) % 10, i)).collect()))
        .collect();
    let q = summed(true);
    let before = group_key_values();
    let (out, folded) = run(&q, &batches, false);
    assert_eq!(folded, 100_000);
    assert_eq!(out.len(), 10);
    assert_eq!(group_key_values() - before, 10, "one key per group");
}
