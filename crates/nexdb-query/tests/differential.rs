//! Phase 6 exit criteria 1–2: every generated query equals the reference evaluator under the row
//! path, and every applicable and covered forced column or index path, and automatic selection,
//! equal the row path at the same snapshot — interleaved with maintenance, compactions, index
//! rebuilds, disconnects and GC, in read-only and read-write transactions.

#![allow(clippy::unwrap_used)]

#[path = "../../nexdb-txn/tests/common/mod.rs"]
mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use nexdb_core::query::{AccessPath, Query};
use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, KeyRange, ProjectionDef, ProjectionId, Row, RowId,
    TableDef, TableId, Value, ValueRange,
};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::history::{HistoryConfig, Op, OpResult, execute, generate, result_matches};
use nexdb_model::{Model, seed};
use nexdb_query::{Reader, execute_traced};
use nexdb_txn::{Engine, EngineConfig, TestHooks, Txn};

#[derive(Debug, Default, Clone, Copy)]
struct PathCounts {
    applicable: usize,
    answered: usize,
    not_covered: usize,
    answered_aggregate: usize,
    answered_plain: usize,
    answered_own_writes: usize,
}

#[derive(Debug, Default)]
struct Stats {
    queries: usize,
    /// Query errors (overflow is unit-tested; `sum(id)` over 16 keys cannot overflow).
    errors: usize,
    /// Phase 16: errors of binding a renamed or dropped column.
    bind_errors: usize,
    column: PathCounts,
    index: PathCounts,
    auto_fallbacks: usize,
    /// Queries also run through a read-only view (`ReadTxn`) at the same snapshot.
    read_views: usize,
    auto_paths: [usize; 4],
    /// Phase 15: queries answered by the forced table-columns scan (every table).
    table_columns: usize,
    merged_scans: usize,
    post_compaction_scans: usize,
    pruned_scans: usize,
    index_false_positives: usize,
    /// Phase 21: batches of the streamed row and table-columns scans.
    streamed_batches: usize,
    /// Phase 23 item 10: automatic plans through an ordered index (`explain`), and those
    /// with a pushed-down `ORDER BY … LIMIT`.
    ordered_plans: usize,
    ordered_pushed: usize,
    /// Phase 24 (review of items 7–8b, M1): automatic fallbacks by the path the plan chose
    /// first (`bitmap`, `column`, `table columns`, `ordered`, `row`).
    fallbacks_by_path: std::collections::BTreeMap<&'static str, usize>,
    /// Phase 24: armed around the automatic run only, for a facet-capture hook that rebuilds
    /// an index between a bitmap plan's estimate and its run (`None`: no hook).
    arm: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// The kind of a plan's scan, for [`Stats::fallbacks_by_path`].
fn scan_kind(scan: &nexdb_query::Scan) -> &'static str {
    match scan {
        nexdb_query::Scan::Bitmap { .. } => "bitmap",
        nexdb_query::Scan::Column { .. } => "column",
        nexdb_query::Scan::TableColumns { .. } => "table columns",
        nexdb_query::Scan::OrderedIndex { .. } => "ordered",
        _ => "row",
    }
}

/// A reader whose scans come as one collected batch: the `Reader` defaults of
/// `table_columns` and `rows` (Phase 21's streamed-vs-collected property).
struct Collected<'a, 'e>(&'a Txn<'e>);

