//! Planner, forced paths, `explain` and cross-path results (Phase 6 spec, exit criteria 3–4).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{ColumnId, Error, Row, TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_model::history::items_table;
use rizzdb_model::query::{evaluate, matches};
use rizzdb_query::{AccessPath, Order, Query, avg, col, count, count_star, lit, max, min, sum};
use rizzdb_query::{Reader, execute, execute_traced, explain};
use rizzdb_txn::{Engine, EngineConfig};

const T: TableId = TableId::ZERO;
const WAIT: Duration = Duration::from_secs(1);

fn row(id: i64, cat: &str, value: Option<f64>) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        value.map_or(Value::Null, Value::float),
        Value::Null,
    ])
}

/// `items` with the `category` index, covered. Phase 25b (ADR-0035): the `(id, category,
/// value)` projection is deleted with projections; the table-columns scan is the forced
/// columnar path on every table.
fn engine() -> Engine {
    engine_with(EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    })
}

/// [`engine`] with a row-primary `items` (`RIZZDB_STORAGE=column` makes the default
/// column-primary, whose planner rules differ: Phase 15 spec, "Planner"), for tests of the
/// row-table rules.
fn row_engine() -> Engine {
    let mut cfg = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    if cfg.row_storage == rizzdb_txn::RowStorage::Column {
        cfg.row_storage = rizzdb_txn::RowStorage::Lsm;
    }
    engine_with(cfg)
}

fn engine_with(cfg: EngineConfig) -> Engine {
    let e = Engine::create(Arc::new(SimVfs::new(1)), cfg).unwrap();
    e.create_table(items_table()).unwrap();
    e.create_index("items_category", T, ColumnId::new(1))
        .unwrap();
    let mut tx = e.begin();
    for (id, cat, v) in [
        (1, "books", Some(10.0)),
        (2, "toys", None),
        (3, "books", Some(f64::NAN)),
        (4, "toys", Some(-0.0)),
        (5, "café", Some(30.0)),
        (6, "books", Some(5.0)),
    ] {
        tx.insert(T, row(id, cat, v)).unwrap();
    }
    tx.commit().unwrap();
    catch_up(&e);
    e
}

fn catch_up(e: &Engine) {
    let ts = e.visible_ts();
    assert!(e.wait_for_index(rizzdb_core::IndexId::ZERO, ts, WAIT));
}

/// The query under every applicable path (and auto) equals the reference evaluator.
fn check_all_paths(reader: &impl Reader, q: &Query) -> usize {
    let def = reader.table_def(T).unwrap();
    let expected = evaluate(&q.bind(&def).unwrap(), reader.scan(T).unwrap());
    let mut answered = 0;
    for force in [
        None,
        Some(AccessPath::Row),
        Some(AccessPath::TableColumns),
        Some(AccessPath::Index),
    ] {
        let mut q = q.clone();
        q.force = force;
        match (&expected, execute(reader, &q)) {
            (_, Err(Error::AccessPathUnavailable { .. })) => {}
            (Ok(e), Ok(actual)) => {
                matches(e, &actual).unwrap_or_else(|m| panic!("{force:?} {q:?}: {m}"));
                answered += 1;
            }
            (Err(e), Err(a)) => assert_eq!(e, &a),
            (e, a) => panic!("{force:?}: expected {e:?}, got {a:?}"),
        }
    }
    answered
}

fn plan_text(e: &Engine, q: &Query) -> String {
    explain(&e.begin(), q).unwrap().to_string()
}

