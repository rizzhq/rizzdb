//! Tests of the per-batch typed aggregation kernel against the per-row fold (the
//! oracle: the same `Aggregator` with the kernel off), with the key counter, overflowing sums
//! across lanes and batches, NULLs, filters, empty batches and the typed array's span bound.

use crate::aggregate::*;
use crate::kernels::Layout;
use crate::{Order, Query, avg, count, count_star, max, min, sum};
use proptest::prelude::*;
use rizzdb_core::{Batch, Column, ColumnVec, DataType, ResultBatch, Value};
use rizzdb_core::{ColumnDef, ColumnId, Dict, RowId, TableDef, TableId};
use std::sync::Arc;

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
            c("dt", DataType::Date),
        ],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    }
}

const ALL: [ColumnId; 6] = [
    ColumnId::ZERO,
    ColumnId::new(1),
    ColumnId::new(2),
    ColumnId::new(3),
    ColumnId::new(4),
    ColumnId::new(5),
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
                Value::from_physical(t, rizzdb_core::Physical::I64(x))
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
            // `dt`: a date from the key (review of A9, 3: a Date key on the kernel path).
            ints(
                &|r| r.0.map(|k| k.rem_euclid(200_000) - 100_000),
                DataType::Date,
            ),
        ],
    }
}