impl Reader for Collected<'_, '_> {
    fn table_id(&self, name: &str) -> nexdb_core::Result<TableId> {
        self.0.table_id(name)
    }
    fn table_def(&self, t: TableId) -> nexdb_core::Result<TableDef> {
        Reader::table_def(self.0, t)
    }
    fn projections_of(&self, t: TableId) -> Vec<ProjectionDef> {
        Reader::projections_of(self.0, t)
    }
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        Reader::indexes_of(self.0, t)
    }
    fn scan(&self, t: TableId) -> nexdb_core::Result<Vec<(RowId, Row)>> {
        Reader::scan(self.0, t)
    }
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> nexdb_core::Result<Option<(RowId, Row)>> {
        Reader::get_by_pk(self.0, t, key)
    }
    fn scan_range(&self, t: TableId, range: &KeyRange) -> nexdb_core::Result<Vec<(RowId, Row)>> {
        Reader::scan_range(self.0, t, range)
    }
    fn scan_projection(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> nexdb_core::Result<Batch> {
        Reader::scan_projection(self.0, p, filter)
    }
    fn scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> nexdb_core::Result<Batch> {
        Reader::scan_projection_columns(self.0, p, columns, filter)
    }
    fn try_scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> nexdb_core::Result<Batch> {
        Reader::try_scan_projection_columns(self.0, p, columns, filter)
    }
    fn index_lookup(&self, i: IndexId, value: &Value) -> nexdb_core::Result<Vec<(RowId, Row)>> {
        Reader::index_lookup(self.0, i, value)
    }
    fn index_scan(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
    ) -> nexdb_core::Result<Batch> {
        Reader::index_scan(self.0, i, value, columns)
    }
    fn try_index_scan(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
    ) -> nexdb_core::Result<Batch> {
        Reader::try_index_scan(self.0, i, value, columns)
    }
    fn scan_table_columns(
        &self,
        t: TableId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> nexdb_core::Result<Batch> {
        Reader::scan_table_columns(self.0, t, columns, filter)
    }
}

const WAIT: Duration = Duration::from_secs(5);

/// Runs `query` on every path; returns the row-path result and checks the others against it.
fn run_query(engine: &Engine, txn: &Txn<'_>, query: &Query, stats: &mut Stats) -> OpResult {
    let forced = |path| {
        let mut q = query.clone();
        q.force = Some(path);
        q
    };
    let row = execute_traced(txn, &forced(AccessPath::Row)).map(|(r, _)| r);
    stats.queries += 1;
    stats.errors += usize::from(row.is_err());
    stats.bind_errors += usize::from(matches!(row, Err(Error::UnknownColumnName { .. })));
    let ts = txn.snapshot().read_ts;
    // Phase 15: the table-columns scan answers on every storage, overlay included.
    let by_columns = execute_traced(txn, &forced(AccessPath::TableColumns)).map(|(r, _)| r);
    assert_eq!(by_columns, row, "TableColumns at {ts}: {query:?}");
    stats.table_columns += 1;
    // Phase 21 exit 6: the streamed scans (3-row batches, `config()`) equal the same plans
    // over the scans collected into one batch, exactly.
    for path in [AccessPath::Row, AccessPath::TableColumns] {
        let q = forced(path);
        let streamed = execute_traced(txn, &q);
        let collected = execute_traced(&Collected(txn), &q);
        if let Ok((_, trace)) = &streamed {
            stats.streamed_batches += trace.batches;
        }
        assert_eq!(
            streamed.map(|(r, _)| r),
            collected.map(|(r, _)| r),
            "{path:?} streamed vs collected at {ts}: {query:?}"
        );
    }
    for path in [AccessPath::Column, AccessPath::Index] {
        let q = forced(path);
        // Applicability is decided by the planner alone.
        if matches!(
            nexdb_query::plan(txn, &q),
            Err(Error::AccessPathUnavailable { .. })
        ) {
            continue;
        }
        let covered = match path {
            AccessPath::Column => engine.wait_for_coverage(ProjectionId::ZERO, ts, WAIT),
            _ => engine.wait_for_index(IndexId::ZERO, ts, WAIT),
        };
        let ps = engine.projection_stats();
        let before = (
            ps.merged_scans.load(Relaxed),
            ps.post_compaction_scans.load(Relaxed),
            ps.pruned_scans.load(Relaxed),
            engine.index_stats().false_positives.load(Relaxed),
        );
        let result = execute_traced(txn, &q).map(|(r, _)| r);
        let counts = match path {
            AccessPath::Column => &mut stats.column,
            _ => &mut stats.index,
        };
        counts.applicable += 1;
        match result {
            Err(Error::NotCovered { .. }) => {
                assert!(!covered, "{path:?} not covered after a successful wait");
                counts.not_covered += 1;
            }
            other => {
                assert_eq!(other, row, "{path:?} at {ts}: {query:?}");
                counts.answered += 1;
                if query.is_aggregate() {
                    counts.answered_aggregate += 1;
                } else {
                    counts.answered_plain += 1;
                }
                counts.answered_own_writes += usize::from(txn.has_writes());
            }
        }
        stats.merged_scans += ps.merged_scans.load(Relaxed) - before.0;
        stats.post_compaction_scans += ps.post_compaction_scans.load(Relaxed) - before.1;
        stats.pruned_scans += ps.pruned_scans.load(Relaxed) - before.2;
        stats.index_false_positives +=
            engine.index_stats().false_positives.load(Relaxed) - before.3;
    }
    if let Ok(plan) = nexdb_query::explain(txn, query) {
        let text = plan.to_string();
        if text.contains("OrderedIndex") {
            stats.ordered_plans += 1;
            stats.ordered_pushed += usize::from(!text.contains("keep=all"));
        }
    }
    let original = nexdb_query::plan(txn, query)
        .ok()
        .map(|p| scan_kind(&p.scan));
    if let Some(arm) = &stats.arm {
        arm.store(true, Relaxed);
    }
    let auto = execute_traced(txn, query);
    if let Some(arm) = &stats.arm {
        arm.store(false, Relaxed);
    }
    match auto {
        Ok((result, trace)) => {
            assert_eq!(Ok(&result), row.as_ref(), "auto at {ts}: {query:?}");
            stats.auto_fallbacks += usize::from(trace.fallback);
            if trace.fallback {
                *stats
                    .fallbacks_by_path
                    .entry(original.unwrap_or("none"))
                    .or_default() += 1;
            }
            stats.auto_paths[trace.path as usize] += 1;
        }
        Err(e) => assert_eq!(row.as_ref().err(), Some(&e), "auto at {ts}: {query:?}"),
    }
    if !txn.has_writes() {
        let view = engine.read_at(ts).unwrap();
        let viewed = execute_traced(&view, query).map(|(r, _)| r);
        assert_eq!(viewed, row, "read view at {ts}: {query:?}");
        stats.read_views += 1;
    }
    OpResult::Query(row)
}

fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        stream_capacity: 3,
        block_rows: 4,
        // Phase 13b exit criterion 1: LSM tables with tiny settings (every history freezes,
        // flushes and compacts; `EngineTarget` runs storage work after random commits).
        row_storage: nexdb_txn::RowStorage::Lsm,
        lsm: nexdb_txn::LsmConfig::tiny(),
        // Phase 21: streamed scans of 3-row batches (carry-overs, multi-batch aggregates).
        stream_batch_rows: 3,
        ..EngineConfig::default()
    }
}

