//! Phase 31 integration tests: logical plan IR, rule-based rewrites (verified against the
//! reference model), cost-based access-path selection (closing P2 decision log row 59), and
//! light-query planner fast paths.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexDef, IndexId, KeyRange, Result, Row, RowId,
    TableDef, TableDefInput, TableId, Value, ValueRange,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    Batches, FacetPath, FacetQuery, JoinKind, LogicalPlan, Order, Query, Reader, Scan, col,
    count_star, execute, explain, explain_facets, explain_logical, facets, lit, logical_plan,
    plan_logical, sum,
};
use rizzdb_txn::{Engine, EngineConfig, RowStorage, Txn};

fn col_def(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn items_def() -> TableDefInput {
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![
            col_def("id", DataType::Int64, false),
            col_def("a", DataType::Int64, true),
            col_def("b", DataType::Int64, true),
            col_def("val", DataType::Float64, true),
            col_def("tag", DataType::Text, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// A `Reader` wrapper that counts catalog and storage calls to verify light-query fast paths
/// and `Scan::Empty` short-circuiting.
struct CountingReader<'a> {
    inner: &'a Txn<'a>,
    indexes_of_calls: AtomicUsize,
    storage_calls: AtomicUsize,
    bitmap_estimate_calls: AtomicUsize,
}

impl<'a> CountingReader<'a> {
    fn new(inner: &'a Txn<'a>) -> Self {
        Self {
            inner,
            indexes_of_calls: AtomicUsize::new(0),
            storage_calls: AtomicUsize::new(0),
            bitmap_estimate_calls: AtomicUsize::new(0),
        }
    }

    fn indexes_of_calls(&self) -> usize {
        self.indexes_of_calls.load(Ordering::Relaxed)
    }

    fn storage_calls(&self) -> usize {
        self.storage_calls.load(Ordering::Relaxed)
    }

    fn bitmap_estimate_calls(&self) -> usize {
        self.bitmap_estimate_calls.load(Ordering::Relaxed)
    }
}

impl Reader for CountingReader<'_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        self.inner.table_id(name)
    }
    fn table_def(&self, t: TableId) -> Result<TableDef> {
        Reader::table_def(self.inner, t)
    }
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        self.indexes_of_calls.fetch_add(1, Ordering::Relaxed);
        Reader::indexes_of(self.inner, t)
    }
    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::scan(self.inner, t)
    }
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::get_by_pk(self.inner, t, key)
    }
    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::scan_range(self.inner, t, range)
    }
    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::index_range_keep(self.inner, i, range, keep)
    }
    fn index_readable(&self, i: IndexId) -> bool {
        Reader::index_readable(self.inner, i)
    }
    fn bitmap_scan(
        &self,
        s: &rizzdb_txn::BitmapScan,
        columns: &[ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::bitmap_scan(self.inner, s, columns)
    }
    fn try_bitmap_scan(
        &self,
        s: &rizzdb_txn::BitmapScan,
        columns: &[ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::try_bitmap_scan(self.inner, s, columns)
    }
    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        self.bitmap_estimate_calls.fetch_add(1, Ordering::Relaxed);
        Reader::bitmap_estimate(self.inner, s)
    }
    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: Option<&'r ValueRange>,
    ) -> Result<Batches<'r>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::table_columns(self.inner, t, columns, filter)
    }
    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        self.storage_calls.fetch_add(1, Ordering::Relaxed);
        Reader::rows(self.inner, t, columns)
    }
}

#[test]
fn pk_point_lookup_skips_indexes_of_and_bitmap_estimates() {
    let vfs = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let mut def = items_def();
    def.columns[1].nullable = false;
    let (t, _) = engine.create_table(def).unwrap();
    let _ = engine.create_index("items_a", t, ColumnId::new(1)).unwrap();
    let mut tx = engine.begin();
    for id in 1..=10 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(id % 3),
                Value::Int64(id * 2),
                Value::float(id as f64),
                Value::text("ok"),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let reader = CountingReader::new(&ro);

    // Single-conjunct PK lookup (fast path): zero `indexes_of`, zero `bitmap_estimate`.
    let q1 = Query::table("items")
        .filter(col("id").eq(lit(5)))
        .select(["id", "tag"]);
    let r1 = execute(&reader, &q1).unwrap();
    assert_eq!(r1.to_rows(), vec![vec![Value::Int64(5), Value::text("ok")]]);
    assert_eq!(
        reader.indexes_of_calls(),
        0,
        "PK fast path must not call indexes_of"
    );
    assert_eq!(reader.bitmap_estimate_calls(), 0);
    assert_eq!(reader.storage_calls(), 1);

    // Multi-conjunct PK lookup (general path, deferred indexes_of): still zero `indexes_of`.
    let q2 = Query::table("items")
        .filter(col("id").eq(lit(5)).and(col("a").eq(lit(2))))
        .select(["id"]);
    let r2 = execute(&reader, &q2).unwrap();
    assert_eq!(r2.to_rows(), vec![vec![Value::Int64(5)]]);
    assert_eq!(
        reader.indexes_of_calls(),
        0,
        "multi-conjunct PK lookup must defer indexes_of"
    );
    assert_eq!(reader.bitmap_estimate_calls(), 0);
}

