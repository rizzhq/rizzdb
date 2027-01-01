//! Seeded spill-equivalence & `MemoryManager` differential oracle (`ADR-0080`, `ADR-0088`,
//! `ADR-0089`).
//!
//! Runs randomized SQL queries exercising every spilling operator in `rizzdb-exec` — external
//! merge sort (`ORDER BY`), partitioned/sorted `GROUP BY`, partitioned `DISTINCT`, partitioned
//! `UNION`, and 2-way/3-way Grace hash `JOIN` (`INNER` / `LEFT`) over wide rows and out-of-row
//! `.blb` values — twice:
//!
//! 1. With a generous `MemoryManager`-backed `QueryMemoryPool` (verifying `spill_bytes == 0`).
//! 2. With a tight `MemoryManager`-backed `QueryMemoryPool` forcing spill.
//!
//! Asserts exact result-set equality (including `NULL` ordering, `DECIMAL` scale, and
//! deterministic tie-breaking), zero leaked `query-spill-*` temporary files on `SimVfs`, and zero
//! leaked `QueryMemoryPool` / `MemoryManager` (`MemoryClass::Query`) reservations after normal
//! completion, mid-stream cancellation, and runtime errors.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rizzdb_core::ast::AggFunc;
use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{MemoryClass, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, execute_sql, prepare_sql};
use rizzdb_sql::WindowFunc;
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

#[derive(Clone, Copy, Debug)]
pub struct SpillScale {
    pub main_rows: usize,
    pub right_rows: usize,
    pub third_rows: usize,
    pub blob_bytes: usize,
    pub tight_pool_bytes: usize,
    pub query_count: usize,
    pub use_free_allowance: bool,
}

#[allow(dead_code)]
impl SpillScale {
    /// Fast deterministic CI smoke (`< 2 s` debug per storage) that disables the 256 KiB free
    /// allowance so smaller datasets still spill every operator family with zero coverage loss.
    pub const SMOKE: Self = Self {
        main_rows: 220,
        right_rows: 130,
        third_rows: 48,
        blob_bytes: 512,
        tight_pool_bytes: 128 * 1024,
        query_count: 28,
        use_free_allowance: false,
    };

    /// Deeper differential sweep for `tests/diff/` and `[profile.differentials]`.
    pub const DIFF: Self = Self {
        main_rows: 2_800,
        right_rows: 1_600,
        third_rows: 400,
        blob_bytes: 320,
        tight_pool_bytes: 448 * 1024,
        query_count: 34,
        use_free_allowance: true,
    };
}

