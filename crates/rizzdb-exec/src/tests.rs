//! The engine's entry over a real engine: plans, access paths and results.

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_sql::ir::EmptyCatalog;
use rizzdb_txn::{Engine, EngineConfig, Txn};

use super::*;

struct Cat<'a>(&'a Txn<'a>);

impl rizzdb_sql::CatalogLookup for Cat<'_> {
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
        let key = match &name.schema {
            Some(s) => rizzdb_core::ObjectName::new(s, &name.name),
            None => rizzdb_core::ObjectName::in_public(&name.name),
        };
        self.0.table(&key)
    }
    fn table_def(&self, table: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        self.0.table_def(table)
    }
}

/// An engine with `t(k INT64 PRIMARY KEY, v TEXT, n INT64 NULL)` holding `k` in `0..10`,
/// `v = "v{k % 3}"` and `n = k`, `NULL` for even `k`.
fn engine() -> Engine {
    let e = Engine::create(
        Arc::new(rizzdb_log::SimVfs::new(7)),
        EngineConfig::default(),
    )
    .unwrap();
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![
                col("k", DataType::Int64, false),
                col("v", DataType::Text, false),
                col("n", DataType::Int64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut txn = e.begin();
    for k in 0..10 {
        let n = if k % 2 == 0 {
            Value::Null
        } else {
            Value::Int64(k)
        };
        txn.insert(
            t,
            Row::new(vec![
                Value::Int64(k),
                Value::text(&format!("v{}", k % 3)),
                n,
            ]),
        )
        .unwrap();
    }
    txn.commit().unwrap();
    e
}

fn run(e: &Engine, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
    let txn = e.begin_read_only();
    let hints: Vec<Option<DataType>> = params.iter().map(|_| None).collect();
    let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql)?, &Cat(&txn), &hints)?;
    let p = prepare(&bound)?.expect("covered");
    let ctx = QueryCtx::new(usize::MAX, 0);
    Ok(p.execute_all(params, &ctx, &txn)?.to_rows())
}