/// The query's result folded over `batches` (each with its selected rows), by the kernel or
/// (`oracle`) by today's per-row fold; and the rows the kernel folded.
fn run(q: &Query, batches: &[(Batch, Vec<usize>)], oracle: bool) -> (Vec<Vec<Value>>, u64) {
    let def = table();
    let bq = q.bind(&def).unwrap();
    let layout = Layout(&ALL);
    let ctx_a = crate::budget::ExecCtx::current();
    let mem_a = rizzdb_exec::meter::Meter::new(&ctx_a);
    let mut a = Aggregator::new(&bq, &mem_a);
    if oracle {
        a.without_kernel();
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
        .agg(avg("d"))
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
        // Review of A9 (3): a Decimal and a Date key on the kernel path.
        kernel_aggs(Query::table("t").group_by(["d"])),
        kernel_aggs(Query::table("t").group_by(["dt"])),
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
    (0u8..6, 0u8..4, 0u8..3, 1usize..5).prop_flat_map(|(keys, vals, nulls, n)| {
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
                                3 => [i64::MIN, i64::MAX, 0, -1][(r % 4) as usize],
                                // Review of A9 (2): near the extremes, within one window's
                                // reach, so the doubling growth clamps at `i64::MIN` / `MAX`
                                // (140 000 values, as first suggested, rarely fit a window).
                                4 => i64::MIN + (r % 40_000) as i64,
                                _ => i64::MAX - (r % 40_000) as i64,
                            };
                            let v = value(vals, next());
                            let w = value(vals, next());
                            // Small Decimal keys with the small key span, so a Decimal key
                            // runs on the kernel too; wide ones otherwise.
                            let d = if keys == 0 {
                                k * 25
                            } else {
                                (next() % 2_000_000_000_000) as i64 - 1_000_000_000_000
                            };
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
        ..rizzdb_seed::proptest_config()
    })]

    /// Exit 3, item A9: the typed kernel equals today's per-row fold for every shape: keys of
    /// any span, NULL patterns, filters, batch sizes 1–8 192 and `Int64` sums that overflow
    /// `i64` across lanes and batches (`SUM` of `Int64` is exact in `i128`; a result beyond
    /// `i64` is an error in both).
    #[test]
    fn slow_typed_kernel_equals_value_fold(batches in rows_strategy()) {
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
            let ctx_a = crate::budget::ExecCtx::current();
            let mem_a = rizzdb_exec::meter::Meter::new(&ctx_a);
            let mut a = Aggregator::new(&bq, &mem_a);
            if oracle {
                a.without_kernel();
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

/// Review of A9 (1): the slots re-base at batch granularity. One outlier key first, then 100
/// batches of keys 0..9: the kernel re-bases at the second batch and folds every row (not 1
/// of 100 001); batches alternating between far-apart key ranges re-base each time and equal
/// the oracle; a re-base not yet amortized (fewer rows since the last one than the slots)
/// leaves the batch to today's path.
#[test]
fn the_kernel_rebases_at_batch_granularity() {
    let q = summed(true);
    let mut outlier = vec![all(vec![r(1_000_000_000, 7)])];
    outlier.extend((0..100).map(|b| all((0..1_000).map(|i| r((i + b) % 10, i)).collect())));
    let (got, folded) = run(&q, &outlier, false);
    assert_eq!(got, run(&q, &outlier, true).0);
    assert!(
        folded * 100 >= 100_001 * 99,
        "{folded} of 100 001 by the kernel"
    );
    assert_eq!(folded, 100_001);
    // Alternating ranges 0..100 and 1e9..1e9+100, 1 000 rows a batch.
    let far = 1_000_000_000;
    let alternating: Vec<_> = (0..20)
        .map(|b| {
            let base = if b % 2 == 0 { 0 } else { far };
            all((0..1_000).map(|i| r(base + i % 100, i)).collect())
        })
        .collect();
    let (got, folded) = run(&q, &alternating, false);
    assert_eq!(got, run(&q, &alternating, true).0);
    assert_eq!(folded, 20_000, "every batch re-bases or fits");
    // Not amortized: a wide window (keys 0 and 60 000 in 2 rows), then a far batch.
    let early = vec![
        all(vec![r(0, 1), r(60_000, 2)]),
        all(vec![r(far, 3), r(far + 1, 4)]),
        all((0..70_000).map(|i| r(i % 50, i)).collect()),
        all(vec![r(far, 5), r(far + 1, 6)]),
    ];
    let (got, folded) = run(&q, &early, false);
    assert_eq!(got, run(&q, &early, true).0);
    assert_eq!(
        folded,
        2 + 70_000 + 2,
        "the second batch waits (2 rows since the base, 60 001 slots); the fourth re-bases"
    );
}

/// Review of A9 (3): Decimal and Date keys, and AVG of a Decimal, run on the kernel path
/// (`from_physical` rebuilds the key; `avg_finish` divides by the scale's power of ten).
#[test]
fn decimal_and_date_keys_run_on_the_kernel() {
    let rows: Vec<R> = (0..500)
        .map(|i| (Some(i % 7), Some(i), Some(1), Some((i % 5) * 25), Some(0)))
        .collect();
    let batches = vec![all(rows)];
    for key in ["d", "dt"] {
        let q = Query::table("t")
            .group_by([key])
            .agg(avg("d"))
            .agg(sum("v"))
            .agg(count_star());
        let (got, folded) = run(&q, &batches, false);
        assert_eq!(folded, 500, "{key}");
        assert_eq!(got, run(&q, &batches, true).0, "{key}");
        assert!(
            matches!(got[0][0], Value::Decimal(_) | Value::Date(_)),
            "{:?}",
            got[0]
        );
    }
}

/// Review of A9 (2): the doubling growth stays within `i64` near both extremes. Keys 40 000
/// from an extreme, then keys at offsets 1, 3, 7, … double the slots, until a window of
/// 65 536 would pass `i64::MIN` or `i64::MAX` and is clamped there (fails without either
/// clamp: a base below `i64::MIN`, or slots past `i64::MAX`).
#[test]
fn growth_is_clamped_at_the_i64_extremes() {
    for toward_max in [false, true] {
        let key = |offset: i64| {
            if toward_max {
                i64::MAX - 40_000 + offset
            } else {
                i64::MIN + 40_000 - offset
            }
        };
        let mut batches = vec![all(vec![r(key(0), 1)])];
        let mut offset = 1;
        while offset < 40_000 {
            batches.push(all(vec![r(key(offset), 1)]));
            offset = 2 * offset + 1;
        }
        batches.push(all(vec![r(key(40_000), 1)]));
        let q = summed(true);
        let (got, folded) = run(&q, &batches, false);
        assert_eq!(got, run(&q, &batches, true).0, "toward max {toward_max}");
        assert_eq!(folded, batches.len() as u64, "every key by the kernel");
    }
}

/// Keys beyond the typed array's span fold typed too (the sparse groups), and equal the
/// per-row fold: keys in the kernel's window and in the sparse groups (one key in both), over
/// several batches, with every group's key built once; a batch with a NULL takes the per-row
/// path and the three merge.
#[test]
fn keys_beyond_the_span_fold_typed() {
    let q = summed(true);
    let far = 10 * i64::try_from(MAX_SPAN).unwrap();
    let wide: Vec<(Batch, Vec<usize>)> = (0..4_i64)
        .map(|b| {
            let mut rows = vec![r(1, 1), r(2, 2)];
            // From here on the batch is past the span: 300 distinct far keys, and the
            // window's keys 1 and 2 again.
            rows.extend((0..300).map(|i| r(far + 7 * i, i + b)));
            rows.extend([r(1, 10), r(2, 20), r(-far, 5)]);
            all(rows)
        })
        .collect();
    let before = group_key_values();
    let (got, folded) = run(&q, &wide, false);
    assert_eq!(group_key_values() - before, 303, "one key per group");
    assert_eq!(
        folded,
        4 * 2,
        "the kernel stops at each batch's first far key"
    );
    assert_eq!(got, run(&q, &wide, true).0);
    assert_eq!(got.len(), 303);
    assert_eq!(got[0][0], Value::Int64(-far), "groups in key order");

    let mut mixed = wide;
    mixed.push(all(vec![
        r(1, 1),
        (None, Some(1), Some(0), Some(0), Some(0)),
        r(far, 3),
    ]));
    assert_eq!(run(&q, &mixed, false).0, run(&q, &mixed, true).0);
}

/// An aggregate's `ORDER BY … LIMIT` selects its first groups instead of sorting every group,
/// with the same result: ties in key order, any limit.
#[test]
fn a_limited_order_selects_the_same_groups_as_the_sort() {
    // 500 groups whose sums tie in runs of five.
    let rows: Vec<R> = (0..500).map(|k| r(k * 1_000, (k / 5) % 40)).collect();
    let batches = vec![all(rows)];
    for order in [Order::Asc, Order::Desc] {
        let sorted = run(&summed(true).order_by("sum(v)", order), &batches, false).0;
        assert_eq!(sorted.len(), 500);
        for limit in [0, 1, 4, 5, 6, 37, 499, 500, 501] {
            let q = summed(true).order_by("sum(v)", order).limit(limit);
            let got = run(&q, &batches, false).0;
            assert_eq!(got, sorted[..limit.min(500)].to_vec(), "{order:?} {limit}");
            assert_eq!(got, run(&q, &batches, true).0);
        }
    }
}

/// `batch_of` with `t` as dictionary codes over `dict` (a text not in it is kept beside it).
fn coded(rows: &[R], dict: &DictEntries) -> (Batch, Vec<usize>) {
    let (mut batch, sel) = all(rows.to_vec());
    let mut text = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
    for r in rows {
        text.push(&r.4.map_or(Value::Null, |x| Value::text(&format!("s{x}"))));
    }
    batch.columns[4] = text;
    (batch, sel)
}

/// Grouping by one lookup a row (batches whose rows are mostly groups of their own) equals
/// the groups counted by hand: one, two and three keys of integers, texts and dictionary
/// codes with NULLs, over batches of many groups, of few, of fewer than the path takes,
/// with the same dictionary again, another one and texts outside it, and rows left out.
#[test]
fn slow_many_groups_a_batch_equal_the_groups_counted_by_hand() {
    use rand::{RngExt, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(11));
    // Dictionaries are sorted texts.
    let dicts: Vec<DictEntries> = [(0, 400), (200, 900), (0, 40)]
        .iter()
        .map(|(from, to)| {
            let mut texts: Vec<String> = (*from..*to).map(|i| format!("s{i}")).collect();
            texts.sort();
            texts.into_iter().map(Arc::from).collect()
        })
        .collect();
    for round in 0..12 {
        // Rows of each batch and the range their keys are drawn from: wide (every row a
        // group), narrow (few groups), and small batches.
        let shapes: Vec<(usize, i64)> = (0..rng.random_range(2..7))
            .map(|_| {
                let n = [3, 63, 64, 500, 3000][rng.random_range(0..5)];
                (n, [4, 50, 700, 1_000_000][rng.random_range(0..4)])
            })
            .collect();
        let mut batches = Vec::new();
        let mut kept: Vec<R> = Vec::new();
        for (n, range) in shapes {
            let opt = |rng: &mut rand_chacha::ChaCha8Rng, range: i64| {
                (!rng.random_bool(0.05)).then(|| rng.random_range(0..range))
            };
            // The batch's texts: in two of the dictionaries, in two others, or in none whole.
            let texts = [(0, 40), (200, 400), (0, 1000)][rng.random_range(0..3)];
            let rows: Vec<R> = (0..n)
                .map(|_| {
                    let k = opt(&mut rng, range).map(|k| k << 10);
                    let v = opt(&mut rng, 1000);
                    let t = opt(&mut rng, texts.1 - texts.0).map(|t| t + texts.0);
                    (k, v, opt(&mut rng, range), Some(0), t)
                })
                .collect();
            let (batch, mut sel) = match rng.random_range(0..3) {
                0 => all(rows.clone()),
                // The same dictionary for batches in a row, then another.
                d => coded(&rows, &dicts[(round + d) % dicts.len()]),
            };
            if rng.random_bool(0.3) {
                sel.retain(|_| rng.random_bool(0.8));
            }
            kept.extend(sel.iter().map(|i| rows[*i]));
            batches.push((batch, sel));
        }
        let int = |x: Option<i64>| x.map_or(Value::Null, Value::Int64);
        let text = |x: Option<i64>| x.map_or(Value::Null, |x| Value::text(&format!("s{x}")));
        type Key = fn(&R) -> Vec<Option<i64>>;
        let cases: [(&[&str], Key); 4] = [
            (&["k", "w"], |r| vec![r.0, r.2]),
            (&["t", "k"], |r| vec![r.4, r.0]),
            (&["w", "t", "k"], |r| vec![r.2, r.4, r.0]),
            (&["t", "w"], |r| vec![r.4, r.2]),
        ];
        for (names, key) in cases {
            let q = Query::table("t")
                .group_by(names.iter().copied())
                .agg(count_star())
                .agg(sum("v"))
                .agg(min("v"))
                .agg(max("v"));
            // key -> (count, sum, min, max) of `v`.
            type Folded = (i64, Option<i64>, Option<i64>, Option<i64>);
            let mut expected: std::collections::BTreeMap<Vec<Option<i64>>, Folded> =
                Default::default();
            for r in &kept {
                let e = expected.entry(key(r)).or_default();
                e.0 += 1;
                if let Some(v) = r.1 {
                    e.1 = Some(e.1.unwrap_or(0) + v);
                    e.2 = Some(e.2.map_or(v, |m| m.min(v)));
                    e.3 = Some(e.3.map_or(v, |m| m.max(v)));
                }
            }
            let mut expected: Vec<Vec<Value>> = expected
                .into_iter()
                .map(|(k, (n, s, lo, hi))| {
                    let mut row: Vec<Value> = names
                        .iter()
                        .zip(k)
                        .map(|(name, x)| if *name == "t" { text(x) } else { int(x) })
                        .collect();
                    row.extend([Value::Int64(n), int(s), int(lo), int(hi)]);
                    row
                })
                .collect();
            expected.sort();
            for oracle in [false, true] {
                let mut got = run(&q, &batches, oracle).0;
                got.sort();
                assert_eq!(got, expected, "round {round} {names:?}");
            }
        }
    }
}

/// The first groups of many by an integer aggregate (the candidates are cut on the integers
/// before the full order) are the sort's first: ties at the cut, NULL sums, both directions.
#[test]
fn the_first_of_many_groups_are_the_sorts_first() {
    // 6000 groups; sums tie in runs of seven, every 50th group's is NULL.
    let rows: Vec<R> = (0..6000)
        .map(|k| {
            let v = (k % 50 != 0).then_some((k * 7919 % 6000) / 7);
            (Some(k), v, Some(0), Some(0), Some(0))
        })
        .collect();
    let with_nulls = vec![all(rows.clone())];
    let without: Vec<R> = rows.into_iter().filter(|r| r.1.is_some()).collect();
    let without = vec![all(without)];
    for batches in [&with_nulls, &without] {
        for order in [Order::Asc, Order::Desc] {
            let sorted = run(&summed(true).order_by("sum(v)", order), batches, false).0;
            for limit in [1, 6, 7, 8, 100, 749, 750, 5000] {
                let q = summed(true).order_by("sum(v)", order).limit(limit);
                let got = run(&q, batches, false).0;
                assert_eq!(got, sorted[..limit].to_vec(), "{order:?} {limit}");
            }
        }
    }
}

/// Compact sparse groups (`Zero`, `One`, `Many`) match the row-by-row oracle on wide-span
/// batches (including `wide_jump` batches where the second key is within `MAX_SPAN` of the
/// first while the full batch exceeds it), with `Decimal` keys, `ORDER BY ... LIMIT`, and
/// exact overflow detection on direct `finish`.
#[test]
fn compact_sparse_groups_cover_zero_one_many_and_wide_jump() {
    let far = 2 * i64::try_from(MAX_SPAN).unwrap();
    // Batch 0 starts with a jump of 10_000 (inside MAX_SPAN) before exceeding MAX_SPAN,
    // exercising the wide-jump pre-check; later rows revisit key 0 (in the 1-slot kernel).
    let make_batch = |offset: i64| {
        let mut rows = vec![
            (Some(0), Some(10), Some(1), Some(25), Some(0)),
            (Some(10_000), Some(20), Some(2), Some(50), Some(0)),
        ];
        rows.extend((0..1200_i64).map(|i| {
            let k = (i * 1013 + offset) % far;
            (Some(k), Some(i - 500), Some(i * 3), Some(i % 100), Some(0))
        }));
        rows.push((Some(0), Some(7), Some(9), Some(75), Some(0)));
        all(rows)
    };
    let batches = vec![make_batch(0), make_batch(37), make_batch(91)];

    // Zero summed columns (`SparseGroups::Zero`).
    let q_zero = Query::table("t")
        .group_by(["k"])
        .agg(count_star())
        .agg(count("v"))
        .order_by("count(*)", Order::Desc)
        .limit(15);
    assert_eq!(
        run(&q_zero, &batches, false).0,
        run(&q_zero, &batches, true).0
    );

    // One summed column (`SparseGroups::One`) with COUNT/SUM/AVG and LIMIT.
    let q_one = Query::table("t")
        .group_by(["k"])
        .agg(count_star())
        .agg(sum("v"))
        .agg(avg("v"))
        .order_by("sum(v)", Order::Desc)
        .limit(20);
    let (got, folded) = run(&q_one, &batches, false);
    assert_eq!(got, run(&q_one, &batches, true).0);
    assert!(
        folded <= 10,
        "wide-jump pre-check keeps dense kernel compact (folded={folded})"
    );

    // One summed Decimal column with Date key.
    let q_dec = Query::table("t")
        .group_by(["dt"])
        .agg(sum("d"))
        .agg(avg("d"));
    let dec_batches: Vec<_> = (0..2_i64)
        .map(|b| {
            let rows: Vec<R> = (0..300_i64)
                .map(|i| (Some(i), Some(i), Some(0), Some(i * 10), Some(0)))
                .collect();
            let (mut batch, sel) = all(rows);
            // Populate wide Date keys in the `dt` column (index 5).
            let mut dt = Column::empty(DataType::Date);
            for i in 0..300_i64 {
                let day = if i == 0 {
                    0
                } else if i == 1 {
                    5_000
                } else {
                    (i * 997 + b * 17) % far
                };
                dt.push_i64(day);
            }
            batch.columns[5] = dt;
            (batch, sel)
        })
        .collect();
    assert_eq!(
        run(&q_dec, &dec_batches, false).0,
        run(&q_dec, &dec_batches, true).0
    );

    // Two summed columns (`SparseGroups::Two`), full output and Top-K LIMIT.
    let q_two = Query::table("t")
        .group_by(["k"])
        .agg(sum("v"))
        .agg(sum("w"))
        .agg(count_star());
    assert_eq!(
        run(&q_two, &batches, false).0,
        run(&q_two, &batches, true).0
    );
    let q_two_top = Query::table("t")
        .group_by(["k"])
        .agg(sum("v"))
        .agg(sum("w"))
        .agg(count_star())
        .order_by("sum(w)", Order::Desc)
        .limit(15);
    assert_eq!(
        run(&q_two_top, &batches, false).0,
        run(&q_two_top, &batches, true).0
    );

    // Three summed columns (`SparseGroups::Many`) with direct finish and Top-K LIMIT.
    let q_many = Query::table("t")
        .group_by(["k"])
        .agg(sum("v"))
        .agg(sum("w"))
        .agg(avg("v"))
        .agg(count_star())
        .order_by("sum(w)", Order::Desc)
        .limit(15);
    assert_eq!(
        run(&q_many, &batches, false).0,
        run(&q_many, &batches, true).0
    );

    // Mixed NULL batch triggers `self.counts` fallback while earlier batches populated
    // `SparseGroups::Two`, exercising `SparseGroups::Two::totals()`.
    let mut mixed_batches = batches.clone();
    mixed_batches.push(all(vec![
        (Some(0), Some(5), None, Some(10), Some(0)),
        (None, Some(3), Some(4), Some(20), Some(0)),
    ]));
    assert_eq!(
        run(&q_two, &mixed_batches, false).0,
        run(&q_two, &mixed_batches, true).0
    );

    // Overflow on direct `SparseGroups::One`, `Two` (2nd sum), and `Many` (3rd sum) finishes.
    for (q_ovf, ovf_pair) in [
        (
            Query::table("t").group_by(["k"]).agg(sum("v")),
            (i64::MAX, 0),
        ),
        (
            Query::table("t")
                .group_by(["k"])
                .agg(sum("v"))
                .agg(sum("w")),
            (1, i64::MAX),
        ),
        (
            Query::table("t")
                .group_by(["k"])
                .agg(sum("v"))
                .agg(sum("w"))
                .agg(avg("v")),
            (1, i64::MAX),
        ),
    ] {
        let bound = q_ovf.bind(&table()).unwrap();
        let needed = bound.needed_columns();
        let layout = Layout(&needed);
        let mut ovf_rows: Vec<R> = vec![
            (Some(0), Some(1), Some(1), Some(0), Some(0)),
            (
                Some(far),
                Some(ovf_pair.0),
                Some(ovf_pair.1),
                Some(0),
                Some(0),
            ),
            (Some(far), Some(1), Some(1), Some(0), Some(0)),
        ];
        ovf_rows.extend((0..100_i64).map(|i| (Some(i * 2000), Some(1), Some(1), Some(0), Some(0))));
        let (ovf_batch, _) = all(ovf_rows);
        let ctx_agg = crate::budget::ExecCtx::current();
        let mem_agg = rizzdb_exec::meter::Meter::new(&ctx_agg);
        let mut agg = Aggregator::new(&bound, &mem_agg);
        agg.fold_all(&layout, &ovf_batch);
        assert!(matches!(
            agg.finish(),
            Err(rizzdb_core::Error::NumericOverflow)
        ));
    }
}

/// Whole-batch dense 1-key (`I64`, `Dict`) and 2-key (`(I64, Dict)`, `(Dict, I64)`,
/// `(I64, I64)`) grouping with `MIN`/`MAX` (including `i64::MIN`/`i64::MAX`, `F64`
/// `-inf`/`+inf`/`NaN`/`-0.0`, and NULLs) and `Float64` `SUM`/`AVG` match the per-row
/// oracle across dict switches, span growth, and wide-span fallbacks.
#[test]
fn dense_grouped_extremes_and_float_sums_match_oracle() {
    let dict1: DictEntries = ["s0", "s1", "s2", "s3"]
        .into_iter()
        .map(Arc::from)
        .collect();
    let dict2: DictEntries = ["s1", "s2", "s3", "s4", "s5"]
        .into_iter()
        .map(Arc::from)
        .collect();

    // Batch 0: small span (0..5) with i64::MIN/i64::MAX values and dict1.
    let rows0: Vec<R> = vec![
        (Some(0), Some(i64::MAX), Some(1), Some(10), Some(0)),
        (Some(1), Some(i64::MIN), Some(2), Some(20), Some(1)),
        (Some(2), Some(42), Some(1), Some(30), Some(2)),
        (Some(3), Some(-7), Some(3), Some(40), Some(3)),
        (Some(0), Some(100), Some(2), Some(50), Some(0)),
        (Some(1), Some(-5), Some(1), Some(60), Some(1)),
    ];
    // Batch 1: expands key span (-5..12), switches to dict2, includes NULL values.
    let rows1: Vec<R> = vec![
        (Some(-5), Some(i64::MAX), Some(-2), Some(15), Some(1)),
        (Some(12), None, Some(5), Some(25), Some(4)),
        (Some(0), Some(i64::MIN), Some(1), Some(35), Some(1)),
        (Some(3), Some(i64::MAX), Some(3), Some(45), Some(2)),
        (Some(12), Some(0), Some(5), Some(55), Some(5)),
    ];
    // Batch 2: NULL key + wide outlier to exercise fallback and table consistency.
    let rows2: Vec<R> = vec![
        (None, Some(99), Some(1), Some(5), Some(2)),
        (Some(1_000_000), Some(-100), Some(900_000), Some(5), Some(3)),
        (Some(0), Some(50), Some(1), Some(5), Some(0)),
    ];
    let batches = vec![
        coded(&rows0, &dict1),
        coded(&rows1, &dict2),
        coded(&rows2, &dict1),
    ];

    for keys in [
        vec!["k"],
        vec!["t"],
        vec!["k", "t"],
        vec!["t", "k"],
        vec!["k", "w"],
    ] {
        let q = Query::table("t")
            .group_by(keys.iter().copied())
            .agg(count_star())
            .agg(min("v"))
            .agg(max("v"))
            .agg(sum("d"));
        let def = table();
        let bq = q.bind(&def).unwrap();
        let layout = Layout(&ALL);
        let ctx_fast = crate::budget::ExecCtx::current();
        let mem_fast = rizzdb_exec::meter::Meter::new(&ctx_fast);
        let mut fast = Aggregator::new(&bq, &mem_fast);
        let ctx_slow = crate::budget::ExecCtx::current();
        let mem_slow = rizzdb_exec::meter::Meter::new(&ctx_slow);
        let mut slow = Aggregator::new(&bq, &mem_slow);
        for (batch, sel) in &batches {
            fast.fold_all(&layout, batch);
            slow.fold_rows(&layout, batch, sel);
        }
        assert_eq!(
            rows_of(fast.finish().unwrap().0),
            rows_of(slow.finish().unwrap().0),
            "keys={keys:?}"
        );
    }

    // Float64 MIN/MAX/SUM/AVG with -inf, +inf, NaN, -0.0, and NULLs over 1-key I64 and 2-key (I64, Dict).
    let ft = TableDef {
        id: TableId::ZERO,
        name: "f".to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: true,
            },
            ColumnDef {
                name: "t".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
            ColumnDef {
                name: "x".to_owned(),
                data_type: DataType::Float64,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let make_fbatch = |rows: &[(Option<i64>, Option<&str>, Option<f64>)], dict: &DictEntries| {
        let mut ck = Column::empty(DataType::Int64);
        let mut ct = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
        let mut cx = Column::empty(DataType::Float64);
        for &(k, t, x) in rows {
            ck.push(&k.map_or(Value::Null, Value::Int64));
            ct.push(&t.map_or(Value::Null, Value::text));
            cx.push(&x.map_or(Value::Null, Value::float));
        }
        Batch {
            row_ids: (0..rows.len() as u64).map(RowId::new).collect(),
            columns: vec![ck, ct, cx],
        }
    };
    let fd: DictEntries = ["a", "b"].into_iter().map(Arc::from).collect();
    let fbatches = vec![
        make_fbatch(
            &[
                (Some(0), Some("a"), Some(f64::NEG_INFINITY)),
                (Some(0), Some("b"), Some(f64::NAN)),
                (Some(1), Some("a"), Some(-0.0)),
                (Some(1), Some("b"), Some(1.5)),
            ],
            &fd,
        ),
        make_fbatch(
            &[
                (Some(0), Some("a"), Some(2.5)),
                (Some(0), Some("b"), Some(f64::INFINITY)),
                (Some(1), Some("a"), None),
                (Some(2), Some("b"), Some(f64::NAN)),
            ],
            &fd,
        ),
    ];
    let needed = [ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)];
    let layout = Layout(&needed);
    for keys in [vec!["k"], vec!["t"], vec!["k", "t"]] {
        let q = Query::table("f")
            .group_by(keys.iter().copied())
            .agg(count_star())
            .agg(min("x"))
            .agg(max("x"))
            .agg(sum("x"))
            .agg(avg("x"));
        let b = q.bind(&ft).unwrap();
        let ctx_fast = crate::budget::ExecCtx::current();
        let mem_fast = rizzdb_exec::meter::Meter::new(&ctx_fast);
        let mut fast = Aggregator::new(&b, &mem_fast);
        let ctx_slow = crate::budget::ExecCtx::current();
        let mem_slow = rizzdb_exec::meter::Meter::new(&ctx_slow);
        let mut slow = Aggregator::new(&b, &mem_slow);
        for batch in &fbatches {
            fast.fold_all(&layout, batch);
            let sel: Vec<usize> = (0..batch.len()).collect();
            slow.fold_rows(&layout, batch, &sel);
        }
        assert_eq!(
            rows_of(fast.finish().unwrap().0),
            rows_of(slow.finish().unwrap().0),
            "float keys={keys:?}"
        );
    }
}
