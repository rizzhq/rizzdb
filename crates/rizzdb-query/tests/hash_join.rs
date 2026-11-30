//! Phase 33 tests: hash join (`Inner`, `Left`, `Semi`, `Anti`), build-side selection,
//! memory budget enforcement, multi-way e-shop joins with aggregates, and randomized
//! differentials against an independent nested-loop join oracle.

use std::sync::Arc;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    AggFunc, BoundAgg, BoundExpr, CmpOp, ExecConfig, JoinKind, LogicalPlan, Order, Query,
    execute_logical, execute_logical_with_config, logical_plan,
};
use rizzdb_txn::{Engine, EngineConfig};

fn col_def(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

type RowFilter<'a> = &'a dyn Fn(&[Value]) -> bool;

/// Independent nested-loop reference join oracle (no hash table, no build-side swap).
fn oracle_join(
    kind: JoinKind,
    left: &[Vec<Value>],
    right: &[Vec<Value>],
    on: &[(usize, usize)],
    filter: Option<RowFilter<'_>>,
) -> Vec<Vec<Value>> {
    let right_width = right.first().map_or(0, Vec::len);
    let mut out = Vec::new();
    for l in left {
        let mut matched = false;
        for r in right {
            let eq_ok = on
                .iter()
                .all(|&(lp, rp)| l[lp] != Value::Null && r[rp] != Value::Null && l[lp] == r[rp]);
            if !eq_ok {
                continue;
            }
            let mut combined = l.clone();
            combined.extend_from_slice(r);
            if filter.is_none_or(|f| f(&combined)) {
                matched = true;
                match kind {
                    JoinKind::Inner | JoinKind::Left => out.push(combined),
                    JoinKind::Semi | JoinKind::Anti => break,
                }
            }
        }
        match kind {
            JoinKind::Inner => {}
            JoinKind::Left if !matched => {
                let mut padded = l.clone();
                padded.resize(l.len() + right_width, Value::Null);
                out.push(padded);
            }
            JoinKind::Semi if matched => out.push(l.clone()),
            JoinKind::Anti if !matched => out.push(l.clone()),
            _ => {}
        }
    }
    out
}

#[test]
fn randomized_hash_joins_match_nested_loop_oracle() {
    rizzdb_model::seed::for_each_seed(4, |seed| {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let vfs = Arc::new(SimVfs::new(seed));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

        let (lt, _) = engine
            .create_table(TableDefInput {
                name: "l".to_owned(),
                columns: vec![
                    col_def("id", DataType::Int64, false),
                    col_def("k1", DataType::Int64, true),
                    col_def("k2", DataType::Text, true),
                    col_def("v", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (rt, _) = engine
            .create_table(TableDefInput {
                name: "r".to_owned(),
                columns: vec![
                    col_def("id", DataType::Int64, false),
                    col_def("k1", DataType::Int64, true),
                    col_def("k2", DataType::Text, true),
                    col_def("w", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();

        let l_count = rng.random_range(0..25_i64);
        let r_count = rng.random_range(0..25_i64);
        let mut tx = engine.begin();
        for id in 0..l_count {
            let k1 = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(0..5))
            };
            let k2 = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::text(["a", "b", "c"][rng.random_range(0..3)])
            };
            let v = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(-5..=5))
            };
            tx.insert(lt, Row::new(vec![Value::Int64(id), k1, k2, v]))
                .unwrap();
        }
        for id in 0..r_count {
            let k1 = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(0..5))
            };
            let k2 = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::text(["a", "b", "c"][rng.random_range(0..3)])
            };
            let w = if rng.random_bool(0.2) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(-5..=5))
            };
            tx.insert(rt, Row::new(vec![Value::Int64(id), k1, k2, w]))
                .unwrap();
        }
        tx.commit().unwrap();

        let ro = engine.begin_read_only();
        let l_lp = logical_plan(&ro, &Query::table("l")).unwrap();
        let r_lp = logical_plan(&ro, &Query::table("r")).unwrap();
        let l_rows = execute_logical(&ro, &l_lp).unwrap().to_rows();
        let r_rows = execute_logical(&ro, &r_lp).unwrap().to_rows();

        // Filter: l.v < r.w (positions 3 and 7 in combined row).
        let theta = BoundExpr::Cmp(
            CmpOp::Lt,
            Box::new(BoundExpr::Column(ColumnId::new(3), DataType::Int64)),
            Box::new(BoundExpr::Column(ColumnId::new(7), DataType::Int64)),
        );
        let theta_oracle = |row: &[Value]| match (&row[3], &row[7]) {
            (Value::Int64(a), Value::Int64(b)) => a < b,
            _ => false,
        };

        for kind in [
            JoinKind::Inner,
            JoinKind::Left,
            JoinKind::Semi,
            JoinKind::Anti,
        ] {
            for on in [vec![(1, 1)], vec![(1, 1), (2, 2)], vec![]] {
                for with_filter in [false, true] {
                    let filter_expr = with_filter.then(|| theta.clone());
                    let join = LogicalPlan::join(
                        kind,
                        l_lp.clone(),
                        r_lp.clone(),
                        on.clone(),
                        filter_expr,
                    )
                    .unwrap();
                    let mut got = execute_logical(&ro, &join).unwrap().to_rows();
                    let mut exp = oracle_join(
                        kind,
                        &l_rows,
                        &r_rows,
                        &on,
                        if with_filter {
                            Some(&theta_oracle)
                        } else {
                            None
                        },
                    );
                    // Handle empty-right width for Left oracle when r_rows is empty.
                    if kind == JoinKind::Left && r_rows.is_empty() {
                        for row in &mut exp {
                            row.resize(8, Value::Null);
                        }
                    }
                    // Compare as multisets (Inner build-side swap may reorder output rows).
                    got.sort();
                    exp.sort();
                    assert_eq!(
                        got, exp,
                        "RIZZDB_SEED={seed} kind={kind} on={on:?} filter={with_filter}"
                    );
                }
            }
        }
    });
}