fn ints(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Int64(x) => x,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_row_of_constants_and_parameters() {
    let e = engine();
    let rows = run(&e, "SELECT 1, 'a', NULL, $1 + 1", &[Value::Int32(7)]).unwrap();
    assert_eq!(
        rows,
        vec![vec![
            Value::Int32(1),
            Value::text("a"),
            Value::Null,
            Value::Int32(8)
        ]]
    );
    assert!(run(&e, "SELECT 1 WHERE false", &[]).unwrap().is_empty());
}

#[test]
fn filter_sort_distinct_limit_and_offset() {
    let e = engine();
    let rows = run(&e, "SELECT k FROM t WHERE n IS NULL ORDER BY k DESC", &[]).unwrap();
    assert_eq!(ints(&rows), vec![8, 6, 4, 2, 0]);
    let rows = run(&e, "SELECT DISTINCT v FROM t ORDER BY v", &[]).unwrap();
    assert_eq!(rows.len(), 3);
    let rows = run(
        &e,
        "SELECT k FROM t ORDER BY k LIMIT 3 OFFSET $1",
        &[Value::Int64(2)],
    );
    assert_eq!(ints(&rows.unwrap()), vec![2, 3, 4]);
    let rows = run(&e, "SELECT k FROM t ORDER BY n NULLS FIRST, k LIMIT 2", &[]).unwrap();
    assert_eq!(ints(&rows), vec![0, 2]);
    assert!(run(&e, "SELECT k FROM t LIMIT -1", &[]).is_err());
}

#[test]
fn primary_key_points_and_ranges() {
    let e = engine();
    assert_eq!(
        ints(&run(&e, "SELECT k FROM t WHERE k = 4", &[]).unwrap()),
        vec![4]
    );
    let rows = run(&e, "SELECT k, v FROM t WHERE k = $1", &[Value::Int64(5)]).unwrap();
    assert_eq!(rows, vec![vec![Value::Int64(5), Value::text("v2")]]);
    assert!(
        run(&e, "SELECT k FROM t WHERE k = NULL", &[])
            .unwrap()
            .is_empty()
    );
    let rows = run(&e, "SELECT k FROM t WHERE k >= 3 AND k < 6 ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&rows), vec![3, 4, 5]);
    let rows = run(&e, "SELECT k FROM t WHERE 7 < k ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&rows), vec![8, 9]);
}

#[test]
fn uncovered_shapes_prepare_to_none() {
    let e = engine();
    let txn = e.begin_read_only();
    let bind =
        |sql: &str| rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &Cat(&txn), &[]).unwrap();
    assert!(
        prepare(&bind(
            "SELECT COUNT(*) FROM t a GROUP BY (SELECT b.n FROM t b WHERE b.k = a.k)"
        ))
        .unwrap()
        .is_none()
    );
    let begin = rizzdb_sql::bind(&rizzdb_sql::parse("BEGIN").unwrap(), &EmptyCatalog, &[]);
    assert!(prepare(&begin.unwrap()).unwrap().is_none());
}

#[test]
fn statements_the_planner_rejects_raise_their_errors_when_prepared() {
    let e = engine();
    let txn = e.begin_read_only();
    let unlowered = "unexpected unlowered aggregate in typed expression";
    let ungrouped = "column \"v\" must appear in GROUP BY";
    for (sql, message) in [
        ("SELECT v FROM t WHERE COUNT(*) > 1", unlowered),
        (
            "SELECT v FROM t WHERE STRING_AGG(v, ',') = 'a'",
            "aggregate function STRING_AGG is not allowed in this clause",
        ),
        ("SELECT SUM(COUNT(*)) FROM t", unlowered),
        ("SELECT SUM(COUNT(n)) FROM t", unlowered),
        ("SELECT v, COUNT(*) FROM t GROUP BY k", ungrouped),
        ("SELECT v FROM t ORDER BY SUM(n) DESC", ungrouped),
        (
            "SELECT a.k, BM25() FROM t a JOIN t b ON a.k = b.k WHERE FTS_MATCH('x')",
            "fts_match / MATCH ... AGAINST / bm25 are currently supported on single-table queries",
        ),
    ] {
        let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &Cat(&txn), &[]).unwrap();
        match prepare(&bound) {
            Err(Error::InvalidQuery { message: m, .. }) => assert_eq!(m, message, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn early_stop_and_memory_limit() {
    let e = engine();
    let txn = e.begin_read_only();
    let bound = rizzdb_sql::bind(
        &rizzdb_sql::parse("SELECT k, v FROM t ORDER BY v").unwrap(),
        &Cat(&txn),
        &[],
    )
    .unwrap();
    let p = prepare(&bound).unwrap().unwrap();
    let ctx = QueryCtx::new(64, 0);
    assert!(matches!(
        p.execute_all(&[], &ctx, &txn),
        Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(ctx.used(), 0);
    let ctx = QueryCtx::new(usize::MAX, 0);
    ctx.cancel();
    assert!(p.execute_all(&[], &ctx, &txn).is_err());
}

/// The read each statement took, by storage method.
struct Spy<'a> {
    txn: &'a Txn<'a>,
    reads: std::cell::RefCell<Vec<String>>,
}

impl Storage for Spy<'_> {
    fn table_def(&self, t: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        Storage::table_def(self.txn, t)
    }
    fn indexes_of(&self, t: TableId) -> Vec<rizzdb_core::IndexDef> {
        Storage::indexes_of(self.txn, t)
    }
    fn index_readable(&self, i: rizzdb_core::IndexId) -> bool {
        Storage::index_readable(self.txn, i)
    }
    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        Storage::table_rows_estimate(self.txn, t)
    }
    fn index_range_estimate(
        &self,
        i: rizzdb_core::IndexId,
        r: &rizzdb_core::KeyRange,
    ) -> Option<u64> {
        Storage::index_range_estimate(self.txn, i, r)
    }
    fn plan_catalog_version(&self) -> Option<rizzdb_core::CatalogVersion> {
        Storage::plan_catalog_version(self.txn)
    }
    fn bitmap_estimate(&self, s: &storage::BitmapScan) -> Option<storage::Estimate> {
        Storage::bitmap_estimate(self.txn, s)
    }
    fn bitmap_scan(
        &self,
        s: &storage::BitmapScan,
        columns: &[ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.reads
            .borrow_mut()
            .push(format!("bitmap {}", s.conds.len()));
        Storage::bitmap_scan(self.txn, s, columns)
    }
    fn scan<'b>(
        &'b self,
        t: TableId,
        columns: &'b [ColumnId],
        filters: &storage::ScanFilters,
    ) -> Result<storage::Batches<'b>> {
        let mut read = match filters.ranges.len() {
            0 => "scan".to_owned(),
            n => format!("scan {n} ranges"),
        };
        if !filters.text.is_empty() {
            read.push_str(&format!(" {} like", filters.text.len()));
        }
        if !filters.json.is_empty() {
            read.push_str(&format!(" {} json", filters.json.len()));
        }
        if !filters.projs.is_empty() {
            read.push_str(&format!(" {} paths", filters.projs.len()));
        }
        self.reads.borrow_mut().push(read);
        Storage::scan(self.txn, t, columns, filters)
    }
    fn scan_filters_rows(&self, t: TableId) -> bool {
        Storage::scan_filters_rows(self.txn, t)
    }
    fn pk_points(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.reads
            .borrow_mut()
            .push(format!("points {}", keys.len()));
        Storage::pk_points(self.txn, t, keys, columns)
    }
    fn index_ranges<'b>(
        &'b self,
        i: rizzdb_core::IndexId,
        ranges: &[rizzdb_core::KeyRange],
        keep: &storage::IndexKeep,
        columns: &'b [ColumnId],
    ) -> Result<storage::Batches<'b>> {
        self.reads
            .borrow_mut()
            .push(format!("index {} {keep:?}", ranges.len()));
        Storage::index_ranges(self.txn, i, ranges, keep, columns)
    }
    fn rows_by_id(
        &self,
        t: TableId,
        ids: &[rizzdb_core::RowId],
        columns: &[ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.reads.borrow_mut().push(format!("rows {}", ids.len()));
        Storage::rows_by_id(self.txn, t, ids, columns)
    }
    fn ordered_filter_limit(
        &self,
        t: TableId,
        index: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        cut: &crate::storage::Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Option<rizzdb_core::Batch>> {
        let what = format!("index {index:?}");
        let pre = match cut.prefilter {
            Some(rizzdb_txn::Prefilter::Rows(c)) => format!(" of {} rows", c.len()),
            Some(rizzdb_txn::Prefilter::Bitmap(_)) => " of bitmap".to_owned(),
            None => String::new(),
        };
        self.reads
            .borrow_mut()
            .push(format!("{what} cut {} {:?}{pre}", cut.n, cut.tie));
        Storage::ordered_filter_limit(
            self.txn,
            t,
            index,
            range,
            cut,
            predicate_columns,
            columns,
            predicate,
        )
    }
    fn reads_extremes(&self, t: TableId) -> bool {
        Storage::reads_extremes(self.txn, t)
    }
    fn index_extreme(
        &self,
        i: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.reads
            .borrow_mut()
            .push(format!("index {i:?} end {reverse}"));
        Storage::index_extreme(self.txn, i, range, reverse)
    }
    fn index_range_count(
        &self,
        i: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
    ) -> Result<u64> {
        self.reads.borrow_mut().push(format!("count index {i:?}"));
        Storage::index_range_count(self.txn, i, range)
    }
    fn json_bitmap(
        &self,
        i: rizzdb_core::IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        self.reads
            .borrow_mut()
            .push(format!("json {}", preds.len()));
        Storage::json_bitmap(self.txn, i, preds)
    }
    fn bitmap_rows(
        &self,
        s: &crate::storage::BitmapScan,
    ) -> Result<Option<rizzdb_txn::Candidates>> {
        self.reads.borrow_mut().push("bitmap rows".to_owned());
        Storage::bitmap_rows(self.txn, s)
    }
    fn fts_matched(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
    ) -> Result<rizzdb_txn::Candidates> {
        self.reads.borrow_mut().push(format!("matched {query:?}"));
        Storage::fts_matched(self.txn, index, query, within)
    }
    fn fts_ranked(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
        ties: bool,
    ) -> Result<Vec<(rizzdb_core::RowId, f32)>> {
        self.reads
            .borrow_mut()
            .push(format!("ranked {query:?} {limit} ties={ties}"));
        Storage::fts_ranked(self.txn, index, query, within, limit, ties)
    }
    fn create_spill_file(&self) -> Option<rizzdb_txn::SpillFile> {
        Storage::create_spill_file(self.txn)
    }
}

/// `engine()` with 5000 more rows (`k` from 10, `n` `NULL`), so an index read pays, and an
/// ordered index on `n` (descending when `desc`).
fn indexed(desc: bool) -> Engine {
    let e = engine();
    let t = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let mut txn = e.begin();
    for k in 10..5010 {
        txn.insert(
            t,
            Row::new(vec![Value::Int64(k), Value::text("w"), Value::Null]),
        )
        .unwrap();
    }
    txn.commit().unwrap();
    let (i, _) = e
        .create_ordered_index_with_desc("t_n", t, vec![ColumnId::new(2)], vec![desc], false)
        .unwrap();
    e.wait_index_ready(i, std::time::Duration::from_secs(10))
        .unwrap();
    e
}

fn spy(e: &Engine, sql: &str, params: &[Value]) -> (Vec<Vec<Value>>, Vec<String>) {
    let txn = e.begin_read_only();
    let hints: Vec<Option<DataType>> = params.iter().map(|_| None).collect();
    let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &Cat(&txn), &hints).unwrap();
    let p = prepare(&bound).unwrap().expect("covered");
    let ctx = QueryCtx::new(usize::MAX, 0);
    let s = Spy {
        txn: &txn,
        reads: std::cell::RefCell::default(),
    };
    let rows = p.execute_all(params, &ctx, &s).unwrap().to_rows();
    (rows, s.reads.into_inner())
}

#[test]
fn parameter_comparisons_go_into_the_scan_as_ranges() {
    let e = engine();
    let sql = "SELECT k FROM t WHERE n >= $1 ORDER BY k";
    let (rows, reads) = spy(&e, sql, &[Value::Int64(5)]);
    assert_eq!(ints(&rows), [5, 7, 9]);
    assert_eq!(reads, ["scan 1 ranges"]);
    // A NULL value admits no row, and no range.
    let (rows, reads) = spy(&e, sql, &[Value::Null]);
    assert!(rows.is_empty());
    assert_eq!(reads, ["scan"]);
    // With a literal range of the same column, both apply.
    let sql = "SELECT k FROM t WHERE n >= $1 AND n < 9 ORDER BY k";
    let (rows, reads) = spy(&e, sql, &[Value::Int64(3)]);
    assert_eq!(ints(&rows), [3, 5, 7]);
    assert_eq!(reads, ["scan 2 ranges"]);
    // `<>` keeps no range.
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM t WHERE n <> $1 ORDER BY k",
        &[Value::Int64(3)],
    );
    assert_eq!(ints(&rows), [1, 5, 7, 9]);
    assert_eq!(reads, ["scan"]);
    // An aggregate over the scan answers from the ranged rows.
    let (rows, _) = spy(
        &e,
        "SELECT count(*) FROM t WHERE n > $1",
        &[Value::Int64(4)],
    );
    assert_eq!(ints(&rows), [3]);
}

#[test]
fn ordered_index_ranges_and_sets() {
    for desc in [false, true] {
        let e = indexed(desc);
        let (rows, reads) = spy(&e, "SELECT k FROM t WHERE n >= 5 AND n < 9 ORDER BY k", &[]);
        assert_eq!(ints(&rows), [5, 7], "desc {desc}");
        assert_eq!(reads, ["index 1 All"]);
        let (rows, reads) = spy(&e, "SELECT k FROM t WHERE n = $1", &[Value::Int64(3)]);
        assert_eq!(ints(&rows), [3]);
        assert_eq!(reads, ["index 1 All"]);
        let (rows, reads) = spy(&e, "SELECT k FROM t WHERE n IN (1, 9, 4) ORDER BY k", &[]);
        assert_eq!(ints(&rows), [1, 9]);
        assert_eq!(reads, ["index 3 All"]);
        // A NULL bound matches nothing; a value of another type leaves the filter to decide.
        let (rows, reads) = spy(&e, "SELECT k FROM t WHERE n > $1", &[Value::Null]);
        assert!(rows.is_empty());
        assert!(reads.is_empty(), "{reads:?}");
    }
}

#[test]
fn index_extremes_keep_the_first_rows_of_the_order() {
    for desc in [false, true] {
        let e = indexed(desc);
        let (rows, reads) = spy(
            &e,
            "SELECT k FROM t ORDER BY n DESC NULLS LAST LIMIT 2",
            &[],
        );
        assert_eq!(ints(&rows), [9, 7], "desc {desc}");
        let rule = if desc { "First" } else { "Last" };
        assert_eq!(reads, [format!("index 1 {rule} {{ n: 2, tie: 0..1 }}")]);
        let (rows, reads) = spy(
            &e,
            "SELECT k FROM t WHERE n > 1 ORDER BY n LIMIT 1 OFFSET 1",
            &[],
        );
        assert_eq!(ints(&rows), [5]);
        let rule = if desc { "Last" } else { "First" };
        assert_eq!(reads, [format!("index 1 {rule} {{ n: 2, tie: 0..1 }}")]);
        // NULLS LAST on a nullable column is not the index's order; a residual conjunct may
        // drop kept rows: both read without a keep rule.
        let (rows, reads) = spy(&e, "SELECT k FROM t ORDER BY n ASC NULLS LAST LIMIT 1", &[]);
        assert_eq!(ints(&rows), [1]);
        assert_eq!(reads, ["scan"]);
        let (rows, _) = spy(
            &e,
            "SELECT k FROM t WHERE n > 1 AND k <> 3 ORDER BY n LIMIT 1",
            &[],
        );
        assert_eq!(ints(&rows), [5]);
    }
    let e = indexed(false);
    let (rows, reads) = spy(&e, "SELECT k FROM t ORDER BY k DESC LIMIT 3", &[]);
    assert_eq!(ints(&rows), [5009, 5008, 5007]);
    assert_eq!(reads, ["index 1 Last { n: 3, tie: 0..1 }"]);
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE k IN (2, 4, 40000)", &[]);
    assert_eq!(ints(&rows), [2, 4]);
    assert_eq!(reads, ["points 3"]);
}

#[test]
fn bitmap_conditions_intersect() {
    let e = indexed(false);
    let t = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let (i, ts) = e.create_index("t_v", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_index(i, ts, std::time::Duration::from_secs(10)));
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE v = 'v1' ORDER BY k", &[]);
    assert_eq!(ints(&rows), [1, 4, 7]);
    assert_eq!(reads, ["bitmap 1"]);
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM t WHERE v IN ('v0', 'v2') AND k < 4 ORDER BY k",
        &[],
    );
    assert_eq!(ints(&rows), [0, 2, 3]);
    assert_eq!(reads.len(), 1);
    assert_ne!(reads[0], "scan");
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE v = $1", &[Value::Null]);
    assert!(rows.is_empty());
    assert!(reads.is_empty(), "{reads:?}");
    // Most rows hold `w`: another read is cheaper than the bitmap's.
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE v = 'w' AND k < 12", &[]);
    assert_eq!(ints(&rows).len(), 2);
    assert_ne!(reads, ["bitmap 1"]);
}

