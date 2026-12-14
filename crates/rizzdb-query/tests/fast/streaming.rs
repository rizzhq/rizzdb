//! Streaming-batch counting tests: the executor consumes a streamed scan batch by batch. A
//! synthetic reader generates the batches and counts, at every pull, how many batches the
//! consumer still holds: every row of every batch shares one `Arc<str>` sentinel in a text
//! column, so its strong count is the number of rows alive. An aggregate over 100 000 rows
//! holds no earlier batch when it pulls the next (at most one batch at a time); a `LIMIT 10`
//! without `ORDER BY` stops pulling once it has 10 rows. The text column's values are clones
//! of the sentinel (`Value::Text` shares its `Arc`).

#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::sync::Arc;

use rizzdb_core::{
    Batch, Column, ColumnDef, ColumnId, ColumnVec, DataType, Error, IndexDef, KeyRange, Result,
    Row, RowId, TableDef, TableId, Value, ValueRange,
};
use rizzdb_query::{AccessPath, Query, col, count, count_star, lit, sum};
use rizzdb_query::{Batches, Reader, execute_traced};

struct Synthetic {
    def: TableDef,
    rows: usize,
    batch: usize,
    sentinel: Arc<str>,
    /// Batches generated.
    pulled: Cell<usize>,
    /// The most sentinel references alive (beyond the reader's own) at a pull.
    held_at_pull: Cell<usize>,
}

impl Synthetic {
    fn new(rows: usize, batch: usize) -> Self {
        let c = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: true,
        };
        Self {
            def: TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![
                    c("cat", DataType::Int64),
                    c("name", DataType::Text),
                    c("v", DataType::Int64),
                ],
                primary_key: vec![ColumnId::ZERO],
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            },
            rows,
            batch,
            sentinel: Arc::from("sentinel"),
            pulled: Cell::new(0),
            held_at_pull: Cell::new(0),
        }
    }

    /// Rows `from..to` passing `filter`: `cat = i % 10`, `name` the sentinel, `v = i`.
    fn batch_of(
        &self,
        from: usize,
        to: usize,
        columns: &[ColumnId],
        filter: &[ValueRange],
    ) -> Batch {
        let value = |c: usize, i: usize| match c {
            0 => Value::Int64(i64::try_from(i % 10).unwrap()),
            1 => Value::Text(self.sentinel.clone()),
            _ => Value::Int64(i64::try_from(i).unwrap()),
        };
        let rows: Vec<usize> = (from..to)
            .filter(|i| {
                filter
                    .iter()
                    .all(|f| f.matches(&value(f.column.index(), *i)))
            })
            .collect();
        let n = rows.len();
        let ints = |f: &dyn Fn(usize) -> i64| {
            Column::new(
                ColumnVec::Int64(rows.iter().map(|i| f(*i)).collect()),
                vec![true; n],
            )
        };
        Batch {
            row_ids: rows.iter().map(|i| RowId::new(*i as u64)).collect(),
            columns: columns
                .iter()
                .map(|c| match c.index() {
                    0 => ints(&|i| i64::try_from(i % 10).unwrap()),
                    1 => Column::new(
                        ColumnVec::Text(vec![self.sentinel.clone(); n]),
                        vec![true; n],
                    ),
                    _ => ints(&|i| i64::try_from(i).unwrap()),
                })
                .collect(),
        }
    }

    fn stream<'r>(&'r self, columns: Vec<ColumnId>, filter: &'r [ValueRange]) -> Batches<'r> {
        let mut next = 0;
        Box::new(std::iter::from_fn(move || {
            if next >= self.rows {
                return None;
            }
            let held = Arc::strong_count(&self.sentinel) - 1;
            self.held_at_pull.set(self.held_at_pull.get().max(held));
            self.pulled.set(self.pulled.get() + 1);
            let to = (next + self.batch).min(self.rows);
            let b = self.batch_of(next, to, &columns, filter);
            next = to;
            Some(Ok(b))
        }))
    }
}

fn unsupported<T>() -> Result<T> {
    Err(Error::Unsupported {
        message: "not a path of the synthetic reader".to_owned(),
    })
}