/// Compile-time exhaustive per-[`rizzdb_core::DataType`] SQL fixture (`(ddl_type, lit_a, lit_b)`)
/// used by the spill-equivalence oracle to exercise every `DataType` variant through `.spl` spill
/// files with zero wildcard (`_`) or skip arms.
fn spill_oracle_type_fixture(
    dt: rizzdb_core::DataType,
) -> (&'static str, &'static str, &'static str) {
    use rizzdb_core::DataType;
    match dt {
        DataType::Int16 => ("SMALLINT", "-5", "19"),
        DataType::Int32 => ("INTEGER", "-123", "456"),
        DataType::Int64 => ("BIGINT", "-99999", "88888"),
        DataType::Float32 => ("REAL", "1.25::real", "-3.5::real"),
        DataType::Float64 => ("DOUBLE PRECISION", "2.75", "-0.5"),
        DataType::Bool => ("BOOLEAN", "TRUE", "FALSE"),
        DataType::Text => ("TEXT", "'spill-a'", "'spill-b'"),
        DataType::Json => ("JSONB", "'{\"s\":1}'::jsonb", "'{\"s\":2}'::jsonb"),
        DataType::Decimal { .. } => ("NUMERIC(12, 2)", "42.50", "-17.25"),
        DataType::Date => ("DATE", "DATE '2026-03-08'", "DATE '2026-11-01'"),
        DataType::Timestamp => (
            "TIMESTAMP",
            "TIMESTAMP '2026-03-08 02:30:00'",
            "TIMESTAMP '2026-11-01 01:30:00'",
        ),
        DataType::Bytes => ("BYTEA", "'\\xdeadbeef'::bytea", "'\\x010203'::bytea"),
        DataType::Uuid => (
            "UUID",
            "'550e8400-e29b-41d4-a716-446655440000'::uuid",
            "'6ba7b810-9dad-11d1-80b4-00c04fd430c8'::uuid",
        ),
        DataType::Timestamptz => (
            "TIMESTAMPTZ",
            "TIMESTAMPTZ '2026-03-08 07:30:00+00'",
            "TIMESTAMPTZ '2026-11-01 05:30:00+00'",
        ),
        DataType::Interval => ("INTERVAL", "INTERVAL '1 mon'", "INTERVAL '30 days'"),
        DataType::Time => ("TIME", "TIME '06:30:15.5'", "TIME '23:59:59'"),
        DataType::Enum(_) => (
            "spill_stage",
            "'alpha'::spill_stage",
            "'gamma'::spill_stage",
        ),
        DataType::Array(_) => ("INTEGER[]", "ARRAY[10, 20]", "ARRAY[20, 30]"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpFamily {
    OrderBy,
    GroupBy,
    Distinct,
    DistinctOn,
    Union,
    SetOp,
    Join2Way,
    RightFullJoin,
    Join3Way,
    Lateral,
    FetchWithTies,
    TypedSpill,
    Window,
    WithRecursive,
    Correlated,
    StringAggDistinct,
    PreAggJoin,
    ProjectSet,
    Combined,
}

struct GeneratedQuery {
    family: OpFamily,
    ordered: bool,
    sql: String,
}

struct ExecOutcome {
    rows: Vec<Vec<Value>>,
    spill_bytes: u64,
    spill_files: u64,
}

fn assert_no_leaks(
    vfs: &SimVfs,
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    seed: u64,
    label: &str,
) {
    assert_eq!(
        pool.used(),
        0,
        "seed={seed}: QueryMemoryPool leaked {} bytes after {label}",
        pool.used()
    );
    let mgr_query = engine.memory_manager().used(MemoryClass::Query);
    assert_eq!(
        mgr_query, 0,
        "seed={seed}: MemoryManager(Query) leaked {mgr_query} bytes after {label}"
    );
    let leftover: Vec<String> = vfs
        .list()
        .expect("vfs list")
        .into_iter()
        .filter(|name| rizzdb_log::checkpoint::is_query_spill_name(name))
        .collect();
    assert!(
        leftover.is_empty(),
        "seed={seed}: leftover query spill files after {label}: {leftover:?}"
    );
}

fn stream_query(engine: &Engine, pool: &Arc<QueryMemoryPool>, sql: &str, seed: u64) -> ExecOutcome {
    stream_query_mode(engine, pool, sql, seed, true)
}

fn stream_query_mode(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    sql: &str,
    seed: u64,
    use_free_allowance: bool,
) -> ExecOutcome {
    let prep =
        prepare_sql(sql).unwrap_or_else(|e| panic!("seed={seed}: prepare failed for `{sql}`: {e}"));
    let stmt = Statement::new().metered(Some(pool));
    let st = Arc::new(if use_free_allowance {
        stmt
    } else {
        stmt.without_free_allowance()
    });
    let ro = engine.begin_read_only();
    let mut rows = Vec::new();
    let (res, prof) = capture(|| {
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    for i in 0..batch.len() {
                        rows.push(batch.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
    });
    drop(ro);
    res.unwrap_or_else(|e| panic!("seed={seed}: stream failed for `{sql}`: {e}"));
    ExecOutcome {
        rows,
        spill_bytes: prof.counter(Counter::SpillBytes),
        spill_files: prof.counter(Counter::SpillFiles),
    }
}

fn insert_chunked(engine: &Engine, table: &str, vals: &[String]) {
    for chunk in vals.chunks(250) {
        execute_sql(
            engine,
            &format!("INSERT INTO {table} VALUES {}", chunk.join(", ")),
        )
        .expect("chunked insert");
    }
}

fn cmp_value_strict(a: &Value, b: &Value) -> std::cmp::Ordering {
    match a.cmp(b) {
        std::cmp::Ordering::Equal => match (a, b) {
            (Value::Decimal(x), Value::Decimal(y)) => x.scale().cmp(&y.scale()),
            _ => std::cmp::Ordering::Equal,
        },
        ord => ord,
    }
}

fn cmp_row_strict(a: &[Value], b: &[Value]) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| {
        for (va, vb) in a.iter().zip(b.iter()) {
            let ord = cmp_value_strict(va, vb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    })
}

fn assert_results_equal(
    seed: u64,
    storage: RowStorage,
    sql: &str,
    ordered: bool,
    generous: &mut [Vec<Value>],
    tight: &mut [Vec<Value>],
) {
    assert_eq!(
        tight.len(),
        generous.len(),
        "seed={seed} ({storage:?}): row count mismatch on `{sql}` (in-memory={}, spilled={})",
        generous.len(),
        tight.len()
    );
    if !ordered {
        generous.sort_by(|a, b| cmp_row_strict(a, b));
        tight.sort_by(|a, b| cmp_row_strict(a, b));
    }
    for (idx, (g, t)) in generous.iter().zip(tight.iter()).enumerate() {
        assert_eq!(
            cmp_row_strict(t, g),
            std::cmp::Ordering::Equal,
            "seed={seed} ({storage:?}): row {idx} mismatch (ordered={ordered}, value or DECIMAL scale) on `{sql}`:\n  in-memory={g:?}\n  spilled  ={t:?}"
        );
    }
}

fn make_blob_text(rng: &mut StdRng, prefix: &str, idx: usize, len: usize) -> String {
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut s = format!("{prefix}-{idx:05}-");
    let c1 = ALPHA[rng.random_range(0..ALPHA.len())] as char;
    let c2 = ALPHA[rng.random_range(0..ALPHA.len())] as char;
    while s.len() < len {
        s.push(c1);
        s.push(c2);
    }
    s.truncate(len);
    s
}

fn build_dataset(
    seed: u64,
    storage: RowStorage,
    scale: SpillScale,
) -> (Arc<SimVfs>, Engine, StdRng) {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x5B11_1E00);
    let vfs = Arc::new(SimVfs::new(seed));
    let mut cfg = EngineConfig {
        row_storage: storage,
        // Low threshold so wide TEXT/BYTEA payloads are genuinely stored out-of-row in `.blb`.
        inline_value_threshold: 128,
        // Keep individual scan batches small so tight query pools exercise multi-run /
        // multi-partition spilling without failing on a single oversized scan chunk.
        stream_batch_rows: 128,
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;
    let engine = Engine::create(vfs.clone(), cfg).expect("create engine");

    execute_sql(
        &engine,
        "CREATE TYPE spill_stage AS ENUM ('alpha', 'beta', 'gamma')",
    )
    .expect("create spill_stage enum");
    {
        let mut all_types: Vec<rizzdb_core::DataType> =
            rizzdb_core::DataType::SCALAR_SAMPLE_TYPES.to_vec();
        all_types.push(rizzdb_core::DataType::Array(
            rizzdb_core::ArrayElemType::Int32,
        ));
        let mut cols = vec!["id INT PRIMARY KEY".to_owned(), "pad TEXT".to_owned()];
        let mut row_a = vec!["1".to_owned(), "'p1'".to_owned()];
        let mut row_b = vec!["2".to_owned(), "'p2'".to_owned()];
        let mut row_n = vec!["3".to_owned(), "NULL".to_owned()];
        for (idx, dt) in all_types.into_iter().enumerate() {
            let (ddl_ty, lit_a, lit_b) = spill_oracle_type_fixture(dt);
            cols.push(format!("c{idx} {ddl_ty}"));
            row_a.push(lit_a.to_owned());
            row_b.push(lit_b.to_owned());
            row_n.push("NULL".to_owned());
        }
        execute_sql(
            &engine,
            &format!("CREATE TABLE t_all_types ({})", cols.join(", ")),
        )
        .expect("create t_all_types");
        execute_sql(
            &engine,
            &format!(
                "INSERT INTO t_all_types VALUES ({}), ({}), ({})",
                row_a.join(", "),
                row_b.join(", "),
                row_n.join(", ")
            ),
        )
        .expect("seed t_all_types");
    }
    execute_sql(
        &engine,
        "CREATE TABLE t_main (id INT PRIMARY KEY, grp INT, tag TEXT, amt DECIMAL(12, 2), body TEXT, raw BYTEA, flag BOOL, stage spill_stage, tod TIME, dur INTERVAL, ts_tz TIMESTAMPTZ)",
    )
    .expect("create t_main");
    execute_sql(
        &engine,
        "CREATE TABLE t_right (id INT PRIMARY KEY, k INT, label TEXT, weight DECIMAL(10, 2), payload TEXT)",
    )
    .expect("create t_right");
    execute_sql(
        &engine,
        "CREATE TABLE t_third (id INT PRIMARY KEY, k INT, note TEXT)",
    )
    .expect("create t_third");

    let key_domain = (scale.main_rows / 4).max(32) as i64;
    let null_mod = rng.random_range(7..=15) as usize;
    let skew_hot_key = rng.random_range(1..=5) as i64;
    let stages = [
        "'alpha'::spill_stage",
        "'beta'::spill_stage",
        "'gamma'::spill_stage",
    ];
    let tods = [
        "TIME '00:00:00'",
        "TIME '08:15:30.25'",
        "TIME '14:45:00'",
        "TIME '23:59:59'",
    ];
    let durs = [
        "INTERVAL '1 mon'",
        "INTERVAL '30 days'",
        "INTERVAL '720:00:00'",
        "INTERVAL '2 days 03:04:05'",
    ];
    let tstzs = [
        "TIMESTAMPTZ '2026-03-08 07:30:00+00'",
        "TIMESTAMPTZ '2026-06-15 18:45:00+00'",
        "TIMESTAMPTZ '2026-11-01 05:30:00+00'",
        "TIMESTAMPTZ '2026-12-31 23:30:00+00'",
    ];

    let mut main_vals = Vec::with_capacity(scale.main_rows);
    for i in 0..scale.main_rows {
        let grp_sql = if i % null_mod == 0 {
            "NULL".to_owned()
        } else if i % 41 == 0 {
            skew_hot_key.to_string()
        } else {
            rng.random_range(0..key_domain).to_string()
        };
        let tag_sql = if i % (null_mod + 2) == 0 {
            "NULL".to_owned()
        } else {
            format!("'tag-{:04}'", rng.random_range(0..key_domain))
        };
        let amt_sql = if i % 13 == 0 {
            "NULL".to_owned()
        } else {
            let cents: i64 = rng.random_range(-50_000..=50_000);
            let sign = if cents < 0 { "-" } else { "" };
            let abs = cents.unsigned_abs();
            format!("DECIMAL '{sign}{}.{:02}'", abs / 100, abs % 100)
        };
        let body_sql = if i % 19 == 0 {
            "NULL".to_owned()
        } else {
            format!("'{}'", make_blob_text(&mut rng, "mb", i, scale.blob_bytes))
        };
        let raw_hex = format!(
            "{:08x}{}",
            i as u32,
            "ab".repeat((scale.blob_bytes / 2).max(90))
        );
        let flag_sql = match i % 5 {
            0 => "NULL",
            1 | 2 => "TRUE",
            _ => "FALSE",
        };
        let stage_sql = if i % 17 == 0 {
            "NULL"
        } else {
            stages[i % stages.len()]
        };
        let tod_sql = if i % 11 == 0 {
            "NULL"
        } else {
            tods[i % tods.len()]
        };
        let dur_sql = if i % 13 == 0 {
            "NULL"
        } else {
            durs[i % durs.len()]
        };
        let tstz_sql = if i % 15 == 0 {
            "NULL"
        } else {
            tstzs[i % tstzs.len()]
        };
        main_vals.push(format!(
            "({i}, {grp_sql}, {tag_sql}, {amt_sql}, {body_sql}, '\\x{raw_hex}'::bytea, {flag_sql}, {stage_sql}, {tod_sql}, {dur_sql}, {tstz_sql})"
        ));
    }
    insert_chunked(&engine, "t_main", &main_vals);

    let mut right_vals = Vec::with_capacity(scale.right_rows);
    for i in 0..scale.right_rows {
        let k_sql = if i % 9 == 0 {
            "NULL".to_owned()
        } else if i % 37 == 0 {
            skew_hot_key.to_string()
        } else {
            rng.random_range(0..(key_domain + 20)).to_string()
        };
        let label_sql = if i % 11 == 0 {
            "NULL".to_owned()
        } else {
            format!("'tag-{:04}'", rng.random_range(0..key_domain))
        };
        let weight_cents: i64 = rng.random_range(-20_000..=20_000);
        let sign = if weight_cents < 0 { "-" } else { "" };
        let abs = weight_cents.unsigned_abs();
        let weight_sql = format!("DECIMAL '{sign}{}.{:02}'", abs / 100, abs % 100);
        let payload = make_blob_text(&mut rng, "rb", i, scale.blob_bytes);
        right_vals.push(format!(
            "({i}, {k_sql}, {label_sql}, {weight_sql}, '{payload}')"
        ));
    }
    insert_chunked(&engine, "t_right", &right_vals);

    let mut third_vals = Vec::with_capacity(scale.third_rows);
    for i in 0..scale.third_rows {
        let k_sql = if i % 8 == 0 {
            "NULL".to_owned()
        } else {
            rng.random_range(0..key_domain).to_string()
        };
        let note = make_blob_text(&mut rng, "tb", i, scale.blob_bytes);
        third_vals.push(format!("({i}, {k_sql}, '{note}')"));
    }
    insert_chunked(&engine, "t_third", &third_vals);

    // Checkpoint so flushed runs + `.blb` out-of-row blob files are exercised on reads.
    engine.checkpoint().expect("checkpoint dataset");
    let has_blob_files = vfs
        .list()
        .expect("vfs list")
        .iter()
        .any(|name| name.ends_with(".blb"));
    assert!(
        has_blob_files,
        "seed={seed} ({storage:?}): expected `.blb` out-of-row files after checkpoint"
    );

    (vfs, engine, rng)
}

#[derive(Clone, Copy)]
enum WindowSpecGroup {
    /// `ORDER BY body DESC NULLS LAST, id ASC` (single large spilled partition with wide rows).
    WideOrder,
    /// `ORDER BY grp ASC NULLS FIRST` (peer-group ties + NULL peers).
    PeerOrder,
    /// `PARTITION BY grp ORDER BY amt ASC NULLS FIRST, id ASC` (multi-partition).
    Partitioned,
}

/// Compile-time exhaustive mapping from every [`WindowFunc`] variant (no `_ =>` wildcard) to its
/// spill-equivalence SQL expression(s) grouped by shared `OVER (...)` specification. Adding a new
/// [`WindowFunc`] variant forces adding a matching spill oracle expression here.
fn window_func_spill_exprs(func: WindowFunc) -> Vec<(WindowSpecGroup, &'static str)> {
    match func {
        WindowFunc::RowNumber => vec![(
            WindowSpecGroup::WideOrder,
            "ROW_NUMBER() OVER (ORDER BY body DESC NULLS LAST, id ASC) AS rn",
        )],
        WindowFunc::Rank => vec![(
            WindowSpecGroup::PeerOrder,
            "RANK() OVER (ORDER BY grp ASC NULLS FIRST) AS rnk",
        )],
        WindowFunc::DenseRank => vec![(
            WindowSpecGroup::PeerOrder,
            "DENSE_RANK() OVER (ORDER BY grp ASC NULLS FIRST) AS drnk",
        )],
        WindowFunc::PercentRank => vec![(
            WindowSpecGroup::PeerOrder,
            "PERCENT_RANK() OVER (ORDER BY grp ASC NULLS FIRST) AS prnk",
        )],
        WindowFunc::CumeDist => vec![(
            WindowSpecGroup::PeerOrder,
            "CUME_DIST() OVER (ORDER BY grp ASC NULLS FIRST) AS cdist",
        )],
        WindowFunc::Ntile => vec![(
            WindowSpecGroup::WideOrder,
            "NTILE(7) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS bkt",
        )],
        WindowFunc::Lag => vec![
            (
                WindowSpecGroup::WideOrder,
                "LAG(amt, 3) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS lg3",
            ),
            (
                WindowSpecGroup::WideOrder,
                "LAG(amt, 0) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS lg0",
            ),
            (
                WindowSpecGroup::WideOrder,
                "LAG(amt, -2) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS lg_neg",
            ),
            // Huge and `i64::MAX` offsets must stream in O(1) RAM without OOM/overflow.
            (
                WindowSpecGroup::WideOrder,
                "LAG(amt, 9223372036854775807, DECIMAL '-1.00') OVER (ORDER BY body DESC NULLS LAST, id ASC) AS lg_max",
            ),
            (
                WindowSpecGroup::WideOrder,
                "LAG(amt, NULL) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS lg_null",
            ),
        ],
        WindowFunc::Lead => vec![
            (
                WindowSpecGroup::WideOrder,
                "LEAD(amt, 3) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS ld3",
            ),
            (
                WindowSpecGroup::WideOrder,
                "LEAD(amt, -2) OVER (ORDER BY body DESC NULLS LAST, id ASC) AS ld_neg",
            ),
            (
                WindowSpecGroup::WideOrder,
                "LEAD(amt, 9223372036854775807, DECIMAL '-2.00') OVER (ORDER BY body DESC NULLS LAST, id ASC) AS ld_max",
            ),
        ],
        WindowFunc::FirstValue => vec![(
            WindowSpecGroup::WideOrder,
            "FIRST_VALUE(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS fv",
        )],
        WindowFunc::LastValue => vec![
            (
                WindowSpecGroup::WideOrder,
                "LAST_VALUE(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS lv_row",
            ),
            (
                WindowSpecGroup::PeerOrder,
                "LAST_VALUE(amt) OVER (ORDER BY grp ASC NULLS FIRST RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS lv_peer",
            ),
        ],
        WindowFunc::NthValue => vec![
            (
                WindowSpecGroup::WideOrder,
                "NTH_VALUE(amt, 5) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS nv_all",
            ),
            (
                WindowSpecGroup::PeerOrder,
                "NTH_VALUE(amt, 3) OVER (ORDER BY grp ASC NULLS FIRST RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS nv_peer",
            ),
        ],
        WindowFunc::Agg(AggFunc::Sum) => vec![(
            WindowSpecGroup::WideOrder,
            "SUM(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING) AS win_sum",
        )],
        WindowFunc::Agg(AggFunc::Avg) => vec![(
            WindowSpecGroup::Partitioned,
            "AVG(amt) OVER (PARTITION BY grp ORDER BY amt ASC NULLS FIRST, id ASC) AS grp_avg",
        )],
        WindowFunc::Agg(AggFunc::Min) => vec![(
            // Exercises metered `MonotonicDeque` over spilled sliding `MIN`.
            WindowSpecGroup::WideOrder,
            "MIN(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN 4 PRECEDING AND 4 FOLLOWING) AS win_min",
        )],
        WindowFunc::Agg(AggFunc::Max) => vec![(
            // Exercises metered `MonotonicDeque` over spilled sliding `MAX`.
            WindowSpecGroup::WideOrder,
            "MAX(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN 4 PRECEDING AND 4 FOLLOWING) AS win_max",
        )],
        WindowFunc::Agg(AggFunc::Count) => vec![
            // Exercises spilled `RANGE` and `GROUPS` peer-group frames.
            (
                WindowSpecGroup::PeerOrder,
                "COUNT(*) OVER (ORDER BY grp ASC NULLS FIRST RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rng_cnt",
            ),
            (
                WindowSpecGroup::PeerOrder,
                "COUNT(amt) OVER (ORDER BY grp ASC NULLS FIRST GROUPS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS grp_cnt",
            ),
        ],
        WindowFunc::Agg(
            AggFunc::CountDistinct
            | AggFunc::SumDistinct
            | AggFunc::AvgDistinct
            | AggFunc::BoolAnd
            | AggFunc::BoolOr
            | AggFunc::ArrayAgg
            | AggFunc::ArrayAggDistinct
            | AggFunc::StringAgg
            | AggFunc::StringAggDistinct
            | AggFunc::JsonbAgg
            | AggFunc::JsonbAggDistinct
            | AggFunc::JsonbObjectAgg
            | AggFunc::StddevSamp
            | AggFunc::StddevSampDistinct
            | AggFunc::StddevPop
            | AggFunc::StddevPopDistinct
            | AggFunc::VarSamp
            | AggFunc::VarSampDistinct
            | AggFunc::VarPop
            | AggFunc::VarPopDistinct
            | AggFunc::PercentileCont
            | AggFunc::PercentileDisc,
        ) => vec![],
    }
}

fn all_window_func_spill_queries() -> Vec<GeneratedQuery> {
    let variants = [
        WindowFunc::RowNumber,
        WindowFunc::Rank,
        WindowFunc::DenseRank,
        WindowFunc::PercentRank,
        WindowFunc::CumeDist,
        WindowFunc::Ntile,
        WindowFunc::Lag,
        WindowFunc::Lead,
        WindowFunc::FirstValue,
        WindowFunc::LastValue,
        WindowFunc::NthValue,
        WindowFunc::Agg(AggFunc::Count),
        WindowFunc::Agg(AggFunc::Sum),
        WindowFunc::Agg(AggFunc::Avg),
        WindowFunc::Agg(AggFunc::Min),
        WindowFunc::Agg(AggFunc::Max),
    ];
    let mut wide_exprs = Vec::new();
    let mut peer_exprs = Vec::new();
    let mut part_exprs = Vec::new();
    for v in variants {
        for (grp, expr) in window_func_spill_exprs(v) {
            match grp {
                WindowSpecGroup::WideOrder => wide_exprs.push(expr),
                WindowSpecGroup::PeerOrder => peer_exprs.push(expr),
                WindowSpecGroup::Partitioned => part_exprs.push(expr),
            }
        }
    }
    vec![
        GeneratedQuery {
            family: OpFamily::Window,
            ordered: true,
            sql: format!(
                "SELECT id, grp, body, {} FROM t_main ORDER BY id ASC",
                wide_exprs.join(", ")
            ),
        },
        GeneratedQuery {
            family: OpFamily::Window,
            ordered: true,
            sql: format!(
                "SELECT id, grp, body, {} FROM t_main ORDER BY id ASC",
                peer_exprs.join(", ")
            ),
        },
        GeneratedQuery {
            family: OpFamily::Window,
            ordered: true,
            sql: format!(
                "SELECT id, grp, body, {} FROM t_main ORDER BY id ASC",
                part_exprs.join(", ")
            ),
        },
    ]
}

fn generate_queries(rng: &mut StdRng, count: usize) -> Vec<GeneratedQuery> {
    // Baseline queries guaranteeing every spilling operator family runs at least once per seed.
    let mut queries = vec![
        GeneratedQuery {
            family: OpFamily::OrderBy,
            ordered: true,
            sql: "SELECT id, grp, amt, length(body), octet_length(raw), body FROM t_main ORDER BY amt DESC NULLS FIRST, body ASC NULLS LAST, id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::GroupBy,
            ordered: false,
            sql: "SELECT body, grp, COUNT(*), COUNT(DISTINCT tag), SUM(amt), AVG(amt), MIN(amt), MAX(amt) FROM t_main GROUP BY body, grp".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Distinct,
            ordered: false,
            sql: "SELECT DISTINCT grp, tag, amt, body FROM t_main".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Union,
            ordered: false,
            sql: "SELECT grp, tag, amt, body FROM t_main UNION SELECT k, label, weight, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join2Way,
            ordered: false,
            sql: "SELECT l.id, r.id, l.amt, r.weight, l.body, r.payload FROM t_main l INNER JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join2Way,
            ordered: false,
            sql: "SELECT l.id, r.id, l.amt, r.weight, l.body, r.payload FROM t_main l LEFT JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join3Way,
            ordered: true,
            sql: "SELECT l.grp, COUNT(*), SUM(l.amt), MIN(m.note) FROM t_main l INNER JOIN t_right r ON l.grp = r.k LEFT JOIN t_third m ON r.k = m.k GROUP BY l.grp ORDER BY l.grp ASC NULLS LAST".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Combined,
            ordered: true,
            sql: "SELECT DISTINCT l.grp, l.amt, l.body FROM t_main l LEFT JOIN t_right r ON l.grp = r.k ORDER BY l.amt ASC NULLS LAST, l.body DESC NULLS FIRST, l.grp ASC NULLS LAST LIMIT 120 OFFSET 15".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::WithRecursive,
            ordered: true,
            sql: "WITH RECURSIVE r(n, payload) AS (SELECT 1, body FROM t_main WHERE id = 1 UNION ALL SELECT n + 1, payload FROM r WHERE n < 450) SELECT n, length(payload) FROM r ORDER BY n ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::WithRecursive,
            ordered: true,
            sql: "WITH RECURSIVE r(n, payload) AS (SELECT 1, body FROM t_main WHERE id = 1 UNION SELECT CASE WHEN n < 420 THEN n + 1 ELSE 1 END, payload FROM r) SELECT n, length(payload) FROM r ORDER BY n ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::SetOp,
            ordered: false,
            sql: "SELECT grp, tag, body FROM t_main INTERSECT SELECT k, label, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::SetOp,
            ordered: false,
            sql: "SELECT grp, tag, body FROM t_main EXCEPT SELECT k, label, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::RightFullJoin,
            ordered: false,
            sql: "SELECT l.id, r.id, l.body, r.payload FROM t_main l FULL OUTER JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Correlated,
            ordered: true,
            sql: "SELECT l.id, l.grp, (SELECT COUNT(*) FROM t_right r WHERE r.k = l.grp) AS match_cnt, length(l.body) FROM t_main l ORDER BY l.body DESC NULLS LAST, l.id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::StringAggDistinct,
            ordered: false,
            sql: "SELECT grp, STRING_AGG(DISTINCT body, '|' ORDER BY body) FROM t_main GROUP BY grp".to_owned(),
        },
        // Star-schema PreAggJoin reagg: generous pool uses PreAggJoin, tight pool falls back cleanly.
        GeneratedQuery {
            family: OpFamily::PreAggJoin,
            ordered: false,
            sql: "SELECT d.note, COUNT(*), SUM(f.amt), AVG(f.amt) FROM t_main f INNER JOIN t_third d ON d.id = f.grp GROUP BY d.note".to_owned(),
        },
        // Wide-row ProjectSet SRF expansion + sort: verifies `ProjectSetIter::next` stays bounded
        // by `OUT_BATCH_BYTES` and `QueryMemoryPool` under tight memory.
        GeneratedQuery {
            family: OpFamily::ProjectSet,
            ordered: true,
            sql: "SELECT id, body, generate_series(1, 2) AS gs FROM t_main ORDER BY body DESC NULLS LAST, id ASC, gs ASC".to_owned(),
        },
        // Spilled DISTINCT ON over wide rows carrying ENUM and INTERVAL payloads.
        GeneratedQuery {
            family: OpFamily::DistinctOn,
            ordered: true,
            sql: "SELECT DISTINCT ON (body) body, id, grp, stage, dur FROM t_main ORDER BY body ASC NULLS LAST, amt DESC NULLS LAST, id ASC".to_owned(),
        },
        // Spilled LATERAL join + outer sort over wide rows.
        GeneratedQuery {
            family: OpFamily::Lateral,
            ordered: true,
            sql: "SELECT l.id, l.body, lat.max_w FROM t_main l LEFT JOIN LATERAL (SELECT MAX(r.weight) AS max_w FROM t_right r WHERE r.k = l.grp) lat ON TRUE ORDER BY l.body DESC NULLS LAST, l.id ASC".to_owned(),
        },
        // Spilled FETCH FIRST ... ROWS WITH TIES over peer ties with wide payload.
        GeneratedQuery {
            family: OpFamily::FetchWithTies,
            ordered: false,
            sql: "SELECT id, grp, body, stage, tod FROM t_main ORDER BY grp ASC NULLS LAST FETCH FIRST 45 ROWS WITH TIES".to_owned(),
        },
        // Spilled typed sort with row constructor predicate and INTERVAL/TIME/ENUM/TIMESTAMPTZ keys.
        GeneratedQuery {
            family: OpFamily::TypedSpill,
            ordered: true,
            sql: "SELECT id, grp, body, stage, tod, dur, ts_tz FROM t_main WHERE (grp, id) >= (0, 0) OR grp IS NULL ORDER BY dur ASC NULLS LAST, tod DESC NULLS FIRST, stage ASC NULLS LAST, ts_tz ASC NULLS LAST, body ASC NULLS LAST, id ASC".to_owned(),
        },
    ];
    queries.extend(all_window_func_spill_queries());

    let order_cols = [
        "grp", "tag", "amt", "body", "flag", "stage", "tod", "dur", "ts_tz",
    ];
    let dirs = ["ASC", "DESC"];
    let nulls = ["NULLS FIRST", "NULLS LAST"];

    while queries.len() < count {
        match rng.random_range(0..7) {
            0 => {
                let c1 = order_cols[rng.random_range(0..order_cols.len())];
                let c2 = order_cols[rng.random_range(0..order_cols.len())];
                let d1 = dirs[rng.random_range(0..2)];
                let d2 = dirs[rng.random_range(0..2)];
                let n1 = nulls[rng.random_range(0..2)];
                let n2 = nulls[rng.random_range(0..2)];
                let limit = if rng.random_bool(0.5) {
                    format!(
                        " LIMIT {} OFFSET {}",
                        rng.random_range(20..250),
                        rng.random_range(0..80)
                    )
                } else {
                    String::new()
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::OrderBy,
                    ordered: true,
                    sql: format!(
                        "SELECT id, grp, tag, amt, body, raw FROM t_main ORDER BY {c1} {d1} {n1}, {c2} {d2} {n2}, id ASC{limit}"
                    ),
                });
            }
            1 => {
                let having = if rng.random_bool(0.5) {
                    " HAVING COUNT(*) >= 1"
                } else {
                    ""
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::GroupBy,
                    ordered: false,
                    sql: format!(
                        "SELECT body, flag, COUNT(*), SUM(amt), AVG(amt), MIN(tag), MAX(tag) FROM t_main GROUP BY body, flag{having}"
                    ),
                });
            }
            2 => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Distinct,
                    ordered: false,
                    sql: "SELECT DISTINCT body, raw, flag FROM t_main".to_owned(),
                });
            }
            3 => {
                let union_kw = if rng.random_bool(0.5) {
                    "UNION"
                } else {
                    "UNION ALL"
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::Union,
                    ordered: false,
                    sql: format!(
                        "SELECT grp, body FROM t_main {union_kw} SELECT k, payload FROM t_right UNION SELECT k, note FROM t_third"
                    ),
                });
            }
            4 => {
                let join_kw = if rng.random_bool(0.5) {
                    "INNER JOIN"
                } else {
                    "LEFT JOIN"
                };
                let d = dirs[rng.random_range(0..2)];
                let n = nulls[rng.random_range(0..2)];
                queries.push(GeneratedQuery {
                    family: OpFamily::Join2Way,
                    ordered: true,
                    sql: format!(
                        "SELECT l.id, r.id, l.amt, r.weight, l.body FROM t_main l {join_kw} t_right r ON l.grp = r.k AND l.tag = r.label ORDER BY l.amt {d} {n}, l.id ASC, r.id ASC NULLS LAST"
                    ),
                });
            }
            5 => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Join3Way,
                    ordered: false,
                    sql: "SELECT l.id, r.id, m.id, l.body, m.note FROM t_main l INNER JOIN t_right r ON l.grp = r.k INNER JOIN t_third m ON r.k = m.k".to_owned(),
                });
            }
            _ => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Combined,
                    ordered: true,
                    sql: "SELECT l.body, COUNT(*), SUM(l.amt) FROM t_main l LEFT JOIN t_right r ON l.grp = r.k GROUP BY l.body ORDER BY l.body DESC NULLS FIRST LIMIT 100".to_owned(),
                });
            }
        }
    }

    queries
}