#[test]
fn in_sets_with_a_bound_cut_each_range_at_the_limit() {
    let e = Engine::create(
        Arc::new(rizzdb_log::SimVfs::new(7)),
        EngineConfig::default(),
    )
    .unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![col("id"), col("cat"), col("price")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let row = |id: i64| [id, id % 7, (id * 37) % 1000];
    let mut txn = e.begin();
    for id in 0..3000 {
        txn.insert(t, Row::new(row(id).map(Value::Int64).to_vec()))
            .unwrap();
    }
    txn.commit().unwrap();
    let cols = vec![ColumnId::new(1), ColumnId::new(2)];
    let (i, _) = e
        .create_ordered_index_with_desc("t_cat_price", t, cols, vec![false, false], false)
        .unwrap();
    e.wait_index_ready(i, std::time::Duration::from_secs(10))
        .unwrap();
    let mut want: Vec<[i64; 3]> = (0..3000)
        .map(row)
        .filter(|r| [1, 3, 5].contains(&r[1]) && r[2] < 500)
        .collect();
    want.sort_by_key(|r| (r[2], r[0]));
    want.truncate(20);
    let (rows, reads) = spy(
        &e,
        "SELECT id, price FROM t WHERE cat IN (1, 3, 5) AND price < 500 \
         ORDER BY price, id LIMIT 20",
        &[],
    );
    let want: Vec<Vec<Value>> = want
        .iter()
        .map(|r| vec![Value::Int64(r[0]), Value::Int64(r[2])])
        .collect();
    assert_eq!(rows, want);
    // Three ranges, one per member, each cut at the limit with its ties on `price`.
    assert_eq!(reads, ["index 3 First { n: 20, tie: 1..2 }"]);
}

#[test]
fn point_gets_answer_a_filter_that_only_pins_the_key() {
    let e = engine();
    let (rows, reads) = spy(&e, "SELECT v, k, v FROM t WHERE k = $1", &[Value::Int64(4)]);
    assert_eq!(
        rows,
        [vec![Value::text("v1"), Value::Int64(4), Value::text("v1")]]
    );
    assert_eq!(reads, ["points 1"]);
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE k IN (7, 2, 7, NULL, 40)", &[]);
    assert_eq!(ints(&rows), [2, 7]);
    // Distinct, without NULL; an absent key reads nothing.
    assert_eq!(reads, ["points 3"]);
    // No key equals NULL; a value of another type is left to the filter.
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE k = $1", &[Value::Null]);
    assert!(rows.is_empty() && reads.is_empty());
    assert_eq!(
        ints(&run(&e, "SELECT k FROM t WHERE k = 3.0", &[]).unwrap()),
        [3]
    );
    // Another conjunct, an expression or a limit take the general plan.
    let (rows, _) = spy(&e, "SELECT k + 1 FROM t WHERE k = 4 AND v = 'v1'", &[]);
    assert_eq!(ints(&rows), [5]);
    let (rows, _) = spy(&e, "SELECT k FROM t WHERE k = 4 LIMIT 0", &[]);
    assert!(rows.is_empty());
}

#[test]
fn full_text_matches_read_their_rows_and_top_ranked_pages_their_page() {
    let e = engine();
    let t = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    e.create_fulltext_index("t_fts", t, vec![ColumnId::new(1)])
        .unwrap();
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE fts_match('v1') ORDER BY k", &[]);
    assert_eq!(ints(&rows), [1, 4, 7]);
    assert_eq!(reads, ["matched \"v1\"", "rows 3"]);
    // Equal texts score equal: every row tied with the page's last is read, `k` breaks ties.
    let (rows, reads) = spy(
        &e,
        "SELECT k, bm25() > 0 FROM t WHERE fts_match($1) ORDER BY bm25() DESC, k LIMIT 2",
        &[Value::text("v2")],
    );
    assert_eq!(ints(&rows), [2, 5]);
    assert!(rows.iter().all(|r| r[1] == Value::Bool(true)));
    assert_eq!(reads, ["ranked \"v2\" 2 ties=true", "rows 3"]);
    let (rows, reads) = spy(&e, "SELECT k FROM t WHERE fts_match($1)", &[Value::Null]);
    assert!(rows.is_empty());
    assert!(reads.is_empty(), "{reads:?}");
    // Without a match in `WHERE`, the other access path reads and each row is scored.
    let (rows, _) = spy(
        &e,
        "SELECT k, bm25('v0') > 0, fts_match('v0') FROM t WHERE k < 4 ORDER BY k",
        &[],
    );
    let flags: Vec<(Value, Value)> = rows
        .into_iter()
        .map(|r| (r[1].clone(), r[2].clone()))
        .collect();
    let b = Value::Bool;
    assert_eq!(
        flags,
        [
            (b(true), b(true)),
            (b(false), b(false)),
            (b(false), b(false)),
            (b(true), b(true))
        ]
    );
    let err = run(&e, "SELECT k FROM t WHERE fts_match('nope', 'v0')", &[]).unwrap_err();
    assert!(err.to_string().contains("unknown FULLTEXT index"), "{err}");
    let err = run(&e, "SELECT bm25() FROM t", &[]).unwrap_err();
    assert!(
        err.to_string().contains("bm25() with no arguments"),
        "{err}"
    );
}

#[test]
fn json_path_tests_read_the_rows_a_json_bitmap_gives() {
    let e = engine();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("j"),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "a".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut txn = e.begin();
    for k in 0..2000_i64 {
        let c = if k % 100 == 0 { "red" } else { "blue" };
        let doc = format!(r#"{{"c":"{c}","n":{k}}}"#);
        let a = Value::Json(rizzdb_core::Json::parse(&doc).unwrap());
        txn.insert(t, Row::new(vec![Value::Int64(k), a])).unwrap();
    }
    txn.commit().unwrap();
    // Flushed rows have an estimate to price the reads against.
    e.checkpoint_flushing().unwrap();
    e.create_json_bitmap_index("j_a", t, ColumnId::new(1))
        .unwrap();
    let (rows, reads) = spy(&e, "SELECT k FROM j WHERE a->>'c' = 'red' ORDER BY k", &[]);
    assert_eq!(ints(&rows), (0..2000).step_by(100).collect::<Vec<i64>>());
    assert_eq!(reads, ["json 1", "rows 20"]);
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM j WHERE a->>'c' IN ('red', 'green') AND JSON_INT(a, 'n') < $1 ORDER BY k",
        &[Value::Int64(300)],
    );
    assert_eq!(ints(&rows), [0, 100, 200]);
    assert_eq!(reads, ["json 2", "rows 3"]);
    let (rows, reads) = spy(&e, "SELECT k FROM j WHERE a->>'c' = $1", &[Value::Null]);
    assert!(rows.is_empty());
    assert!(reads.is_empty(), "{reads:?}");
    // Most rows match: the scan is cheaper than fetching them by id. It keeps the rows
    // inside the ranges of the comparisons with a constant or a parameter.
    let (rows, reads) = spy(&e, "SELECT k FROM j WHERE a->>'c' = 'blue'", &[]);
    assert_eq!(rows.len(), 1980);
    assert_eq!(reads, ["json 1", "scan 1 json 1 paths"]);
    let e = engine();
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM t WHERE v = 'v1' AND n > $1 ORDER BY k",
        &[Value::Int64(2)],
    );
    assert_eq!(ints(&rows), [7]);
    assert_eq!(reads, ["scan 2 ranges"]);
}

#[test]
fn json_paths_go_into_the_scan_and_json_bitmap_rows_into_ordered_reads() {
    let e = engine();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("j"),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "a".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
                ColumnDef {
                    name: "g".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut txn = e.begin();
    for k in 0..2000_i64 {
        let c = if k % 100 == 0 { "red" } else { "blue" };
        let doc = format!(r#"{{"c":"{c}","n":{}}}"#, k * 2);
        let a = Value::Json(rizzdb_core::Json::parse(&doc).unwrap());
        let g = Value::Int64(k % 200 / 100);
        txn.insert(t, Row::new(vec![Value::Int64(k), a, g]))
            .unwrap();
    }
    txn.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    // The scan tests the path and computes the one the output reads.
    let (rows, reads) = spy(
        &e,
        "SELECT JSON_INT(a, 'n') FROM j WHERE a->>'c' = 'red' ORDER BY 1 LIMIT 3",
        &[],
    );
    assert_eq!(ints(&rows), [0, 200, 400]);
    assert_eq!(reads, ["scan 1 json 2 paths"]);
    // A read by key computes the path from the document.
    let (rows, reads) = spy(&e, "SELECT JSON_INT(a, 'n') FROM j WHERE k = 7", &[]);
    assert_eq!(ints(&rows), [14]);
    assert_eq!(reads, ["points 1"]);
    // With a JSON bitmap index, few rows are read by id; a read in key order takes only the
    // rows it keeps.
    e.create_json_bitmap_index("j_a", t, ColumnId::new(1))
        .unwrap();
    let (rows, reads) = spy(
        &e,
        "SELECT k, JSON_INT(a, 'n') FROM j WHERE a->>'c' = 'red' AND JSON_INT(a, 'n') >= 0 \
         ORDER BY k DESC LIMIT 2",
        &[],
    );
    assert_eq!(ints(&rows), [1900, 1800]);
    assert_eq!(rows[0][1], Value::Int64(3800));
    assert_eq!(reads, ["json 2", "rows 20"]);
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM j WHERE a->>'c' = 'blue' AND JSON_INT(a, 'n') >= 10 \
         ORDER BY k DESC LIMIT 2",
        &[],
    );
    // 1,980 blue rows, less the four with `k < 5`.
    assert_eq!(ints(&rows), [1999, 1998]);
    assert_eq!(
        reads,
        ["json 2", "index IndexId(1) cut 2 0..1 of 1976 rows"]
    );
    // The rows of a bitmap index's equality narrow the JSON bitmap's.
    let (i, ts) = e.create_index("j_g", t, ColumnId::new(2)).unwrap();
    assert!(e.wait_for_index(i, ts, std::time::Duration::from_secs(10)));
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM j WHERE g = 1 AND a->>'c' = 'red' ORDER BY k",
        &[],
    );
    assert_eq!(ints(&rows), (100..2000).step_by(200).collect::<Vec<i64>>());
    assert_eq!(reads, ["json 1", "bitmap rows", "rows 10"]);
}

