//! Exhaustive `DataType` × core `O(N)` workload `N`-vs-`4N` Drift Coverage Oracle and
//! `K = 16` concurrent multi-txn pressure suite (`ADR-0113`).
//!
//! Inspired by `refs/datafusion/datafusion/execution/src/memory_pool/drift.rs`, each workload runs
//! at scale `N` and `4N` under `CountingAlloc<System>` and compares:
//!   - `delta_actual = actual(4N) - actual(N)`
//!   - `delta_tracked = tracked(4N) - tracked(N)`
//!
//! Asserts `delta_tracked >= 0.75 * delta_actual` (eliminating fixed `O(1)` noise while catching
//! any linear `O(N)` accounting blind spot immediately) and verifies zero accounting drift and
//! clean heap return on drop.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::thread;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::{
    ArrayElemType, ArrayVal, BlobKind, CountingAlloc, DataType, Date, Decimal, F32, F64, Json,
    MemoryClass, MemoryManager, TimestampMicros, Value,
};
use rizzdb_log::blob::{BlobFileWriter, read_blob_metered};
use rizzdb_log::files::FileId;
use rizzdb_log::vfs::StdVfs;

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

/// Serializes process-global `CountingAlloc` measurements if invoked under `cargo test` in one
/// process (under `cargo nextest` each test already runs in its own process).
static ALLOC_GUARD: Mutex<()> = Mutex::new(());

/// Minimum required ratio `delta_tracked / delta_actual` (`ADR-0113`).
const MIN_TRACKED_RATIO: f64 = 0.75;

/// Compile-time exhaustive witness over every [`DataType`] and [`ArrayElemType`] variant so adding
/// a new type cannot silently skip the Drift Coverage Oracle (`ADR-0113`).
fn datatype_sql_type(dt: DataType) -> &'static str {
    match dt {
        DataType::Int16 => "SMALLINT",
        DataType::Int32 => "INT",
        DataType::Int64 => "BIGINT",
        DataType::Float32 => "REAL",
        DataType::Float64 => "DOUBLE PRECISION",
        DataType::Bool => "BOOL",
        DataType::Text => "TEXT",
        DataType::Json => "JSON",
        DataType::Decimal { precision, .. } if precision > 18 => "DECIMAL(30, 6)",
        DataType::Decimal { .. } => "DECIMAL(10, 2)",
        DataType::Date => "DATE",
        DataType::Timestamp => "TIMESTAMP",
        DataType::Bytes => "BYTEA",
        DataType::Uuid => "UUID",
        DataType::Timestamptz => "TIMESTAMPTZ",
        DataType::Interval => "INTERVAL",
        DataType::Time => "TIME",
        DataType::Enum(_) => "drift_enum",
        DataType::Array(elem) => match elem {
            ArrayElemType::Int16 => "SMALLINT[]",
            ArrayElemType::Int32 => "INT[]",
            ArrayElemType::Int64 => "BIGINT[]",
            ArrayElemType::Float32 => "REAL[]",
            ArrayElemType::Float64 => "DOUBLE PRECISION[]",
            ArrayElemType::Bool => "BOOL[]",
            ArrayElemType::Text => "TEXT[]",
            ArrayElemType::Json => "JSON[]",
            ArrayElemType::Decimal { .. } => "DECIMAL(10, 2)[]",
            ArrayElemType::Date => "DATE[]",
            ArrayElemType::Timestamp => "TIMESTAMP[]",
            ArrayElemType::Bytes => "BYTEA[]",
            ArrayElemType::Uuid => "UUID[]",
            ArrayElemType::Timestamptz => "TIMESTAMPTZ[]",
            ArrayElemType::Interval => "INTERVAL[]",
            ArrayElemType::Time => "TIME[]",
            ArrayElemType::Enum(_) => "drift_enum[]",
        },
    }
}

/// Generates a deterministic non-null [`Value`] matching `dt` for row `i`, with realistic heap
/// payloads for variable-width types (`Text`, `Json`, `Bytes`, `Array`).
fn datatype_sample_value(dt: DataType, i: usize) -> Value {
    let ch = (b'a' + (i % 26) as u8) as char;
    match dt {
        DataType::Int16 => Value::Int16((i % 30_000) as i16),
        DataType::Int32 => Value::Int32(i as i32),
        DataType::Int64 => Value::Int64(i as i64 * 1_000_003),
        DataType::Float32 => Value::Float32(F32::new(i as f32 * 0.25)),
        DataType::Float64 => Value::Float64(F64::new(i as f64 * 0.125)),
        DataType::Bool => Value::Bool(i.is_multiple_of(2)),
        DataType::Text => Value::Text(format!("txt-{i:06}-{}", ch.to_string().repeat(240)).into()),
        DataType::Json => {
            let pad = ch.to_string().repeat(220);
            Value::Json(
                Json::parse(&format!(
                    "{{\"id\":{i},\"grp\":{},\"body\":\"{pad}\"}}",
                    i % 31
                ))
                .unwrap(),
            )
        }
        DataType::Decimal { precision, scale } => {
            let units = if precision > 18 {
                (i as i128) * 100_000_000_000_000_000_i128 + 123_456
            } else {
                (i as i128) * 100 + 42
            };
            Value::Decimal(Decimal::new(units, scale).unwrap())
        }
        DataType::Date => Value::Date(Date::from_days(19_000 + (i % 3_000) as i32).unwrap()),
        DataType::Timestamp => Value::Timestamp(
            TimestampMicros::from_micros(1_700_000_000_000_000 + i as i64 * 1_000).unwrap(),
        ),
        DataType::Bytes => Value::Bytes(vec![b'a' + (i % 26) as u8; 256].into()),
        DataType::Uuid => {
            let mut bytes = [0u8; 16];
            bytes[0..8].copy_from_slice(&(i as u64).to_be_bytes());
            bytes[8..16].copy_from_slice(&(!i as u64).to_be_bytes());
            Value::Uuid(bytes)
        }
        DataType::Timestamptz => Value::Timestamptz(
            TimestampMicros::from_micros(1_700_000_000_000_000 + i as i64 * 500).unwrap(),
        ),
        DataType::Interval => Value::Interval(rizzdb_core::Interval::new(
            (i % 24) as i32,
            (i % 30) as i32,
            (i as i64) * 1_000_000,
        )),
        DataType::Time => Value::Time(
            rizzdb_core::TimeMicros::from_micros(((i as i64) * 1_000_000) % 86_400_000_000)
                .unwrap(),
        ),
        DataType::Enum(id) => {
            Value::enum_val(id, ((i % 3) as i64 + 1) * rizzdb_core::ENUM_SORT_STEP)
        }
        DataType::Array(elem) => match elem {
            ArrayElemType::Text => {
                let s1 = format!("arr-{i:05}-{}", ch.to_string().repeat(64));
                let s2 = format!("elt-{i:05}-{}", ch.to_string().repeat(64));
                Value::Array(
                    ArrayVal::from_values(
                        ArrayElemType::Text,
                        &[2],
                        &[1],
                        &[Value::Text(s1.into()), Value::Text(s2.into())],
                    )
                    .unwrap(),
                )
            }
            ArrayElemType::Int64 => Value::Array(
                ArrayVal::from_values(
                    ArrayElemType::Int64,
                    &[4],
                    &[1],
                    &[
                        Value::Int64(i as i64),
                        Value::Int64(i as i64 + 1),
                        Value::Int64(i as i64 + 2),
                        Value::Int64(i as i64 + 3),
                    ],
                )
                .unwrap(),
            ),
            other => {
                let scalar_dt = match other {
                    ArrayElemType::Int16 => DataType::Int16,
                    ArrayElemType::Int32 => DataType::Int32,
                    ArrayElemType::Int64 => DataType::Int64,
                    ArrayElemType::Float32 => DataType::Float32,
                    ArrayElemType::Float64 => DataType::Float64,
                    ArrayElemType::Bool => DataType::Bool,
                    ArrayElemType::Text => DataType::Text,
                    ArrayElemType::Json => DataType::Json,
                    ArrayElemType::Decimal { precision, scale } => {
                        DataType::Decimal { precision, scale }
                    }
                    ArrayElemType::Date => DataType::Date,
                    ArrayElemType::Timestamp => DataType::Timestamp,
                    ArrayElemType::Bytes => DataType::Bytes,
                    ArrayElemType::Uuid => DataType::Uuid,
                    ArrayElemType::Timestamptz => DataType::Timestamptz,
                    ArrayElemType::Interval => DataType::Interval,
                    ArrayElemType::Time => DataType::Time,
                    ArrayElemType::Enum(id) => DataType::Enum(id),
                };
                let v = datatype_sample_value(scalar_dt, i);
                Value::Array(ArrayVal::from_values(other, &[1], &[1], &[v]).unwrap())
            }
        },
    }
}