#[test]
fn queries_match_the_reference_on_every_path() {
    /// About a quarter of the 382 bitmap fallbacks of a local run (2026-11-18).
    const BITMAP_FALLBACKS: usize = 95;
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        ..HistoryConfig::default()
    };
    // Phase 24 (review of items 7–8b, M1): before every third index root an automatic run
    // captures (the hook is armed around the automatic `execute` only), the index is rebuilt,
    // so a bitmap plan chosen on a covered estimate meets `NotCovered` at run and falls back
    // to the row path.
    let arm = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stats = Rc::new(RefCell::new(Stats {
        arm: Some(arm.clone()),
        ..Stats::default()
    }));
    seed::for_each_seed(5_000, |s| {
        let ops = generate(s, &cfg);
        let expected = execute(&mut Model::new(), &ops);
        let hook = nexdb_txn::testing::FacetCaptureHook::new();
        let engine = Arc::new(
            Engine::create(
                Arc::new(SimVfs::new(s)),
                EngineConfig {
                    test: TestHooks {
                        facet_capture: Some(hook.clone()),
                        ..TestHooks::default()
                    },
                    ..config()
                },
            )
            .unwrap(),
        );
        let weak = Arc::downgrade(&engine);
        let (armed, captures) = (arm.clone(), std::sync::atomic::AtomicUsize::new(0));
        hook.set(Some(Arc::new(move |i, phase| {
            if phase == nexdb_txn::testing::FacetCapture::Before
                && armed.load(Relaxed)
                && captures.fetch_add(1, Relaxed) % 3 == 2
            {
                weak.upgrade().expect("the engine").rebuild_index(i);
            }
        })));
        let mut target = common::EngineTarget::new(&engine);
        let st = stats.clone();
        let e = &*engine;
        target.query_hook = Some(Box::new(move |txn, q| {
            run_query(e, txn, q, &mut st.borrow_mut())
        }));
        let actual = execute(&mut target, &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            if let Err(m) = result_matches(b, a) {
                panic!("seed {s} op {i}: {:?}: {m}", ops[i]);
            }
        }
    });
    let st = stats.borrow();
    eprintln!("{st:#?}");
    if seed::env_seed().is_some() {
        return;
    }
    for (name, c) in [("column", st.column), ("index", st.index)] {
        assert!(
            c.answered * 100 >= c.applicable * 90,
            "{name}: covered share {}/{}",
            c.answered,
            c.applicable
        );
    }
    // About 25 % of the counts observed on 2026-11-01 (spec Implementation notes).
    let minimums = [
        ("queries", st.queries, 7_900),
        // Phase 21: about 25 % of the 118 958 observed on 2026-11-15 (3.8 per query).
        ("streamed batches", st.streamed_batches, 29_000),
        (
            "column answered, aggregate",
            st.column.answered_aggregate,
            3_700,
        ),
        ("column answered, plain", st.column.answered_plain, 3_300),
        (
            "column answered, own writes",
            st.column.answered_own_writes,
            1_300,
        ),
        (
            "index answered, aggregate",
            st.index.answered_aggregate,
            1_850,
        ),
        ("index answered, plain", st.index.answered_plain, 1_900),
        (
            "index answered, own writes",
            st.index.answered_own_writes,
            750,
        ),
        // Phase 24 (item 8b): before the selectivity rule an automatic index plan was chosen
        // whatever the index's coverage and fell back at run when it was not covered; now the
        // rule estimates without waiting and picks a bitmap scan only while its index covers
        // the snapshot, so the other plans' fallbacks are projection fallbacks (44, 49 and 61
        // in three local runs; the bound on all fallbacks was 340 before, about a quarter of
        // the old count). The bitmap plans' fallbacks come from the hook, below.
        (
            "auto fallbacks of other plans",
            st.auto_fallbacks - st.fallbacks_by_path.get("bitmap").copied().unwrap_or(0),
            12,
        ),
        // Review of items 7–8b (M1): bitmap plans that met `NotCovered` at run (the hook).
        (
            "auto fallbacks of bitmap plans",
            st.fallbacks_by_path.get("bitmap").copied().unwrap_or(0),
            BITMAP_FALLBACKS,
        ),
        (
            "auto on the column path",
            st.auto_paths[AccessPath::Column as usize],
            2_900,
        ),
        // Phase 24 item 9: the fractions follow the bitmap scan's fetch source (row 0.7
        // against the row path and a covering projection, column 0.002, 0.02 since Phase 25a
        // item A10b, against the
        // table-columns scan), so automatic index plans rose from 4 866 to about 10 000
        // (10 042, 9 947 and 10 069 in three local runs; review of items 9–10, L2); the bound
        // is 0.6 × that.
        (
            "auto on the index path",
            st.auto_paths[AccessPath::Index as usize],
            6_000,
        ),
        ("queries through a read view", st.read_views, 6_300),
        ("merged column scans", st.merged_scans, 3_500),
        (
            "post-compaction column scans",
            st.post_compaction_scans,
            3_800,
        ),
        ("pruned column scans", st.pruned_scans, 2_200),
        ("index false positives", st.index_false_positives, 650),
    ];
    for (name, actual, minimum) in minimums {
        assert!(
            actual >= minimum,
            "coverage: {name} = {actual}, expected at least {minimum}"
        );
    }
}