#[test]
fn grouped_and_ungrouped_aggregates() {
    let e = engine();
    let rows = run(
        &e,
        "SELECT v, COUNT(*), COUNT(n), SUM(n), MIN(k), MAX(k) FROM t GROUP BY v ORDER BY v",
        &[],
    )
    .unwrap();
    let int = Value::Int64;
    assert_eq!(
        rows,
        [
            vec![Value::text("v0"), int(4), int(2), int(12), int(0), int(9)],
            vec![Value::text("v1"), int(3), int(2), int(8), int(1), int(7)],
            vec![Value::text("v2"), int(3), int(1), int(5), int(2), int(8)],
        ]
    );
    // HAVING, an expression over the aggregate row and a sort on an aggregate.
    let rows = run(
        &e,
        "SELECT v, SUM(k) * 2 AS s FROM t GROUP BY v HAVING COUNT(*) = 3 ORDER BY s DESC",
        &[],
    )
    .unwrap();
    assert_eq!(
        rows,
        [
            vec![Value::text("v2"), int(30)],
            vec![Value::text("v1"), int(24)]
        ]
    );
    // STRING_AGG folds row by row; no input row still makes the one row of an ungrouped
    // aggregation.
    let rows = run(&e, "SELECT STRING_AGG(v, ',') FROM t WHERE k = 4", &[]).unwrap();
    assert_eq!(rows, [vec![Value::text("v1")]]);
    let rows = run(&e, "SELECT COUNT(*), SUM(n) FROM t WHERE k > 100", &[]).unwrap();
    assert_eq!(rows, [vec![int(0), Value::Null]]);
}

#[test]
fn a_count_an_index_range_answers_counts_index_entries() {
    let e = indexed(false);
    let (rows, reads) = spy(&e, "SELECT COUNT(*) FROM t WHERE n >= 3 AND n < 9", &[]);
    assert_eq!(rows, [vec![Value::Int64(3)]]);
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(reads[0].starts_with("count index"), "{reads:?}");
    // An upper bound alone: the NULL entries of the index are not in its range.
    let (rows, reads) = spy(&e, "SELECT COUNT(*) FROM t WHERE n < 5", &[]);
    assert_eq!(rows, [vec![Value::Int64(2)]]);
    assert!(reads[0].starts_with("count index"), "{reads:?}");
    let (rows, _) = spy(&e, "SELECT COUNT(*) FROM t WHERE n IN (1, 3, 4)", &[]);
    assert_eq!(rows, [vec![Value::Int64(2)]]);
    // A residual condition reads the rows.
    let (rows, reads) = spy(
        &e,
        "SELECT COUNT(*) FROM t WHERE n >= 3 AND n < 9 AND v = 'v1'",
        &[],
    );
    assert_eq!(rows, [vec![Value::Int64(1)]]);
    assert_eq!(reads, ["index 1 All"]);
}

#[test]
fn inner_left_and_chained_joins() {
    let e = engine();
    let sql = "SELECT a.k, b.k FROM t a JOIN t b ON a.n = b.k WHERE a.k < 6 ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    let pairs: Vec<(Value, Value)> = rows
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
    let i = Value::Int64;
    assert_eq!(pairs, vec![(i(1), i(1)), (i(3), i(3)), (i(5), i(5))]);
    let sql = "SELECT a.k, b.v FROM t a LEFT JOIN t b ON a.n = b.k AND b.k > 2 \
               WHERE a.k < 4 ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    let v: Vec<Value> = rows.iter().map(|r| r[1].clone()).collect();
    assert_eq!(
        v,
        vec![Value::Null, Value::Null, Value::Null, Value::text("v0")]
    );
    let sql = "SELECT a.k FROM t a LEFT JOIN t b ON a.n = b.k WHERE b.k IS NULL ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![0, 2, 4, 6, 8]);
    let sql = "SELECT count(*) FROM t a JOIN t b ON a.k = b.k JOIN t c ON b.k = c.k \
               WHERE c.v = $1";
    assert_eq!(ints(&run(&e, sql, &[Value::text("v1")]).unwrap()), vec![3]);
    let sql = "SELECT a.k, b.v FROM t a JOIN t b ON a.n = b.k ORDER BY a.k DESC LIMIT 2";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(
        rows,
        vec![vec![i(9), Value::text("v0")], vec![i(7), Value::text("v1")]]
    );
    let sql = "SELECT a.k, b.k FROM t a CROSS JOIN t b WHERE a.k + b.k = 1 ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![0, 1]);
}

#[test]
fn right_full_outer_and_grouped_correlated_queries() {
    let e = engine();
    let i = Value::Int64;
    // RIGHT OUTER JOIN preserves unmatched right rows (including NULL-key rows) with NULL lefts.
    let sql = "SELECT a.k, b.k FROM (SELECT k, n FROM t WHERE k < 3) a \
               RIGHT JOIN (SELECT k FROM t WHERE k < 5) b ON a.n = b.k \
               ORDER BY b.k, a.k ASC NULLS LAST";
    assert_eq!(
        run(&e, sql, &[]).unwrap(),
        vec![
            vec![Value::Null, i(0)],
            vec![i(1), i(1)],
            vec![Value::Null, i(2)],
            vec![Value::Null, i(3)],
            vec![Value::Null, i(4)],
        ]
    );
    // Pure non-equi FULL OUTER JOIN preserves unmatched rows on both sides.
    let sql = "SELECT a.k, b.k FROM (SELECT k FROM t WHERE k < 3) a \
               FULL OUTER JOIN (SELECT k FROM t WHERE k < 3) b ON a.k + 2 = b.k AND a.k < b.k \
               ORDER BY a.k ASC NULLS LAST, b.k ASC NULLS LAST";
    assert_eq!(
        run(&e, sql, &[]).unwrap(),
        vec![
            vec![i(0), i(2)],
            vec![i(1), Value::Null],
            vec![i(2), Value::Null],
            vec![Value::Null, i(0)],
            vec![Value::Null, i(1)],
        ]
    );
    // Combined correlated WHERE + GROUP BY + correlated HAVING & SELECT expression.
    let sql = "SELECT a.v, COUNT(*) + COALESCE((SELECT MIN(b.k) FROM t b WHERE b.v = a.v), 0) \
               FROM t a \
               WHERE EXISTS (SELECT 1 FROM t b WHERE b.v = a.v AND b.k < a.k) \
               GROUP BY a.v \
               HAVING COUNT(*) >= (SELECT COUNT(*) / 2 FROM t b WHERE b.v = a.v) \
               ORDER BY a.v";
    assert_eq!(
        run(&e, sql, &[]).unwrap(),
        vec![
            vec![Value::text("v0"), i(3)],
            vec![Value::text("v1"), i(3)],
            vec![Value::text("v2"), i(4)],
        ]
    );
}

#[test]
fn semi_anti_and_derived_joins() {
    let e = engine();
    let sql = "SELECT a.k FROM t a LEFT SEMI JOIN t b ON a.n = b.k ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![1, 3, 5, 7, 9]);
    let sql = "SELECT a.k FROM t a LEFT ANTI JOIN t b ON a.n = b.k ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![0, 2, 4, 6, 8]);
    let sql = "SELECT a.k FROM t a LEFT SEMI JOIN t b ON a.n = b.k AND b.k > 9";
    assert!(run(&e, sql, &[]).unwrap().is_empty());
    let sql = "SELECT a.k FROM t a LEFT ANTI JOIN t b ON a.n = b.k AND b.k > 9 ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()).len(), 10);
    let sql = "SELECT a.k, d.k FROM t a JOIN (SELECT k FROM t WHERE k < 3) d ON a.k = d.k \
               ORDER BY a.k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![0, 1, 2]);
    let sql = "WITH w AS (SELECT k, v FROM t WHERE k > 7) \
               SELECT a.k, w.v FROM t a LEFT JOIN w ON a.k = w.k WHERE a.k > 6 ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    let v: Vec<Value> = rows.iter().map(|r| r[1].clone()).collect();
    assert_eq!(v, vec![Value::Null, Value::text("v2"), Value::text("v0")]);
}

#[test]
fn correlated_exists_and_in_run_as_semi_and_anti_joins() {
    let e = engine();
    let sql = "SELECT k FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.k = a.n) ORDER BY k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![1, 3, 5, 7, 9]);
    let sql = "SELECT k FROM t a WHERE NOT EXISTS (SELECT 1 FROM t b WHERE b.k = a.n AND b.k > 4) \
               AND a.k < 8 ORDER BY k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![0, 1, 2, 3, 4, 6]);
    let sql = "SELECT k FROM t a WHERE a.k IN (SELECT b.n FROM t b WHERE b.k = a.k) ORDER BY k";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![1, 3, 5, 7, 9]);
    let sql = "SELECT count(*) FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.k > a.k)";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![9]);
}