#[test]
fn contradictions_and_limit_zero_skip_storage_and_preserve_ungrouped_aggregates() {
    let vfs = Arc::new(SimVfs::new(2));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (t, _) = engine.create_table(items_def()).unwrap();
    let mut tx = engine.begin();
    for id in 1..=5 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(id),
                Value::Int64(id),
                Value::float(id as f64),
                Value::text("x"),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let reader = CountingReader::new(&ro);

    for q in [
        Query::table("items")
            .filter(col("a").gt(lit(10)).and(col("a").lt(lit(5))))
            .select(["id"]),
        Query::table("items")
            .filter(col("a").eq(lit(1)).and(col("a").eq(lit(2))))
            .select(["id"]),
        Query::table("items")
            .filter(col("a").is_null().and(col("a").eq(lit(1))))
            .select(["id"]),
        Query::table("items")
            .filter(lit(1).eq(lit(2)))
            .select(["id"]),
        Query::table("items").select(["id"]).limit(0),
        Query::table("items")
            .filter(col("a").eq(lit(1)).and(col("a").eq(lit(2))))
            .group_by(["tag"])
            .agg(count_star()),
    ] {
        let p = explain(&reader, &q).unwrap();
        assert_eq!(p.scan, Scan::Empty, "{p}");
        let res = execute(&reader, &q).unwrap();
        assert!(res.is_empty(), "{q:?}");
    }
    assert_eq!(
        reader.storage_calls(),
        0,
        "contradictory / LIMIT 0 plans must not touch storage"
    );

    // Un-grouped aggregate over contradictory filter still returns 1 row (0, NULL), touching no storage!
    let agg = Query::table("items")
        .filter(col("a").gt(lit(10)).and(col("a").lt(lit(5))))
        .agg(count_star())
        .agg(sum("b"));
    let p = explain(&reader, &agg).unwrap();
    assert_eq!(p.scan, Scan::Empty, "{p}");
    let res = execute(&reader, &agg).unwrap();
    assert_eq!(res.to_rows(), vec![vec![Value::Int64(0), Value::Null]]);
    assert_eq!(reader.storage_calls(), 0);
}

#[test]
fn rewrites_match_reference_model_under_three_valued_logic() {
    let vfs = Arc::new(SimVfs::new(3));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (t, _) = engine.create_table(items_def()).unwrap();

    let rows = vec![
        vec![
            Value::Int64(1),
            Value::Int64(1),
            Value::Int64(10),
            Value::float(1.5),
            Value::text("a"),
        ],
        vec![
            Value::Int64(2),
            Value::Null,
            Value::Int64(20),
            Value::Null,
            Value::text("b"),
        ],
        vec![
            Value::Int64(3),
            Value::Int64(2),
            Value::Null,
            Value::float(3.0),
            Value::Null,
        ],
        vec![
            Value::Int64(4),
            Value::Int64(5),
            Value::Int64(5),
            Value::float(0.0),
            Value::text("a"),
        ],
        vec![
            Value::Int64(5),
            Value::Null,
            Value::Null,
            Value::float(-2.5),
            Value::text("c"),
        ],
    ];
    let mut tx = engine.begin();
    for r in &rows {
        tx.insert(t, Row::new(r.clone())).unwrap();
    }
    tx.commit().unwrap();

    let queries = [
        // Double negation + De Morgan + constant folding with NULLs.
        Query::table("items")
            .filter(!(col("a").lt(lit(2)).or(lit(3).eq(lit(4)))))
            .select(["id"])
            .order_by("id", Order::Asc),
        Query::table("items")
            .filter(!(!(col("a").eq(lit(1)).and(col("b").ge(lit(10))))))
            .select(["id"])
            .order_by("id", Order::Asc),
        // NOT over contradictory sub-expression: must preserve 3VL NULL!
        Query::table("items")
            .filter(!(col("a").eq(lit(1)).and(col("a").eq(lit(2)))))
            .select(["id"])
            .order_by("id", Order::Asc),
        // Comparison with NULL literal folds to Empty.
        Query::table("items")
            .filter(col("a").eq(lit(Value::Null)))
            .select(["id"]),
        // NULL literal in OR with real predicate.
        Query::table("items")
            .filter(col("a").eq(lit(Value::Null)).or(col("b").eq(lit(20))))
            .select(["id"])
            .order_by("id", Order::Asc),
        // Constant-folded TRUE filter.
        Query::table("items")
            .filter(lit(5).gt(lit(2)).and(lit(Value::Null).is_null()))
            .select(["id"])
            .order_by("id", Order::Asc),
        // Flipped literal-column comparison + aggregate.
        Query::table("items")
            .filter(lit(2).le(col("a")))
            .agg(count_star())
            .agg(sum("val")),
        // LIMIT 0 on un-grouped aggregate returns 0 rows.
        Query::table("items").agg(count_star()).limit(0),
    ];

    let ro = engine.begin_read_only();
    let def = ro.table_def(t).unwrap();
    let snapshot_rows = ro.scan(t).unwrap();
    for q in &queries {
        let got = execute(&ro, q).unwrap();
        let bound = q.bind(&def).unwrap();
        let expected = rizzdb_model::query::evaluate(&bound, snapshot_rows.clone()).unwrap();
        rizzdb_model::query::matches(&expected, &got).unwrap_or_else(|e| {
            panic!("query mismatch for {q:?}: {e}");
        });
    }
}