/// Phase 15 exit criteria 2 and 5: the same suite on column-primary tables (tiny settings: column
/// blocks of 16 entries or 1 KiB); the automatic planner answers through the table-columns
/// scan where no projection covers, and a forced `Column` path is always available.
#[test]
fn queries_match_the_reference_on_column_tables() {
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let stats = Rc::new(RefCell::new(Stats::default()));
    seed::for_each_seed(1_500, |s| {
        let ops = generate(s, &cfg);
        let expected = execute(&mut Model::new(), &ops);
        let engine_config = EngineConfig {
            row_storage: nexdb_txn::RowStorage::Column,
            ..config()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(s)), engine_config).unwrap();
        let mut target = common::EngineTarget::new(&engine);
        let st = stats.clone();
        let e = &engine;
        target.query_hook = Some(Box::new(move |txn, q| {
            run_query(e, txn, q, &mut st.borrow_mut())
        }));
        let actual = execute(&mut target, &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            if let Err(m) = result_matches(b, a) {
                panic!("seed {s} op {i}: {:?}: {m}", ops[i]);
            }
        }
    });
    let st = stats.borrow();
    eprintln!("{st:#?}");
    if seed::env_seed().is_none() {
        assert!(st.queries > 2_000, "queries: {}", st.queries);
        assert!(
            st.auto_paths[AccessPath::TableColumns as usize] > 100,
            "auto on the table-columns path: {:?}",
            st.auto_paths
        );
        assert!(
            st.column.answered > 500,
            "forced Column answered: {:?}",
            st.column
        );
    }
}