#[test]
fn correlated_subqueries_run_once_per_outer_value() {
    let e = engine();
    let sql = "SELECT a.k, (SELECT count(*) FROM t b WHERE b.k = a.n) FROM t a \
               WHERE a.k < 4 ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    let c: Vec<Value> = rows.iter().map(|r| r[1].clone()).collect();
    let i = Value::Int64;
    assert_eq!(c, vec![i(0), i(1), i(0), i(1)]);
    let sql = "SELECT a.k FROM t a WHERE (SELECT max(b.k) FROM t b WHERE b.k < a.k) = $1";
    assert_eq!(ints(&run(&e, sql, &[i(4)]).unwrap()), vec![5]);
    let sql = "SELECT a.k FROM t a WHERE a.k < 3 \
               ORDER BY (SELECT count(*) FROM t b WHERE b.k > a.k) LIMIT 1";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![2]);
    let sql = "SELECT a.k, EXISTS (SELECT 1 FROM t b WHERE b.k = a.n) FROM t a WHERE a.k < 2 \
               ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(rows[1][1], Value::Bool(true));
    assert_eq!(rows[0][1], Value::Bool(false));
    let sql = "SELECT a.n, count(*), (SELECT max(b.k) FROM t b WHERE b.n = a.n) FROM t a \
               GROUP BY a.n ORDER BY a.n LIMIT 2";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(rows, vec![vec![i(1), i(1), i(1)], vec![i(3), i(1), i(3)]]);
    let sql = "SELECT a.n FROM t a GROUP BY a.n \
               HAVING (SELECT count(*) FROM t b WHERE b.k > a.n) > 4 ORDER BY a.n";
    assert_eq!(ints(&run(&e, sql, &[]).unwrap()), vec![1, 3]);
    let sql = "SELECT (SELECT b.k FROM t b WHERE b.k > a.k) FROM t a";
    assert!(matches!(
        run(&e, sql, &[]),
        Err(Error::CardinalityViolation { .. })
    ));
}

#[test]
fn generate_series_is_a_source() {
    let e = engine();
    let sql = "SELECT g FROM generate_series(1, 10, CAST($1 AS BIGINT)) g ORDER BY g DESC";
    assert_eq!(
        ints(&run(&e, sql, &[Value::Int64(4)]).unwrap()),
        vec![9, 5, 1]
    );
    let sql = "SELECT count(*), sum(g) FROM generate_series(1, 5000) g";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(
        rows,
        vec![vec![Value::Int64(5000), Value::Int64(12_502_500)]]
    );
    let sql = "SELECT a.k, g.n FROM t a JOIN generate_series(5, 7) WITH ORDINALITY AS g(v, n) \
               ON a.k = g.v ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    let n: Vec<Value> = rows.iter().map(|r| r[1].clone()).collect();
    assert_eq!(n, vec![Value::Int64(1), Value::Int64(2), Value::Int64(3)]);
    let sql = "SELECT * FROM generate_series(1, 3, 0)";
    assert!(matches!(
        run(&e, sql, &[]),
        Err(Error::InvalidParameterValue { .. })
    ));
    let sql = "SELECT a.k, (SELECT count(*) FROM generate_series(1, a.k)) FROM t a WHERE a.k = 3";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(rows, vec![vec![Value::Int64(3), Value::Int64(3)]]);

    // Decimal generate_series (positive, negative, mixed int/decimal, fractional step, NULL, zero step).
    let dec = |s: &str| Value::parse_decimal_untyped(s).unwrap();
    assert_eq!(
        run(&e, "SELECT g FROM generate_series(1.5, 3) g", &[]).unwrap(),
        vec![vec![dec("1.5")], vec![dec("2.5")]]
    );
    assert_eq!(
        run(&e, "SELECT g FROM generate_series(1, 3.5) g", &[]).unwrap(),
        vec![vec![dec("1.0")], vec![dec("2.0")], vec![dec("3.0")]]
    );
    assert_eq!(
        run(&e, "SELECT g FROM generate_series(3.0, 1.0, -0.5) g", &[]).unwrap(),
        vec![
            vec![dec("3.0")],
            vec![dec("2.5")],
            vec![dec("2.0")],
            vec![dec("1.5")],
            vec![dec("1.0")],
        ]
    );
    assert_eq!(
        run(
            &e,
            "SELECT g, ord FROM generate_series(1.5, 2.0, 0.25) WITH ORDINALITY AS t(g, ord)",
            &[]
        )
        .unwrap(),
        vec![
            vec![dec("1.50"), Value::Int64(1)],
            vec![dec("1.75"), Value::Int64(2)],
            vec![dec("2.00"), Value::Int64(3)],
        ]
    );
    assert!(
        run(&e, "SELECT * FROM generate_series(1.5, 3.0, -1)", &[])
            .unwrap()
            .is_empty()
    );
    assert!(
        run(&e, "SELECT * FROM generate_series(1.5, NULL)", &[])
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        run(&e, "SELECT * FROM generate_series(1.5, 3.0, 0)", &[]),
        Err(Error::InvalidParameterValue { .. })
    ));
}

#[test]
fn expression_equijoin_uses_hash_join() {
    let e = engine();
    // Expression equi-join on both INNER and LEFT JOINs.
    let rows = run(
        &e,
        "SELECT a.k, b.k FROM t a JOIN t b ON a.k = b.k + 2 ORDER BY a.k",
        &[],
    )
    .unwrap();
    assert_eq!(
        rows,
        (2..10)
            .map(|k| vec![Value::Int64(k), Value::Int64(k - 2)])
            .collect::<Vec<_>>()
    );
    let rows = run(
        &e,
        "SELECT a.k, b.k FROM t a LEFT JOIN t b ON a.k + 1 = b.k * 2 WHERE a.k <= 4 ORDER BY a.k",
        &[],
    )
    .unwrap();
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(0), Value::Null],
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::Int64(2)],
            vec![Value::Int64(4), Value::Null],
        ]
    );
    // Verify expression equi-join scales linearly (1500 x 1500 rows would be 2.25M pairs under BNL).
    let rows = run(
        &e,
        "SELECT COUNT(*) FROM generate_series(1, 1500) a(x) \
         JOIN generate_series(1, 1500) b(x) ON a.x = b.x + 10",
        &[],
    )
    .unwrap();
    assert_eq!(rows, vec![vec![Value::Int64(1490)]]);
}

#[test]
fn a_small_side_reads_the_keyed_side_by_its_keys() {
    let e = indexed(false);
    let sql = "SELECT a.k, b.v FROM t a JOIN t b ON a.n = b.k WHERE a.k = 3";
    let (rows, reads) = spy(&e, sql, &[]);
    assert_eq!(rows, vec![vec![Value::Int64(3), Value::text("v0")]]);
    assert_eq!(reads, vec!["points 1", "points 1"]);
    // Inner joins start from the smallest table, whichever the statement names first.
    let sql = "SELECT count(*) FROM t a JOIN t b ON a.k = b.n JOIN t c ON c.k = a.k \
               WHERE c.k = 7";
    let (rows, reads) = spy(&e, sql, &[]);
    assert_eq!(ints(&rows), vec![1]);
    assert_eq!(reads[..2], ["points 1", "points 1"]);
}

#[test]
fn unions_derived_tables_with_items_and_uncorrelated_subqueries() {
    let e = engine();
    let q = |sql: &str| ints(&run(&e, sql, &[]).unwrap());
    assert_eq!(
        q("SELECT k FROM t WHERE k < 2 UNION SELECT k FROM t WHERE k < 3 ORDER BY 1"),
        vec![0, 1, 2]
    );
    assert_eq!(
        q("SELECT count(*) FROM (SELECT k FROM t UNION ALL SELECT k FROM t) d"),
        vec![20]
    );
    assert_eq!(
        q("WITH x AS (SELECT k FROM t WHERE n IS NULL) SELECT count(*) FROM x"),
        vec![5]
    );
    assert_eq!(
        q("SELECT k FROM t WHERE k = (SELECT max(k) FROM t)"),
        vec![9]
    );
    assert_eq!(
        q("SELECT k FROM t WHERE k IN (SELECT n FROM t) ORDER BY k"),
        vec![1, 3, 5, 7, 9]
    );
    assert!(q("SELECT k FROM t WHERE k NOT IN (SELECT n FROM t)").is_empty());
    assert_eq!(
        q("SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM t WHERE k > 100)"),
        vec![0]
    );
    let err = run(&e, "SELECT (SELECT k FROM t)", &[]).unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::CardinalityViolation { .. }),
        "{err:?}"
    );
}

/// Runs the write `sql` and commits it: the affected count and `RETURNING` rows.
fn write(e: &Engine, sql: &str, params: &[Value]) -> Result<(usize, Option<Vec<Vec<Value>>>)> {
    let mut txn = e.begin();
    let hints: Vec<Option<DataType>> = params.iter().map(|_| None).collect();
    let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql)?, &Cat(&txn), &hints)?;
    let p = prepare_write(bound, &txn)?.expect("covered");
    let ctx = QueryCtx::new(usize::MAX, 0);
    let out = p.execute(params, &ctx, &mut txn)?;
    txn.commit()?;
    Ok((out.affected, out.returning.map(|r| r.to_rows())))
}

#[test]
fn delete_by_filter_key_and_returning() {
    let e = engine();
    assert_eq!(
        write(&e, "DELETE FROM t WHERE n IS NULL", &[]).unwrap(),
        (5, None)
    );
    let (n, ret) = write(
        &e,
        "DELETE FROM t WHERE k = $1 RETURNING k * 10, v",
        &[Value::Int64(3)],
    )
    .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        ret.unwrap(),
        vec![vec![Value::Int64(30), Value::text("v0")]]
    );
    assert_eq!(
        write(&e, "DELETE FROM t WHERE k = 3", &[]).unwrap(),
        (0, None)
    );
    let left = run(&e, "SELECT k FROM t ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&left), vec![1, 5, 7, 9]);
    let (n, ret) = write(
        &e,
        "DELETE FROM t WHERE k IN (SELECT k FROM t WHERE k > 6) RETURNING *",
        &[],
    )
    .unwrap();
    assert_eq!((n, ret.map(|r| r.len())), (2, Some(2)));
    assert_eq!(write(&e, "DELETE FROM t", &[]).unwrap(), (2, None));
}

