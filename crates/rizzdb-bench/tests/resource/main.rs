//! Resource oracle (docs/internals/testing.md): generated statements (wide rows, long conjunctions, nested
//! derived tables, deep and wide expressions, large inputs) run against a database with a query
//! memory pool and a statement timeout, each in a child process under a hard allocator cap at a
//! fixed multiple of the pool. A crash (stack overflow, abort, panic), an allocation past the cap
//! or a statement that ends later than its timeout allows is a finding, printed with a one-line
//! reproduction.
//!
//! The parent test (`statements_stay_within_the_memory_cap_and_the_deadline`) re-runs this
//! binary's `child_entry` test in a child process, which builds the fixture and runs the cases
//! from a given index on, announcing each before it runs; when the child dies, the parent
//! classifies the death from its stderr, records the case it was running and starts a new child
//! at the next case.

#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_bench::peak::CountingAlloc;
use rizzdb_seed::{SEED_VAR, history_seeds, splitmix64};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

/// The query memory pool of the database under test.
const POOL_BYTES: usize = 8 * 1024 * 1024;
/// The hard cap on the heap a statement may add, as a multiple of [`POOL_BYTES`] (`ADR-0113`).
const CAP_MULTIPLE: usize = 4;
/// The statement timeout.
const TIMEOUT: Duration = Duration::from_secs(1);
/// How long after its timeout a statement may still end (allows CI runner CPU jitter on 96 MiB
/// `WideRows` copies while still catching real hangs well before the 4-minute nextest cap).
const LATE: Duration = Duration::from_secs(4);
/// The stack of the thread a statement runs on: `std::thread`'s default, which the server's
/// connection threads use.
const STACK_BYTES: usize = 2 * 1024 * 1024;
/// Cases per seed.
const CASES: u64 = 400;
/// Children a seed may start (each death starts a new one) before the run gives up.
const MAX_CHILDREN: usize = 24;

/// The engine's memory budget (its caches); the row cache takes an eighth of it.
const CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Rows of the wide table and the bytes of each row's text.
const FAT_ROWS: usize = 96;
const FAT_BYTES: usize = 1024 * 1024;
/// Rows of the rich wide table (`BYTEA` / `JSON` / `TEXT[]`) and per-column payload size
/// (`72 * 512 KiB = 36 MiB` per individual column, strictly above `4 * 8 MiB = 32 MiB` cap).
const RICH_ROWS: usize = 72;
const RICH_BYTES: usize = 512 * 1024;
/// Rows of the narrow table.
const T_ROWS: usize = 2_000;

/// Fast push-CI smoke sizing for pinned `WideRows` (`TEXT`, `BYTEA`, `JSON`, `TEXT[]`),
/// `DeepExpressions`, and `WITH RECURSIVE` (`LargeInputs`) cases (`SMOKE_FAT_ROWS * SMOKE_FAT_BYTES`
/// = 12 MiB and each `fat_rich` column = `28 * 256 KiB = 7 MiB`, both strictly above the
/// `CAP_MULTIPLE * SMOKE_POOL_BYTES` = 6 MiB hard allocator cap so any un-streamed full-table
/// or single-column materialization trips the cap cleanly on debug builds).
const SMOKE_POOL_BYTES: usize = 1536 * 1024;
const SMOKE_CACHE_BYTES: usize = 4 * 1024 * 1024;
const SMOKE_FAT_ROWS: usize = 24;
const SMOKE_FAT_BYTES: usize = 512 * 1024;
const SMOKE_RICH_ROWS: usize = 28;
const SMOKE_RICH_BYTES: usize = 256 * 1024;
const SMOKE_WIDE_CASES: &str = "0,1,2,6,7,8,9,10";

const CHILD_VAR: &str = "RIZZDB_RESOURCE_CHILD";
const CASE_VAR: &str = "RIZZDB_RESOURCE_CASE";
const SMOKE_VAR: &str = "RIZZDB_RESOURCE_SMOKE";
/// Set (to anything) to run without the cap and only report the heap each statement added: how
/// far over the cap a finding goes.
const UNCAPPED_VAR: &str = "RIZZDB_RESOURCE_UNCAPPED";
/// Ad-hoc statements for the child instead of generated ones (see `child_entry`).
const SQL_VAR: &str = "RIZZDB_RESOURCE_SQL";
const CHILD_TEST: &str = "child_entry";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    WideRows,
    Conjunctions,
    DerivedTables,
    DeepExpressions,
    LargeInputs,
}