/// Phase 16 exit criterion 2: query histories with `ADD`, `RENAME` and `DROP COLUMN` of
/// `items` (payload and added columns): every query binds names and `SELECT *` at its
/// snapshot's definition and equals the reference evaluator on every path, on reference, LSM
/// and column tables.
#[test]
fn queries_match_the_reference_across_schema_changes() {
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        ddl_ratio: 0.04,
        ..HistoryConfig::default()
    };
    let stats = Rc::new(RefCell::new(Stats::default()));
    for storage in [
        nexdb_txn::RowStorage::Reference,
        nexdb_txn::RowStorage::Lsm,
        nexdb_txn::RowStorage::Column,
    ] {
        seed::for_each_seed(300, |s| {
            let ops = generate(s, &cfg);
            let expected = execute(&mut Model::new(), &ops);
            let engine_config = EngineConfig {
                row_storage: storage,
                ..config()
            };
            let engine = Engine::create(Arc::new(SimVfs::new(s)), engine_config).unwrap();
            let mut target = common::EngineTarget::new(&engine);
            let st = stats.clone();
            let e = &engine;
            target.query_hook = Some(Box::new(move |txn, q| {
                run_query(e, txn, q, &mut st.borrow_mut())
            }));
            let actual = execute(&mut target, &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                if let Err(m) = result_matches(b, a) {
                    panic!("{storage:?} seed {s} op {i}: {:?}: {m}", ops[i]);
                }
            }
        });
    }
    let st = stats.borrow();
    eprintln!("{st:#?}");
    if seed::env_seed().is_none() {
        assert!(st.queries > 1_000, "queries: {}", st.queries);
        assert!(
            st.errors > 10,
            "queries failing to bind after a rename or drop: {}",
            st.errors
        );
    }
}

/// Phase 22 item 10 (exit 7): histories with the `lines` table (composite key, `Decimal`,
/// `Date`, nullable `Timestamp`), patches of both tables and queries on `lines` (filters on
/// the leading key column and the new types, `GROUP BY day` with `SUM`/`AVG`/`MIN`/`MAX` of
/// them): every query equals the reference evaluator on every path, on reference, LSM and
/// column tables.
#[test]
fn lines_queries_match_the_reference_on_every_storage() {
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        lines_ratio: 0.4,
        ..HistoryConfig::default()
    };
    let stats = Rc::new(RefCell::new(Stats::default()));
    let (mut lines_queries, mut lines_answered) = (0, 0);
    for storage in [
        nexdb_txn::RowStorage::Reference,
        nexdb_txn::RowStorage::Lsm,
        nexdb_txn::RowStorage::Column,
    ] {
        seed::for_each_seed(200, |s| {
            let ops = generate(s, &cfg);
            lines_queries += ops
                .iter()
                .filter(|o| matches!(o, Op::Query { query, .. } if query.table == "lines"))
                .count();
            let expected = execute(&mut Model::new(), &ops);
            let engine_config = EngineConfig {
                row_storage: storage,
                ..config()
            };
            let engine = Engine::create(Arc::new(SimVfs::new(s)), engine_config).unwrap();
            let mut target = common::EngineTarget::new(&engine);
            let st = stats.clone();
            let e = &engine;
            target.query_hook = Some(Box::new(move |txn, q| {
                run_query(e, txn, q, &mut st.borrow_mut())
            }));
            let actual = execute(&mut target, &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                if let Err(m) = result_matches(b, a) {
                    panic!("{storage:?} seed {s} op {i}: {:?}: {m}", ops[i]);
                }
                if matches!(&ops[i], Op::Query { query, .. } if query.table == "lines")
                    && matches!(b, OpResult::Expected(Ok(r)) if !r.result.is_empty())
                {
                    lines_answered += 1;
                }
            }
        });
    }
    let st = stats.borrow();
    eprintln!("{st:#?}; lines queries {lines_queries}, with rows {lines_answered}");
    if seed::env_seed().is_none() {
        assert!(
            lines_queries > 500 && lines_answered > 250,
            "lines queries: {lines_queries}, with rows {lines_answered}"
        );
    }
}