fn verify_cancel_and_error_cleanup(
    vfs: &SimVfs,
    engine: &Engine,
    generous_pool: &Arc<QueryMemoryPool>,
    tight_pool: &Arc<QueryMemoryPool>,
    seed: u64,
    use_free_allowance: bool,
) {
    let make_stmt = |pool: &Arc<QueryMemoryPool>| {
        let s = Statement::new().metered(Some(pool));
        if use_free_allowance {
            s
        } else {
            s.without_free_allowance()
        }
    };
    // 1. Mid-stream cancellation of a spilling sort releases all MemoryManager bytes and spill files.
    let cancel = Arc::new(AtomicBool::new(false));
    let st = Arc::new(make_stmt(tight_pool).with_cancel_flag(cancel.clone()));
    let prep = prepare_sql("SELECT id, body, raw FROM t_main ORDER BY body DESC, id ASC").unwrap();
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if matches!(item, StreamItem::Batch(_)) {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(())
            })
        })
        .unwrap_err();
    drop(ro);
    assert!(
        err.to_string().to_lowercase().contains("cancel"),
        "seed={seed}: expected cancel error, got {err:?}"
    );
    assert_no_leaks(vfs, engine, tight_pool, seed, "cancelled spilling sort");

    // 2. Runtime error (division by zero) during a spilling ORDER BY / JOIN cleans up cleanly.
    let st_err = Arc::new(make_stmt(tight_pool));
    let err_prep = prepare_sql(
        "SELECT l.id, 1 / (l.id - l.id), l.body, r.payload FROM t_main l INNER JOIN t_right r ON l.grp = r.k ORDER BY l.body DESC",
    )
    .unwrap();
    let ro2 = engine.begin_read_only();
    let run_res = st_err.run(&ro2, || err_prep.stream_query(&ro2, &[], |_| Ok(())));
    drop(ro2);
    assert!(
        run_res.is_err(),
        "seed={seed}: expected division-by-zero error on spilling join+sort"
    );
    assert_no_leaks(vfs, engine, tight_pool, seed, "errored spilling join+sort");

    // 3. Live Reservation retention: while consuming an in-memory window stream, `generous_pool.used()`
    //    must remain > 0 across batches (proving `PartitionOut::InMem` retains its `Reservation`
    //    until the iterator finishes) and drop to 0 once the stream completes.
    let st_live = Arc::new(make_stmt(generous_pool));
    let win_prep = prepare_sql(
        "SELECT id, body, SUM(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC) FROM t_main",
    )
    .unwrap();
    let ro3 = engine.begin_read_only();
    let mut saw_live_reservation = false;
    st_live
        .run(&ro3, || {
            win_prep.stream_query(&ro3, &[], |item| {
                if matches!(item, StreamItem::Batch(_)) && generous_pool.used() > 0 {
                    saw_live_reservation = true;
                }
                Ok(())
            })
        })
        .expect("live reservation window query");
    drop(ro3);
    assert!(
        saw_live_reservation,
        "seed={seed}: expected live QueryMemoryPool reservation (> 0 bytes) during window stream"
    );
    assert_no_leaks(
        vfs,
        engine,
        generous_pool,
        seed,
        "live reservation window stream",
    );
}