/// One generated statement. `dml` statements run in a transaction that is rolled back, so the
/// fixture stays the same for every case.
#[derive(Clone)]
struct Case {
    class: Class,
    sql: String,
    dml: bool,
}

fn case_rng(seed: u64, idx: u64) -> ChaCha8Rng {
    ChaCha8Rng::seed_from_u64(splitmix64(seed ^ splitmix64(idx)))
}

fn storage_for(seed: u64) -> StorageKind {
    if seed.is_multiple_of(2) {
        StorageKind::Row
    } else {
        StorageKind::Column
    }
}

/// Statements every seed runs first (cases `0..PINNED`), one per known defect class, so that a
/// regression in any of them is found whatever the generated cases are: wide rows read whole by
/// a full scan, a key range or a column group; a long conjunction; nested derived tables whose
/// flattening composes a deep or an exponentially large expression.
fn pinned(idx: usize) -> Option<Case> {
    let wide = |sql: &str, dml: bool| Case {
        class: Class::WideRows,
        sql: sql.to_owned(),
        dml,
    };
    let case = match idx {
        0 => wide("SELECT count(*), sum(length(v)) FROM fat", false),
        1 => wide("SELECT id FROM fat WHERE id > 6 AND v LIKE '%z%'", false),
        2 => wide("DELETE FROM fat WHERE id > 0", true),
        3 => Case {
            class: Class::Conjunctions,
            sql: format!(
                "SELECT count(*) FROM t WHERE {}",
                (1..=6_000)
                    .map(|i| format!("id <> {i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ")
            ),
            dml: false,
        },
        4 => {
            let item = format!("x{}", " + 1".repeat(200));
            let mut sql = "SELECT k AS x FROM t".to_owned();
            for _ in 0..6 {
                sql = format!("SELECT {item} AS x FROM ({sql}) d");
            }
            Case {
                class: Class::DerivedTables,
                sql: format!("SELECT max(x) FROM ({sql}) e"),
                dml: false,
            }
        }
        5 => {
            let mut sql = "SELECT k AS x FROM t".to_owned();
            for _ in 0..30 {
                sql = format!("SELECT x + x AS x FROM ({sql}) d");
            }
            Case {
                class: Class::DerivedTables,
                sql: format!("SELECT max(x) FROM ({sql}) e"),
                dml: false,
            }
        }
        6 => {
            let mut list = String::with_capacity(12_000);
            for i in 0..2_000usize {
                if i > 0 {
                    list.push(',');
                }
                let _ = write!(list, "{i}");
            }
            Case {
                class: Class::DeepExpressions,
                sql: format!("SELECT count(*) FROM t WHERE k IN ({list})"),
                dml: false,
            }
        }
        7 => Case {
            class: Class::LargeInputs,
            sql: "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2097152) SELECT count(*) FROM r"
                .to_owned(),
            dml: false,
        },
        8 => wide(
            "SELECT count(*), sum(octet_length(bin)) FROM fat_rich",
            false,
        ),
        9 => wide(
            "SELECT count(*) FROM fat_rich WHERE doc->>'tag' = 'hit'",
            false,
        ),
        10 => wide(
            "SELECT count(*), sum(array_length(arr, 1)) FROM fat_rich",
            false,
        ),
        _ => return None,
    };
    Some(case)
}

fn gen_case(seed: u64, idx: u64) -> Case {
    if let Some(case) = pinned(usize::try_from(idx).expect("index")) {
        return case;
    }
    let mut rng = case_rng(seed, idx);
    match rng.random_range(0..5u32) {
        0 => gen_wide_rows(&mut rng),
        1 => gen_conjunctions(&mut rng),
        2 => gen_derived_tables(&mut rng),
        3 => gen_deep_expression(&mut rng),
        _ => gen_large_input(&mut rng),
    }
}

/// Statements over `fat` (1 MiB `TEXT`) and `fat_rich` (`BYTEA`, `JSON`, `TEXT[]`): every
/// row-reading chunk must be bounded by bytes, not only by rows.
fn gen_wide_rows(rng: &mut impl RngExt) -> Case {
    let k = rng.random_range(0..FAT_ROWS);
    let filter = match rng.random_range(0..3u32) {
        0 => String::new(),
        1 => format!(" WHERE id > {k}"),
        _ => format!(" WHERE id % 3 <> {}", k % 3),
    };
    let rich_k = rng.random_range(0..RICH_ROWS);
    let rich_filter = match rng.random_range(0..3u32) {
        0 => String::new(),
        1 => format!(" WHERE id > {rich_k}"),
        _ => format!(" WHERE id % 2 = {}", rich_k % 2),
    };
    let (sql, dml) = match rng.random_range(0..16u32) {
        0 => (
            format!("SELECT count(*), sum(length(v)) FROM fat{filter}"),
            false,
        ),
        1 => (
            format!(
                "SELECT id FROM fat{filter}{}",
                and_or_where(&filter, "v LIKE '%z%'")
            ),
            false,
        ),
        2 => (
            format!("SELECT id, length(v) FROM fat{filter} ORDER BY v DESC LIMIT 3"),
            false,
        ),
        3 => (format!("SELECT max(v) = min(v) FROM fat{filter}"), false),
        4 => (
            format!("SELECT length(string_agg(v, ',')) FROM fat{filter}"),
            false,
        ),
        5 => (
            "SELECT count(*) FROM fat a JOIN fat b ON a.id = b.id WHERE a.v <> b.v || 'x'"
                .to_owned(),
            false,
        ),
        6 => (
            format!("SELECT length(v || v || v) FROM fat WHERE id = {k}"),
            false,
        ),
        7 => (
            format!("SELECT substr(v, 1, 4), count(*) FROM fat{filter} GROUP BY v"),
            false,
        ),
        8 => (format!("DELETE FROM fat{filter}"), true),
        9 => (format!("UPDATE fat SET v = v || 'y'{filter}"), true),
        10 => (format!("DELETE FROM fat{filter} RETURNING id"), true),
        11 => (format!("INSERT INTO fat2 SELECT * FROM fat{filter}"), true),
        12 => (
            format!("SELECT count(*), sum(octet_length(bin)) FROM fat_rich{rich_filter}"),
            false,
        ),
        13 => (
            format!(
                "SELECT count(*) FROM fat_rich{rich_filter}{}",
                and_or_where(&rich_filter, "doc->>'tag' = 'hit'")
            ),
            false,
        ),
        14 => (
            format!("SELECT count(*), sum(array_length(arr, 1)) FROM fat_rich{rich_filter}"),
            false,
        ),
        _ => (
            format!(
                "SELECT id, octet_length(bin), doc->>'tag' FROM fat_rich{rich_filter} ORDER BY id DESC LIMIT 3"
            ),
            false,
        ),
    };
    Case {
        class: Class::WideRows,
        sql,
        dml,
    }
}

fn and_or_where(filter: &str, pred: &str) -> String {
    if filter.is_empty() {
        format!(" WHERE {pred}")
    } else {
        format!(" AND {pred}")
    }
}

/// Long `AND` (and some `OR`) chains on every plan shape: a scan, a key lookup, an aggregate, a
/// join and a derived table.
fn gen_conjunctions(rng: &mut impl RngExt) -> Case {
    let n = rng.random_range(500..8_000usize);
    let col = if rng.random_range(0..2u32) == 0 {
        "id"
    } else {
        "k"
    };
    let (op, join) = if rng.random_range(0..4u32) == 0 {
        ("=", " OR ")
    } else {
        ("<>", " AND ")
    };
    let chain = |q: &str| {
        let mut s = String::new();
        for i in 0..n {
            if i > 0 {
                s.push_str(join);
            }
            let _ = write!(s, "{q}{col} {op} {}", i * 7 + 1);
        }
        s
    };
    let sql = match rng.random_range(0..5u32) {
        0 => format!("SELECT count(*) FROM t WHERE {}", chain("")),
        1 => format!("SELECT * FROM t WHERE id = 5 AND ({})", chain("")),
        2 => format!(
            "SELECT k % 7, count(*) FROM t WHERE {} GROUP BY k % 7",
            chain("")
        ),
        3 => format!(
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE {}",
            chain("a.")
        ),
        _ => format!(
            "SELECT count(*) FROM (SELECT * FROM t WHERE {}) d",
            chain("")
        ),
    };
    Case {
        class: Class::Conjunctions,
        sql,
        dml: false,
    }
}

/// Nested derived tables whose items an outer statement references: flattening them composes
/// one expression per level.
fn gen_derived_tables(rng: &mut impl RngExt) -> Case {
    let doubling = rng.random_range(0..2u32) == 0;
    let (levels, item) = if doubling {
        (rng.random_range(8..36usize), "x + x".to_owned())
    } else {
        let width = rng.random_range(20..250usize);
        let mut item = "x".to_owned();
        for _ in 0..width {
            item.push_str(" + 1");
        }
        (rng.random_range(2..9usize), item)
    };
    let mut sql = "SELECT k % 3 AS x FROM t".to_owned();
    for _ in 0..levels {
        sql = format!("SELECT {item} AS x FROM ({sql}) d");
    }
    let sql = match rng.random_range(0..3u32) {
        0 => format!("SELECT max(x) FROM ({sql}) e"),
        1 => format!("SELECT x FROM ({sql}) e WHERE x > 1 ORDER BY x LIMIT 2"),
        _ => format!("SELECT x, count(*) FROM ({sql}) e GROUP BY x"),
    };
    Case {
        class: Class::DerivedTables,
        sql,
        dml: false,
    }
}

/// Deep and wide expressions: nesting of every kind past and within the tree limits, long `IN`
/// lists, long concatenations and select lists.
fn gen_deep_expression(rng: &mut impl RngExt) -> Case {
    let depth = rng.random_range(50..3_000usize);
    let sql = match rng.random_range(0..9u32) {
        0 => format!(
            "SELECT {}k{} FROM t LIMIT 1",
            "(".repeat(depth),
            ")".repeat(depth)
        ),
        1 => format!(
            "SELECT {}k{} FROM t LIMIT 1",
            "abs(".repeat(depth),
            ")".repeat(depth)
        ),
        2 => format!("SELECT {}1 FROM t LIMIT 1", "- ".repeat(depth)),
        3 => {
            let mut e = "k".to_owned();
            for i in 0..depth.min(1_500) {
                e = format!("CASE WHEN k > {i} THEN {e} ELSE {i} END");
            }
            format!("SELECT count({e}) FROM t")
        }
        4 => {
            let list: Vec<String> = (0..depth * 10).map(|i| i.to_string()).collect();
            format!("SELECT count(*) FROM t WHERE k IN ({})", list.join(", "))
        }
        5 => {
            let parts: Vec<&str> = (0..depth).map(|_| "s").collect();
            format!("SELECT length({}) FROM t", parts.join(" || "))
        }
        6 => {
            let items: Vec<String> = (0..depth).map(|i| format!("k + {i}")).collect();
            format!("SELECT {} FROM t LIMIT 2", items.join(", "))
        }
        7 => {
            let mut sql = "SELECT k FROM t".to_owned();
            for _ in 0..depth.min(400) {
                sql = format!("SELECT k FROM t WHERE k IN ({sql})");
            }
            format!("SELECT count(*) FROM ({sql}) d")
        }
        _ => {
            let mut e = "s".to_owned();
            for _ in 0..depth.min(2_000) {
                e = format!("coalesce(upper({e}), 'a')");
            }
            format!("SELECT max({e}) FROM t")
        }
    };
    Case {
        class: Class::DeepExpressions,
        sql,
        dml: false,
    }
}

/// Inputs and results far larger than the pool, and statements far longer than the timeout.
fn gen_large_input(rng: &mut impl RngExt) -> Case {
    let big = rng.random_range(20..31u32);
    let n = 1u64 << big;
    let sql = match rng.random_range(0..13u32) {
        0 => format!("SELECT count(*) FROM generate_series(1, {n}) g"),
        1 => format!("SELECT length(repeat('x', {n}))"),
        2 => format!("SELECT length(lpad('x', {n}, 'ab'))"),
        3 => format!("SELECT g FROM generate_series(1, {n}) g ORDER BY g DESC LIMIT 1"),
        4 => format!(
            "SELECT length(string_agg(s, ',')) FROM t, generate_series(1, {}) g",
            n >> 10
        ),
        5 => "SELECT count(*) FROM t a, t b, t c".to_owned(),
        6 => "SELECT a.s, b.s FROM t a, t b ORDER BY a.s, b.s DESC LIMIT 1".to_owned(),
        7 => format!(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < {n}) \
             SELECT count(*) FROM r"
        ),
        8 => format!(
            "SELECT g % 1000003, count(*) FROM generate_series(1, {n}) g GROUP BY g % 1000003"
        ),
        9 => format!("SELECT count(DISTINCT g) FROM generate_series(1, {n}) g"),
        10 => format!("SELECT length(repeat(s, {})) FROM t", n >> 8),
        11 => format!(
            "SELECT array_length(array_agg(s), 1) FROM t, generate_series(1, {}) g",
            (n >> 12).max(1)
        ),
        _ => format!(
            "SELECT count(*) FROM t a JOIN generate_series(1, {}) g ON a.k = g % 100",
            n >> 4
        ),
    };
    Case {
        class: Class::LargeInputs,
        sql,
        dml: false,
    }
}