#[test]
fn logical_plan_api_and_join_unsupported() {
    let vfs = Arc::new(SimVfs::new(4));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (t, _) = engine.create_table(items_def()).unwrap();
    let mut tx = engine.begin();
    tx.insert(
        t,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(42),
            Value::Int64(7),
            Value::float(1.0),
            Value::text("hi"),
        ]),
    )
    .unwrap();
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let q = Query::table("items")
        .filter(lit(42).eq(col("a")))
        .select(["id", "tag"]);

    let explained = explain_logical(&ro, &q).unwrap();
    assert!(
        explained.contains("TableScan items proj=[a, id, tag] filters=[(a = 42)]"),
        "{explained}"
    );

    let lp = logical_plan(&ro, &q).unwrap();
    let physical = plan_logical(&ro, &lp).unwrap();
    let res = rizzdb_query::run(&ro, &physical).unwrap();
    assert_eq!(
        res.to_rows(),
        vec![vec![Value::Int64(1), Value::text("hi")]]
    );

    // Join logical plan is type-checked, displayable, and cleanly returns Unsupported at physical planning.
    let join = LogicalPlan::join(JoinKind::Inner, lp.clone(), lp, vec![(0, 0)], None).unwrap();
    assert!(matches!(
        plan_logical(&ro, &join),
        Err(Error::Unsupported { .. })
    ));
}