/// Phase 22 review (M1): literals of the new types bind, explain with their text forms and
/// execute on every access path.
#[test]
fn explain_renders_new_type_literals() {
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let e = engine();
    let (typed, _) = e
        .create_table(TableDefInput {
            name: "typed".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c(
                    "dec",
                    DataType::Decimal {
                        precision: 10,
                        scale: 2,
                    },
                    true,
                ),
                c("dt", DataType::Date, true),
                c("ts", DataType::Timestamp, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut tx = e.begin();
    tx.insert(
        typed,
        Row::new(vec![
            Value::Int64(1),
            Value::decimal(1_250, 2).unwrap(),
            Value::date_days(20_000).unwrap(),
            Value::timestamp_micros(1).unwrap(),
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    for (col_name, v, text) in [
        ("dec", Value::decimal(1_250, 2).unwrap(), "decimal'12.50'"),
        ("dt", Value::date_days(20_000).unwrap(), "date'2024-10-04'"),
        (
            "ts",
            Value::timestamp_micros(1).unwrap(),
            "timestamp'1970-01-01T00:00:00.000001'",
        ),
    ] {
        let q = Query::table("typed").filter(col(col_name).eq(lit(v.clone())));
        let plan = plan_text(&e, &q);
        // The literal in the filter (row-primary), or in the range the columnar scan decides.
        assert!(
            plan.contains(&format!("({col_name} = {text})"))
                || plan.contains(&format!("{col_name} in [{text}, {text}]")),
            "{plan}"
        );
        let ro = e.begin_read_only();
        assert_eq!(execute(&ro, &q).unwrap().row_count(), 1, "{q:?}");
        assert_eq!(
            execute(&ro, &q.clone().force_access_path(AccessPath::TableColumns))
                .unwrap()
                .row_count(),
            1
        );
        // Constant-folded literal-only expressions still execute on every path.
        let lit_eq = Query::table("items").filter(lit(v.clone()).eq(lit(v.clone())));
        assert!(check_all_paths(&e.begin(), &lit_eq) > 0, "{lit_eq:?}");
        let lit_null = Query::table("items").filter(lit(v).is_null());
        assert!(check_all_paths(&e.begin(), &lit_null) > 0, "{lit_null:?}");
    }
}

#[test]
fn selection_rules_and_explain() {
    let e = row_engine();
    let q = Query::table("items");
    // Rule 1: pk equality → point lookup, even with an index conjunct.
    assert_eq!(
        plan_text(
            &e,
            &q.clone()
                .filter(col("category").eq(lit("books")))
                .filter(col("id").eq(lit(3)))
        ),
        "Project [id, category, value, payload]\n  Filter (category = 'books')\n    RowPointLookup items key=3\n"
    );
    // Rule 2: index equality. Automatically only within the cost model's crossover: 'café'
    // holds 1 of the 6 rows (16.7 %, below the ~22 % row-primary crossover), so the automatic
    // plan is the exact bitmap scan; 'books' holds 3 of 6 (50 %) and uses TableColumnsScan
    // unless forced.
    assert_eq!(
        plan_text(
            &e,
            &q.clone()
                .filter(col("category").eq(lit("café")))
                .select(["id"])
        ),
        "Project [id]\n  BitmapScan items_category in ('café') est=1\n"
    );
    assert_eq!(
        plan_text(
            &e,
            &q.clone()
                .filter(col("category").eq(lit("books")))
                .select(["id"])
        ),
        "Project [id]\n  TableColumnsScan items pushdown=category in ['books', 'books']\n"
    );
    assert_eq!(
        plan_text(
            &e,
            &q.clone()
                .filter(col("category").eq(lit("books")))
                .select(["id"])
                .force_access_path(AccessPath::Index)
        ),
        "Project [id]\n  BitmapScan items_category in ('books') (forced)\n",
        "the exact index scan answers the conjunct (Phase 7c)"
    );
    // Rule 3 (Phase 25b, ADR-0035: the covering-projection rule is deleted): a row table
    // without a usable key or index conjunct is the row scan; the forced table-columns scan
    // pushes down a range conjunct.
    let agg = q
        .clone()
        .filter(col("value").gt(lit(1.0)))
        .group_by(["category"])
        .agg(sum("value"))
        .order_by("sum(value)", Order::Desc)
        .limit(2);
    assert_eq!(
        plan_text(&e, &agg),
        "Limit 2\n  Sort [sum(value) desc]\n    HashAggregate group=[category] aggs=[sum(value)]\n      TableColumnsScan items pushdown=value in (1.0, +∞)\n"
    );
    assert_eq!(
        plan_text(&e, &agg.force_access_path(AccessPath::TableColumns)),
        "Limit 2\n  Sort [sum(value) desc]\n    HashAggregate group=[category] aggs=[sum(value)]\n      TableColumnsScan items pushdown=value in (1.0, +∞) (forced)\n"
    );
    // Rule 4: payload is not projected → row store; pk range intersected and normalized.
    assert_eq!(
        plan_text(
            &e,
            &q.clone()
                .filter(col("id").ge(lit(2)).and(lit(5).gt(col("id"))))
        ),
        "Project [id, category, value, payload]\n  Filter ((id >= 2) AND (id < 5))\n    RowRangeScan items range=[2, 5)\n"
    );
    assert_eq!(
        plan_text(&e, &q.clone().force_access_path(AccessPath::Row)),
        "Project [id, category, value, payload]\n  RowScan items (forced)\n"
    );
}

#[test]
fn only_top_level_usable_conjuncts_narrow() {
    let e = row_engine();
    let tx = e.begin();
    let base = Query::table("items").select(["id", "category"]);
    for (filter, scan) in [
        (
            !col("category").eq(lit("books")),
            "TableColumnsScan items\n",
        ),
        (
            col("category").eq(lit("books")).or(col("id").eq(lit(2))),
            "TableColumnsScan items\n",
        ),
        (col("id").eq(lit(Value::Null)), "Empty items\n"),
        (col("id").ne(lit(5)), "TableColumnsScan items\n"),
        (lit(5).lt(col("id")), "RowRangeScan items range=(5, +∞)\n"),
    ] {
        let q = base.clone().filter(filter);
        let text = explain(&tx, &q).unwrap().to_string();
        assert!(text.ends_with(scan), "{text}");
        let mut row = q.clone();
        row.force = Some(AccessPath::Row);
        let row_text = explain(&tx, &row).unwrap().to_string();
        if text.contains("(5, +∞)") {
            assert!(
                row_text.contains("RowRangeScan items range=(5, +∞)"),
                "{row_text}"
            );
        } else {
            assert!(row_text.contains("RowScan items (forced)"), "{row_text}");
        }
        assert!(check_all_paths(&tx, &q) >= 2);
    }
    // An empty pk intersection folds to Empty (automatic) and returns no rows on every path.
    let q = base.filter(col("id").gt(lit(4)).and(col("id").lt(lit(3))));
    assert!(explain(&tx, &q).unwrap().to_string().contains("Empty"));
    let mut row = q.clone();
    row.force = Some(AccessPath::Row);
    assert!(execute(&tx, &row).unwrap().is_empty());
    check_all_paths(&tx, &q);
}

#[test]
fn forced_paths_fail_instead_of_falling_back() {
    let e = row_engine();
    let tx = e.begin();
    let q = Query::table("items").select(["payload"]);
    assert_eq!(
        execute(&tx, &q.force_access_path(AccessPath::Index)),
        Err(Error::AccessPathUnavailable {
            path: AccessPath::Index
        })
    );
    drop(tx);
    // An index being rebuilt (Phase 11: attached, it is synchronous and never lags): the
    // forced path says NotCovered; the automatic plan leaves the uncovered index out (Phase
    // 24's selectivity rule estimates without waiting) and answers on the row path.
    let mut tx = e.begin();
    tx.insert(T, row(7, "books", Some(1.0))).unwrap();
    tx.commit().unwrap();
    e.rebuild_index(rizzdb_core::IndexId::ZERO);
    let tx = e.begin();
    let q = Query::table("items")
        .filter(col("category").eq(lit("café")))
        .agg(count_star());
    assert!(matches!(
        execute(&tx, &q.clone().force_access_path(AccessPath::Index)),
        Err(Error::NotCovered { .. })
    ));
    let (result, trace) = execute_traced(&tx, &q).unwrap();
    assert_eq!(
        (trace.path, trace.fallback),
        (AccessPath::TableColumns, false)
    );
    assert_eq!(result.to_rows(), vec![vec![Value::Int64(1)]]);
    drop(tx);
    catch_up(&e);
    let (_, trace) = execute_traced(&e.begin(), &q).unwrap();
    // 'café' holds 1 of the 7 rows (14.3 %, below the ~20 % row-primary COUNT(*) crossover),
    // so the caught-up automatic plan is the bitmap scan again, without a fallback.
    assert_eq!((trace.path, trace.fallback), (AccessPath::Index, false));
    // Review of items 7–8b (L3): a selective value (1 'café' row of 507, within both
    // fractions: the column fraction 0.02 of Phase 25a item A10b admits 10.14 rows) is a caught-up automatic
    // bitmap scan again, without a fallback.
    let mut tx = e.begin();
    for id in 100..600 {
        tx.insert(T, row(id, "toys", Some(2.0))).unwrap();
    }
    tx.commit().unwrap();
    catch_up(&e);
    let q = Query::table("items")
        .filter(col("category").eq(lit("café")))
        .select(["id", "payload"]);
    let tx = e.begin();
    assert!(plan_text(&e, &q).contains("BitmapScan items_category in ('café') est=1"));
    let (result, trace) = execute_traced(&tx, &q).unwrap();
    assert_eq!((trace.path, trace.fallback), (AccessPath::Index, false));
    assert_eq!(result.row_count(), 1);
}

#[test]
fn every_path_agrees_with_own_writes() {
    let e = engine();
    let mut tx = e.begin();
    let (r1, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
    tx.update(T, r1, row(1, "toys", Some(7.0))).unwrap();
    tx.insert(T, row(9, "books", Some(2.0))).unwrap();
    let (r6, _) = tx.get_by_pk(T, &[Value::Int64(6)]).unwrap().unwrap();
    tx.delete(T, r6).unwrap();
    let queries = [
        Query::table("items")
            .filter(col("category").eq(lit("books")))
            .select(["id", "value"]),
        Query::table("items")
            .filter(col("category").eq(lit("toys")))
            .agg(count_star())
            .agg(count("value"))
            .agg(sum("value"))
            .agg(min("value"))
            .agg(max("value"))
            .agg(avg("id")),
        Query::table("items")
            .group_by(["category", "value"])
            .agg(count_star())
            .order_by("count(*)", Order::Desc),
        Query::table("items")
            .filter(col("value").ge(lit(5.0)).or(col("value").is_null()))
            .select(["id"])
            .order_by("id", Order::Desc)
            .limit(3),
        Query::table("items")
            .filter(col("id").lt(lit(4)))
            .agg(sum("id")),
    ];
    for q in &queries {
        assert!(check_all_paths(&tx, q) >= 2, "{q:?}");
    }
    // And through a read-only view.
    let view = e.read_at(e.visible_ts()).unwrap();
    for q in &queries {
        check_all_paths(&view, q);
    }
}

#[test]
fn int64_sum_overflow_is_an_error_on_every_path() {
    let e = engine();
    let mut tx = e.begin();
    tx.insert(T, row(i64::MAX, "books", None)).unwrap();
    tx.commit().unwrap();
    catch_up(&e);
    let q = Query::table("items")
        .filter(col("category").eq(lit("books")))
        .agg(sum("id"));
    for path in [AccessPath::Row, AccessPath::TableColumns, AccessPath::Index] {
        assert_eq!(
            execute(&e.begin(), &q.clone().force_access_path(path)),
            Err(Error::NumericOverflow)
        );
    }
}

/// Kernel shapes the `items` histories cannot produce (Phase 6 code review): Bool columns in
/// boolean position, Text ranges, IS NULL of compound expressions, on every path.
#[test]
fn bool_text_and_compound_null_kernels() {
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    let e = Engine::create(
        Arc::new(SimVfs::new(2)),
        EngineConfig {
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
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            c("id", DataType::Int64, false),
            c("flag", DataType::Bool, true),
            c("name", DataType::Text, false),
            c("v", DataType::Float64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    e.create_index("t_name", T, ColumnId::new(2)).unwrap();
    let mut tx = e.begin();
    for (id, flag, name, v) in [
        (1, Some(true), "a", Some(1.0)),
        (2, Some(false), "b", None),
        (3, None, "c", Some(3.0)),
        (4, Some(true), "b", Some(f64::NAN)),
    ] {
        tx.insert(
            T,
            Row::new(vec![
                Value::Int64(id),
                flag.map_or(Value::Null, Value::Bool),
                Value::text(name),
                v.map_or(Value::Null, Value::float),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    catch_up(&e);
    let ids = |q: Query| -> Vec<Value> {
        let tx = e.begin();
        check_all_paths(&tx, &q);
        execute(&tx, &q.select(["id"]))
            .unwrap()
            .rows()
            .map(|r| r.get(0))
            .collect()
    };
    let int = Value::Int64;
    let q = || Query::table("t");
    assert_eq!(ids(q().filter(col("flag"))), vec![int(1), int(4)]);
    assert_eq!(ids(q().filter(!col("flag"))), vec![int(2)]);
    assert_eq!(ids(q().filter(col("name").lt(lit("b")))), vec![int(1)]);
    assert_eq!(
        ids(q().filter(lit("b").le(col("name")))),
        vec![int(2), int(3), int(4)]
    );
    assert_eq!(ids(q().filter(col("name").gt(lit("b")))), vec![int(3)]);
    assert_eq!(
        ids(q().filter(col("v").gt(lit(1.0)).is_null())),
        vec![int(2)]
    );
    assert_eq!(
        ids(q().filter(col("flag").and(col("v").ge(lit(0.0))).is_null())),
        vec![int(3)]
    );
    assert_eq!(ids(q().filter(lit(Value::Null).is_null())).len(), 4);
    assert_eq!(ids(q().filter(lit(false))).len(), 0);
    // A range on the indexed column is never index-narrowed.
    let range = q().filter(col("name").gt(lit("a")));
    assert_eq!(
        execute(
            &e.begin(),
            &range.clone().force_access_path(AccessPath::Index)
        ),
        Err(Error::AccessPathUnavailable {
            path: AccessPath::Index
        })
    );
    assert!(!plan_text(&e, &range).contains("BitmapScan"));
    // Grouping on Bool and Text with every aggregate.
    let tx = e.begin();
    for g in [&["flag"][..], &["name"], &["flag", "name"]] {
        let q = q()
            .group_by(g.iter().copied())
            .agg(count_star())
            .agg(count("v"))
            .agg(min("v"))
            .agg(max("name"))
            .agg(sum("id"))
            .agg(avg("v"));
        assert!(check_all_paths(&tx, &q) >= 3, "{g:?}");
    }
}

#[test]
fn grouped_overflow_with_limit_is_an_error_on_every_path() {
    let e = engine();
    let mut tx = e.begin();
    tx.insert(T, row(i64::MAX, "toys", None)).unwrap();
    tx.commit().unwrap();
    catch_up(&e);
    // The overflowing group would be cut by LIMIT 1 (books sorts first); it still fails.
    let q = Query::table("items")
        .group_by(["category"])
        .agg(sum("id"))
        .order_by("category", Order::Asc)
        .limit(1);
    for path in [None, Some(AccessPath::Row), Some(AccessPath::TableColumns)] {
        let mut q = q.clone();
        q.force = path;
        assert_eq!(
            execute(&e.begin(), &q),
            Err(Error::NumericOverflow),
            "{path:?}"
        );
    }
    let def = e.begin().table_def(T).unwrap();
    let expected = evaluate(&q.bind(&def).unwrap(), e.begin().scan(T).unwrap());
    assert_eq!(expected.err(), Some(Error::NumericOverflow));
}

/// Typed grouping and dictionary kernels (Phase 7b spec): strings added after the stored rows
/// (newer versions and own writes) group and compare with the stored strings, on every path
/// (Phase 25b: the table-columns scan in place of the projection's).
#[test]
fn typed_grouping_over_dictionary_extras() {
    let e = engine();
    let mut tx = e.begin();
    tx.insert(T, row(7, "zebra", Some(1.0))).unwrap();
    tx.insert(T, row(8, "books", Some(4.0))).unwrap();
    tx.commit().unwrap();
    catch_up(&e);
    let mut tx = e.begin();
    tx.insert(T, row(9, "aardvark", Some(2.0))).unwrap();
    tx.insert(T, row(10, "zebra", None)).unwrap();
    let (r2, _) = tx.get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
    tx.update(T, r2, row(2, "aardvark", Some(3.0))).unwrap();
    let queries = [
        Query::table("items")
            .group_by(["category"])
            .agg(count_star())
            .agg(sum("value"))
            .agg(min("value"))
            .agg(max("id")),
        Query::table("items").group_by(["id"]).agg(count("value")),
        Query::table("items").group_by(["value"]).agg(count_star()),
        Query::table("items")
            .filter(col("category").gt(lit("books")))
            .group_by(["category"])
            .agg(count_star()),
        Query::table("items")
            .filter(
                col("category")
                    .le(lit("café"))
                    .and(col("category").ne(lit("zebra"))),
            )
            .select(["id", "category"]),
        Query::table("items")
            .filter(col("category").eq(lit("zebra")))
            .agg(sum("id")),
    ];
    for q in &queries {
        assert!(check_all_paths(&tx, q) >= 2, "{q:?}");
    }
    let view = e.read_at(e.visible_ts()).unwrap();
    for q in &queries {
        check_all_paths(&view, q);
    }
}

/// Residual filters (Phase 7c): an exact index scan answers one `=` conjunct on its column,
/// the rest still runs; duplicates and contradictions stay correct; the row fallback restores
/// the full filter and columns.
#[test]
fn index_scans_drop_only_the_answered_conjunct() {
    use rizzdb_query::plan;
    let e = engine();
    let tx = e.begin();
    let queries = [
        Query::table("items")
            .filter(
                col("category")
                    .eq(lit("books"))
                    .and(col("category").eq(lit("toys"))),
            )
            .agg(count_star()),
        Query::table("items")
            .filter(
                col("category")
                    .eq(lit("books"))
                    .and(col("category").eq(lit("books"))),
            )
            .select(["id"]),
        Query::table("items")
            .filter(
                col("category")
                    .eq(lit("books"))
                    .and(col("value").gt(lit(4.0))),
            )
            .group_by(["category"])
            .agg(count_star()),
        Query::table("items")
            .filter(lit("toys").eq(col("category")))
            .select(["category", "value"]),
    ];
    for q in &queries {
        assert!(check_all_paths(&tx, q) >= 2, "{q:?}");
    }
    let q = queries[2].clone().force_access_path(AccessPath::Index);
    let p = plan(&tx, &q).unwrap();
    let residual = p.residual.as_ref().expect("value > 4 remains");
    assert!(residual.conjuncts().len() == 1, "{residual:?}");
    assert!(
        !plan_text(&e, &q).contains("category = 'books'"),
        "{}",
        plan_text(&e, &q)
    );
    let rows = p.on_rows().unwrap();
    assert_eq!(
        rows.residual, rows.query.filter,
        "the row fallback runs the whole filter"
    );
    assert_eq!(rows.needed, rows.query.needed_columns());
    let count = Query::table("items")
        .filter(col("category").eq(lit("books")))
        .agg(count_star())
        .force_access_path(AccessPath::Index);
    let p = plan(&tx, &count).unwrap();
    assert!(
        p.residual.is_none() && p.needed.is_empty(),
        "COUNT(*) reads no column"
    );
}

/// Phase 15 planner rules for a column-primary table: a key equality is a point lookup, a key
/// range a key-tree seek, everything else the table-columns scan with its pushdown; a forced
/// `TableColumns` path works on every table; every path equals the reference evaluator.
#[test]
fn column_table_planner_rules_and_explain() {
    let e = Engine::create(
        Arc::new(SimVfs::new(2)),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Column,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(items_table()).unwrap();
    let mut tx = e.begin();
    for (id, cat, v) in [
        (1, "books", Some(10.0)),
        (2, "toys", None),
        (3, "books", Some(5.0)),
    ] {
        tx.insert(T, row(id, cat, v)).unwrap();
    }
    tx.commit().unwrap();
    let q = Query::table("items");
    assert_eq!(
        plan_text(&e, &q.clone().filter(col("id").eq(lit(2)))),
        "Project [id, category, value, payload]\n  RowPointLookup items key=2\n"
    );
    assert_eq!(
        plan_text(&e, &q.clone().filter(col("id").ge(lit(2)))),
        "Project [id, category, value, payload]\n  Filter (id >= 2)\n    RowRangeScan items range=[2, +∞)\n"
    );
    let agg = q
        .clone()
        .filter(col("value").gt(lit(1.0)))
        .group_by(["category"])
        .agg(sum("value"));
    assert_eq!(
        plan_text(&e, &agg),
        "HashAggregate group=[category] aggs=[sum(value)]\n  TableColumnsScan items pushdown=value in (1.0, +∞)\n"
    );
    assert_eq!(
        plan_text(&e, &agg.clone().force_access_path(AccessPath::TableColumns)),
        "HashAggregate group=[category] aggs=[sum(value)]\n  TableColumnsScan items pushdown=value in (1.0, +∞) (forced)\n"
    );
    let tx = e.begin();
    let def = tx.table_def(T).unwrap();
    for query in [agg.clone(), q.clone().select(["id", "category"])] {
        let expected = evaluate(&query.bind(&def).unwrap(), tx.scan(T).unwrap()).unwrap();
        for force in [None, Some(AccessPath::Row), Some(AccessPath::TableColumns)] {
            let mut forced = query.clone();
            forced.force = force;
            matches(&expected, &execute(&tx, &forced).unwrap())
                .unwrap_or_else(|m| panic!("{force:?}: {m}"));
        }
    }
    // A forced `TableColumns` on an LSM table (the default `column_scan` over `scan_chunk`).
    let lsm = engine();
    let mut forced = agg.clone();
    forced.force = Some(AccessPath::TableColumns);
    assert!(plan_text(&lsm, &forced).contains("TableColumnsScan items"));
    let tx = lsm.begin();
    let def = tx.table_def(T).unwrap();
    let expected = evaluate(&forced.bind(&def).unwrap(), tx.scan(T).unwrap()).unwrap();
    matches(&expected, &execute(&tx, &forced).unwrap()).unwrap();
}

/// Phase 16 item 2a: queries bind names per snapshot: a renamed column by its new name, a
/// dropped one not at all (and not in `SELECT *`), an added one with its default for the rows
/// stored before; the row and table-columns paths agree.
#[test]
fn queries_bind_the_evolved_schema() {
    let e = engine_with(EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    });
    e.rename_column(T, ColumnId::new(2), "amount").unwrap();
    e.drop_column(T, ColumnId::new(3)).unwrap();
    e.add_column(
        T,
        rizzdb_core::ColumnDef {
            name: "n".to_owned(),
            data_type: rizzdb_core::DataType::Int64,
            nullable: false,
        },
        Value::Int64(3),
    )
    .unwrap();
    let tx = e.begin();
    let all = execute(&tx, &Query::table("items")).unwrap();
    let names: Vec<&str> = all.columns().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["id", "category", "amount", "n"]);
    assert!(matches!(
        execute(&tx, &Query::table("items").select(["payload"])),
        Err(Error::UnknownColumnName { .. })
    ));
    assert!(matches!(
        execute(&tx, &Query::table("items").select(["value"])),
        Err(Error::UnknownColumnName { .. })
    ));
    let sum = Query::table("items").agg(sum("n"));
    for path in [AccessPath::Row, AccessPath::TableColumns] {
        let r = execute(&tx, &sum.clone().force_access_path(path)).unwrap();
        assert_eq!(r.to_rows(), vec![vec![Value::Int64(18)]], "{path:?}");
        let r = execute(
            &tx,
            &Query::table("items")
                .select(["amount"])
                .filter(col("id").eq(lit(1)))
                .force_access_path(path),
        )
        .unwrap();
        assert_eq!(r.to_rows(), vec![vec![Value::float(10.0)]], "{path:?}");
    }
}

/// Phase 30a item 6: a plan made before a schema change is refused by `run` with
/// `SchemaChanged`, not run against the old definition. A dropped and re-added `payload` (the
/// review's reproduction) read the dropped column's slot (`[[Null]]` instead of the default);
/// a rename invalidates a plan too. On every path the planner offers.
#[test]
fn a_retained_plan_is_refused_after_a_schema_change() {
    let e = engine_with(EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let q = Query::table("items")
        .select(["payload"])
        .filter(col("id").eq(lit(1)));
    let paths = [None, Some(AccessPath::Row), Some(AccessPath::TableColumns)];
    let plans: Vec<_> = paths
        .iter()
        .map(|&force| {
            let mut q = q.clone();
            q.force = force;
            explain(&e.begin(), &q).unwrap()
        })
        .collect();
    for plan in &plans {
        assert_eq!(
            rizzdb_query::run(&e.begin(), plan).unwrap().to_rows(),
            vec![vec![Value::Null]]
        );
    }
    e.drop_column(T, ColumnId::new(3)).unwrap();
    e.add_column(
        T,
        rizzdb_core::ColumnDef {
            name: "payload".to_owned(),
            data_type: rizzdb_core::DataType::Int64,
            nullable: false,
        },
        Value::Int64(7),
    )
    .unwrap();
    let tx = e.begin();
    for (plan, force) in plans.iter().zip(paths) {
        assert_eq!(
            rizzdb_query::run(&tx, plan).map(|r| r.to_rows()),
            Err(Error::SchemaChanged { table: T }),
            "{force:?}"
        );
    }
    // A fresh plan reads the re-added column's default.
    assert_eq!(
        execute(&tx, &q).unwrap().to_rows(),
        vec![vec![Value::Int64(7)]]
    );
    // A rename changes the definition, so it invalidates a plan as well.
    let plan = explain(&e.begin(), &q).unwrap();
    e.rename_column(T, ColumnId::new(2), "amount").unwrap();
    assert_eq!(
        rizzdb_query::run(&e.begin(), &plan).map(|r| r.to_rows()),
        Err(Error::SchemaChanged { table: T })
    );
}

/// Phase 30a item 6 (batch B review, finding 6): a plain `DROP COLUMN`, with nothing re-added,
/// changes the definition too (the slot stays; its evolution records the drop), so a retained
/// plan of each of the six scan kinds is refused. Index DDL does not change the table's
/// definition and refuses nothing.
#[test]
fn a_retained_plan_of_every_scan_kind_is_refused_after_a_drop_column() {
    let e = engine_with(EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let (ordered, _) = e
        .create_ordered_index("items_value", T, vec![ColumnId::new(2)], false)
        .unwrap();
    e.wait_index_ready(ordered, WAIT).unwrap();
    let base = Query::table("items").select(["id"]);
    let queries = [
        base.clone().filter(col("id").eq(lit(1))),
        base.clone()
            .filter(col("id").gt(lit(1)).and(col("id").lt(lit(4))))
            .force_access_path(AccessPath::Row),
        base.clone().force_access_path(AccessPath::Row),
        base.clone()
            .filter(col("category").eq(lit("books")))
            .force_access_path(AccessPath::Index),
        base.clone()
            .filter(col("value").gt(lit(1.0)))
            .force_access_path(AccessPath::Index),
        base.clone()
            .filter(col("value").gt(lit(1.0)))
            .force_access_path(AccessPath::TableColumns),
    ];
    let plans: Vec<_> = queries
        .iter()
        .map(|q| explain(&e.begin(), q).unwrap())
        .collect();
    let kinds: Vec<&str> = plans
        .iter()
        .map(|p| match p.scan {
            rizzdb_query::Scan::RowPoint { .. } | rizzdb_query::Scan::RowPoints { .. } => "point",
            rizzdb_query::Scan::RowRange { .. } => "range",
            rizzdb_query::Scan::RowFull => "full",
            rizzdb_query::Scan::Bitmap { .. } => "bitmap",
            rizzdb_query::Scan::OrderedIndex { .. } | rizzdb_query::Scan::OrderedIndexIn { .. } => {
                "ordered"
            }
            rizzdb_query::Scan::TableColumns { .. } => "table columns",
            rizzdb_query::Scan::Empty => "empty",
            rizzdb_query::Scan::IndexExtremes { .. } => "extremes",
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "point",
            "range",
            "full",
            "bitmap",
            "ordered",
            "table columns"
        ]
    );
    let (other, _) = e
        .create_ordered_index("items_category_o", T, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(other, WAIT).unwrap();
    e.drop_index(other).unwrap();
    for (plan, kind) in plans.iter().zip(&kinds) {
        let r = rizzdb_query::run(&e.begin(), plan);
        assert!(r.is_ok(), "{kind} after index DDL: {r:?}");
    }
    e.drop_column(T, ColumnId::new(3)).unwrap();
    let tx = e.begin();
    for (plan, kind) in plans.iter().zip(&kinds) {
        assert_eq!(
            rizzdb_query::run(&tx, plan).map(|r| r.to_rows()),
            Err(Error::SchemaChanged { table: T }),
            "{kind}"
        );
    }
}

/// Phase 30a item 8: a `BitmapCond` built over an ordered index (its fields are public) is
/// refused with an error where a plan consumes it (`run`), and the plan still prints: no
/// panic.
#[test]
fn a_bitmap_condition_over_an_ordered_index_is_an_error() {
    let e = engine();
    let (ordered, _) = e
        .create_ordered_index("items_value", T, vec![ColumnId::new(2)], false)
        .unwrap();
    let q = Query::table("items")
        .filter(col("category").eq(lit("books")))
        .select(["id"])
        .force_access_path(AccessPath::Index);
    let tx = e.begin();
    let mut plan = explain(&tx, &q).unwrap();
    let def = tx.indexes_of(T).into_iter().find(|i| i.id == ordered);
    let rizzdb_query::Scan::Bitmap { conds, .. } = &mut plan.scan else {
        panic!("{plan}")
    };
    conds[0].index = def.unwrap();
    let text = plan.to_string();
    assert!(
        text.contains("BitmapScan items_value[0] in ('books')"),
        "{text}"
    );
    match rizzdb_query::run(&tx, &plan) {
        Err(Error::InvalidQuery { message }) => assert!(message.contains("ordered"), "{message}"),
        other => panic!("{other:?}"),
    }
}

/// Phase 30a item 16: `Float64` equality and order agree across the layers. `F64::new`
/// stores `-0.0` as `0.0` and every NaN as one NaN, the greatest non-NULL value of the total
/// order, so `= -0.0` finds a stored `0.0`, `= NaN` finds NaN, `> +inf` returns the NaN rows,
/// and NULL matches no comparison: on the row path, an ordered index on `value`, the
/// table-columns scan and the model's evaluator, on each storage.
#[test]
fn float_equality_and_order_agree_across_paths() {
    let ids = |r: rizzdb_query::ResultSet| -> Vec<i64> {
        let mut ids: Vec<i64> = r
            .to_rows()
            .into_iter()
            .map(|row| match row[0] {
                Value::Int64(id) => id,
                ref v => panic!("{v:?}"),
            })
            .collect();
        ids.sort_unstable();
        ids
    };
    let q = |f| Query::table("items").filter(f).select(["id"]);
    let (inf, nan) = (f64::INFINITY, f64::NAN);
    // (filter, ids, whether the ordered index answers it: not a NULL literal or `<>`).
    let cases = [
        (col("value").eq(lit(-0.0)), vec![4, 7], true),
        (col("value").eq(lit(0.0)), vec![4, 7], true),
        (col("value").eq(lit(nan)), vec![3], true),
        (col("value").gt(lit(inf)), vec![3], true),
        (col("value").ge(lit(nan)), vec![3], true),
        (col("value").lt(lit(nan)), vec![1, 4, 5, 6, 7], true),
        (col("value").le(lit(-0.0)), vec![4, 7], true),
        (col("value").gt(lit(-0.0)), vec![1, 3, 5, 6], true),
        (col("value").ge(lit(-inf)), vec![1, 3, 4, 5, 6, 7], true),
        (col("value").lt(lit(inf)), vec![1, 4, 5, 6, 7], true),
        (col("value").eq(lit(Value::Null)), vec![], false),
        (col("value").ne(lit(nan)), vec![1, 4, 5, 6, 7], false),
    ];
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        let e = engine_with(EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        });
        let mut tx = e.begin();
        tx.insert(T, row(7, "toys", Some(0.0))).unwrap();
        tx.commit().unwrap();
        let (ordered, _) = e
            .create_ordered_index("items_value", T, vec![ColumnId::new(2)], false)
            .unwrap();
        e.wait_index_ready(ordered, WAIT).unwrap();
        let tx = e.begin();
        for (filter, expected, indexed) in &cases {
            let q = q(filter.clone());
            assert_eq!(
                ids(execute(&tx, &q).unwrap()),
                *expected,
                "{storage:?} {q:?}"
            );
            // Auto, row, table-columns and (for a usable conjunct) the ordered index on
            // `value`, each against the model's evaluator.
            let answered = check_all_paths(&tx, &q);
            assert_eq!(answered, if *indexed { 4 } else { 3 }, "{storage:?} {q:?}");
            if *indexed {
                let forced = q.clone().force_access_path(AccessPath::Index);
                let text = explain(&tx, &forced).unwrap().to_string();
                assert!(text.contains("OrderedIndex items_value"), "{text}");
            }
        }
    }
}

/// The forced table-columns plan's pushdown of `filter` on `items`.
fn pushdown(e: &Engine, filter: rizzdb_query::Expr) -> Vec<rizzdb_core::ValueRange> {
    let q = Query::table("items")
        .filter(filter)
        .force_access_path(AccessPath::TableColumns);
    match explain(&e.begin(), &q).unwrap().scan {
        rizzdb_query::Scan::TableColumns { pushdown, .. } => pushdown,
        other => panic!("{other:?}"),
    }
}

/// Phase 30a item 20: the pushdown folds every usable conjunct on its column into one range
/// (the tighter bound wins, `Excluded` at equal values); a contradictory pair keeps the
/// first conjunct only. The whole filter stays residual.
#[test]
fn a_two_sided_range_pushes_down_both_bounds() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let e = row_engine();
    let value = ColumnId::new(2);
    let f = |x: f64| Value::float(x);
    let range = |column, lower, upper| {
        Some(rizzdb_core::ValueRange {
            column,
            lower,
            upper,
        })
    };
    let v = || col("value");
    for (filter, expected) in [
        (
            v().gt(lit(1.0)).and(v().lt(lit(5.0))),
            range(value, Excluded(f(1.0)), Excluded(f(5.0))),
        ),
        (
            v().lt(lit(5.0)).and(v().ge(lit(1.0))).and(v().le(lit(5.0))),
            range(value, Included(f(1.0)), Excluded(f(5.0))),
        ),
        (
            v().ge(lit(1.0)).and(v().gt(lit(1.0))).and(v().gt(lit(0.5))),
            range(value, Excluded(f(1.0)), Unbounded),
        ),
        (
            v().eq(lit(3.0)).and(v().lt(lit(5.0))),
            range(value, Included(f(3.0)), Included(f(3.0))),
        ),
        (
            v().ge(lit(5.0)).and(v().le(lit(5.0))),
            range(value, Included(f(5.0)), Included(f(5.0))),
        ),
        // The first usable conjunct chooses the column; the others on it fold in.
        (
            col("id")
                .gt(lit(2))
                .and(v().lt(lit(5.0)))
                .and(col("id").le(lit(4))),
            range(
                ColumnId::ZERO,
                Excluded(Value::Int64(2)),
                Included(Value::Int64(4)),
            ),
        ),
        // A conjunct on another column does not fold in (batch B review, finding 7).
        (
            col("id").gt(lit(2)).and(v().gt(lit(1.0))),
            range(ColumnId::ZERO, Excluded(Value::Int64(2)), Unbounded),
        ),
        // A NULL literal is not usable; the range comes from the rest.
        (
            v().lt(lit(Value::Null))
                .and(v().gt(lit(1.0)))
                .and(v().le(lit(9.0))),
            range(value, Excluded(f(1.0)), Included(f(9.0))),
        ),
        // Contradictory pairs: the first conjunct only (an empty range has no form).
        (
            v().gt(lit(5.0)).and(v().lt(lit(1.0))),
            range(value, Excluded(f(5.0)), Unbounded),
        ),
        (
            v().gt(lit(5.0)).and(v().le(lit(5.0))),
            range(value, Excluded(f(5.0)), Unbounded),
        ),
        (
            v().eq(lit(1.0)).and(v().eq(lit(2.0))),
            range(value, Included(f(1.0)), Included(f(1.0))),
        ),
    ] {
        // The range of the first conjunct's column.
        let ranges = pushdown(&e, filter.clone());
        assert_eq!(ranges.first().cloned(), expected, "{filter:?}");
    }
    // One range per column, in the order of the columns' first conjuncts; `<>`, an `OR` and
    // a conjunct between two columns push nothing.
    let filter = col("id")
        .gt(lit(2))
        .and(v().lt(lit(5.0)))
        .and(col("id").le(lit(4)))
        .and(col("category").ne(lit("x")))
        .and(v().gt(lit(0.5)).or(col("id").eq(lit(9))));
    assert_eq!(
        pushdown(&e, filter),
        vec![
            range(
                ColumnId::ZERO,
                Excluded(Value::Int64(2)),
                Included(Value::Int64(4))
            )
            .unwrap(),
            range(value, Unbounded, Excluded(f(5.0))).unwrap(),
        ]
    );
    // Its result, forced to the table columns among the paths, equals the model's.
    let q = Query::table("items")
        .filter(col("id").gt(lit(2)).and(v().gt(lit(1.0))))
        .select(["id"]);
    assert!(check_all_paths(&e.begin(), &q) >= 3);
    assert_eq!(
        execute(&e.begin(), &q.force_access_path(AccessPath::TableColumns))
            .unwrap()
            .to_rows(),
        // NaN (id 3) is above every other value.
        vec![
            vec![Value::Int64(3)],
            vec![Value::Int64(5)],
            vec![Value::Int64(6)]
        ]
    );
    // The explain golden: both bounds, and nothing left for the executor.
    let q = Query::table("items")
        .filter(v().gt(lit(1.0)).and(v().lt(lit(5.0))))
        .select(["id"])
        .force_access_path(AccessPath::TableColumns);
    assert_eq!(
        plan_text(&e, &q),
        "Project [id]\n  TableColumnsScan items pushdown=value in (1.0, 5.0) (forced)\n"
    );
    // Two columns pushed, the conjuncts the scan does not decide left: a `<>`, and a
    // contradictory pair (its first range is pushed, both conjuncts stay).
    let q = Query::table("items")
        .filter(
            v().gt(lit(1.0))
                .and(col("id").le(lit(4)))
                .and(col("category").ne(lit("x"))),
        )
        .select(["id"])
        .force_access_path(AccessPath::TableColumns);
    assert_eq!(
        plan_text(&e, &q),
        "Project [id]\n  Filter (category <> 'x')\n    TableColumnsScan items pushdown=value in (1.0, +∞) AND id in (-∞, 4] (forced)\n"
    );
    let q = Query::table("items")
        .filter(
            v().gt(lit(5.0))
                .and(v().lt(lit(1.0)))
                .and(col("id").le(lit(4))),
        )
        .select(["id"])
        .force_access_path(AccessPath::TableColumns);
    assert_eq!(
        plan_text(&e, &q),
        "Project [id]\n  Filter ((value > 5.0) AND (value < 1.0))\n    TableColumnsScan items pushdown=value in (5.0, +∞) AND id in (-∞, 4] (forced)\n"
    );
    assert!(execute(&e.begin(), &q).unwrap().to_rows().is_empty());
}

/// [`engine`]'s rows and ids 10..106 (`value` = id) in a compacted column-primary `items` of
/// 16-entry groups.
fn grouped_engine() -> Engine {
    let mut lsm = rizzdb_txn::LsmConfig::tiny();
    lsm.group_entries = [16, 16];
    let e = engine_with(EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Column,
        lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let mut tx = e.begin();
    for id in 10..106 {
        tx.insert(T, row(id, "toys", Some(id as f64))).unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(T).unwrap();
    e
}

/// Phase 30a item 20: with both bounds pushed down, the column scan skips the groups wholly
/// above the upper bound (before, only the lower bound reached it and no group was skipped).
#[test]
fn a_two_sided_range_skips_groups_above_its_upper_bound() {
    let e = grouped_engine();
    let q = Query::table("items")
        .filter(col("value").gt(lit(1.0)).and(col("value").lt(lit(5.0))))
        .select(["id"])
        .force_access_path(AccessPath::TableColumns);
    let tx = e.begin_read_only();
    let (result, s) = rizzdb_txn::capture_scan_stats(|| execute(&tx, &q).unwrap());
    assert!(result.is_empty(), "{:?}", result.to_rows());
    // Group 0 holds keys 1..=19 (NaN and values below 5.0 among them); every later group's
    // values are at least 20.
    assert!(s.groups_total > 1, "{s:?}");
    assert_eq!(s.groups_skipped + 1, s.groups_total, "{s:?}");
}

/// Phase 30a item 20: results are unchanged on every path (against the model) for two-sided
/// ranges: equal bounds, inverted bounds, mixed inclusive and exclusive sides, a NULL literal,
/// and the stored NULL, NaN and 0.0 rows; on the row and column-primary storages, and over
/// compacted column groups. Besides `value` (`Float64`), the integer key `id` and (on
/// `lines`) a `Decimal` column (batch B review, finding 7).
#[test]
fn two_sided_ranges_match_the_model_on_every_path() {
    let points = [
        -f64::INFINITY,
        -1.0,
        -0.0,
        5.0,
        10.0,
        30.0,
        50.0,
        f64::INFINITY,
        f64::NAN,
    ];
    type Side = fn(rizzdb_query::Expr, rizzdb_query::Expr) -> rizzdb_query::Expr;
    let lows: [Side; 3] = [|c, v| c.gt(v), |c, v| c.ge(v), |c, v| c.eq(v)];
    let highs: [Side; 3] = [|c, v| c.lt(v), |c, v| c.le(v), |c, v| c.eq(v)];
    let storage = |row_storage| {
        engine_with(EngineConfig {
            row_storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        })
    };
    for e in [
        storage(rizzdb_txn::RowStorage::Lsm),
        storage(rizzdb_txn::RowStorage::Column),
        grouped_engine(),
    ] {
        let tx = e.begin();
        let mut checked = 0;
        for a in points {
            for b in points {
                for low in lows {
                    for high in highs {
                        let (x, y) = (low(col("value"), lit(a)), high(col("value"), lit(b)));
                        for filter in [x.clone().and(y.clone()), y.and(x)] {
                            let q = Query::table("items").filter(filter).select(["id"]);
                            assert!(check_all_paths(&tx, &q) >= 3, "{q:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        for filter in [
            col("value")
                .gt(lit(Value::Null))
                .and(col("value").lt(lit(30.0))),
            col("value")
                .ge(lit(5.0))
                .and(col("id").gt(lit(1)))
                .and(col("value").lt(lit(5.0))),
        ] {
            let q = Query::table("items").filter(filter).select(["id"]);
            assert!(check_all_paths(&tx, &q) >= 3, "{q:?}");
        }
        assert_eq!(checked, 9 * 9 * 9 * 2);
        let ids = [i64::MIN, -1, 0, 1, 3, 6, 50, i64::MAX].map(Value::Int64);
        let checked = two_sided("id", &ids, &mut |filter| {
            let q = Query::table("items").filter(filter).select(["id"]);
            assert!(check_all_paths(&tx, &q) >= 3, "{q:?}");
        });
        assert_eq!(checked, 8 * 8 * 9 * 2);
    }
    let (e, t) = typed_engine();
    let d = |units| Value::decimal(units, 2).unwrap();
    let prices = [
        d(-999_999_999_999),
        d(-9_999),
        d(0),
        d(2_341),
        d(2_342),
        d(25_787),
        d(999_999_999_999),
    ];
    let checked = two_sided("price", &prices, &mut |filter| {
        let q = Query::table("lines").filter(filter).select(["id"]);
        same_on_every_path(&e, t, &q);
    });
    assert_eq!(checked, 7 * 7 * 9 * 2);
}

/// Calls `check` with every two-sided filter on `column` over `points`: a lower side (`>`,
/// `>=`, `=`) at one point and an upper side (`<`, `<=`, `=`) at another, in both orders.
/// Returns how many it made.
fn two_sided(column: &str, points: &[Value], check: &mut dyn FnMut(rizzdb_query::Expr)) -> usize {
    type Side = fn(rizzdb_query::Expr, rizzdb_query::Expr) -> rizzdb_query::Expr;
    let lows: [Side; 3] = [|c, v| c.gt(v), |c, v| c.ge(v), |c, v| c.eq(v)];
    let highs: [Side; 3] = [|c, v| c.lt(v), |c, v| c.le(v), |c, v| c.eq(v)];
    let mut made = 0;
    for a in points {
        for b in points {
            for low in lows {
                for high in highs {
                    let x = low(col(column), lit(a.clone()));
                    let y = high(col(column), lit(b.clone()));
                    check(x.clone().and(y.clone()));
                    check(y.and(x));
                    made += 2;
                }
            }
        }
    }
    made
}

/// A `lines` table of the new types (Phase 22 item 5b): `id`, `day Date` (indexed), `price
/// Decimal(12, 2)`, `wide Decimal(14, 2)`, `at Timestamp`, `big Decimal(18, 0)`.
fn typed_engine() -> (Engine, TableId) {
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let e = Engine::create(
        Arc::new(SimVfs::new(3)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: "lines".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c("day", DataType::Date, false),
                c("price", DataType::decimal(12, 2).unwrap(), true),
                c("wide", DataType::decimal(14, 2).unwrap(), true),
                c("at", DataType::Timestamp, true),
                c("big", DataType::decimal(18, 0).unwrap(), true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (i, _) = e.create_index("lines_day", t, ColumnId::new(1)).unwrap();
    let mut tx = e.begin();
    for id in 0..30i64 {
        let null = id % 7 == 3;
        let opt = |v: Value| if null { Value::Null } else { v };
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::date_days(i32::try_from(id % 4).unwrap() + 19_000).unwrap(),
                opt(Value::decimal(id * 1_234 - 9_999, 2).unwrap()),
                opt(Value::decimal(id * 700, 2).unwrap()),
                opt(Value::timestamp_micros(id * 3_600_000_001 - 7).unwrap()),
                Value::Null,
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    assert!(e.wait_for_index(i, e.visible_ts(), WAIT));
    (e, t)
}

/// `q` on every access path (and auto) equals the reference evaluator; returns the auto
/// result.
fn same_on_every_path(e: &Engine, t: TableId, q: &Query) -> rizzdb_query::ResultSet {
    let tx = e.begin();
    let def = tx.table_def(t).unwrap();
    let expected = evaluate(&q.bind(&def).unwrap(), tx.scan(t).unwrap()).unwrap();
    for force in [AccessPath::Row, AccessPath::Index, AccessPath::TableColumns] {
        match execute(&tx, &q.clone().force_access_path(force)) {
            Err(Error::AccessPathUnavailable { .. }) => {}
            Ok(actual) => matches(&expected, &actual).unwrap_or_else(|m| panic!("{force:?}: {m}")),
            Err(other) => panic!("{force:?}: {other:?}"),
        }
    }
    let auto = execute(&tx, q).unwrap();
    matches(&expected, &auto).unwrap();
    auto
}

/// Phase 22 item 5b (ADR-0026 decisions 1 and 5): filters, `GROUP BY`, `ORDER BY` and the
/// aggregates on `Decimal`, `Date` and `Timestamp` columns, with their result types, on every
/// access path against the reference evaluator.
#[test]
fn new_type_queries_on_every_path() {
    use rizzdb_core::DataType;
    let (e, t) = typed_engine();
    let day = |d: i32| lit(Value::date_days(19_000 + d).unwrap());
    let cents = |c: i64| lit(Value::decimal(c, 2).unwrap());
    let q = Query::table("lines")
        .filter(col("price").ge(cents(1_250)).or(col("day").eq(day(1))))
        .group_by(["day"])
        .agg(sum("price"))
        .agg(avg("price"))
        .agg(min("at"))
        .agg(max("price"))
        .agg(count("at"))
        .order_by("day", Order::Desc);
    let r = same_on_every_path(&e, t, &q);
    let types: Vec<DataType> = r.columns().iter().map(|(_, t)| *t).collect();
    assert_eq!(
        types,
        [
            DataType::Date,
            DataType::decimal(18, 2).unwrap(),
            DataType::Float64,
            DataType::Timestamp,
            DataType::decimal(12, 2).unwrap(),
            DataType::Int64,
        ]
    );
    let rows = r.to_rows();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0][0], Value::date_days(19_003).unwrap(), "descending");
    // A decimal column compares with another precision at its scale, and with a literal of
    // its scale; dates and timestamps with their literals.
    for filter in [
        col("wide").gt(col("price")),
        col("price").lt(cents(0)).and(col("day").ne(day(2))),
        col("at").le(lit(Value::timestamp_micros(36_000_000_000).unwrap())),
        col("day").eq(day(3)),
    ] {
        same_on_every_path(&e, t, &Query::table("lines").filter(filter.clone()));
        same_on_every_path(
            &e,
            t,
            &Query::table("lines")
                .filter(filter)
                .select(["id", "price", "at"])
                .order_by("price", Order::Asc),
        );
    }
    // The exact decimal sum and one-rounding average.
    let r = same_on_every_path(
        &e,
        t,
        &Query::table("lines").agg(sum("price")).agg(avg("price")),
    );
    let sum: i64 = (0..30)
        .filter(|id| id % 7 != 3)
        .map(|id| id * 1_234 - 9_999)
        .sum();
    assert_eq!(r.to_rows()[0][0], Value::decimal(sum, 2).unwrap());
    let n = (0..30).filter(|id| id % 7 != 3).count();
    #[allow(clippy::cast_precision_loss)]
    let avg = sum as f64 / (n * 100) as f64;
    assert_eq!(r.to_rows()[0][1], Value::float(avg));
}

/// Review of items 4–5b (finding 1): a decimal literal beyond its column's precision binds
/// (precision does not matter to comparison) but is no key, key bound, index value or pushed-down
/// range of the column, so its conjunct stays residual; every path, on every storage, equals the
/// reference evaluator. Also a `Decimal` index scan through the planner (finding 2).
#[test]
fn decimal_literals_beyond_the_column_precision() {
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    let d42 = DataType::decimal(4, 2).unwrap();
    let c = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: d42,
        nullable: false,
    };
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        let config = EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(3)), config).unwrap();
        let (t, _) = e
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![c("k"), c("p")],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (i, _) = e.create_index("t_p", t, ColumnId::new(1)).unwrap();
        let mut tx = e.begin();
        for k in -20i64..20 {
            let row = vec![
                Value::decimal(k * 450, 2).unwrap(),
                Value::decimal(k * 400, 2).unwrap(),
            ];
            tx.insert(t, Row::new(row)).unwrap();
        }
        tx.commit().unwrap();
        assert!(e.wait_for_index(i, e.visible_ts(), WAIT));
        e.maintain_storage();
        let cents = |c: i64| lit(Value::decimal(c, 2).unwrap());
        for name in ["k", "p"] {
            for v in [100_000, -100_000] {
                for filter in [
                    col(name).eq(cents(v)),
                    col(name).lt(cents(v)),
                    col(name).gt(cents(v)),
                    col(name).le(cents(v)).and(col("p").ge(cents(-4_000))),
                ] {
                    let r = same_on_every_path(&e, t, &Query::table("t").filter(filter.clone()));
                    let n = r.to_rows().len();
                    assert!(n == 0 || n >= 10, "{storage:?} {filter:?}: {n} rows");
                }
            }
        }
        // A literal within the precision uses the `Decimal` index (forced: Phase 24 item 9's
        // column fraction keeps the automatic plan of 1 row in 40 on the column-primary
        // table's scan).
        let q = Query::table("t").filter(col("p").eq(cents(1_200)));
        let r = same_on_every_path(&e, t, &q);
        assert_eq!(r.to_rows().len(), 1, "{storage:?}");
        let tx = e.begin();
        let plan = explain(&tx, &q.clone().force_access_path(AccessPath::Index)).unwrap();
        assert!(
            matches!(&plan.scan, rizzdb_query::Scan::Bitmap { conds, .. } if conds[0].values == [Value::decimal(1_200, 2).unwrap()]),
            "{storage:?}: {:?}",
            plan.scan
        );
        // Out of precision: no index scan, the conjunct is residual.
        let q = Query::table("t").filter(col("p").eq(cents(100_000)));
        let plan = explain(&tx, &q).unwrap();
        assert!(
            !matches!(plan.scan, rizzdb_query::Scan::Bitmap { .. }),
            "{storage:?}"
        );
        assert!(plan.residual.is_some());
    }
}

/// Phase 22 item 5b: what a query of the new types cannot do is rejected when it is built:
/// `SUM`/`AVG` of a date or timestamp, a decimal literal at another scale, a comparison across
/// kinds; `SUM` of decimals beyond 18 digits is `NumericOverflow` on every path.
#[test]
fn new_type_queries_rejected_at_build_and_decimal_overflow() {
    let (e, t) = typed_engine();
    let tx = e.begin();
    for q in [
        Query::table("lines").agg(sum("day")),
        Query::table("lines").agg(avg("at")),
        Query::table("lines").filter(col("price").eq(lit(Value::decimal(1_250, 3).unwrap()))),
        Query::table("lines").filter(col("day").eq(lit(19_000))),
        Query::table("lines").filter(col("at").gt(col("day"))),
    ] {
        assert!(
            matches!(execute(&tx, &q), Err(Error::InvalidQuery { .. })),
            "{q:?}"
        );
    }
    drop(tx);
    let mut tx = e.begin();
    let big = Value::decimal(999_999_999_999_999_999, 0).unwrap();
    for id in [100, 101] {
        let mut values = tx.scan(t).unwrap()[0].1.values().to_vec();
        values[0] = Value::Int64(id);
        values[5] = big.clone();
        tx.insert(t, Row::new(values)).unwrap();
    }
    tx.commit().unwrap();
    let one = Query::table("lines")
        .filter(col("id").eq(lit(100)))
        .agg(sum("big"));
    let two = Query::table("lines").agg(sum("big"));
    let tx = e.begin();
    for path in [AccessPath::Row, AccessPath::TableColumns] {
        match execute(&tx, &one.clone().force_access_path(path)) {
            Err(Error::AccessPathUnavailable { .. }) => continue,
            r => assert_eq!(r.unwrap().to_rows(), vec![vec![big.clone()]], "{path:?}"),
        }
        assert_eq!(
            execute(&tx, &two.clone().force_access_path(path)),
            Err(Error::NumericOverflow),
            "{path:?}"
        );
    }
}

/// A list of values of a one-column primary key (an `OR` of equalities, which is what SQL's
/// `IN` parses into) is read by point lookups on both storages; the conjunct it answers leaves
/// the residual; lists the planner does not take plan as before; the rows are those of every
/// other path.
#[test]
fn a_list_of_primary_keys_is_read_by_point_lookups() {
    // A balanced tree, as the SQL parser builds for an `IN` list.
    fn ids(keys: &[i64]) -> rizzdb_query::Expr {
        match keys {
            [k] => col("id").eq(lit(*k)),
            _ => {
                let (left, right) = keys.split_at(keys.len().div_ceil(2));
                ids(left).or(ids(right))
            }
        }
    }
    let q = Query::table("items");
    let column = EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Column,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    for e in [row_engine(), engine_with(column)] {
        assert_eq!(
            plan_text(&e, &q.clone().filter(ids(&[5, 2, 9, 2]))),
            "Project [id, category, value, payload]\n  RowPointLookup items keys=[2, 5, 9]\n"
        );
        // Another conjunct stays in the residual; the list does not.
        assert_eq!(
            plan_text(
                &e,
                &q.clone()
                    .filter(ids(&[1, 3, 6]))
                    .filter(col("category").eq(lit("books")))
                    .force_access_path(AccessPath::Row)
            ),
            "Project [id, category, value, payload]\n  Filter (category = 'books')\n    RowPointLookup items keys=[1, 3, 6] (forced)\n"
        );
        // One equality on the key wins; the list is then a residual.
        let both = q.clone().filter(ids(&[1, 3])).filter(col("id").eq(lit(3)));
        assert!(plan_text(&e, &both).contains("RowPointLookup items key=3"));
        // More than eight keys: the first eight and the count of the rest.
        let many: Vec<i64> = (1..=11).collect();
        assert!(
            plan_text(&e, &q.clone().filter(ids(&many)))
                .contains("keys=[1, 2, 3, 4, 5, 6, 7, 8, ... 3 more]")
        );
        // Not taken: a NULL in the list, a negated list, a list under an OR with another
        // column, a list on another column, a list past the bound.
        let null = ids(&[1, 2]).or(col("id").eq(lit(Value::Null)));
        let other = ids(&[1, 2]).or(col("category").eq(lit("toys")));
        let long: Vec<i64> = (0..=rizzdb_query::MAX_POINT_KEYS as i64).collect();
        let not_taken = [
            q.clone().filter(null),
            q.clone().filter(!ids(&[1, 2])),
            q.clone().filter(other),
            q.clone().filter(ids(&long)),
        ];
        for query in &not_taken {
            let plan = explain(&e.begin(), query).unwrap();
            assert!(
                !matches!(plan.scan, rizzdb_query::Scan::RowPoints { .. }),
                "{plan}"
            );
        }
        let exactly: Vec<i64> = (1..=rizzdb_query::MAX_POINT_KEYS as i64).collect();
        let taken = [
            q.clone().filter(ids(&[5, 2, 9, 2])),
            q.clone()
                .filter(ids(&[1, 3, 6]))
                .filter(col("category").eq(lit("books"))),
            q.clone().filter(ids(&[40, 41])),
            q.clone()
                .filter(ids(&[6, 1]))
                .order_by("value", Order::Desc)
                .limit(1),
            q.clone().filter(ids(&[1, 2, 3, 4, 5, 6])).agg(sum("value")),
            q.clone().filter(ids(&exactly)),
            both,
        ];
        for query in taken.iter().chain(&not_taken) {
            assert!(check_all_paths(&e.begin(), query) > 0, "{query:?}");
        }
        // A transaction's own writes among the keys: inserted, updated, deleted.
        let mut tx = e.begin();
        tx.insert(T, row(40, "new", Some(1.5))).unwrap();
        let (id, _) = tx.get_by_pk(T, &[Value::Int64(3)]).unwrap().unwrap();
        tx.update(T, id, row(3, "changed", None)).unwrap();
        let (id, _) = tx.get_by_pk(T, &[Value::Int64(6)]).unwrap().unwrap();
        tx.delete(T, id).unwrap();
        for query in &taken {
            assert!(check_all_paths(&tx, query) > 0, "{query:?}");
        }
    }
}

/// Random lists of keys (present, absent, repeated), alone or with another conjunct, an order
/// and a limit: the point lookups return the reference evaluator's rows, as every other path
/// does, on a row-primary and a column-primary table.
mod key_lists {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 48, ..rizzdb_model::seed::proptest_config() })]

        #[test]
        fn a_key_list_equals_the_reference(
            keys in prop::collection::vec(-2i64..12, 2..14),
            category in prop::option::of(prop::sample::select(vec!["books", "toys", "none"])),
            limit in prop::option::of(0usize..4),
        ) {
            let list = keys
                .iter()
                .map(|k| col("id").eq(lit(*k)))
                .reduce(rizzdb_query::Expr::or)
                .unwrap();
            let mut q = Query::table("items").filter(list);
            if let Some(c) = category {
                q = q.filter(col("category").eq(lit(c)));
            }
            if let Some(n) = limit {
                q = q.order_by("id", Order::Desc).limit(n);
            }
            let column = EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Column,
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            };
            for e in [row_engine(), engine_with(column)] {
                let plan = explain(&e.begin(), &q).unwrap();
                prop_assert!(
                    // (`id = 8 OR id = 8` is simplified to one equality: a point read.)
                    matches!(
                        plan.scan,
                        rizzdb_query::Scan::RowPoints { .. }
                            | rizzdb_query::Scan::RowPoint { .. }
                            | rizzdb_query::Scan::Empty
                    ),
                    "{}", plan
                );
                prop_assert!(check_all_paths(&e.begin(), &q) > 0);
            }
        }
    }
}

/// Phase 22 item 7d (decision 12): on a composite key `(a, b)`, the planner pushes the
/// conjuncts on the leading column `a` into a key range of one-component prefixes, and a point
/// read only for a one-column key. Over random conjunctions of comparisons on `a`, `b` and `v`
/// (literals inside and outside the stored keys), the plan's result equals the reference
/// evaluator's on every storage and access path, and a filter with an `a` conjunct plans a
/// key-range scan.
mod composite_pushdown {
    use super::*;
    use proptest::prelude::*;
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    use rizzdb_query::Expr;
    use rizzdb_query::Scan;

    /// The leading key column's types (review of items 7b–7d, finding 2): an integer, a
    /// terminated text component, a one-byte boolean.
    const LEADING: [DataType; 3] = [DataType::Int64, DataType::Text, DataType::Bool];

    /// The leading column's value number `i` of type `LEADING[kind]`: text values with NULs and
    /// shared prefixes.
    fn leading(kind: usize, i: i64) -> Value {
        match kind {
            0 => Value::Int64(i),
            1 => Value::text(["", "a", "a\0", "a\0b", "ab", "b", "\0"][i.rem_euclid(7) as usize]),
            _ => Value::Bool(i.rem_euclid(2) == 0),
        }
    }

    fn engine(storage: rizzdb_txn::RowStorage, kind: usize) -> (Engine, TableId) {
        let c = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: false,
        };
        let config = EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(5)), config).unwrap();
        let (t, _) = e
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![
                    c("v", DataType::Int64),
                    c("a", LEADING[kind]),
                    c("b", DataType::Int64),
                ],
                primary_key: vec![ColumnId::new(1), ColumnId::new(2)],
            })
            .unwrap();
        let mut keys = std::collections::BTreeSet::new();
        let mut tx = e.begin();
        for a in -3i64..4 {
            for b in [-2i64, 0, 1, i64::MAX] {
                if keys.insert((leading(kind, a), b)) {
                    let row = vec![
                        Value::Int64(a.wrapping_mul(b) % 7),
                        leading(kind, a),
                        Value::Int64(b),
                    ];
                    tx.insert(t, Row::new(row)).unwrap();
                }
            }
        }
        tx.commit().unwrap();
        e.maintain_storage();
        (e, t)
    }

    fn conjunct() -> impl Strategy<Value = (usize, usize, i64)> {
        (
            0usize..3,
            0usize..6,
            prop_oneof![-5i64..6, Just(i64::MAX), Just(i64::MIN)],
        )
    }

    fn expr(kind: usize, (column, op, v): (usize, usize, i64)) -> Expr {
        let c = col(["v", "a", "b"][column]);
        let l = lit(if column == 1 {
            leading(kind, v)
        } else {
            Value::Int64(v)
        });
        match op {
            0 => c.eq(l),
            1 => c.lt(l),
            2 => c.le(l),
            3 => c.gt(l),
            4 => c.ge(l),
            _ => c.ne(l),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_model::seed::proptest_config() })]

        #[test]
        fn leading_column_pushdown_equals_the_residual_plan(
            kind in 0usize..3,
            conjuncts in prop::collection::vec(conjunct(), 1..4),
        ) {
            let filter = conjuncts
                .iter()
                .map(|c| expr(kind, *c))
                .reduce(Expr::and)
                .unwrap();
            let q = Query::table("t").filter(filter);
            for storage in [
                rizzdb_txn::RowStorage::Reference,
                rizzdb_txn::RowStorage::Lsm,
                rizzdb_txn::RowStorage::Column,
            ] {
                let (e, t) = engine(storage, kind);
                same_on_every_path(&e, t, &q);
                let tx = e.begin();
                let plan = explain(&tx, &q.clone().force_access_path(AccessPath::Row)).unwrap();
                let on_a = conjuncts.iter().any(|(c, op, _)| *c == 1 && *op != 5);
                prop_assert_eq!(
                    matches!(plan.scan, Scan::RowRange { .. }),
                    on_a,
                    "{:?}: {:?}",
                    storage,
                    plan.scan
                );
                prop_assert!(!matches!(plan.scan, Scan::RowPoint { .. }), "no point read");
            }
        }
    }
}