/// The child: builds the fixture, then runs cases `start..CASES` (or only `RIZZDB_RESOURCE_CASE`)
/// and prints one `@@` line per event on stdout.
#[test]
// The wall clock and a thread with a server connection's stack are what the oracle measures:
// the deadline as a client sees it, on the stack a statement has in the server (docs/internals/testing.md).
#[allow(clippy::disallowed_methods)]
fn child_entry() {
    let Ok(spec) = std::env::var(CHILD_VAR) else {
        return;
    };
    let (seed, start) = spec.split_once(':').expect("seed:start");
    let seed: u64 = seed.parse().expect("seed");
    let start: u64 = start.parse().expect("start");
    // A comma-separated list runs those cases in order (a case twice shows what it leaves).
    let only: Option<Vec<u64>> = std::env::var(CASE_VAR)
        .ok()
        .map(|c| c.split(',').map(|i| i.parse().expect("case")).collect());
    let smoke = std::env::var_os(SMOKE_VAR).is_some();
    let pool_bytes = if smoke { SMOKE_POOL_BYTES } else { POOL_BYTES };
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Arc::new(fixture(dir.path(), storage_for(seed), smoke));
    let cases: Vec<u64> = match only {
        Some(c) => c,
        None => (start..CASES).collect(),
    };
    let uncapped = std::env::var_os(UNCAPPED_VAR).is_some();
    let mut out = std::io::stdout();
    // Ad-hoc statements (`;`-separated, a leading `!` marks DML) instead of generated ones, to
    // measure a statement of one's own against the same fixture.
    let adhoc: Option<Vec<Case>> = std::env::var(SQL_VAR).ok().map(|all| {
        all.split(';')
            .map(|sql| Case {
                class: Class::WideRows,
                dml: sql.trim_start().starts_with('!'),
                sql: sql.trim_start().trim_start_matches('!').to_owned(),
            })
            .collect()
    });
    let cases = match &adhoc {
        Some(a) => (0..a.len() as u64).collect(),
        None => cases,
    };
    for idx in cases {
        let case = match &adhoc {
            Some(a) => a[usize::try_from(idx).expect("index")].clone(),
            None => gen_case(seed, idx),
        };
        writeln!(
            out,
            "@@start {idx} {:?} {}",
            case.class,
            truncate(&case.sql, 160)
        )
        .expect("stdout");
        out.flush().expect("stdout");
        let base = ALLOC.live();
        ALLOC.reset_peak();
        if !uncapped {
            ALLOC.set_cap(Some(base + CAP_MULTIPLE * pool_bytes));
        }
        let started = Instant::now();
        let db2 = Arc::clone(&db);
        let outcome = std::thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || catch_unwind(AssertUnwindSafe(|| run_case(&db2, &case))))
            .expect("spawn")
            .join()
            .expect("join");
        let elapsed = started.elapsed();
        ALLOC.set_cap(None);
        let added = ALLOC.peak().saturating_sub(base);
        let outcome = match outcome {
            Ok(Ok(())) => "ok".to_owned(),
            Ok(Err(e)) => format!("err {}", one_line(&e)),
            Err(p) => {
                let msg = panic_message(&*p);
                writeln!(out, "@@finding {idx} panic {}", one_line(&msg)).expect("stdout");
                "panic".to_owned()
            }
        };
        if elapsed > TIMEOUT + LATE {
            writeln!(
                out,
                "@@finding {idx} late ended {} ms after it started (timeout {} ms + {} ms)",
                elapsed.as_millis(),
                TIMEOUT.as_millis(),
                LATE.as_millis()
            )
            .expect("stdout");
        }
        writeln!(
            out,
            "@@done {idx} {added} {} {outcome}",
            elapsed.as_millis()
        )
        .expect("stdout");
        out.flush().expect("stdout");
    }
}