/// Phase 23 item 10 (exits 6 and 9): query histories with ordered-index DDL (unique nullable
/// `Float64` `items(value)`, composite `items(category, value)`, `lines(day, sku)`, unique
/// `codes(n)`) and drops of the projection: the planner's ordered-index plans (chosen only
/// while the index is readable at the snapshot, with `ORDER BY … LIMIT` pushdown) equal the
/// reference evaluator and the forced row path, on reference, LSM and column tables.
#[test]
fn ordered_index_queries_match_the_reference_on_every_storage() {
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        lines_ratio: 0.3,
        ordered_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let stats = Rc::new(RefCell::new(Stats::default()));
    for storage in [
        nexdb_txn::RowStorage::Reference,
        nexdb_txn::RowStorage::Lsm,
        nexdb_txn::RowStorage::Column,
    ] {
        seed::for_each_seed(200, |s| {
            let ops = generate(s, &cfg);
            let expected = execute(&mut Model::new(), &ops);
            let engine_config = EngineConfig {
                row_storage: storage,
                ..config()
            };
            let engine = Engine::create(Arc::new(SimVfs::new(s)), engine_config).unwrap();
            let mut target = common::EngineTarget::new(&engine);
            let st = stats.clone();
            let e = &engine;
            target.query_hook = Some(Box::new(move |txn, q| {
                run_query(e, txn, q, &mut st.borrow_mut())
            }));
            let actual = execute(&mut target, &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                if let Err(m) = result_matches(b, a) {
                    panic!("{storage:?} seed {s} op {i}: {:?}: {m}", ops[i]);
                }
            }
        });
    }
    let st = stats.borrow();
    eprintln!("{st:#?}");
    if seed::env_seed().is_none() {
        assert!(st.queries > 1_000, "queries: {}", st.queries);
        assert!(
            st.ordered_plans > 200 && st.ordered_pushed > 20,
            "ordered-index plans {}, pushed down {}",
            st.ordered_plans,
            st.ordered_pushed
        );
    }
}

/// Phase 8 exit criterion 3, query layer: on insert-only histories with `items` on the
/// append-only columnar test authority, every query equals the reference evaluator on every
/// path, including the automatic fallback to the authority.
#[test]
fn queries_match_the_reference_on_the_columnar_authority() {
    let cfg = HistoryConfig {
        insert_only: true,
        gc_ratio: 0.05,
        projection_ratio: 0.2,
        index_ratio: 0.2,
        query_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let stats = Rc::new(RefCell::new(Stats::default()));
    seed::for_each_seed(1_000, |s| {
        let ops = generate(s, &cfg);
        let expected = execute(&mut Model::new(), &ops);
        let engine_config = EngineConfig {
            test: TestHooks {
                columnar_tables: vec![nexdb_model::history::ITEMS.to_owned()],
                ..config().test
            },
            ..config()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(s)), engine_config).unwrap();
        let mut target = common::EngineTarget::new(&engine);
        let st = stats.clone();
        let e = &engine;
        target.query_hook = Some(Box::new(move |txn, q| {
            run_query(e, txn, q, &mut st.borrow_mut())
        }));
        let actual = execute(&mut target, &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            if let Err(m) = result_matches(b, a) {
                panic!("seed {s} op {i}: {:?}: {m}", ops[i]);
            }
        }
    });
    let st = stats.borrow();
    if seed::env_seed().is_none() {
        assert!(st.queries > 1_500, "queries: {}", st.queries);
        assert!(
            st.auto_fallbacks > 0,
            "auto fallbacks: {}",
            st.auto_fallbacks
        );
    }
}
