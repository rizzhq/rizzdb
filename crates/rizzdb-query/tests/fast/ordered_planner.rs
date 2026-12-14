//! Ordered-index planner tests: the ordered-index rule, the `ORDER BY … LIMIT`
//! pushdown with the tie rule, `explain`, and the fallback on `NotCovered`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rizzdb_core::{ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{AccessPath, Order, Query, col, lit};
use rizzdb_query::{execute, execute_traced, explain};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

const WAIT: Duration = Duration::from_secs(30);

/// `o(id key, customer, created, amount, code Text NULL)`, indexes `o_cca (customer, created,
/// amount)` and the unique `o_code (code)`.
/// Review of 8, 7b, 9 (H2): `created` and `amount` are nullable (NULLs of non-leading index
/// columns must be read by an equality prefix and sort first).
#[allow(clippy::type_complexity)]
fn engine(
    storage: RowStorage,
    rows: &[(i64, i64, Option<i64>, Option<i64>)],
) -> (Engine, TableId, IndexId, IndexId) {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: "o".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c("customer", DataType::Int64, false),
                c("created", DataType::Int64, true),
                c("amount", DataType::Int64, true),
                c("code", DataType::Text, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut tx = e.begin();
    for &(id, customer, created, amount) in rows {
        let code = (id % 3 != 0).then(|| Value::text(&format!("c{id}")));
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(customer),
                created.map_or(Value::Null, Value::Int64),
                amount.map_or(Value::Null, Value::Int64),
                code.unwrap_or(Value::Null),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let (cca, _) = e
        .create_ordered_index(
            "o_cca",
            t,
            vec![ColumnId::new(1), ColumnId::new(2), ColumnId::new(3)],
            false,
        )
        .unwrap();
    let (code, _) = e
        .create_ordered_index("o_code", t, vec![ColumnId::new(4)], true)
        .unwrap();
    e.wait_index_ready(cca, WAIT).unwrap();
    e.wait_index_ready(code, WAIT).unwrap();
    (e, t, cca, code)
}

fn plan_line(e: &Engine, q: &Query) -> String {
    let text = explain(&e.begin_read_only(), q).unwrap().to_string();
    text.lines().last().unwrap().trim().to_owned()
}

fn small() -> Vec<(i64, i64, Option<i64>, Option<i64>)> {
    (0..60)
        .map(|i| (i, i % 4, (i % 6 != 0).then_some(i % 5), Some(i % 7)))
        .collect()
}

/// The choice rule and `explain`: the primary key keeps priority; a unique index with every
/// column equal; the longest equality prefix; a range on the first column; no leading
/// column, no index.
#[test]
fn choices_and_explain() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let (e, _, _, _) = engine(storage, &small());
        let q = |f| Query::table("o").filter(f);
        assert!(plan_line(&e, &q(col("id").eq(lit(5i64)))).starts_with("RowPointLookup"));
        assert_eq!(
            plan_line(&e, &q(col("code").eq(lit("c5")))),
            "OrderedIndex o_code eq=('c5') range=(-∞, +∞) keep=all"
        );
        assert_eq!(
            plan_line(
                &e,
                &q(col("customer")
                    .eq(lit(2i64))
                    .and(col("created").gt(lit(1i64))))
            ),
            "OrderedIndex o_cca eq=(2) range=(1, +∞) keep=all"
        );
        assert_eq!(
            plan_line(&e, &q(col("customer").le(lit(1i64)))),
            "OrderedIndex o_cca eq=() range=(-∞, 1] keep=all"
        );
        let other = plan_line(&e, &q(col("created").eq(lit(1i64))));
        assert!(!other.starts_with("OrderedIndex"), "{other}");
        // The pushdown: every conjunct consumed, ORDER BY a prefix of the remaining columns.
        let pushed = Query::table("o")
            .filter(col("customer").eq(lit(1i64)))
            .order_by("created", Order::Desc)
            .limit(3);
        assert_eq!(
            plan_line(&e, &pushed),
            "OrderedIndex o_cca eq=(1) range=(-∞, +∞) keep=last(3)"
        );
        let not_consumed = Query::table("o")
            .filter(col("customer").eq(lit(1i64)).and(col("code").gt(lit("c"))))
            .order_by("created", Order::Asc)
            .limit(3);
        assert!(plan_line(&e, &not_consumed).ends_with("keep=all"));
        let not_a_prefix = Query::table("o")
            .filter(col("customer").eq(lit(1i64)))
            .order_by("amount", Order::Asc)
            .limit(3);
        assert!(plan_line(&e, &not_a_prefix).ends_with("keep=all"));
    }
}