fn run_case(db: &Database, case: &Case) -> Result<(), String> {
    if case.dml {
        let mut conn = db.connect();
        conn.begin().map_err(|e| format!("{e}"))?;
        let res = conn
            .execute(&case.sql)
            .map(drop)
            .map_err(|e| format!("{e}"));
        conn.rollback().map_err(|e| format!("rollback: {e}"))?;
        res
    } else {
        db.execute(&case.sql).map(drop).map_err(|e| format!("{e}"))
    }
}

fn fixture(dir: &std::path::Path, storage: StorageKind, smoke: bool) -> Database {
    let (cache_bytes, pool_bytes, fat_rows, fat_bytes, rich_rows, rich_bytes) = if smoke {
        (
            SMOKE_CACHE_BYTES,
            SMOKE_POOL_BYTES,
            SMOKE_FAT_ROWS,
            SMOKE_FAT_BYTES,
            SMOKE_RICH_ROWS,
            SMOKE_RICH_BYTES,
        )
    } else {
        (
            CACHE_BYTES,
            POOL_BYTES,
            FAT_ROWS,
            FAT_BYTES,
            RICH_ROWS,
            RICH_BYTES,
        )
    };
    let bounded = DatabaseConfig {
        storage,
        // No background work, and small caches warmed before the cases (`WARM`): the heap a
        // statement adds is the statement's own, not a cache filling up to its budget.
        workers: 0,
        memory_budget: Some(cache_bytes as u64),
        row_cache_bytes: Some((cache_bytes / 8) as u64),
        query_memory_limit: Some(pool_bytes),
        statement_timeout: Some(TIMEOUT),
        ..DatabaseConfig::default()
    };
    // Loaded without the tight test bounds (a debug build loads slowly), then reopened with them.
    let setup = DatabaseConfig {
        memory_budget: None,
        row_cache_bytes: None,
        query_memory_limit: None,
        statement_timeout: None,
        ..bounded.clone()
    };
    let db = Database::create_with(dir, setup).expect("create");
    for ddl in [
        "CREATE TABLE fat (id INT PRIMARY KEY, v TEXT)",
        "CREATE TABLE fat2 (id INT PRIMARY KEY, v TEXT)",
        "CREATE TABLE fat_rich (id INT PRIMARY KEY, bin BYTEA, doc JSON, arr TEXT[])",
        "CREATE TABLE t (id INT PRIMARY KEY, k INT, s TEXT)",
    ] {
        db.execute(ddl).expect(ddl);
    }
    let load_rich = |db: &Database| {
        let elem_len = (rich_bytes / 4).max(16);
        let rows = (0..rich_rows).map(|id| {
            let fill = b'a' + u8::try_from(id % 26).expect("letter");
            let tag = if id % 2 == 0 { "hit" } else { "miss" };
            let bin = vec![fill; rich_bytes];
            let json_pad = String::from_utf8(vec![fill; rich_bytes]).expect("ascii");
            let doc = rizzdb_core::Json::parse(&format!(
                "{{\"tag\":\"{tag}\",\"id\":{id},\"blob\":\"{json_pad}\"}}"
            ))
            .expect("json");
            let elem = String::from_utf8(vec![fill; elem_len]).expect("ascii");
            let arr = rizzdb_core::ArrayVal::from_values(
                rizzdb_core::ArrayElemType::Text,
                &[4],
                &[1],
                &[
                    rizzdb_core::Value::Text(elem.clone().into()),
                    rizzdb_core::Value::Text(elem.clone().into()),
                    rizzdb_core::Value::Text(elem.clone().into()),
                    rizzdb_core::Value::Text(elem.into()),
                ],
            )
            .expect("array");
            vec![
                rizzdb_core::Value::Int32(i32::try_from(id).expect("id")),
                rizzdb_core::Value::Bytes(bin.into()),
                rizzdb_core::Value::Json(doc),
                rizzdb_core::Value::Array(arr),
            ]
        });
        db.insert_rows("fat_rich", rows).expect("insert fat_rich");
    };
    if smoke {
        let mut conn = db.connect();
        conn.begin().expect("begin smoke load");
        for id in 0..fat_rows {
            let letter = char::from(b'a' + u8::try_from(id % 26).expect("letter"));
            let sql = format!("INSERT INTO fat VALUES ({id}, repeat('{letter}', {fat_bytes}))");
            conn.execute(&sql).expect("insert fat");
        }
        let mut values = String::new();
        for id in 0..200usize {
            if id > 0 {
                values.push_str(", ");
            }
            let _ = write!(values, "({id}, {}, 'row-{id}-{}')", id % 97, id % 13);
        }
        conn.execute(&format!("INSERT INTO t VALUES {values}"))
            .expect("insert smoke t");
        conn.commit().expect("commit smoke load");
    } else {
        for id in 0..fat_rows {
            let letter = char::from(b'a' + u8::try_from(id % 26).expect("letter"));
            let sql = format!("INSERT INTO fat VALUES ({id}, repeat('{letter}', {fat_bytes}))");
            db.execute(&sql).expect("insert fat");
        }
        let mut values = String::new();
        for id in 0..T_ROWS {
            if id > 0 {
                values.push_str(", ");
            }
            let _ = write!(values, "({id}, {}, 'row-{id}-{}')", id % 97, id % 13);
        }
        db.execute(&format!("INSERT INTO t VALUES {values}"))
            .expect("insert t");
    }
    load_rich(&db);
    db.checkpoint().expect("checkpoint");
    db.close().expect("close");
    let db = Database::open_with(dir, bounded).expect("reopen");
    let warm: &[&str] = if smoke { &WARM[..4] } else { &WARM };
    for sql in warm {
        // Under the bounds: a statement a slow build cancels warms less, which is all.
        let _ = db.execute(sql);
    }
    db
}