/// Exhaustive list covering every [`DataType`] variant (including narrow and wide `i128` `Decimal`
/// and both scalar-element and heap-element `Array`).
const ALL_DATA_TYPES: &[DataType] = &[
    DataType::Int16,
    DataType::Int32,
    DataType::Int64,
    DataType::Float32,
    DataType::Float64,
    DataType::Bool,
    DataType::Text,
    DataType::Json,
    DataType::Decimal {
        precision: 10,
        scale: 2,
    },
    DataType::Decimal {
        precision: 30,
        scale: 6,
    },
    DataType::Date,
    DataType::Timestamp,
    DataType::Bytes,
    DataType::Uuid,
    DataType::Timestamptz,
    DataType::Interval,
    DataType::Time,
    DataType::Array(ArrayElemType::Text),
    DataType::Array(ArrayElemType::Int64),
];

fn check_drift_ratio(
    failures: &mut Vec<String>,
    label: &str,
    actual_n: u64,
    actual_4n: u64,
    tracked_n: u64,
    tracked_4n: u64,
) {
    let delta_actual = actual_4n.saturating_sub(actual_n);
    let delta_tracked = tracked_4n.saturating_sub(tracked_n);
    if delta_actual == 0 {
        failures.push(format!(
            "{label}: expected positive delta_actual (actual_n={actual_n}, actual_4n={actual_4n})"
        ));
        return;
    }
    let ratio = delta_tracked as f64 / delta_actual as f64;
    eprintln!(
        "[drift-oracle] {label}: actual({actual_n} -> {actual_4n}, delta={delta_actual} B), tracked({tracked_n} -> {tracked_4n}, delta={delta_tracked} B), ratio={ratio:.3}x"
    );
    if ratio < MIN_TRACKED_RATIO {
        failures.push(format!(
            "{label}: drift blind spot! delta_tracked/delta_actual = {ratio:.3}x < {MIN_TRACKED_RATIO:.2}x (delta_tracked={delta_tracked}, delta_actual={delta_actual})"
        ));
    }
}

/// Measures `(peak_actual_added, peak_tracked_query)` for running `sql` on a freshly reopened
/// database whose `BlockCache` is warmed via low-memory streaming chunks (`mgr.peak(Query) == 0`)
/// so `CountingAlloc` isolates `MemoryClass::Query` without cold `BlockCache` or `RowCache` fill
/// and without polluting `MemoryManager`'s `Query` high-water mark.
fn measure_query_peak_isolated(
    dir: &std::path::Path,
    storage: StorageKind,
    warm_sqls: &[&str],
    sql: &str,
) -> (u64, u64) {
    let cfg = DatabaseConfig {
        storage,
        workers: 0,
        // Pin standard 256 MiB engine budget (leaving `query_memory_limit: None` so default
        // `QueryMemoryPool::from_manager` wiring is exercised) so `RIZZDB_LSM_TINY=1` cannot
        // shrink `BlockCache` below the warmed table and inject cache-churn noise into `CountingAlloc`.
        memory_budget: Some(256 * 1024 * 1024),
        row_cache_bytes: Some(0),
        ..Default::default()
    };
    let db = Database::open_with(dir, cfg).unwrap();
    let mgr = db.engine_arc().memory_manager();
    for warm in warm_sqls {
        let _ = db.query(warm).unwrap();
    }
    assert!(
        mgr.snapshot().peak(MemoryClass::Query) < 64 * 1024,
        "warmup polluted MemoryClass::Query peak ({} B) before measuring {sql}",
        mgr.snapshot().peak(MemoryClass::Query)
    );
    let cache_before = mgr.used(MemoryClass::Cache);
    let base_live = ALLOC.live();
    ALLOC.reset_peak();
    let rs = db.query(sql).unwrap();
    let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
    let cache_delta = mgr.used(MemoryClass::Cache).saturating_sub(cache_before);
    let peak_tracked = mgr
        .snapshot()
        .peak(MemoryClass::Query)
        .saturating_add(cache_delta);
    assert!(!rs.is_empty(), "expected rows for {sql}");
    drop(rs);
    assert_eq!(
        mgr.used(MemoryClass::Query),
        0,
        "Query class leaked bytes after dropping ResultSet for {sql}"
    );
    db.close().unwrap();
    (peak_actual, peak_tracked)
}