#[test]
fn update_by_filter_with_expressions_defaults_and_returning() {
    let e = engine();
    assert_eq!(
        write(&e, "UPDATE t SET n = k * 2 WHERE n IS NULL", &[]).unwrap(),
        (5, None)
    );
    let (n, ret) = write(
        &e,
        "UPDATE t SET v = $1, n = n + 1 WHERE k = $2 RETURNING k, v, n",
        &[Value::text("x"), Value::Int64(4)],
    )
    .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        ret.unwrap(),
        vec![vec![Value::Int64(4), Value::text("x"), Value::Int64(9)]]
    );
    assert_eq!(
        write(&e, "UPDATE t SET n = DEFAULT WHERE k < 2", &[]).unwrap(),
        (2, None)
    );
    let rows = run(&e, "SELECT n FROM t WHERE k < 2 OR k = 4 ORDER BY k", &[]).unwrap();
    assert_eq!(
        rows,
        vec![vec![Value::Null], vec![Value::Null], vec![Value::Int64(9)]]
    );
    // Storage refuses a primary-key change, as for the old engine.
    assert!(matches!(
        write(&e, "UPDATE t SET k = k + 100 WHERE k < 2", &[]),
        Err(rizzdb_core::Error::PrimaryKeyChanged { .. })
    ));
}

#[test]
fn insert_values_and_select_with_defaults_and_returning() {
    let e = engine();
    let (n, ret) = write(
        &e,
        "INSERT INTO t (k, v) VALUES (10, 'a'), ($1, $2) RETURNING k, n",
        &[Value::Int64(11), Value::text("b")],
    )
    .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        ret.unwrap(),
        vec![
            vec![Value::Int64(10), Value::Null],
            vec![Value::Int64(11), Value::Null]
        ]
    );
    assert_eq!(
        write(
            &e,
            "INSERT INTO t SELECT k + 100, v, n FROM t WHERE k < 3",
            &[]
        )
        .unwrap(),
        (3, None)
    );
    let rows = run(&e, "SELECT k FROM t WHERE k >= 10 ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&rows), vec![10, 11, 100, 101, 102]);
    // A duplicate key fails the statement.
    assert!(write(&e, "INSERT INTO t VALUES (1, 'x', NULL)", &[]).is_err());
}

#[test]
fn insert_on_conflict_do_nothing_and_do_update() {
    let e = engine();
    assert_eq!(
        write(
            &e,
            "INSERT INTO t VALUES (1, 'x', 5), (20, 'y', 6) ON CONFLICT DO NOTHING",
            &[]
        )
        .unwrap(),
        (1, None)
    );
    let (n, ret) = write(
        &e,
        "INSERT INTO t VALUES (2, 'z', 7), (21, 'w', 8) ON CONFLICT (k) \
         DO UPDATE SET v = t.v || excluded.v, n = excluded.n WHERE t.k < 10 RETURNING k, v, n",
        &[],
    )
    .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        ret.unwrap(),
        vec![
            vec![Value::Int64(2), Value::text("v2z"), Value::Int64(7)],
            vec![Value::Int64(21), Value::text("w"), Value::Int64(8)]
        ]
    );
    // A row updated twice in one statement fails it.
    assert!(
        write(
            &e,
            "INSERT INTO t VALUES (3, 'a', 1), (3, 'b', 2) ON CONFLICT (k) DO UPDATE SET n = 0",
            &[]
        )
        .is_err()
    );
    // No unique constraint on `v`.
    let txn = e.begin();
    let bound = rizzdb_sql::bind(
        &rizzdb_sql::parse("INSERT INTO t VALUES (1, 'a', 1) ON CONFLICT (v) DO NOTHING").unwrap(),
        &Cat(&txn),
        &[],
    )
    .unwrap();
    assert!(prepare_write(bound, &txn).is_err());
}