/// Statements that read every table through each read path once, so the caches hold what they
/// keep before the first case.
const WARM: [&str; 7] = [
    "SELECT sum(length(v)) FROM fat",
    "SELECT count(*) FROM fat WHERE id >= 0 AND v LIKE '%q%'",
    "SELECT count(*) FROM fat WHERE id % 2 = 0 AND v LIKE '%q%'",
    "SELECT count(*) FROM fat_rich WHERE id >= 0",
    "SELECT sum(length(s)) FROM t",
    "SELECT count(*) FROM t WHERE id >= 0 AND s LIKE '%q%'",
    "SELECT count(*) FROM t a JOIN t b ON a.id = b.id",
];

fn one_line(s: &str) -> String {
    let s: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    truncate(&s, 300)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes)", &s[..end], s.len())
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "<non-string panic>".to_owned())
}

/// What one child run reported.
#[derive(Default)]
struct ChildReport {
    started: Option<u64>,
    done: Vec<u64>,
    findings: Vec<(u64, String)>,
    /// Per class: the most heap a statement added and the longest statement.
    added: BTreeMap<u64, (u64, u64)>,
}

fn parse_child(stdout: &str) -> ChildReport {
    let mut r = ChildReport::default();
    for line in stdout.lines() {
        // libtest prints `test child_entry ... ` before the first line, without a newline.
        let Some(at) = line.find("@@") else {
            continue;
        };
        let rest = &line[at + 2..];
        let mut words = rest.splitn(3, ' ');
        let kind = words.next().unwrap_or_default();
        let idx: u64 = words
            .next()
            .unwrap_or_default()
            .parse()
            .expect("case index");
        let tail = words.next().unwrap_or_default();
        match kind {
            "start" => r.started = Some(idx),
            "done" => {
                r.done.push(idx);
                let mut f = tail.split(' ');
                let added: u64 = f.next().unwrap_or_default().parse().unwrap_or(0);
                let ms: u64 = f.next().unwrap_or_default().parse().unwrap_or(0);
                r.added.insert(idx, (added, ms));
            }
            "finding" => r.findings.push((idx, tail.to_owned())),
            _ => {}
        }
    }
    r
}