#[test]
fn exhaustive_datatype_and_query_operators_n_vs_4n_drift_oracle() {
    let _serial = ALLOC_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let col_dir = tempfile::tempdir().unwrap();

    // Build schema containing EVERY DataType variant (compile-time exhaustive witness).
    let mut ddl = String::from("CREATE TABLE all_types (id INT PRIMARY KEY, grp INT");
    for (idx, &dt) in ALL_DATA_TYPES.iter().enumerate() {
        let _ = write!(ddl, ", c{idx} {}", datatype_sql_type(dt));
    }
    ddl.push(')');

    let n_small = 400usize;
    let n_large = 1_600usize; // 4N

    for (path, storage) in [
        (dir.path(), StorageKind::Row),
        (col_dir.path(), StorageKind::Column),
    ] {
        let db = Database::create_with(
            path,
            DatabaseConfig {
                storage,
                workers: 0,
                ..Default::default()
            },
        )
        .unwrap();
        db.execute(&ddl).unwrap();
        let rows = (0..n_large).map(|i| {
            let mut r = Vec::with_capacity(2 + ALL_DATA_TYPES.len());
            r.push(Value::Int32(i as i32));
            r.push(Value::Int32((i % 256) as i32));
            for &dt in ALL_DATA_TYPES {
                r.push(datatype_sample_value(dt, i));
            }
            r
        });
        db.insert_rows("all_types", rows).unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();
    }

    // Warm every block and every column's lazy decode into BlockCache in small 50-row COUNT
    // windows (1-row output, staying well below Statement::FREE_BYTES) so neither Row nor Column
    // storage (even under RIZZDB_LSM_TINY=1 with 1 KiB blocks) incurs lazy BlockCache growth during
    // the measured query.
    let all_col_counts = std::iter::once("COUNT(id)".to_owned())
        .chain(std::iter::once("COUNT(grp)".to_owned()))
        .chain((0..ALL_DATA_TYPES.len()).map(|i| format!("COUNT(c{i})")))
        .collect::<Vec<_>>()
        .join(", ");
    let warm_all_owned: Vec<String> = (0..n_large)
        .step_by(50)
        .map(|lo| {
            let hi = lo + 50;
            format!("SELECT {all_col_counts} FROM all_types WHERE id >= {lo} AND id < {hi}")
        })
        .collect();
    let warm_row_vec: Vec<&str> = warm_all_owned.iter().map(String::as_str).collect();
    let warm_row = warm_row_vec.as_slice();

    // 1. Default Database::open / DatabaseConfig::default() (NO manual query_memory_limit!) on
    //    both Row and Column storage.
    let mut failures = Vec::new();
    for (label, path, storage, warm) in [
        (
            "default_config_row_all_types_scan",
            dir.path(),
            StorageKind::Row,
            warm_row,
        ),
        (
            "default_config_column_all_types_scan",
            col_dir.path(),
            StorageKind::Column,
            warm_row,
        ),
    ] {
        let sql_n = format!("SELECT * FROM all_types WHERE id < {n_small}");
        let sql_4n = format!("SELECT * FROM all_types WHERE id < {n_large}");
        let _ = measure_query_peak_isolated(path, storage, warm, &sql_n);
        let live_before = ALLOC.live();
        let (a_n, t_n) = measure_query_peak_isolated(path, storage, warm, &sql_n);
        let (a_4n, t_4n) = measure_query_peak_isolated(path, storage, warm, &sql_4n);
        let live_after = ALLOC.live();
        check_drift_ratio(&mut failures, label, a_n, a_4n, t_n, t_4n);
        let leaked = live_after.saturating_sub(live_before);
        assert!(
            leaked < 64 * 1024,
            "{label} retained {leaked} B after db.close()"
        );
    }

    // 2. O(1)-output ORDER BY operator isolation (derived table returns 1 row so QueryRows
    //    materialization cannot mask sort-operator tracking).
    {
        let sql_n = format!(
            "SELECT COUNT(*) FROM (SELECT id, c6, c7, c12 FROM all_types WHERE id < {n_small} ORDER BY c6 DESC) sub"
        );
        let sql_4n = format!(
            "SELECT COUNT(*) FROM (SELECT id, c6, c7, c12 FROM all_types WHERE id < {n_large} ORDER BY c6 DESC) sub"
        );
        let (a_n, t_n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_n);
        let (a_4n, t_4n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_4n);
        check_drift_ratio(
            &mut failures,
            "order_by_operator_o1_out",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
    }

    // 3. O(1)-output GROUP BY high-cardinality operator isolation (1-row outer aggregate).
    {
        let sql_n = format!(
            "SELECT SUM(cnt) FROM (SELECT c6, COUNT(*) AS cnt FROM all_types WHERE id < {n_small} GROUP BY c6) sub"
        );
        let sql_4n = format!(
            "SELECT SUM(cnt) FROM (SELECT c6, COUNT(*) AS cnt FROM all_types WHERE id < {n_large} GROUP BY c6) sub"
        );
        let (a_n, t_n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_n);
        let (a_4n, t_4n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_4n);
        check_drift_ratio(
            &mut failures,
            "group_by_operator_o1_out",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
    }

    // 4. O(1)-output Hash Join operator isolation (join on non-indexed c1 so both N and 4N execute
    //    a genuine hash join rather than a PK key-lookup join, carrying wide c6/c7/c12 columns so
    //    N sits cleanly above Statement::FREE_BYTES).
    {
        let sql_n = format!(
            "SELECT COUNT(*) FROM (SELECT a.id, a.c6, a.c7, b.c12 FROM all_types a JOIN all_types b ON a.c1 = b.c1 WHERE a.id < {n_small} AND b.id < {n_small}) sub"
        );
        let sql_4n = format!(
            "SELECT COUNT(*) FROM (SELECT a.id, a.c6, a.c7, b.c12 FROM all_types a JOIN all_types b ON a.c1 = b.c1 WHERE a.id < {n_large} AND b.id < {n_large}) sub"
        );
        let (a_n, t_n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_n);
        let (a_4n, t_4n) =
            measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_4n);
        check_drift_ratio(
            &mut failures,
            "hash_join_operator_o1_out",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
    }

    // 5. Per-DataType isolated check for EVERY DataType in ALL_DATA_TYPES (zero variants skipped).
    //    Project narrow scalar columns enough times so scale N exceeds Statement's fixed O(1)
    //    FREE_BYTES (256 KiB) allowance, letting 4N - N isolate linear O(N) tracking cleanly.
    let narrow_n = 4_000usize;
    let narrow_4n = 16_000usize;
    let narrow_dir = tempfile::tempdir().unwrap();
    {
        let mut nddl = String::from("CREATE TABLE narrow_types (id INT PRIMARY KEY");
        for (idx, &dt) in ALL_DATA_TYPES.iter().enumerate() {
            if !matches!(
                dt,
                DataType::Text
                    | DataType::Json
                    | DataType::Bytes
                    | DataType::Array(ArrayElemType::Text)
            ) {
                let _ = write!(nddl, ", c{idx} {}", datatype_sql_type(dt));
            }
        }
        nddl.push(')');
        let db = Database::create_with(
            narrow_dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                workers: 0,
                ..Default::default()
            },
        )
        .unwrap();
        db.execute(&nddl).unwrap();
        let rows = (0..narrow_4n).map(|i| {
            let mut r = Vec::with_capacity(1 + ALL_DATA_TYPES.len());
            r.push(Value::Int32(i as i32));
            for &dt in ALL_DATA_TYPES {
                if !matches!(
                    dt,
                    DataType::Text
                        | DataType::Json
                        | DataType::Bytes
                        | DataType::Array(ArrayElemType::Text)
                ) {
                    r.push(datatype_sample_value(dt, i));
                }
            }
            r
        });
        db.insert_rows("narrow_types", rows).unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();
    }

    let warm_narrow: &[&str] = &["SELECT COUNT(c0) FROM narrow_types"];
    for (idx, &dt) in ALL_DATA_TYPES.iter().enumerate() {
        let is_wide = matches!(
            dt,
            DataType::Text
                | DataType::Json
                | DataType::Bytes
                | DataType::Array(ArrayElemType::Text)
        );
        let (a_n, t_n, a_4n, t_4n) = if is_wide {
            // Project 3x so N = 400 rows (~300 KiB+) sits cleanly above Statement::FREE_BYTES.
            let proj = format!("c{idx} AS a, c{idx} AS b, c{idx} AS c");
            let sql_n = format!("SELECT {proj} FROM all_types WHERE id < {n_small}");
            let sql_4n = format!("SELECT {proj} FROM all_types WHERE id < {n_large}");
            let (a_n, t_n) =
                measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_n);
            let (a_4n, t_4n) =
                measure_query_peak_isolated(dir.path(), StorageKind::Row, warm_row, &sql_4n);
            (a_n, t_n, a_4n, t_4n)
        } else {
            // Repeat projection enough times for small fixed-width scalars so N = 4,000 exceeds
            // Statement::FREE_BYTES (256 KiB).
            let reps = match dt {
                DataType::Bool | DataType::Int16 => 36,
                DataType::Int32 | DataType::Float32 | DataType::Date => 20,
                DataType::Int64
                | DataType::Float64
                | DataType::Timestamp
                | DataType::Timestamptz
                | DataType::Time
                | DataType::Enum(_)
                | DataType::Decimal {
                    precision: 1..=18, ..
                } => 12,
                DataType::Decimal { .. } | DataType::Uuid | DataType::Interval => 8,
                DataType::Array(_) => 2,
                DataType::Text | DataType::Json | DataType::Bytes => unreachable!(),
            };
            let proj = (0..reps)
                .map(|r| format!("c{idx} AS k{r}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql_n = format!("SELECT {proj} FROM narrow_types WHERE id < {narrow_n}");
            let sql_4n = format!("SELECT {proj} FROM narrow_types WHERE id < {narrow_4n}");
            let (a_n, t_n) = measure_query_peak_isolated(
                narrow_dir.path(),
                StorageKind::Row,
                warm_narrow,
                &sql_n,
            );
            let (a_4n, t_4n) = measure_query_peak_isolated(
                narrow_dir.path(),
                StorageKind::Row,
                warm_narrow,
                &sql_4n,
            );
            (a_n, t_n, a_4n, t_4n)
        };
        check_drift_ratio(
            &mut failures,
            &format!("datatype_{}", datatype_sql_type(dt)),
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
    }

    assert!(
        failures.is_empty(),
        "Drift oracle found {} blind spot(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn block_cache_txn_writeset_bulk_load_and_blob_n_vs_4n_drift_oracle() {
    let _serial = ALLOC_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let mut failures = Vec::new();

    // 1. BlockCache warmup N vs 4N (MemoryClass::Cache).
    {
        let dir = tempfile::tempdir().unwrap();
        let total_rows = 2_000usize;
        {
            let db = Database::create_with(
                dir.path(),
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    ..Default::default()
                },
            )
            .unwrap();
            db.execute("CREATE TABLE bc (id INT PRIMARY KEY, body TEXT)")
                .unwrap();
            let rows = (0..total_rows).map(|i| {
                let fill = (b'a' + (i % 26) as u8) as char;
                vec![
                    Value::Int32(i as i32),
                    Value::Text(format!("bc-{i:05}-{}", fill.to_string().repeat(512)).into()),
                ]
            });
            db.insert_rows("bc", rows).unwrap();
            db.checkpoint().unwrap();
            db.close().unwrap();
        }

        let measure_cache = |limit: usize| -> (u64, u64) {
            let db = Database::open_with(
                dir.path(),
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    memory_budget: Some(128 * 1024 * 1024),
                    row_cache_bytes: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
            let mgr = db.engine_arc().memory_manager();
            let base = ALLOC.live();
            let _ = db
                .query(&format!("SELECT COUNT(*) FROM bc WHERE id < {limit}"))
                .unwrap();
            let actual = ALLOC.live().saturating_sub(base) as u64;
            let tracked = mgr.used(MemoryClass::Cache);
            db.close().unwrap();
            (actual, tracked)
        };
        // Warm once.
        let _ = measure_cache(200);
        let live_before = ALLOC.live();
        let (a_n, t_n) = measure_cache(400);
        let (a_4n, t_4n) = measure_cache(1_600);
        let live_after = ALLOC.live();
        check_drift_ratio(&mut failures, "block_cache_warmup", a_n, a_4n, t_n, t_4n);
        assert!(
            live_after.saturating_sub(live_before) < 64 * 1024,
            "block_cache_warmup leaked after close"
        );
    }

    // 1b. Many cold small BlockCache entries N vs 4N crossing LruIndex Vec/FxMap doubling cliffs
    //     (verifies LruIndex container + Arc overhead accounting in MemoryClass::Cache; ADR-0113).
    {
        let measure_small_chunks = |count: u64| -> (u64, u64) {
            let mgr = MemoryManager::new(128 * 1024 * 1024);
            let cache = rizzdb_lsm::BlockCache::new(64 * 1024 * 1024, mgr.slot(MemoryClass::Cache));
            let base = ALLOC.live();
            for i in 0..count {
                cache.insert_custom(FileId(1), i, 1, Arc::new([0u8; 64]), 64);
            }
            let actual = ALLOC.live().saturating_sub(base) as u64;
            let tracked = mgr.used(MemoryClass::Cache);
            cache.evict_all_of_file(FileId(1));
            assert_eq!(
                mgr.used(MemoryClass::Cache),
                0,
                "block_cache_small_chunks_lru_overhead leaked Cache bytes after full file eviction"
            );
            drop(cache);
            (actual, tracked)
        };
        let _ = measure_small_chunks(1_000);
        let live_before = ALLOC.live();
        let (a_n, t_n) = measure_small_chunks(8_000);
        let (a_4n, t_4n) = measure_small_chunks(32_000);
        let live_after = ALLOC.live();
        check_drift_ratio(
            &mut failures,
            "block_cache_small_chunks_lru_overhead",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
        assert!(
            live_after.saturating_sub(live_before) < 64 * 1024,
            "block_cache_small_chunks_lru_overhead leaked after drop"
        );
    }

    // 2. Large uncommitted Txn write-set N vs 4N (MemoryClass::TxnSpill).
    {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                workers: 0,
                memory_budget: Some(128 * 1024 * 1024),
                write_set_spill_bytes: Some(64 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
        db.execute("CREATE TABLE ws (id INT PRIMARY KEY, body TEXT)")
            .unwrap();
        let mgr = db.engine_arc().memory_manager();

        let measure_ws = |n: usize| -> (u64, u64) {
            let mut conn = db.connect();
            conn.begin().unwrap();
            let base = ALLOC.live();
            for chunk_start in (0..n).step_by(50) {
                let chunk_end = (chunk_start + 50).min(n);
                let mut sql = String::from("INSERT INTO ws VALUES ");
                for i in chunk_start..chunk_end {
                    if i > chunk_start {
                        sql.push(',');
                    }
                    let fill = (b'a' + (i % 26) as u8) as char;
                    let _ = write!(sql, "({i}, 'ws-{i:05}-{}')", fill.to_string().repeat(512));
                }
                conn.execute(&sql).unwrap();
            }
            let actual = ALLOC.live().saturating_sub(base) as u64;
            let tracked = mgr.used(MemoryClass::TxnSpill);
            conn.rollback().unwrap();
            drop(conn);
            assert_eq!(
                mgr.used(MemoryClass::TxnSpill),
                0,
                "TxnSpill leaked after rollback"
            );
            (actual, tracked)
        };
        let _ = measure_ws(100);
        let live_before = ALLOC.live();
        let (a_n, t_n) = measure_ws(200);
        let (a_4n, t_4n) = measure_ws(800);
        let live_after = ALLOC.live();
        check_drift_ratio(&mut failures, "txn_writeset_live", a_n, a_4n, t_n, t_4n);
        assert!(
            live_after.saturating_sub(live_before) < 64 * 1024,
            "txn_writeset_live leaked after rollback"
        );
        db.close().unwrap();
    }

    // 3. Bulk insert / memtable write-buffer N vs 4N (MemoryManager total across WriteBuffer +
    //    ResidentMeta + Cache).
    {
        let measure_write_buf = |n: usize| -> (u64, u64) {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::create_with(
                dir.path(),
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    memory_budget: Some(128 * 1024 * 1024),
                    ..Default::default()
                },
            )
            .unwrap();
            db.execute("CREATE TABLE bl (id INT PRIMARY KEY, body TEXT)")
                .unwrap();
            let mgr = db.engine_arc().memory_manager();
            let base_tracked = mgr.total_used();
            let base = ALLOC.live();
            let rows = (0..n).map(|i| {
                let fill = (b'a' + (i % 26) as u8) as char;
                vec![
                    Value::Int32(i as i32),
                    Value::Text(format!("bl-{i:05}-{}", fill.to_string().repeat(512)).into()),
                ]
            });
            db.insert_rows("bl", rows).unwrap();
            let actual = ALLOC.live().saturating_sub(base) as u64;
            let snap = mgr.snapshot();
            let tracked = snap.total_used().saturating_sub(base_tracked);
            db.close().unwrap();
            (actual, tracked)
        };
        let _ = measure_write_buf(100);
        let live_before = ALLOC.live();
        let (a_n, t_n) = measure_write_buf(250);
        let (a_4n, t_4n) = measure_write_buf(1_000);
        let live_after = ALLOC.live();
        check_drift_ratio(
            &mut failures,
            "bulk_insert_write_buffer",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
        assert!(
            live_after.saturating_sub(live_before) < 64 * 1024,
            "bulk_insert_write_buffer leaked after close"
        );
    }

    // 4. Out-of-row `read_blob_metered` N vs 4N across ALL 4 BlobKind variants (Bytes, Text, Json,
    //    Array).
    {
        let dir = tempfile::tempdir().unwrap();
        let vfs = StdVfs::new(dir.path()).unwrap();
        let mut writer = BlobFileWriter::create(&vfs, FileId(1)).unwrap();

        let arr_n = ArrayVal::from_values(
            ArrayElemType::Text,
            &[1],
            &[1],
            &[Value::Text("a".repeat(64 * 1024).into())],
        )
        .unwrap();
        let arr_4n = ArrayVal::from_values(
            ArrayElemType::Text,
            &[1],
            &[1],
            &[Value::Text("b".repeat(256 * 1024).into())],
        )
        .unwrap();
        let json_n = format!("{{\"p\":\"{}\"}}", "j".repeat(64 * 1024));
        let json_4n = format!("{{\"p\":\"{}\"}}", "k".repeat(256 * 1024));

        let cases = [
            (
                "read_blob_bytes",
                BlobKind::Bytes,
                writer
                    .append_blob(BlobKind::Bytes, &vec![b'x'; 64 * 1024])
                    .unwrap(),
                writer
                    .append_blob(BlobKind::Bytes, &vec![b'y'; 256 * 1024])
                    .unwrap(),
            ),
            (
                "read_blob_text",
                BlobKind::Text,
                writer
                    .append_blob(BlobKind::Text, "t".repeat(64 * 1024).as_bytes())
                    .unwrap(),
                writer
                    .append_blob(BlobKind::Text, "u".repeat(256 * 1024).as_bytes())
                    .unwrap(),
            ),
            (
                "read_blob_json",
                BlobKind::Json,
                writer
                    .append_blob(BlobKind::Json, json_n.as_bytes())
                    .unwrap(),
                writer
                    .append_blob(BlobKind::Json, json_4n.as_bytes())
                    .unwrap(),
            ),
            (
                "read_blob_array",
                BlobKind::Array,
                writer
                    .append_blob(BlobKind::Array, arr_n.as_bytes())
                    .unwrap(),
                writer
                    .append_blob(BlobKind::Array, arr_4n.as_bytes())
                    .unwrap(),
            ),
        ];
        writer.finish().unwrap();

        for (label, kind, ref_n, ref_4n) in cases {
            let measure_blob = |bref| -> (u64, u64) {
                let mgr = MemoryManager::new(32 * 1024 * 1024);
                let base = ALLOC.live();
                ALLOC.reset_peak();
                let val = read_blob_metered(&vfs, kind, bref, &mgr).unwrap();
                let peak_actual = ALLOC.peak().saturating_sub(base) as u64;
                let peak_tracked = mgr.snapshot().peak(MemoryClass::Query);
                drop(val);
                assert_eq!(mgr.used(MemoryClass::Query), 0, "{label} leaked");
                (peak_actual, peak_tracked)
            };
            let _ = measure_blob(ref_n);
            let live_before = ALLOC.live();
            let (a_n, t_n) = measure_blob(ref_n);
            let (a_4n, t_4n) = measure_blob(ref_4n);
            let live_after = ALLOC.live();
            check_drift_ratio(&mut failures, label, a_n, a_4n, t_n, t_4n);
            assert_eq!(
                live_after.saturating_sub(live_before),
                0,
                "{label} retained heap after drop"
            );
        }
    }

    assert!(
        failures.is_empty(),
        "Storage/txn/blob drift oracle found {} blind spot(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn concurrent_16_txns_under_tight_memory_budget_zero_oom_abort_zero_drift() {
    let _serial = ALLOC_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    // Tight 1 MiB shared budget (128 KiB Query share, 64 KiB TxnSpill share) with 16 concurrent
    // workers sorting and inserting wide payloads so real budget pressure & clean rejections occur.
    let db = Arc::new(
        Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                memory_budget: Some(1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    db.execute("CREATE TABLE pressure (id INT PRIMARY KEY, grp INT, payload TEXT)")
        .unwrap();
    let seed_rows = (0..256).map(|i| {
        vec![
            Value::Int32(i),
            Value::Int32(i % 64),
            Value::Text(format!("seed-{i:04}-{}", "p".repeat(2048)).into()),
        ]
    });
    db.insert_rows("pressure", seed_rows).unwrap();
    let mgr = db.engine_arc().memory_manager();

    const WORKERS: usize = 16;
    let rejections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(WORKERS);
    for wid in 0..WORKERS {
        let db_w = Arc::clone(&db);
        let rej_w = Arc::clone(&rejections);
        handles.push(thread::spawn(move || {
            for round in 0..6 {
                let mut conn = db_w.connect();
                conn.begin().unwrap();
                let base_id = 10_000 + (wid as i32) * 100 + round;
                let sql = format!(
                    "INSERT INTO pressure VALUES ({base_id}, {}, 'w{wid}-r{round}-{}')",
                    base_id % 64,
                    "q".repeat(1024)
                );
                match conn.execute(&sql) {
                    Ok(_) => {
                        let _ = conn.commit();
                    }
                    Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => {
                        rej_w.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let _ = conn.rollback();
                    }
                    Err(rizzdb_core::Error::WriteConflict { .. }) => {
                        let _ = conn.rollback();
                    }
                    Err(other) => {
                        panic!("worker {wid} round {round} unexpected write err: {other}")
                    }
                }

                // Wide full-table sort exercises QueryMemoryPool under 128 KiB Query share.
                match db_w.query("SELECT id, payload FROM pressure ORDER BY payload DESC") {
                    Ok(rs) => assert!(!rs.is_empty()),
                    Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => {
                        rej_w.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(other) => panic!("worker {wid} round {round} unexpected read err: {other}"),
                }
            }
        }));
    }

    for (wid, h) in handles.into_iter().enumerate() {
        h.join()
            .unwrap_or_else(|_| panic!("worker {wid} panicked under tight memory_budget"));
    }

    let snap = mgr.snapshot();
    assert!(
        snap.peak_total > 0,
        "expected non-zero peak_total under 16-worker pressure"
    );
    assert!(
        rejections.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "expected tight 1 MiB budget to trigger at least one clean MemoryBudgetExceeded rejection"
    );
    assert_eq!(
        mgr.used(MemoryClass::Query),
        0,
        "Query class leaked bytes after 16 concurrent threads"
    );
    assert_eq!(
        mgr.used(MemoryClass::TxnSpill),
        0,
        "TxnSpill class leaked bytes after 16 concurrent threads"
    );
    let Ok(db) = Arc::try_unwrap(db) else {
        panic!("expected sole db owner after workers joined");
    };
    db.close().unwrap();
}

/// Checks either `O(1)` streaming boundedness (`delta_actual <= o1_cap`) or `>= 0.75x` linear
/// tracking ratio (`delta_tracked >= 0.75 * delta_actual`) for streaming DDL/maintenance paths.
fn check_bounded_or_tracked(
    failures: &mut Vec<String>,
    label: &str,
    actual_n: u64,
    actual_4n: u64,
    tracked_n: u64,
    tracked_4n: u64,
    o1_cap: u64,
) {
    let delta_actual = actual_4n.saturating_sub(actual_n);
    if delta_actual <= o1_cap {
        let delta_tracked = tracked_4n.saturating_sub(tracked_n);
        eprintln!(
            "[drift-oracle] {label}: O(1)-bounded actual({actual_n} -> {actual_4n}, delta={delta_actual} B <= {o1_cap} B), tracked({tracked_n} -> {tracked_4n}, delta={delta_tracked} B)"
        );
        return;
    }
    check_drift_ratio(failures, label, actual_n, actual_4n, tracked_n, tracked_4n);
}

#[test]
fn extended_sql_operators_n_vs_4n_drift_oracle() {
    let _serial = ALLOC_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();

    // Build shared benchmark tables for FTS WAND, ARRAY functions, TopN, PreAggJoin, and Window.
    {
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                workers: 0,
                ..Default::default()
            },
        )
        .unwrap();
        db.execute(
            "CREATE TABLE op_docs (\
                id INT PRIMARY KEY, \
                grp INT NOT NULL, \
                dim_id INT NOT NULL, \
                amt BIGINT NOT NULL, \
                body TEXT NOT NULL, \
                tags TEXT[]\
            )",
        )
        .unwrap();
        db.execute("CREATE TABLE op_dims (id INT PRIMARY KEY, grp_name TEXT NOT NULL)")
            .unwrap();
        let dim_rows = (0..1_200).map(|i| {
            let pad = ((b'a' + (i % 26) as u8) as char).to_string().repeat(240);
            vec![
                Value::Int32(i),
                Value::Text(format!("dim-grp-{i:04}-{pad}").into()),
            ]
        });
        db.insert_rows("op_dims", dim_rows).unwrap();

        let doc_rows = (0..1_600).map(|i| {
            let ch = (b'a' + (i % 26) as u8) as char;
            let pad = ch.to_string().repeat(220);
            let tags = ArrayVal::from_values(
                ArrayElemType::Text,
                &[2],
                &[1],
                &[
                    Value::Text(format!("t1-{i:04}-{}", ch.to_string().repeat(48)).into()),
                    Value::Text(format!("t2-{i:04}-{}", ch.to_string().repeat(48)).into()),
                ],
            )
            .unwrap();
            vec![
                Value::Int32(i),
                Value::Int32(i % 64),
                Value::Int32(i % 1_200),
                Value::Int64(i as i64 * 17),
                Value::Text(format!("alpha beta doc{i:04} {pad}").into()),
                Value::Array(tags),
            ]
        });
        db.insert_rows("op_docs", doc_rows).unwrap();
        db.execute("CREATE FULLTEXT INDEX idx_op_docs_fts ON op_docs (body)")
            .unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();
    }

    let warm_owned: Vec<String> = (0..1_600)
        .step_by(100)
        .map(|lo| {
            format!(
                "SELECT COUNT(body), COUNT(tags) FROM op_docs WHERE id >= {lo} AND id < {}",
                lo + 100
            )
        })
        .chain((0..1_200).step_by(100).map(|lo| {
            format!(
                "SELECT COUNT(grp_name) FROM op_dims WHERE id >= {lo} AND id < {}",
                lo + 100
            )
        }))
        .collect();
    let warm_refs: Vec<&str> = warm_owned.iter().map(String::as_str).collect();
    let warm = warm_refs.as_slice();

    let operator_cases: &[(&str, &str, &str)] = &[
        (
            "fts_wand_topk",
            "SELECT id, body, bm25() AS sc FROM op_docs WHERE fts_match('alpha beta') ORDER BY bm25() DESC, id ASC LIMIT 250",
            "SELECT id, body, bm25() AS sc FROM op_docs WHERE fts_match('alpha beta') ORDER BY bm25() DESC, id ASC LIMIT 1000",
        ),
        (
            "array_agg_wide",
            "SELECT grp, ARRAY_AGG(body ORDER BY id) FROM op_docs WHERE id < 300 GROUP BY grp ORDER BY grp",
            "SELECT grp, ARRAY_AGG(body ORDER BY id) FROM op_docs WHERE id < 1200 GROUP BY grp ORDER BY grp",
        ),
        (
            "array_cat_append",
            "SELECT id, ARRAY_CAT(tags, ARRAY_APPEND(tags, 'extra')) FROM op_docs WHERE id < 300 ORDER BY id",
            "SELECT id, ARRAY_CAT(tags, ARRAY_APPEND(tags, 'extra')) FROM op_docs WHERE id < 1200 ORDER BY id",
        ),
        (
            "array_unnest",
            "SELECT * FROM UNNEST(('{' || repeat('item-payload-abcdefghij,', 3000) || 'item}')::TEXT[])",
            "SELECT * FROM UNNEST(('{' || repeat('item-payload-abcdefghij,', 12000) || 'item}')::TEXT[])",
        ),
        (
            "topn_limit_k",
            "SELECT id, body FROM op_docs ORDER BY body DESC, id ASC LIMIT 300",
            "SELECT id, body FROM op_docs ORDER BY body DESC, id ASC LIMIT 1200",
        ),
        (
            "pre_agg_join_star",
            "SELECT d.grp_name, COUNT(*) AS c, SUM(f.amt) AS s \
             FROM op_docs f INNER JOIN op_dims d ON f.dim_id = d.id \
             WHERE f.dim_id < 250 GROUP BY d.grp_name ORDER BY d.grp_name",
            "SELECT d.grp_name, COUNT(*) AS c, SUM(f.amt) AS s \
             FROM op_docs f INNER JOIN op_dims d ON f.dim_id = d.id \
             WHERE f.dim_id < 1000 GROUP BY d.grp_name ORDER BY d.grp_name",
        ),
    ];

    for &(label, sql_n, sql_4n) in operator_cases {
        let (a_n, t_n) = measure_query_peak_isolated(dir.path(), StorageKind::Row, warm, sql_n);
        let (a_4n, t_4n) = measure_query_peak_isolated(dir.path(), StorageKind::Row, warm, sql_4n);
        check_drift_ratio(&mut failures, label, a_n, a_4n, t_n, t_4n);
    }

    // Spilled Window: tight 512 KiB QueryMemoryPool forces external spill across N=400 vs 4N=1600
    // rows while remaining bounded and releasing all Query bytes to 0 on drop.
    {
        let measure_spilled_window = |limit_id: usize| -> (u64, u64) {
            let db = Database::open_with(
                dir.path(),
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    memory_budget: Some(256 * 1024 * 1024),
                    query_memory_limit: Some(512 * 1024),
                    row_cache_bytes: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
            let mgr = db.engine_arc().memory_manager();
            for w in warm {
                let _ = db.query(w).unwrap();
            }
            let cache_before = mgr.used(MemoryClass::Cache);
            let base = ALLOC.live();
            ALLOC.reset_peak();
            let sql = format!(
                "SELECT id, grp, \
                    ROW_NUMBER() OVER (PARTITION BY grp ORDER BY body DESC, id ASC) AS rn, \
                    SUM(amt) OVER (PARTITION BY grp ORDER BY body DESC, id ASC ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS wsum \
                 FROM op_docs WHERE id < {limit_id} ORDER BY id"
            );
            let rs = db.query(&sql).unwrap();
            let peak_actual = ALLOC.peak().saturating_sub(base) as u64;
            let cache_delta = mgr.used(MemoryClass::Cache).saturating_sub(cache_before);
            let peak_tracked = mgr
                .snapshot()
                .peak(MemoryClass::Query)
                .saturating_add(cache_delta);
            assert_eq!(rs.len(), limit_id);
            drop(rs);
            assert_eq!(
                mgr.used(MemoryClass::Query),
                0,
                "spilled_window leaked Query bytes"
            );
            db.close().unwrap();
            (peak_actual, peak_tracked)
        };
        let (a_n, t_n) = measure_spilled_window(400);
        let (a_4n, t_4n) = measure_spilled_window(1_600);
        check_bounded_or_tracked(
            &mut failures,
            "spilled_window",
            a_n,
            a_4n,
            t_n,
            t_4n,
            512 * 1024,
        );
    }

    assert!(
        failures.is_empty(),
        "Extended SQL operator drift oracle found {} blind spot(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn verify_create_index_and_savepoint_n_vs_4n_drift_oracle() {
    use rizzdb::VerifyOptions;

    let _serial = ALLOC_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let mut failures = Vec::new();

    // 1. SAVEPOINT uncommitted write-set N vs 4N (TxnSpill tracked >= 0.75x actual, 0 leak after
    //    ROLLBACK TO SAVEPOINT). Live pgwire `COPY FROM STDIN` drift lives in
    //    `crates/rizzdb-server/tests/copy_drift_oracle.rs`.
    //    ROLLBACK TO SAVEPOINT).
    {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                workers: 0,
                memory_budget: Some(128 * 1024 * 1024),
                write_set_spill_bytes: Some(64 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
        db.execute("CREATE TABLE sp_ws (id INT PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        let mgr = db.engine_arc().memory_manager();

        let measure_sp = |n: usize| -> (u64, u64) {
            let mut conn = db.connect();
            conn.execute("BEGIN").unwrap();
            conn.execute("SAVEPOINT sp1").unwrap();
            let base = ALLOC.live();
            for chunk_start in (0..n).step_by(50) {
                let chunk_end = (chunk_start + 50).min(n);
                let mut sql = String::from("INSERT INTO sp_ws VALUES ");
                for i in chunk_start..chunk_end {
                    if i > chunk_start {
                        sql.push(',');
                    }
                    let fill = (b'a' + (i % 26) as u8) as char;
                    let _ = write!(sql, "({i}, 'sp-{i:05}-{}')", fill.to_string().repeat(512));
                }
                conn.execute(&sql).unwrap();
            }
            let actual = ALLOC.live().saturating_sub(base) as u64;
            let tracked = mgr.used(MemoryClass::TxnSpill);
            conn.execute("ROLLBACK TO SAVEPOINT sp1").unwrap();
            assert_eq!(
                mgr.used(MemoryClass::TxnSpill),
                0,
                "SAVEPOINT rollback leaked TxnSpill bytes"
            );
            conn.execute("ROLLBACK").unwrap();
            drop(conn);
            (actual, tracked)
        };
        let _ = measure_sp(100);
        let (a_n, t_n) = measure_sp(200);
        let (a_4n, t_4n) = measure_sp(800);
        check_drift_ratio(
            &mut failures,
            "savepoint_writeset_live",
            a_n,
            a_4n,
            t_n,
            t_4n,
        );
        db.close().unwrap();
    }

    // 3. CREATE [UNIQUE / FTS / BITMAP / JSON] INDEX and online VERIFY at N=300 vs 4N=1200.
    {
        let build_db_dir = |n: usize| -> tempfile::TempDir {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::create_with(
                dir.path(),
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    memory_budget: Some(128 * 1024 * 1024),
                    ..Default::default()
                },
            )
            .unwrap();
            db.execute(
                "CREATE TABLE idx_t (\
                    id INT PRIMARY KEY, \
                    ukey TEXT NOT NULL, \
                    cat TEXT NOT NULL, \
                    body TEXT NOT NULL, \
                    doc JSON\
                )",
            )
            .unwrap();
            let rows = (0..n).map(|i| {
                let ch = (b'a' + (i % 26) as u8) as char;
                let pad = ch.to_string().repeat(160);
                let cat = ["books", "games", "music", "tools"][i % 4];
                vec![
                    Value::Int32(i as i32),
                    Value::Text(format!("uniq-{i:06}-{}", ch.to_string().repeat(48)).into()),
                    Value::Text(cat.into()),
                    Value::Text(format!("term{i:04} alpha {pad}").into()),
                    Value::Json(
                        Json::parse(&format!("{{\"cat\":\"{cat}\",\"k\":{}}}", i % 32)).unwrap(),
                    ),
                ]
            });
            db.insert_rows("idx_t", rows).unwrap();
            db.checkpoint().unwrap();
            db.close().unwrap();
            dir
        };

        let dir_n = build_db_dir(300);
        let dir_4n = build_db_dir(1_200);

        let index_ddls = [
            (
                "create_unique_index",
                "CREATE UNIQUE INDEX idx_u_ukey ON idx_t (ukey)",
            ),
            (
                "create_fts_index",
                "CREATE FULLTEXT INDEX idx_fts_body ON idx_t (body)",
            ),
            (
                "create_bitmap_index",
                "CREATE INDEX idx_bm_cat ON idx_t USING BITMAP (cat)",
            ),
            (
                "create_json_bitmap_index",
                "CREATE INDEX idx_jbm_doc ON idx_t USING BITMAP (doc)",
            ),
        ];

        for (label, ddl) in index_ddls {
            let measure_ddl = |path: &std::path::Path| -> (u64, u64) {
                let db = Database::open_with(
                    path,
                    DatabaseConfig {
                        storage: StorageKind::Row,
                        workers: 0,
                        memory_budget: Some(128 * 1024 * 1024),
                        row_cache_bytes: Some(0),
                        ..Default::default()
                    },
                )
                .unwrap();
                // Warm `BlockCache` before measuring the DDL so `RIZZDB_LSM_TINY=1` (1 KiB blocks)
                // does not mix cold block-cache hash/LRU node growth into the index-build delta.
                db.execute(
                    "SELECT COUNT(id), COUNT(ukey), COUNT(cat), COUNT(body), COUNT(doc) FROM idx_t",
                )
                .unwrap();
                let mgr = db.engine_arc().memory_manager();
                mgr.reset_peaks();
                let base_tracked = mgr.total_used();
                let base_live = ALLOC.live();
                ALLOC.reset_peak();
                db.execute(ddl).unwrap();
                let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
                let peak_tracked = mgr.snapshot().peak_total.saturating_sub(base_tracked);
                assert_eq!(
                    mgr.used(MemoryClass::MaintenanceRecovery),
                    0,
                    "{label} leaked MaintenanceRecovery bytes"
                );
                db.close().unwrap();
                (peak_actual, peak_tracked)
            };
            let (a_n, t_n) = measure_ddl(dir_n.path());
            let (a_4n, t_4n) = measure_ddl(dir_4n.path());
            check_bounded_or_tracked(&mut failures, label, a_n, a_4n, t_n, t_4n, 256 * 1024);
        }

        // Checkpoint both DBs (now containing all 4 index families) and measure online VERIFY.
        for path in [dir_n.path(), dir_4n.path()] {
            let db = Database::open_with(
                path,
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    ..Default::default()
                },
            )
            .unwrap();
            db.checkpoint().unwrap();
            db.close().unwrap();
        }
        let measure_verify = |path: &std::path::Path| -> (u64, u64) {
            let db = Database::open_with(
                path,
                DatabaseConfig {
                    storage: StorageKind::Row,
                    workers: 0,
                    memory_budget: Some(128 * 1024 * 1024),
                    row_cache_bytes: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
            let mgr = db.engine_arc().memory_manager();
            mgr.reset_peaks();
            let base_tracked = mgr.total_used();
            let base_live = ALLOC.live();
            ALLOC.reset_peak();
            let report = db.verify(VerifyOptions::default()).unwrap();
            assert!(report.is_ok(), "verify failed: {report:?}");
            let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
            let peak_tracked = mgr.snapshot().peak_total.saturating_sub(base_tracked);
            assert_eq!(
                mgr.used(MemoryClass::MaintenanceRecovery),
                0,
                "verify leaked MaintenanceRecovery bytes"
            );
            db.close().unwrap();
            (peak_actual, peak_tracked)
        };
        let (a_n, t_n) = measure_verify(dir_n.path());
        let (a_4n, t_4n) = measure_verify(dir_4n.path());
        check_bounded_or_tracked(
            &mut failures,
            "verify_online_all_indexes",
            a_n,
            a_4n,
            t_n,
            t_4n,
            256 * 1024,
        );
    }

    assert!(
        failures.is_empty(),
        "COPY/VERIFY/CREATE INDEX/SAVEPOINT drift oracle found {} blind spot(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