/// Runs one seeded spill-equivalence and `MemoryManager` differential pass on `storage`.
pub fn run_spill_equivalence_seed(seed: u64, storage: RowStorage, scale: SpillScale) {
    let (vfs, engine, mut rng) = build_dataset(seed, storage, scale);
    let mgr = engine.memory_manager();
    let generous_pool = QueryMemoryPool::with_manager(256 << 20, mgr.clone());
    let tight_pool = QueryMemoryPool::with_manager(scale.tight_pool_bytes, mgr);

    let queries = generate_queries(&mut rng, scale.query_count);
    let mut spilled_families = std::collections::BTreeSet::new();

    for q in &queries {
        let mut gen_out = stream_query_mode(
            &engine,
            &generous_pool,
            &q.sql,
            seed,
            scale.use_free_allowance,
        );
        assert_eq!(
            gen_out.spill_bytes, 0,
            "seed={seed} ({storage:?}): generous 256 MiB pool unexpectedly spilled on `{}`",
            q.sql
        );
        assert_no_leaks(&vfs, &engine, &generous_pool, seed, &q.sql);

        let mut tight_out =
            stream_query_mode(&engine, &tight_pool, &q.sql, seed, scale.use_free_allowance);
        assert_no_leaks(&vfs, &engine, &tight_pool, seed, &q.sql);

        assert_results_equal(
            seed,
            storage,
            &q.sql,
            q.ordered,
            &mut gen_out.rows,
            &mut tight_out.rows,
        );

        if tight_out.spill_bytes > 0 && tight_out.spill_files > 0 {
            spilled_families.insert(format!("{:?}", q.family));
        }
    }

    for required in [
        "OrderBy",
        "GroupBy",
        "Distinct",
        "DistinctOn",
        "Union",
        "SetOp",
        "Join2Way",
        "RightFullJoin",
        "Lateral",
        "FetchWithTies",
        "TypedSpill",
        "Window",
        "WithRecursive",
    ] {
        assert!(
            spilled_families.contains(required),
            "seed={seed} ({storage:?}): tight pool ({} B) failed to force spill for operator family `{required}` (spilled={spilled_families:?})",
            scale.tight_pool_bytes
        );
    }

    verify_cancel_and_error_cleanup(
        &vfs,
        &engine,
        &generous_pool,
        &tight_pool,
        seed,
        scale.use_free_allowance,
    );
}