impl Reader for Synthetic {
    fn table_id(&self, _name: &str) -> Result<TableId> {
        Ok(TableId::ZERO)
    }
    fn table_def(&self, _t: TableId) -> Result<std::sync::Arc<TableDef>> {
        Ok(std::sync::Arc::new(self.def.clone()))
    }
    fn indexes_of(&self, _t: TableId) -> Vec<IndexDef> {
        Vec::new()
    }
    fn scan(&self, _t: TableId) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn get_by_pk(&self, _t: TableId, _key: &[Value]) -> Result<Option<(RowId, Row)>> {
        unsupported()
    }
    fn scan_range(&self, _t: TableId, _range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn table_columns<'r>(
        &'r self,
        _t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec(), filter))
    }
    fn rows<'r>(&'r self, _t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec(), &[]))
    }
}

#[test]
fn an_aggregate_over_100_000_rows_holds_one_batch_at_a_time() {
    for path in [AccessPath::TableColumns, AccessPath::Row] {
        let r = Synthetic::new(100_000, 1_000);
        let q = Query::table("t")
            .group_by(["cat"])
            .agg(count_star())
            .agg(count("name"))
            .agg(sum("v"))
            .force_access_path(path);
        let (result, trace) = execute_traced(&r, &q).unwrap();
        assert_eq!(r.pulled.get(), 100, "{path:?}");
        assert_eq!(trace.batches, 100);
        assert_eq!(
            r.held_at_pull.get(),
            0,
            "{path:?}: no earlier batch is alive when the next one is pulled"
        );
        let rows = result.to_rows();
        assert_eq!(rows.len(), 10);
        for (g, row) in rows.iter().enumerate() {
            let g = i64::try_from(g).unwrap();
            // cat g: v = g, g + 10, …; 10 000 rows.
            let total: i64 = (0..10_000).map(|k| g + 10 * k).sum();
            assert_eq!(
                row,
                &vec![
                    Value::Int64(g),
                    Value::Int64(10_000),
                    Value::Int64(10_000),
                    Value::Int64(total)
                ]
            );
        }
    }
}

#[test]
fn a_limit_without_order_by_stops_pulling() {
    // v ≥ 995 selects 5 rows of the first batch and every row of the second: LIMIT 10 needs two
    // batches of the 100.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["v"])
        .filter(col("v").ge(lit(995)))
        .limit(10)
        .force_access_path(AccessPath::TableColumns);
    let (result, trace) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 2);
    assert_eq!(trace.batches, 2);
    let values: Vec<Value> = result
        .to_rows()
        .into_iter()
        .map(|mut v| v.remove(0))
        .collect();
    assert_eq!(values, (995..1_005).map(Value::Int64).collect::<Vec<_>>());
    // With ORDER BY everything is read.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["v"])
        .order_by("v", rizzdb_query::Order::Desc)
        .limit(10)
        .force_access_path(AccessPath::TableColumns);
    let (result, _) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 100);
    assert_eq!(result.to_rows()[0], vec![Value::Int64(99_999)]);
}

/// `GROUP_KEY_VALUES` counts the `Vec<Value>` group keys built. A typed `Int64` key builds one
/// key per group (not per batch), and every row goes through the typed kernel.
#[test]
fn group_key_values_counts_one_key_per_group() {
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .group_by(["cat"])
        .agg(sum("v"))
        .force_access_path(AccessPath::TableColumns);
    let before = rizzdb_query::group_key_values();
    let rows = rizzdb_query::kernel_rows();
    let (result, _) = execute_traced(&r, &q).unwrap();
    assert_eq!(result.to_rows().len(), 10);
    assert_eq!(rizzdb_query::group_key_values() - before, 10);
    assert_eq!(rizzdb_query::kernel_rows() - rows, 100_000);
}