#[test]
fn three_way_eshop_join_with_aggregate_sort_limit() {
    let vfs = Arc::new(SimVfs::new(3301));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    let (orders, _) = engine
        .create_table(TableDefInput {
            name: "orders".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("status", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (lines, _) = engine
        .create_table(TableDefInput {
            name: "order_lines".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("order_id", DataType::Int64, false),
                col_def("product_id", DataType::Int64, false),
                col_def("amount", DataType::Int64, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (products, _) = engine
        .create_table(TableDefInput {
            name: "products".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("category", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    let mut tx = engine.begin();
    for (id, status) in [(1, "paid"), (2, "paid"), (3, "cancelled")] {
        tx.insert(
            orders,
            Row::new(vec![Value::Int64(id), Value::text(status)]),
        )
        .unwrap();
    }
    for (id, cat) in [(10, "books"), (20, "books"), (30, "music"), (40, "games")] {
        tx.insert(products, Row::new(vec![Value::Int64(id), Value::text(cat)]))
            .unwrap();
    }
    for (id, oid, pid, amt) in [
        (1, 1, 10, 100),
        (2, 1, 30, 50),
        (3, 2, 20, 200),
        (4, 2, 40, 75),
        (5, 3, 10, 999), // cancelled order: filtered out
    ] {
        tx.insert(
            lines,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(oid),
                Value::Int64(pid),
                Value::Int64(amt),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let paid_orders = logical_plan(
        &ro,
        &Query::table("orders").filter(rizzdb_query::col("status").eq(rizzdb_query::lit("paid"))),
    )
    .unwrap();
    let all_lines = logical_plan(&ro, &Query::table("order_lines")).unwrap();
    let all_products = logical_plan(&ro, &Query::table("products")).unwrap();

    // (paid_orders JOIN order_lines ON orders.id = order_lines.order_id)
    // Schema: [orders.id(0), orders.status(1), lines.id(2), lines.order_id(3), lines.product_id(4), lines.amount(5)]
    let ol =
        LogicalPlan::join(JoinKind::Inner, paid_orders, all_lines, vec![(0, 1)], None).unwrap();
    // JOIN products ON lines.product_id(4) = products.id(0)
    // Schema: [..., lines.amount(5), products.id(6), products.category(7)]
    let olp = LogicalPlan::join(JoinKind::Inner, ol, all_products, vec![(4, 0)], None).unwrap();

    // GROUP BY category(7), SUM(amount(5)), COUNT(*) ORDER BY sum(amount) DESC LIMIT 2
    let agg = LogicalPlan::Aggregate {
        group_by: vec![ColumnId::new(7)],
        aggs: vec![
            BoundAgg {
                func: AggFunc::Sum,
                column: Some(ColumnId::new(5)),
                input: DataType::Int64,
            },
            BoundAgg {
                func: AggFunc::Count,
                column: None,
                input: DataType::Int64,
            },
        ],
        schema: vec![
            ("category".to_owned(), DataType::Text),
            ("sum(amount)".to_owned(), DataType::Int64),
            ("count(*)".to_owned(), DataType::Int64),
        ],
        input: Box::new(olp),
    };
    let top2 = LogicalPlan::Limit {
        count: 2,
        input: Box::new(LogicalPlan::Sort {
            keys: vec![(1, Order::Desc)],
            input: Box::new(agg),
        }),
    };

    let got = execute_logical(&ro, &top2).unwrap().to_rows();
    assert_eq!(
        got,
        vec![
            vec![Value::text("books"), Value::Int64(300), Value::Int64(2)],
            vec![Value::text("games"), Value::Int64(75), Value::Int64(1)],
        ]
    );
}

#[test]
fn hash_join_enforces_memory_budget() {
    let vfs = Arc::new(SimVfs::new(3302));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (a, _) = engine
        .create_table(TableDefInput {
            name: "a".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("payload", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (b, _) = engine
        .create_table(TableDefInput {
            name: "b".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("payload", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    let mut tx = engine.begin();
    let big = "x".repeat(256);
    for i in 0..50_i64 {
        tx.insert(a, Row::new(vec![Value::Int64(i), Value::text(&big)]))
            .unwrap();
        tx.insert(b, Row::new(vec![Value::Int64(i), Value::text(&big)]))
            .unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let la = logical_plan(&ro, &Query::table("a")).unwrap();
    let lb = logical_plan(&ro, &Query::table("b")).unwrap();
    let join = LogicalPlan::join(JoinKind::Inner, la, lb, vec![(0, 0)], None).unwrap();

    // Tight 1 KiB budget must fail with Error::MemoryBudgetExceeded.
    let err = execute_logical_with_config(
        &ro,
        &join,
        ExecConfig {
            join_memory_budget: 1024,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { used, budget: 1024 } if used > 1024),
        "unexpected error: {err:?}"
    );

    // Generous budget succeeds.
    let ok = execute_logical(&ro, &join).unwrap();
    assert_eq!(ok.row_count(), 50);
}