#[test]
fn column_primary_50_percent_lookup_vs_facet_fetch() {
    let vfs = Arc::new(SimVfs::new(5));
    let cfg = EngineConfig {
        row_storage: RowStorage::Column,
        ..Default::default()
    };
    let engine = Engine::create(vfs, cfg).unwrap();
    let (t, _) = engine
        .create_table(TableDefInput {
            name: "tc".to_owned(),
            columns: vec![
                col_def("id", DataType::Int64, false),
                col_def("a", DataType::Int64, false),
                col_def("b", DataType::Int64, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (idx_a, _) = engine.create_index("tc_a", t, ColumnId::new(1)).unwrap();
    let (idx_b, _) = engine.create_index("tc_b", t, ColumnId::new(2)).unwrap();

    let mut tx = engine.begin();
    for id in 0..1_000_i64 {
        // `a = 0` for 500 rows (50 %), `a = 1` for 250 rows (25 %), `a = 2` for 250 rows (25 %).
        let a = if id < 500 {
            0
        } else if id < 750 {
            1
        } else {
            2
        };
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(a),
                Value::Int64(id % 5),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let ts = engine.visible_ts();
    assert!(engine.wait_for_index(idx_a, ts, std::time::Duration::from_secs(30)));
    assert!(engine.wait_for_index(idx_b, ts, std::time::Duration::from_secs(30)));

    let ro = engine.begin_read_only();

    // 50 % query lookup on column-primary chooses BitmapScan (closes P2 row 59).
    let q50 = Query::table("tc")
        .filter(col("a").eq(lit(0)))
        .select(["id", "a"]);
    let p50 = explain(&ro, &q50).unwrap();
    assert!(
        matches!(p50.scan, Scan::Bitmap { .. }),
        "50 % column lookup should choose BitmapScan, got:\n{p50}"
    );

    // 50 % facet query with a residual filter chooses Scan; 25 % chooses Fetch.
    let f50 = FacetQuery::table("tc")
        .filter(col("a").eq(lit(0)).and(col("id").ge(lit(0))))
        .count("b");
    let (_, path50) = facets(&ro, &f50).unwrap();
    assert_eq!(
        path50,
        FacetPath::Scan,
        "50 % column facet fetch should choose Scan: {}",
        explain_facets(&ro, &f50).unwrap()
    );

    let f25 = FacetQuery::table("tc")
        .filter(col("a").eq(lit(1)).and(col("id").ge(lit(0))))
        .count("b");
    let (_, path25) = facets(&ro, &f25).unwrap();
    assert_eq!(
        path25,
        FacetPath::Fetch,
        "25 % column facet fetch should choose Fetch: {}",
        explain_facets(&ro, &f25).unwrap()
    );
}

#[test]
fn randomized_three_valued_rewrites_match_model() {
    use rand::Rng;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use rizzdb_query::{CmpOp, Expr};

    rizzdb_model::seed::for_each_seed(4, |seed| {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);

        let vfs = Arc::new(SimVfs::new(seed));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
        let (t, _) = engine.create_table(items_def()).unwrap();

        let mut tx = engine.begin();
        for id in 0..40_i64 {
            let a = if rng.random_bool(0.25) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(-3..=4))
            };
            let b = if rng.random_bool(0.25) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(-3..=4))
            };
            let val = if rng.random_bool(0.25) {
                Value::Null
            } else {
                Value::float(f64::from(rng.random_range(-5..=5)) * 0.5)
            };
            let tag = if rng.random_bool(0.25) {
                Value::Null
            } else {
                Value::text(["a", "b", "c"][rng.random_range(0..3)])
            };
            tx.insert(t, Row::new(vec![Value::Int64(id), a, b, val, tag]))
                .unwrap();
        }
        tx.commit().unwrap();

        fn gen_expr(rng: &mut ChaCha8Rng, depth: usize) -> Expr {
            let ops = [
                CmpOp::Eq,
                CmpOp::Ne,
                CmpOp::Lt,
                CmpOp::Le,
                CmpOp::Gt,
                CmpOp::Ge,
            ];
            if depth == 0 || rng.random_bool(0.45) {
                let col_name = ["id", "a", "b"][rng.random_range(0..3)];
                match rng.random_range(0..6) {
                    0 => {
                        let op = ops[rng.random_range(0..ops.len())];
                        let v = Value::Int64(rng.random_range(-3..=4));
                        Expr::Cmp(op, Box::new(col(col_name)), Box::new(lit(v)))
                    }
                    1 => {
                        // Flipped literal-column comparison.
                        let op = ops[rng.random_range(0..ops.len())];
                        let v = Value::Int64(rng.random_range(-3..=4));
                        Expr::Cmp(op, Box::new(lit(v)), Box::new(col(col_name)))
                    }
                    2 => col(col_name).is_null(),
                    3 => {
                        let op = ops[rng.random_range(0..ops.len())];
                        let x = Value::Int64(rng.random_range(-2..=2));
                        let y = Value::Int64(rng.random_range(-2..=2));
                        Expr::Cmp(op, Box::new(lit(x)), Box::new(lit(y)))
                    }
                    4 => {
                        let op = ops[rng.random_range(0..ops.len())];
                        Expr::Cmp(op, Box::new(col(col_name)), Box::new(lit(Value::Null)))
                    }
                    _ => lit(Value::Bool(rng.random_bool(0.5))),
                }
            } else {
                match rng.random_range(0..3) {
                    0 => gen_expr(rng, depth - 1).and(gen_expr(rng, depth - 1)),
                    1 => gen_expr(rng, depth - 1).or(gen_expr(rng, depth - 1)),
                    _ => !gen_expr(rng, depth - 1),
                }
            }
        }

        let ro = engine.begin_read_only();
        let def = ro.table_def(t).unwrap();
        let snapshot_rows = ro.scan(t).unwrap();

        for i in 0..200 {
            let filter = gen_expr(&mut rng, 3);
            let mut q = match i % 3 {
                0 => Query::table("items")
                    .filter(filter)
                    .select(["id", "a"])
                    .order_by("id", Order::Asc),
                1 => Query::table("items")
                    .filter(filter)
                    .agg(count_star())
                    .agg(sum("b")),
                _ => Query::table("items")
                    .filter(filter)
                    .group_by(["tag"])
                    .agg(count_star())
                    .order_by("tag", Order::Asc),
            };
            if rng.random_bool(0.3) {
                q = q.limit(rng.random_range(0..5));
            }
            let got = execute(&ro, &q).unwrap();
            let bound = q.bind(&def).unwrap();
            let expected = rizzdb_model::query::evaluate(&bound, snapshot_rows.clone()).unwrap();
            rizzdb_model::query::matches(&expected, &got).unwrap_or_else(|e| {
                panic!("RIZZDB_SEED={seed} case {i} mismatch for {q:?}: {e}");
            });
        }
    });
}