/// Verifies `PreAggJoin` soft-reserve fallback (both `should_use` upfront rejection and `try_run`
/// wide-row `prescan_dim` fallback) to Grace hash join + spilled aggregate, plus `MonotonicDeque`
/// `Reservation` budget enforcement with zero leaks on `storage`.
#[allow(dead_code)]
pub fn run_pre_agg_join_fallback_and_monotonic_deque_budget(seed: u64, storage: RowStorage) {
    let vfs = Arc::new(SimVfs::new(seed));
    let mut cfg = EngineConfig {
        row_storage: storage,
        inline_value_threshold: 128,
        stream_batch_rows: 128,
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;
    let engine = Engine::create(vfs.clone(), cfg).expect("create engine");
    let mgr = engine.memory_manager();
    let generous_pool = QueryMemoryPool::with_manager(256 << 20, mgr.clone());

    // 1. PreAggJoin reagg:
    //    (a) `should_use` fallback when estimated working set exceeds `FREE_BYTES + pool` (500 dim
    //        rows × 4 fan-in = 2,000 fact rows), verified via EXPLAIN + spilled execution parity.
    execute_sql(
        &engine,
        "CREATE TABLE t_paj_dim (id INT PRIMARY KEY, grp_txt TEXT)",
    )
    .expect("create t_paj_dim");
    execute_sql(
        &engine,
        "CREATE TABLE t_paj_fact (id INT PRIMARY KEY, dim_id INT, v INT)",
    )
    .expect("create t_paj_fact");
    let pad = "p".repeat(600);
    let dim_vals: Vec<String> = (0..500).map(|i| format!("({i}, '{pad}-{i:04}')")).collect();
    insert_chunked(&engine, "t_paj_dim", &dim_vals);
    let fact_vals: Vec<String> = (0..2_000)
        .map(|i| format!("({i}, {}, {})", i % 500, (i * 7) % 100))
        .collect();
    insert_chunked(&engine, "t_paj_fact", &fact_vals);

    let paj_sql = "SELECT d.grp_txt, COUNT(*), SUM(f.v), AVG(f.v) FROM t_paj_fact f INNER JOIN t_paj_dim d ON d.id = f.dim_id GROUP BY d.grp_txt";
    let gen_explain = execute_sql(&engine, &format!("EXPLAIN {paj_sql}")).expect("explain paj");
    let gen_plan = format!("{gen_explain:?}");
    assert!(
        gen_plan.contains("PreAggJoin"),
        "seed={seed} ({storage:?}): expected PreAggJoin under generous pool, got {gen_plan}"
    );
    let mut gen_out = stream_query(&engine, &generous_pool, paj_sql, seed);
    assert_no_leaks(&vfs, &engine, &generous_pool, seed, "generous PreAggJoin");

    let very_tight = QueryMemoryPool::with_manager(256 * 1024, mgr.clone());
    let tight_stmt = Arc::new(Statement::new().metered(Some(&very_tight)));
    let tight_explain_res =
        rizzdb_query::execute_sql_with(&engine, &format!("EXPLAIN {paj_sql}"), &tight_stmt)
            .expect("tight explain");
    let tight_plan = format!("{tight_explain_res:?}");
    assert!(
        !tight_plan.contains("PreAggJoin"),
        "seed={seed} ({storage:?}): expected PreAggJoin to fall back under 256 KiB pool, got {tight_plan}"
    );
    assert_no_leaks(&vfs, &engine, &very_tight, seed, "tight PreAggJoin EXPLAIN");

    let mut tight_out = stream_query(&engine, &very_tight, paj_sql, seed);
    assert!(
        tight_out.spill_bytes > 0 && tight_out.spill_files > 0,
        "seed={seed} ({storage:?}): expected tight 256 KiB PreAggJoin fallback to spill"
    );
    assert_results_equal(
        seed,
        storage,
        paj_sql,
        false,
        &mut gen_out.rows,
        &mut tight_out.rows,
    );
    assert_no_leaks(
        &vfs,
        &engine,
        &very_tight,
        seed,
        "tight PreAggJoin fallback",
    );

    //    (b) Defense-in-depth `try_run` fallback when row-count estimate is small (300 dim rows)
    //        but wide TEXT payloads (~1.4 KiB each) overflow the pool during `prescan_dim`.
    execute_sql(
        &engine,
        "CREATE TABLE t_paj_wide_dim (id INT PRIMARY KEY, wide TEXT)",
    )
    .expect("create t_paj_wide_dim");
    execute_sql(
        &engine,
        "CREATE TABLE t_paj_wide_fact (id INT PRIMARY KEY, dim_id INT, v INT)",
    )
    .expect("create t_paj_wide_fact");
    let wide_pad = "w".repeat(1_400);
    let wide_dim_vals: Vec<String> = (0..300)
        .map(|i| format!("({i}, '{wide_pad}-{i:04}')"))
        .collect();
    insert_chunked(&engine, "t_paj_wide_dim", &wide_dim_vals);
    let wide_fact_vals: Vec<String> = (0..1_200)
        .map(|i| format!("({i}, {}, {})", i % 300, i % 50))
        .collect();
    insert_chunked(&engine, "t_paj_wide_fact", &wide_fact_vals);

    let wide_sql = "SELECT d.wide, COUNT(*), SUM(f.v) FROM t_paj_wide_fact f INNER JOIN t_paj_wide_dim d ON d.id = f.dim_id GROUP BY d.wide";
    let mut wide_gen = stream_query(&engine, &generous_pool, wide_sql, seed);
    assert_no_leaks(
        &vfs,
        &engine,
        &generous_pool,
        seed,
        "generous wide PreAggJoin",
    );
    let mut wide_tight = stream_query(&engine, &very_tight, wide_sql, seed);
    assert!(
        wide_tight.spill_bytes > 0 && wide_tight.spill_files > 0,
        "seed={seed} ({storage:?}): expected wide-dim PreAggJoin try_run fallback to spill"
    );
    assert_results_equal(
        seed,
        storage,
        wide_sql,
        false,
        &mut wide_gen.rows,
        &mut wide_tight.rows,
    );
    assert_no_leaks(&vfs, &engine, &very_tight, seed, "wide PreAggJoin fallback");

    // 2. Metered MonotonicDeque: sliding MAX over strictly descending wide TEXT values (`grp_txt`)
    //    keeps all 500 rows queued in the deque (~300 KiB > `FREE_BYTES + 16 KiB`), failing cleanly
    //    with `MemoryBudgetExceeded` (not OOM) and leaking 0 bytes.
    let tiny_pool = QueryMemoryPool::with_manager(16 * 1024, mgr);
    let dq_sql = "SELECT id, MAX(grp_txt) OVER (ORDER BY grp_txt DESC NULLS LAST ROWS BETWEEN 500 PRECEDING AND 500 FOLLOWING) FROM t_paj_dim";
    let prep = prepare_sql(dq_sql).expect("prepare sliding MAX(grp_txt)");
    let st = Arc::new(Statement::new().metered(Some(&tiny_pool)));
    let ro = engine.begin_read_only();
    let res = st.run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())));
    drop(ro);
    assert!(
        matches!(res, Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })),
        "seed={seed} ({storage:?}): expected MemoryBudgetExceeded from metered MonotonicDeque on tiny 16 KiB pool, got {res:?}"
    );
    assert_no_leaks(
        &vfs,
        &engine,
        &tiny_pool,
        seed,
        "tiny MonotonicDeque budget",
    );
}