#[test]
fn top_k_and_un_ordered_projection_hold_one_batch_at_a_time() {
    // Streaming TopKOp holds at most one input batch at a time over 100 000 rows.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["cat", "v"])
        .order_by("cat", rizzdb_query::Order::Asc)
        .order_by("v", rizzdb_query::Order::Desc)
        .limit(15)
        .force_access_path(AccessPath::TableColumns);
    let (result, trace) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 100);
    assert_eq!(trace.batches, 100);
    assert_eq!(
        r.held_at_pull.get(),
        0,
        "TopKOp must not retain earlier batches"
    );
    let rows = result.to_rows();
    assert_eq!(rows.len(), 15);
    // Category 0 has v = 0, 10, ..., 99_990: top 15 descending are 99_990, 99_980, ..., 99_850.
    for (i, row) in rows.iter().enumerate() {
        let expected_v = 99_990 - 10 * i64::try_from(i).unwrap();
        assert_eq!(row, &vec![Value::Int64(0), Value::Int64(expected_v)]);
    }

    // Non-ordered FilterProjectOp streams batches without concatenating them.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["v"])
        .filter(col("cat").eq(lit(0)))
        .force_access_path(AccessPath::TableColumns);
    let (result, trace) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 100);
    assert_eq!(trace.batches, 100);
    assert_eq!(
        r.held_at_pull.get(),
        0,
        "FilterProjectOp must hold at most one input batch at a time"
    );
    assert_eq!(result.row_count(), 10_000);
}