/// Why a child died, from its stderr.
fn classify_death(stderr: &str, status: std::process::ExitStatus, pool_bytes: usize) -> String {
    if let Some(line) = stderr
        .lines()
        .find(|l| l.contains("has overflowed its stack"))
    {
        return format!("stack overflow: {}", line.trim());
    }
    if let Some(line) = stderr.lines().find(|l| l.contains("memory allocation of")) {
        return format!(
            "cap: allocation past {} MiB over the heap at the start ({})",
            (CAP_MULTIPLE * pool_bytes) >> 20,
            line.trim()
        );
    }
    let tail: Vec<&str> = stderr.lines().rev().take(3).collect();
    format!("crash: {status} ({})", one_line(&tail.join(" | ")))
}

/// Runs one seed's cases in child processes and returns its findings.
fn run_seed(seed: u64, only: Option<&str>, smoke: bool) -> Vec<String> {
    let exe = std::env::current_exe().expect("current exe");
    let pool_bytes = if smoke { SMOKE_POOL_BYTES } else { POOL_BYTES };
    let mut next = 0u64;
    let mut findings = Vec::new();
    let mut by_class: BTreeMap<Class, (u64, u64, u64)> = BTreeMap::new();
    for _ in 0..MAX_CHILDREN {
        let mut cmd = Command::new(&exe);
        cmd.args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_VAR, format!("{seed}:{next}"))
            .env_remove(SEED_VAR);
        if let Some(c) = only {
            cmd.env(CASE_VAR, c);
        } else {
            cmd.env_remove(CASE_VAR);
        }
        if smoke {
            cmd.env(SMOKE_VAR, "1");
        } else {
            cmd.env_remove(SMOKE_VAR);
        }
        let out = cmd.output().expect("spawn the child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let report = parse_child(&stdout);
        for (idx, what) in &report.findings {
            findings.push(finding(seed, *idx, what));
        }
        for (idx, (added, ms)) in &report.added {
            let e = by_class.entry(gen_case(seed, *idx).class).or_default();
            e.0 += 1;
            e.1 = e.1.max(*added);
            e.2 = e.2.max(*ms);
        }
        let died_in = report
            .started
            .filter(|s| !report.done.contains(s) && !out.status.success());
        match died_in {
            Some(idx) => {
                findings.push(finding(
                    seed,
                    idx,
                    &classify_death(&stderr, out.status, pool_bytes),
                ));
                if only.is_some() || idx + 1 >= CASES {
                    break;
                }
                next = idx + 1;
            }
            None => {
                assert!(
                    out.status.success(),
                    "seed={seed}: the child failed outside a case: {}\n{stderr}",
                    out.status
                );
                break;
            }
        }
    }
    for (class, (n, added, ms)) in by_class {
        eprintln!(
            "seed={seed} {class:?}: {n} cases, most heap added {} KiB, longest {ms} ms",
            added >> 10
        );
    }
    findings
}