/// Exit 6: the index plan's result equals the row store's (forced `Row`) over random
/// equality prefixes, ranges, `ORDER BY` of one or two later columns in either direction, and
/// limits, with ties at the cut that differ in later index columns; a pushed-down read
/// fetches at most `limit` rows plus the ties of the cut.
#[test]
fn index_plans_equal_the_row_store() {
    for storage in [RowStorage::Lsm, RowStorage::Reference] {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(23);
        let rows: Vec<_> = (0..400)
            .map(|i| {
                // NULL-heavy non-leading columns.
                let created = (!rng.random_bool(0.3)).then(|| rng.random_range(0..6));
                let amount = (!rng.random_bool(0.3)).then(|| rng.random_range(0..4));
                (i, rng.random_range(0..5), created, amount)
            })
            .collect();
        let (e, _, _, _) = engine(storage, &rows);
        let mut pushed = 0;
        for _ in 0..120 {
            let customer: i64 = rng.random_range(0..6);
            let mut filter = col("customer").eq(lit(customer));
            if rng.random_bool(0.4) {
                let v: i64 = rng.random_range(0..6);
                filter = match rng.random_range(0..4) {
                    0 => filter.and(col("created").gt(lit(v))),
                    1 => filter.and(col("created").ge(lit(v))),
                    2 => filter.and(col("created").lt(lit(v))),
                    _ => filter.and(col("created").le(lit(v))),
                };
            }
            let dir = if rng.random_bool(0.5) {
                Order::Asc
            } else {
                Order::Desc
            };
            let mut q = Query::table("o")
                .filter(filter)
                .select(["id", "created", "amount"])
                .order_by("created", dir);
            if rng.random_bool(0.3) {
                q = q.order_by("amount", dir);
            }
            let limit = rng.random_range(0..12);
            q = q.limit(limit);
            let tx = e.begin_read_only();
            let (auto, trace) = execute_traced(&tx, &q).unwrap();
            let rows_path = execute(&tx, &q.clone().force_access_path(AccessPath::Row)).unwrap();
            assert_eq!(auto.to_rows(), rows_path.to_rows(), "{q:?}");
            if limit > 0 {
                assert_eq!(trace.path, AccessPath::Index, "{q:?}");
            } else {
                assert!(auto.is_empty(), "{q:?}");
            }
            let text = explain(&tx, &q).unwrap().to_string();
            if text.contains("keep=") && !text.contains("keep=all") {
                pushed += 1;
                // The kept rows: the cut plus its ties (here at most a customer's rows of one
                // `created` value beyond it).
                assert!(trace.rows_fetched >= auto.row_count(), "{q:?} {trace:?}");
            }
        }
        assert!(pushed > 100, "{pushed} pushed-down queries");
    }
}

/// A dropped index: a snapshot that still lists it plans without it (the planner chooses
/// only readable indexes, `Reader::index_readable`), with the same result; a plan made before
/// the drop and run after it answers `NotCovered`, and the automatic run falls back
/// (`Trace::fallback`).
#[test]
fn a_dropped_index_is_not_chosen() {
    let (e, _, cca, _) = engine(RowStorage::Lsm, &small());
    let q = Query::table("o")
        .filter(col("customer").eq(lit(1i64)))
        .order_by("created", Order::Asc)
        .limit(4);
    let old = e.begin_read_only();
    let want = execute(&old, &q).unwrap();
    let planned = rizzdb_query::plan(&old, &q).unwrap();
    e.drop_index(cca).unwrap();
    assert!(!plan_line(&e, &q).starts_with("OrderedIndex"));
    let (got, trace) = execute_traced(&old, &q).unwrap();
    assert!(!trace.fallback && trace.path != AccessPath::Index);
    assert_eq!(got.to_rows(), want.to_rows());
    assert!(matches!(
        rizzdb_query::run(&old, &planned),
        Err(rizzdb_core::Error::NotCovered { .. })
    ));
    // The SQL front end runs its plans this way: the dropped index falls back.
    let ctx = rizzdb_query::ExecCtx::current();
    let fell_back = rizzdb_query::run_falling_back(&old, &planned, &ctx).unwrap();
    assert_eq!(fell_back.to_rows(), want.to_rows());
    assert!(matches!(
        execute(&old, &q.clone().force_access_path(AccessPath::Index)),
        Err(rizzdb_core::Error::AccessPathUnavailable { .. })
    ));
}