#[test]
fn typed_min_max_matches_reference_model_across_all_orderable_types() {
    use rizzdb_core::{ColumnDef, DataType, Row, TableDefInput};
    use rizzdb_log::SimVfs;
    use rizzdb_query::{Order, execute, max, min};
    use rizzdb_txn::{Engine, EngineConfig};
    use std::sync::Arc;

    let vfs = Arc::new(SimVfs::new(32));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (t, _) = engine
        .create_table(TableDefInput {
            name: "typed_ext".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c("grp", DataType::Text, true),
                c("i", DataType::Int64, true),
                c(
                    "d",
                    DataType::Decimal {
                        precision: 10,
                        scale: 2,
                    },
                    true,
                ),
                c("dt", DataType::Date, true),
                c("ts", DataType::Timestamp, true),
                c("f", DataType::Float64, true),
                c("b", DataType::Bool, true),
                c("s", DataType::Text, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    let mut tx = engine.begin();
    let rows = vec![
        vec![
            Value::Int64(1),
            Value::text("g1"),
            Value::Int64(-50),
            Value::decimal(-100, 2).unwrap(),
            Value::date_days(100).unwrap(),
            Value::timestamp_micros(500).unwrap(),
            Value::float(-2.5),
            Value::Bool(true),
            Value::text("zebra"),
        ],
        vec![
            Value::Int64(2),
            Value::text("g1"),
            Value::Int64(42),
            Value::decimal(999, 2).unwrap(),
            Value::date_days(50).unwrap(),
            Value::timestamp_micros(1000).unwrap(),
            Value::float(3.25),
            Value::Bool(false),
            Value::text("alpha"),
        ],
        vec![
            Value::Int64(3),
            Value::text("g2"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::Int64(4),
            Value::Null,
            Value::Int64(7),
            Value::decimal(0, 2).unwrap(),
            Value::date_days(200).unwrap(),
            Value::timestamp_micros(0).unwrap(),
            Value::float(0.0),
            Value::Bool(false),
            Value::text("mid"),
        ],
    ];
    for r in rows {
        tx.insert(t, Row::new(r)).unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    let def = ro.table_def(t).unwrap();
    let snapshot = ro.scan(t).unwrap();

    for q in [
        Query::table("typed_ext")
            .group_by(["grp"])
            .agg(min("i"))
            .agg(max("i"))
            .agg(min("d"))
            .agg(max("d"))
            .agg(min("dt"))
            .agg(max("dt"))
            .agg(min("ts"))
            .agg(max("ts"))
            .agg(min("f"))
            .agg(max("f"))
            .agg(min("b"))
            .agg(max("b"))
            .agg(min("s"))
            .agg(max("s"))
            .order_by("grp", Order::Asc),
        Query::table("typed_ext")
            .agg(min("i"))
            .agg(max("f"))
            .agg(min("b"))
            .agg(max("s")),
    ] {
        let got = execute(&ro, &q).unwrap();
        let bound = q.bind(&def).unwrap();
        let expected = rizzdb_model::query::evaluate(&bound, snapshot.clone()).unwrap();
        rizzdb_model::query::matches(&expected, &got).unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn ordered_index_strips_answered_prefix_and_range_residuals() {
    use rizzdb_core::{ColumnDef, DataType, Row, TableDefInput};
    use rizzdb_log::SimVfs;
    use rizzdb_query::{Order, execute, explain};
    use rizzdb_txn::{Engine, EngineConfig};
    use std::sync::Arc;

    let vfs = Arc::new(SimVfs::new(33));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let (t, _) = engine
        .create_table(TableDefInput {
            name: "orders".to_owned(),
            columns: vec![
                c("id", DataType::Int64),
                c("customer", DataType::Int64),
                c("created", DataType::Int64),
                c("amount", DataType::Int64),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let _ = engine
        .create_ordered_index(
            "orders_cust_created",
            t,
            vec![ColumnId::new(1), ColumnId::new(2)],
            false,
        )
        .unwrap();
    assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());
    let mut tx = engine.begin();
    for i in 0..20_i64 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(i),
                Value::Int64(i % 3),
                Value::Int64(100 + i),
                Value::Int64(i * 10),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    // Both `customer = 1` (prefix) and `created >= 105` (range on next col) are stripped!
    let q = Query::table("orders")
        .filter(col("customer").eq(lit(1)).and(col("created").ge(lit(105))))
        .select(["id", "created"])
        .order_by("created", Order::Desc)
        .limit(5);
    let plan = explain(&ro, &q).unwrap();
    assert!(
        plan.residual.is_none(),
        "expected stripped residual, got:\n{plan}"
    );
    let got = execute(&ro, &q).unwrap().to_rows();
    let expected = execute(&ro, &q.force_access_path(AccessPath::Row))
        .unwrap()
        .to_rows();
    assert_eq!(got, expected);
}

struct WideGroupReader {
    def: TableDef,
    rows: usize,
    batch: usize,
    /// Modulo for distinct keys (`0` means every row has a distinct key).
    distinct: usize,
    text_len: usize,
    pulled: Cell<usize>,
}

impl WideGroupReader {
    fn new(rows: usize, batch: usize, distinct: usize, text_len: usize) -> Self {
        let c = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: false,
        };
        Self {
            def: TableDef {
                id: TableId::ZERO,
                name: "w".to_owned(),
                columns: vec![
                    c("k", DataType::Int64),
                    c("t", DataType::Text),
                    c("v1", DataType::Int64),
                    c("v2", DataType::Int64),
                    c("v3", DataType::Int64),
                ],
                primary_key: vec![ColumnId::ZERO],
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            },
            rows,
            batch,
            distinct,
            text_len,
            pulled: Cell::new(0),
        }
    }

    fn stream<'r>(&'r self, columns: Vec<ColumnId>) -> Batches<'r> {
        let mut next = 0;
        Box::new(std::iter::from_fn(move || {
            if next >= self.rows {
                return None;
            }
            self.pulled.set(self.pulled.get() + 1);
            let to = (next + self.batch).min(self.rows);
            let n = to - next;
            let batch = Batch {
                row_ids: (next..to).map(|i| RowId::new(i as u64)).collect(),
                columns: columns
                    .iter()
                    .map(|c| match c.index() {
                        // Wide stride (1_000_000) forces SparseGroups beyond MAX_SPAN = 65_536.
                        0 => Column::new(
                            ColumnVec::Int64(
                                (next..to)
                                    .map(|i| {
                                        let g = if self.distinct == 0 {
                                            i
                                        } else {
                                            i % self.distinct
                                        };
                                        i64::try_from(g).unwrap() * 1_000_000
                                    })
                                    .collect(),
                            ),
                            vec![true; n],
                        ),
                        1 => Column::new(
                            ColumnVec::Text(
                                (next..to)
                                    .map(|i| {
                                        let g = if self.distinct == 0 {
                                            i
                                        } else {
                                            i % self.distinct
                                        };
                                        let mut s = format!("k{g:08}_");
                                        if self.text_len > s.len() {
                                            s.extend(std::iter::repeat_n(
                                                'x',
                                                self.text_len - s.len(),
                                            ));
                                        }
                                        Arc::<str>::from(s)
                                    })
                                    .collect(),
                            ),
                            vec![true; n],
                        ),
                        _ => Column::new(
                            ColumnVec::Int64((next..to).map(|i| (i % 100) as i64).collect()),
                            vec![true; n],
                        ),
                    })
                    .collect(),
            };
            next = to;
            Some(Ok(batch))
        }))
    }
}

impl Reader for WideGroupReader {
    fn table_id(&self, _name: &str) -> Result<TableId> {
        Ok(TableId::ZERO)
    }
    fn table_def(&self, _t: TableId) -> Result<std::sync::Arc<TableDef>> {
        Ok(std::sync::Arc::new(self.def.clone()))
    }
    fn indexes_of(&self, _t: TableId) -> Vec<IndexDef> {
        Vec::new()
    }
    fn scan(&self, _t: TableId) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn get_by_pk(&self, _t: TableId, _key: &[Value]) -> Result<Option<(RowId, Row)>> {
        unsupported()
    }
    fn scan_range(&self, _t: TableId, _range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn table_columns<'r>(
        &'r self,
        _t: TableId,
        columns: &'r [ColumnId],
        _filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec()))
    }
    fn rows<'r>(&'r self, _t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec()))
    }
}

/// Wide-span `Int64` `GROUP BY` (`SparseGroups::Zero`, `One`, `Two`, and `Many`) must charge
/// `QueryMemoryPool` incrementally during `fold` so an over-budget query aborts mid-scan rather
/// than scanning the entire table first.
#[test]
fn sparse_int64_group_by_enforces_memory_budget_mid_scan() {
    use rizzdb_query::{QueryMemoryPool, execute};

    let pool = QueryMemoryPool::new(128 * 1024);
    let queries = [
        ("Zero", Query::table("w").group_by(["k"]).agg(count_star())),
        (
            "One",
            Query::table("w")
                .group_by(["k"])
                .agg(count_star())
                .agg(sum("v1")),
        ),
        (
            "Two",
            Query::table("w")
                .group_by(["k"])
                .agg(sum("v1"))
                .agg(sum("v2")),
        ),
        (
            "Many",
            Query::table("w")
                .group_by(["k"])
                .agg(sum("v1"))
                .agg(sum("v2"))
                .agg(sum("v3")),
        ),
    ];

    for (variant, q) in &queries {
        // 50,000 distinct wide-span keys across 50 batches of 1,000 rows.
        // Total allowance is 256 KiB (free) + 128 KiB (pool) = 384 KiB (~2,450 groups), so the
        // query must fail within the first few batches instead of pulling all 50.
        let r = WideGroupReader::new(50_000, 1_000, 0, 0);
        let err = pool
            .run(|| execute(&r, q))
            .expect_err("over-budget wide-span GROUP BY must fail");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "{variant}: expected MemoryBudgetExceeded, got {err:?}"
        );
        assert!(
            r.pulled.get() <= 5,
            "{variant}: expected early mid-scan abort (<= 5 batches), pulled {}",
            r.pulled.get()
        );
        assert_eq!(pool.used(), 0, "{variant}: pool must release on error");
    }

    // Under-budget wide-span GROUP BY (500 distinct keys across 5,000 rows) must succeed with
    // exact results across all four SparseGroups variants.
    for (variant, q) in &queries {
        let r = WideGroupReader::new(5_000, 1_000, 500, 0);
        let rs = pool
            .run(|| execute(&r, q))
            .unwrap_or_else(|e| panic!("{variant}: under-budget query failed: {e:?}"));
        assert_eq!(rs.row_count(), 500, "{variant}");
        assert_eq!(r.pulled.get(), 5, "{variant}");
        assert_eq!(pool.used(), 0, "{variant}");
    }
}

/// Long `Text` group keys must charge their string payload bytes to `QueryMemoryPool` in
/// `Aggregator::new_group`, aborting early mid-scan when over budget.
#[test]
fn long_text_group_by_enforces_memory_budget_mid_scan() {
    use rizzdb_query::{QueryMemoryPool, execute};

    // 2,000 distinct 4 KiB strings across 200 batches of 10 rows = 8 MiB of key payloads.
    // Without payload charging, 2,000 * 160 B = 320 KiB < 384 KiB would pass the 128 KiB pool.
    let pool = QueryMemoryPool::new(128 * 1024);
    let r = WideGroupReader::new(2_000, 10, 0, 4_096);
    let q = Query::table("w").group_by(["t"]).agg(count_star());
    let err = pool
        .run(|| execute(&r, &q))
        .expect_err("long-Text GROUP BY must exceed 128 KiB pool");
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert!(
        r.pulled.get() <= 20,
        "expected early mid-scan abort (<= 20 batches), pulled {}",
        r.pulled.get()
    );
    assert_eq!(pool.used(), 0);
}