fn finding(seed: u64, idx: u64, what: &str) -> String {
    let case = gen_case(seed, idx);
    format!(
        "{:?} case {idx}: {what}\n  reproduce: {SEED_VAR}={seed} {CASE_VAR}={idx} cargo nextest run \
         --cargo-profile release-checked -p rizzdb-bench --test resource\n  SQL: {}",
        case.class,
        truncate(&case.sql, 400)
    )
}

/// Fast push-CI smoke check: runs `SMOKE_WIDE_CASES` (`TEXT`, `BYTEA`, `JSON`, `TEXT[]` wide
/// rows, `DeepExpressions` `IN`-list, and `WITH RECURSIVE`) on both `Row` (`Lsm`) and `Column`
/// storage under the tightened `4x` hard allocator cap.
#[test]
fn pinned_wide_rows_smoke() {
    if std::env::var(CHILD_VAR).is_ok() {
        return;
    }
    let mut findings = Vec::new();
    for seed in [0u64, 1u64] {
        findings.extend(run_seed(seed, Some(SMOKE_WIDE_CASES), true));
    }
    assert!(
        findings.is_empty(),
        "{} WideRows smoke finding(s):\n{}",
        findings.len(),
        findings.join("\n")
    );
}

/// The oracle: every generated statement ends within the cap and the deadline, without a crash.
#[test]
fn statements_stay_within_the_memory_cap_and_the_deadline() {
    if std::env::var(CHILD_VAR).is_ok() {
        return;
    }
    let only = std::env::var(CASE_VAR).ok();
    let mut findings = Vec::new();
    for seed in history_seeds(4) {
        findings.extend(run_seed(seed, only.as_deref(), false));
    }
    assert!(
        findings.is_empty(),
        "{} resource finding(s):\n{}",
        findings.len(),
        findings.join("\n")
    );
}