/// Adds `name(id INT64 PRIMARY KEY, p INT64 NULL REFERENCES t(k))` whose key deletes by
/// `on_delete`.
fn child(e: &Engine, name: &str, on_delete: rizzdb_core::ForeignKeyAction) {
    let col = |name: &str, nullable| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable,
    };
    let parent = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    e.create_table_with_options(
        TableDefInput {
            name: rizzdb_core::ObjectName::in_public(name),
            columns: vec![col("id", false), col("p", true)],
            primary_key: vec![ColumnId::ZERO],
        },
        None,
        rizzdb_core::TableConstraints {
            foreign_keys: vec![rizzdb_core::ForeignKeyConstraint {
                name: None,
                columns: vec![ColumnId::new(1)],
                parent_table: parent,
                parent_columns: vec![ColumnId::ZERO],
                on_delete,
                on_update: rizzdb_core::ForeignKeyAction::NoAction,
                validated: true,
            }],
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn foreign_keys_check_children_and_act_on_deleted_parents() {
    use rizzdb_core::{Error, ForeignKeyAction};
    let e = engine();
    child(&e, "c", ForeignKeyAction::Cascade);
    child(&e, "d", ForeignKeyAction::SetNull);
    child(&e, "r", ForeignKeyAction::Restrict);
    write(&e, "INSERT INTO c VALUES (1, 1), (2, 2), (3, NULL)", &[]).unwrap();
    write(&e, "INSERT INTO d VALUES (1, 1), (2, 2)", &[]).unwrap();
    write(&e, "INSERT INTO r VALUES (1, 5)", &[]).unwrap();
    assert!(matches!(
        write(&e, "INSERT INTO c VALUES (4, 42)", &[]),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert!(matches!(
        write(&e, "UPDATE d SET p = 42 WHERE id = 1", &[]),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert_eq!(
        write(&e, "DELETE FROM t WHERE k = 1", &[]).unwrap(),
        (1, None)
    );
    assert_eq!(
        ints(&run(&e, "SELECT id FROM c ORDER BY id", &[]).unwrap()),
        vec![2, 3]
    );
    assert_eq!(
        run(&e, "SELECT p FROM d ORDER BY id", &[]).unwrap(),
        vec![vec![Value::Null], vec![Value::Int64(2)]]
    );
    assert!(matches!(
        write(&e, "DELETE FROM t WHERE k = 5", &[]),
        Err(Error::RestrictViolation(_))
    ));
}

#[test]
fn keyless_tables_match_their_rows_whole() {
    let e = engine();
    e.create_table(TableDefInput {
        name: rizzdb_core::ObjectName::in_public("bag"),
        columns: vec![ColumnDef {
            name: "x".to_owned(),
            data_type: DataType::Int64,
            nullable: true,
        }],
        primary_key: Vec::new(),
    })
    .unwrap();
    write(&e, "INSERT INTO bag VALUES (1), (1), (2), (NULL)", &[]).unwrap();
    assert_eq!(
        write(&e, "UPDATE bag SET x = 3 WHERE x = 1", &[]).unwrap(),
        (2, None)
    );
    let (n, ret) = write(&e, "DELETE FROM bag WHERE x > 2 RETURNING x", &[]).unwrap();
    assert_eq!((n, ret.map(|r| r.len())), (2, Some(2)));
    assert_eq!(write(&e, "DELETE FROM bag", &[]).unwrap(), (2, None));
}

fn explain(e: &Engine, sql: &str, params: &[Value]) -> (String, String) {
    let txn = e.begin_read_only();
    let hints: Vec<Option<DataType>> = params.iter().map(|_| None).collect();
    let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &Cat(&txn), &hints).unwrap();
    let p = prepare(&bound).unwrap().expect("covered");
    p.explain(params, &QueryCtx::new(usize::MAX, 0), &txn)
        .unwrap()
}

#[test]
fn explain_names_each_read_and_what_the_filter_leaves() {
    let e = indexed(false);
    let t = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let (i, ts) = e.create_index("t_v", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_index(i, ts, std::time::Duration::from_secs(10)));
    for (sql, params, want) in [
        (
            "SELECT v FROM t WHERE k = 3",
            vec![],
            "Project [v]\nRowPointLookup t key=3",
        ),
        (
            "SELECT v FROM t WHERE k = $1",
            vec![Value::Int64(4)],
            "Project [v]\nRowPointLookup t key=4",
        ),
        (
            "SELECT v FROM t WHERE k IN (4, 2) AND n > 1",
            vec![],
            "Project [v]\nFilter (((k = 4) OR (k = 2)) AND (n > 1))\nRowPointLookup t keys=[2, 4]",
        ),
        (
            "SELECT k FROM t WHERE k >= 5 AND k < 9 ORDER BY k DESC LIMIT 2",
            vec![],
            "Limit 2\nSort [k desc nulls first]\nProject [k]\nRowRangeScan t range=[5, 9), keep=last(2)",
        ),
        (
            "SELECT k FROM t WHERE n >= 5 AND n < 9",
            vec![],
            "Project [k]\nOrderedIndex t_n range=[5, 9) keep=all",
        ),
        (
            "SELECT k FROM t WHERE n IN (1, 3)",
            vec![],
            "Project [k]\nOrderedIndexIn t_n range=[1, 1] ∪ [3, 3] keep=all",
        ),
        (
            "SELECT k FROM t WHERE v = 'v1'",
            vec![],
            "Project [k]\nFilter (v = 'v1')\nBitmapScan t t_v[0] in ('v1')",
        ),
        (
            "SELECT count(*) FROM t WHERE v LIKE 'v%'",
            vec![],
            "HashAggregate group=[] aggs=[COUNT(*)]\nTableColumnsScan t pushdown=v LIKE 'v%'",
        ),
        (
            "SELECT a.k FROM t a JOIN t b ON a.n = b.k WHERE a.k < 6",
            vec![],
            "Project [k]\n  Join Inner on=[(n = k)]\n    Project [k, n]\n    \
             RowRangeScan t range=(-∞, 6)\n    Project [k]\n    TableColumnsScan t",
        ),
    ] {
        let (text, _) = explain(&e, sql, &params);
        assert_eq!(text, want, "{sql}");
    }
    let (_, line) = explain(&e, "SELECT k FROM t WHERE n >= 5 AND n < 9 LIMIT 1", &[]);
    assert_eq!(line, "OrderedIndex t_n range=[5, 9) keep=all");
}

#[test]
fn min_and_max_read_the_key_and_index_ends() {
    let e = indexed(false);
    let (rows, reads) = spy(&e, "SELECT MIN(k), MAX(k), MIN(n), MAX(n) FROM t", &[]);
    assert_eq!(
        rows,
        [vec![
            Value::Int64(0),
            Value::Int64(5009),
            Value::Int64(1),
            Value::Int64(9)
        ]]
    );
    assert_eq!(
        reads,
        [
            "index IndexId(0) end false",
            "index IndexId(0) end true",
            "index IndexId(1) end false",
            "index IndexId(1) end true"
        ]
    );
    // A conjunct the ends do not answer, or another aggregate, folds the rows.
    let (rows, reads) = spy(&e, "SELECT MAX(k) FROM t WHERE k < 7", &[]);
    assert_eq!(ints(&rows), [6]);
    assert_eq!(reads, ["index IndexId(0) end true"]);
    let (_, reads) = spy(&e, "SELECT MAX(k) FROM t WHERE v = 'v1'", &[]);
    assert!(!reads.iter().any(|r| r.contains("end")), "{reads:?}");
    let (_, reads) = spy(&e, "SELECT MAX(k), COUNT(*) FROM t", &[]);
    assert!(!reads.iter().any(|r| r.contains("end")), "{reads:?}");
}

#[test]
fn an_ordered_read_runs_the_filter_and_stops_at_the_limit() {
    let e = indexed(false);
    // The key's order is the sort's; `v` is left to the filter, which the read runs.
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM t WHERE k > 4000 AND v = 'w' ORDER BY k LIMIT 3",
        &[],
    );
    assert_eq!(ints(&rows), [4001, 4002, 4003]);
    assert_eq!(reads, ["index IndexId(0) cut 3 0..1"]);
    let (rows, reads) = spy(
        &e,
        "SELECT k FROM t WHERE v = 'w' ORDER BY k DESC LIMIT 2",
        &[],
    );
    assert_eq!(ints(&rows), [5009, 5008]);
    assert_eq!(reads, ["index IndexId(0) cut 2 0..1"]);
    // A filter error ends the read.
    let err = run(
        &e,
        "SELECT k FROM t WHERE k > 4000 AND 1 / (k - 4002) > 0 ORDER BY k LIMIT 3",
        &[],
    );
    assert!(err.is_err(), "{err:?}");
}

#[test]
fn a_derived_table_that_renames_and_filters_reads_the_table_by_key() {
    let e = indexed(false);
    for sql in [
        "SELECT * FROM (SELECT k AS i, v FROM t WHERE v = 'w') d WHERE d.i = 4001",
        "WITH d (i, w) AS (SELECT k, v FROM t) SELECT i FROM d WHERE i = 4001 AND w = 'w'",
    ] {
        let (rows, reads) = spy(&e, sql, &[]);
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(rows[0][0], Value::Int64(4001), "{sql}");
        assert_eq!(reads, ["points 1"], "{sql}");
    }
    // A derived table that keeps a limit is read as it is.
    let (rows, reads) = spy(
        &e,
        "SELECT * FROM (SELECT k FROM t ORDER BY k LIMIT 3) d WHERE d.k = 1",
        &[],
    );
    assert_eq!(ints(&rows), [1]);
    assert_ne!(reads, ["points 1"]);
}

#[test]
fn a_keyset_bound_reads_one_side_of_the_index() {
    let e = indexed(false);
    let t = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let (i, _) = e
        .create_ordered_index_with_desc(
            "t_v_k",
            t,
            vec![ColumnId::new(1), ColumnId::ZERO],
            vec![false, false],
            false,
        )
        .unwrap();
    e.wait_index_ready(i, std::time::Duration::from_secs(10))
        .unwrap();
    for sql in [
        "SELECT k FROM t WHERE v > 'v2' OR (v = 'v2' AND k > 5) ORDER BY v, k LIMIT 3",
        "SELECT k FROM t WHERE (v = 'v2' AND k > 5) OR v > 'v2' ORDER BY v, k LIMIT 3",
        "SELECT k FROM t WHERE v > 'v2' OR (v = 'v2' AND (k > 5)) ORDER BY v, k LIMIT 3",
    ] {
        let (rows, reads) = spy(&e, sql, &[]);
        assert_eq!(ints(&rows), [8, 10, 11], "{sql}");
        assert_eq!(reads, ["index 1 First { n: 3, tie: 0..2 }"], "{sql}");
    }
    // Before the tuple, in the key's order backwards.
    let (rows, _) = spy(
        &e,
        "SELECT k FROM t WHERE v < 'v1' OR (v = 'v1' AND k < 4) ORDER BY v DESC, k DESC LIMIT 2",
        &[],
    );
    assert_eq!(ints(&rows), [1, 9]);
}

#[test]
fn int16_int32_aggregates_and_fts_late_top_k_ties() {
    let e = Engine::create(
        Arc::new(rizzdb_log::SimVfs::new(42)),
        EngineConfig::default(),
    )
    .unwrap();
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("m"),
            columns: vec![
                col("id", DataType::Int32, false),
                col("grp", DataType::Int16, false),
                col("sparse_k", DataType::Int32, false),
                col("val", DataType::Int32, true),
                col("tag", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut txn = e.begin();
    for i in 1..=200i32 {
        let grp = (i % 4) as i16 - 1;
        let sparse_k = if i % 2 == 0 {
            i * 100_000
        } else {
            -i * 100_000
        };
        let val = if i % 10 == 0 {
            Value::Null
        } else {
            Value::Int32(i * 10)
        };
        let tag = Value::text(if i % 3 == 0 {
            "pro laptop"
        } else {
            "air laptop"
        });
        txn.insert(
            t,
            Row::new(vec![
                Value::Int32(i),
                Value::Int16(grp),
                Value::Int32(sparse_k),
                val,
                tag,
            ]),
        )
        .unwrap();
    }
    txn.commit().unwrap();
    e.create_fulltext_index("m_fts", t, vec![ColumnId::new(4)])
        .unwrap();

    // 1. Ungrouped Int32/Int16 SUM, MIN, MAX, COUNT(DISTINCT).
    let rows = run(
        &e,
        "SELECT SUM(val), MIN(val), MAX(val), COUNT(DISTINCT grp), COUNT(DISTINCT id) FROM m",
        &[],
    )
    .unwrap();
    let expected_sum: i64 = (1..=200i64).filter(|i| i % 10 != 0).map(|i| i * 10).sum();
    assert_eq!(
        rows,
        vec![vec![
            Value::Int64(expected_sum),
            Value::Int32(10),
            Value::Int32(1990),
            Value::Int64(4),
            Value::Int64(200),
        ]]
    );

    // 2. Dense single-key Int16 GROUP BY, sparse Int32 GROUP BY, and 2-key (Int16, Text) / (Int16, Int32) GROUP BY.
    let rows = run(
        &e,
        "SELECT grp, COUNT(*), SUM(val), MIN(id), MAX(id) FROM m GROUP BY grp ORDER BY grp",
        &[],
    )
    .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0][0], Value::Int16(-1));
    assert_eq!(rows[0][1], Value::Int64(50));

    let sparse = run(
        &e,
        "SELECT COUNT(*) FROM (SELECT sparse_k, SUM(id) AS s FROM m GROUP BY sparse_k) d",
        &[],
    )
    .unwrap();
    assert_eq!(sparse, vec![vec![Value::Int64(200)]]);

    let pair = run(
        &e,
        "SELECT grp, tag, COUNT(*) FROM m GROUP BY grp, tag ORDER BY grp, tag",
        &[],
    )
    .unwrap();
    assert_eq!(pair.len(), 8);

    // 3. FTS Top-K with many tied BM25 scores and tie-breaker `id ASC` / `id DESC` + `OFFSET`.
    let asc = run(
        &e,
        "SELECT id, tag, bm25() FROM m WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 5",
        &[],
    )
    .unwrap();
    assert_eq!(
        asc.iter().map(|r| r[0].clone()).collect::<Vec<_>>(),
        vec![
            Value::Int32(3),
            Value::Int32(6),
            Value::Int32(9),
            Value::Int32(12),
            Value::Int32(15),
        ]
    );
    let desc = run(
        &e,
        "SELECT id, tag, bm25() FROM m WHERE fts_match('pro') ORDER BY bm25() DESC, id DESC LIMIT 4",
        &[],
    )
    .unwrap();
    assert_eq!(
        desc.iter().map(|r| r[0].clone()).collect::<Vec<_>>(),
        vec![
            Value::Int32(198),
            Value::Int32(195),
            Value::Int32(192),
            Value::Int32(189),
        ]
    );
    let off = run(
        &e,
        "SELECT id, tag, bm25() FROM m WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 3 OFFSET 2",
        &[],
    )
    .unwrap();
    assert_eq!(
        off.iter().map(|r| r[0].clone()).collect::<Vec<_>>(),
        vec![Value::Int32(9), Value::Int32(12), Value::Int32(15)]
    );
}

#[test]
fn lateral_flatten_derived_guard_and_plan_routing() {
    let e = engine();
    let txn = e.begin_read_only();

    // Correlated LATERAL derived table that only renames+filters a base table must NOT be
    // flattened across the join boundary by `flatten_derived`, and must preserve `j.lateral`.
    let sql_corr = "SELECT a.k, s.k2 FROM t a CROSS JOIN LATERAL (SELECT b.k AS k2 FROM t b WHERE b.k = a.k) s ORDER BY a.k";
    let rizzdb_sql::BoundStatement::Query(q_corr) =
        rizzdb_sql::bind(&rizzdb_sql::parse(sql_corr).unwrap(), &Cat(&txn), &[]).unwrap()
    else {
        panic!("expected Query");
    };
    assert!(q_corr.select.joins[0].lateral);
    let mut after_flatten = q_corr.select.clone();
    subquery::flatten_derived(&mut after_flatten);
    assert_eq!(after_flatten.joins.len(), 1);
    assert!(after_flatten.joins[0].lateral);
    assert!(
        matches!(
            after_flatten.joins[0].right,
            rizzdb_sql::BoundFrom::Subquery { .. }
        ),
        "flatten_derived must never flatten a lateral derived table across a join boundary"
    );
    after_flatten
        .verify_invariants()
        .expect("invariants hold after flatten_derived");

    // Uncorrelated LATERAL derived table must have `j.lateral == false`.
    let sql_uncorr = "SELECT a.k, s.k2 FROM t a JOIN LATERAL (SELECT b.k AS k2 FROM t b) s ON s.k2 = a.k ORDER BY a.k";
    let rizzdb_sql::BoundStatement::Query(q_uncorr) =
        rizzdb_sql::bind(&rizzdb_sql::parse(sql_uncorr).unwrap(), &Cat(&txn), &[]).unwrap()
    else {
        panic!("expected Query");
    };
    assert!(
        !q_uncorr.select.joins[0].lateral,
        "uncorrelated LATERAL must clear BoundJoin::lateral"
    );

    // End-to-end execution matches expected 10 rows and respects early LIMIT.
    let rows = run(&e, sql_corr, &[]).unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0], vec![Value::Int64(0), Value::Int64(0)]);
    assert_eq!(rows[9], vec![Value::Int64(9), Value::Int64(9)]);

    let lim_rows = run(
        &e,
        "SELECT a.k, g.x FROM t a CROSS JOIN LATERAL generate_series(1, a.k) AS g(x) LIMIT 3",
        &[],
    )
    .unwrap();
    assert_eq!(lim_rows.len(), 3);
}

#[test]
fn lateral_open_iter_propagates_scan_filters() {
    let e = engine();
    let txn = e.begin_read_only();
    let sql = "SELECT a.k, s.k2, s.name \
               FROM t a \
               CROSS JOIN LATERAL ( \
                   SELECT b.k AS k2, b.v AS name \
                   FROM t b \
                   WHERE b.n >= a.k AND b.v LIKE 'v%' \
               ) s \
               ORDER BY a.k, s.k2";
    let parsed = rizzdb_sql::parse(sql).unwrap();
    let bound = rizzdb_sql::bind(&parsed, &Cat(&txn), &[]).unwrap();
    let prepared = prepare(&bound).unwrap().expect("plan lateral query");
    let params = prepared.bind_params(&[]).unwrap();
    let ctx = QueryCtx::new(usize::MAX, 0);
    let spy = Spy {
        txn: &txn,
        reads: std::cell::RefCell::new(Vec::new()),
    };
    // Use `Prepared::execute` (streaming `LateralJoin::run` -> `LateralRight::open_iter`).
    let mut rows = Vec::new();
    for batch in prepared.execute(&params, &ctx, &spy).unwrap() {
        let batch = batch.unwrap();
        rows.extend(batch.rows().map(|r| r.to_vec()));
    }
    // Non-null `b.n` values are {1, 3, 5, 7, 9}; for a.k in 0..10: 5+5+4+4+3+3+2+2+1+1 = 30 rows.
    assert_eq!(rows.len(), 30);
    let reads = spy.reads.borrow();
    assert!(
        reads
            .iter()
            .any(|r| r.contains("ranges") && r.contains("like")),
        "streaming LateralRight::open_iter must propagate ScanFilters (ranges + like), got reads={reads:?}"
    );
}

#[test]
fn window_spec_stream_multi_call_spill_shares_single_fd() {
    // Build a table with one wide partition (1200 rows × 512 B text) and 16 window calls in one
    // OVER spec; under a tight query budget, WindowSpecStream must spill the partition and all
    // 16 output columns into ONE shared SpillFile (instead of 1 + 16 separate OS FDs).
    let vfs = std::sync::Arc::new(rizzdb_log::SimVfs::new(0x5711_0008));
    let mut cfg = rizzdb_txn::EngineConfig::default();
    cfg.lsm.max_open_runs = 4;
    cfg.stream_batch_rows = 64;
    let e = Engine::create(vfs, cfg).unwrap();
    let (tbl, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("w"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "v".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "pad".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let mut w = e.begin();
    let filler = "p".repeat(512);
    for i in 1..=1200_i64 {
        w.insert(
            tbl,
            Row::new(vec![
                Value::Int64(i),
                Value::Int64(i * 3),
                Value::text(&format!("{filler}-{i:04}")),
            ]),
        )
        .unwrap();
    }
    w.commit().unwrap();

    let sql = "SELECT id, pad, \
               ROW_NUMBER() OVER (ORDER BY id), \
               RANK() OVER (ORDER BY id), \
               DENSE_RANK() OVER (ORDER BY id), \
               PERCENT_RANK() OVER (ORDER BY id), \
               CUME_DIST() OVER (ORDER BY id), \
               NTILE(4) OVER (ORDER BY id), \
               SUM(v) OVER (ORDER BY id), \
               COUNT(*) OVER (ORDER BY id), \
               MIN(v) OVER (ORDER BY id), \
               MAX(v) OVER (ORDER BY id), \
               AVG(v) OVER (ORDER BY id), \
               LAG(v, 1) OVER (ORDER BY id), \
               LEAD(v, 1) OVER (ORDER BY id), \
               FIRST_VALUE(v) OVER (ORDER BY id), \
               LAST_VALUE(v) OVER (ORDER BY id), \
               NTH_VALUE(v, 2) OVER (ORDER BY id) \
               FROM w";

    // In-memory reference result.
    let expected = run(&e, sql, &[]).unwrap();
    assert_eq!(expected.len(), 1200);

    // Measure 1-call spilled baseline vs 16-call spilled query on the exact same partition:
    // sharing one multi-segment SpillFile means 16 calls must create the SAME number of
    // partition SpillFiles (zero additional files beyond the 1-call baseline; old per-call
    // implementation created +15 extra SpillFiles).
    let sql_one = "SELECT id, pad, ROW_NUMBER() OVER (ORDER BY id) FROM w";
    let txn = e.begin_read_only();
    let run_spilled = |q: &str, budget: usize| -> (Vec<Vec<Value>>, u64, u64) {
        let parsed = rizzdb_sql::parse(q).unwrap();
        let bound = rizzdb_sql::bind(&parsed, &Cat(&txn), &[]).unwrap();
        let prepared = prepare(&bound).unwrap().expect("plan window");
        let params = prepared.bind_params(&[]).unwrap();
        let mut out = Vec::new();
        let ctx = QueryCtx::new(budget, 0);
        let (res, prof) = rizzdb_core::profile::capture(|| -> Result<()> {
            for batch in prepared.execute(&params, &ctx, &txn)? {
                let batch = batch?;
                out.extend(batch.rows().map(|r| r.to_vec()));
            }
            Ok(())
        });
        res.unwrap();
        assert_eq!(ctx.used(), 0, "spilled window leaked query memory for {q}");
        (
            out,
            prof.counter(rizzdb_core::profile::Counter::SpillFiles),
            prof.counter(rizzdb_core::profile::Counter::SpillBytes),
        )
    };

    let (_, one_call_files, one_call_bytes) = run_spilled(sql_one, 384 * 1024);
    let (actual, sixteen_call_files, sixteen_call_bytes) = run_spilled(sql, 384 * 1024);
    assert_eq!(actual, expected);
    assert!(one_call_bytes > 0 && sixteen_call_bytes > one_call_bytes);
    // 16 window calls sharing one OVER spec must not open additional SpillFiles beyond the
    // 1-call baseline (at most +1 if slightly different memory timing changes a sort run).
    assert!(
        sixteen_call_files <= one_call_files + 1,
        "16 window calls opened extra SpillFiles (1-call={one_call_files}, 16-call={sixteen_call_files})"
    );

    // Tight 160 KiB budget verifies metered multi-reader chunk refills flush partial output
    // batches cleanly instead of exceeding the pool.
    let (tight_actual, _, _) = run_spilled(sql, 160 * 1024);
    assert_eq!(tight_actual, expected);
}

#[test]
fn correlated_inner_agg_with_local_col_only_on_in_subquery_lhs() {
    let e = engine();
    // The inner COUNT references outer `a.k` AND local `b.k` only on the LHS of `IN (SELECT ...)`.
    // `scan_agg_depths` and `rules::reads` must recognize `b.k` as a local reference instead of
    // rejecting the aggregate as outer-only.
    let sql = "SELECT a.k, \
               (SELECT COUNT(CASE WHEN b.k IN (SELECT 1 UNION ALL SELECT 2) THEN a.k END) FROM t b) \
               FROM t a WHERE a.k < 3 ORDER BY a.k";
    let rows = run(&e, sql, &[]).unwrap();
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(0), Value::Int64(2)],
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(2)],
        ]
    );
}