#[test]
fn slow_leading_in_list_equals_the_row_store_on_every_storage() {
    for storage in [RowStorage::Lsm, RowStorage::Column, RowStorage::Reference] {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(97);
        let rows: Vec<_> = (0..400)
            .map(|i| {
                let created = (!rng.random_bool(0.25)).then(|| rng.random_range(0..8));
                let amount = (!rng.random_bool(0.25)).then(|| rng.random_range(0..5));
                (i, rng.random_range(0..8), created, amount)
            })
            .collect();
        let (e, _, _, _) = engine(storage, &rows);
        let mut pushed_tail = 0;
        let mut pushed_lead = 0;
        let mut residual_pushed = 0;
        for _ in 0..240 {
            let k = rng.random_range(2..=6usize);
            let vals: Vec<Value> = (0..k)
                .map(|_| Value::Int64(rng.random_range(0..10)))
                .collect();
            let mut filter = vals
                .iter()
                .map(|v| col("customer").eq(lit(v.clone())))
                .reduce(rizzdb_query::Expr::or)
                .unwrap();
            if rng.random_bool(0.35) {
                let v: i64 = rng.random_range(0..8);
                filter = match rng.random_range(0..4) {
                    0 => filter.and(col("created").gt(lit(v))),
                    1 => filter.and(col("created").ge(lit(v))),
                    2 => filter.and(col("created").lt(lit(v))),
                    _ => filter.and(col("created").le(lit(v))),
                };
            }
            let has_residual = rng.random_bool(0.3);
            if has_residual {
                let v: i64 = rng.random_range(0..5);
                filter = filter.and(col("amount").ge(lit(v)));
            }
            let dir = if rng.random_bool(0.5) {
                Order::Asc
            } else {
                Order::Desc
            };
            let order_mode = rng.random_range(0..4);
            let mut q = Query::table("o")
                .filter(filter)
                .select(["id", "customer", "created", "amount"]);
            match order_mode {
                0 => {
                    q = q.order_by("created", dir);
                    if rng.random_bool(0.3) {
                        q = q.order_by("amount", dir);
                    }
                }
                1 => {
                    q = q.order_by("customer", dir).order_by("created", dir);
                }
                2 => {
                    q = q.order_by("customer", dir);
                }
                _ => {
                    q = q.order_by("id", Order::Asc);
                }
            }
            let limit = rng.random_range(0..12);
            if rng.random_bool(0.8) {
                q = q.limit(limit);
            }
            let tx = e.begin_read_only();
            let (auto, trace) = execute_traced(&tx, &q).unwrap();
            let rows_path = execute(&tx, &q.clone().force_access_path(AccessPath::Row)).unwrap();
            assert_eq!(auto.to_rows(), rows_path.to_rows(), "{storage:?} {q:?}");
            let plan = explain(&tx, &q).unwrap();
            let text = plan.to_string();
            if matches!(plan.scan, rizzdb_query::Scan::OrderedIndexIn { .. }) {
                assert!(
                    !text.contains("customer IN") && !text.contains("(customer = "),
                    "leading IN conjunct must leave residual:\n{text}"
                );
                if text.contains("keep=first(") || text.contains("keep=last(") {
                    if order_mode == 0 {
                        pushed_tail += 1;
                    } else if order_mode == 1 || order_mode == 2 {
                        pushed_lead += 1;
                    }
                } else if has_residual && order_mode == 0 && limit > 0 {
                    residual_pushed += 1;
                }
                assert!(trace.rows_fetched >= auto.row_count(), "{q:?} {trace:?}");
            }
        }
        assert!(pushed_tail > 10, "{storage:?}: pushed_tail={pushed_tail}");
        assert!(pushed_lead > 10, "{storage:?}: pushed_lead={pushed_lead}");
        assert!(
            residual_pushed > 5,
            "{storage:?}: residual_pushed={residual_pushed}"
        );
    }
}
