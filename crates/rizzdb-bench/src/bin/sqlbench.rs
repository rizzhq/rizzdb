//! `rizzdb-sqlbench`: the embedded database driven by SQL from files, for comparisons with
//! other engines (`scripts/bench/compare/compare.py`).
//!
//! ```text
//! rizzdb-sqlbench load --dir DIR --storage row|column --schema FILE [--after FILE]
//!                      [--table NAME:TYPES:FILE]...
//! rizzdb-sqlbench run --dir DIR --storage row|column --plan FILE [--memory-mb MB]
//! ```
//!
//! `load` creates the database, runs the statements of `--schema` (separated by `;`), inserts
//! the rows of each tab-separated file (TYPES: one letter per column, `i` integer, `f` float,
//! `t` text, `b` boolean, `j` JSON; an empty field is NULL), runs `--after` (indexes), then checkpoints,
//! compacts the loaded tables and waits for their indexes and the maintenance.
//!
//! `run` opens the database and runs the plan, a JSON object `{"warmups": n, "repeats": n,
//! "budget_ms": n, "queries": [{"name": "...", "sql": ["...", ...]}]}`: each query's statements
//! in turn (`warmups` unmeasured runs, then `repeats` measured ones; fewer of both for a query
//! that is slow against `budget_ms`; run `k` uses statement `k` modulo their number). It prints one JSON line per step: `{"open_ms": ...}`, then per query
//! `{"name", "ms": [...], "rows": [[...]]}` (the rows of the first run) or `{"name", "error"}`,
//! then `{"peak_rss_kb": ...}`. A time covers the statement from its text to its rows in memory.
//! A statement that is not a `SELECT` is executed, and its row is the count of rows it changed;
//! an `EXPLAIN` (or `EXPLAIN ANALYZE`) has one text row per line of its plan.
//! A query may have `warmups` and `repeats` of its own, a `check` statement (run after its
//! runs: the line's rows are then the check's, what the query's writes left) and `background`
//! statements with `pace_ms` (a second thread runs each once, in turn, while the query's own
//! statements are measured; the line then has `"background": {"done": n, "s": seconds}`).

// Measurement code: the wall clock and the caller's own files (ADR-0011 binds the engine).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::Value;
use serde_json::{Value as Json, json};

type Res<T> = std::result::Result<T, String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = real_main(&args) {
        eprintln!("rizzdb-sqlbench: {e}");
        std::process::exit(1);
    }
}

fn parse_query_memory_limit(opts: &BTreeMap<String, Vec<String>>) -> Res<Option<usize>> {
    match opts.get("memory-mb").and_then(|v| v.first()) {
        Some(raw) => {
            let mb: usize = raw.parse().map_err(|e| format!("--memory-mb {raw}: {e}"))?;
            Ok((mb > 0).then(|| mb.saturating_mul(1024 * 1024)))
        }
        None => Ok(None),
    }
}

fn real_main(args: &[String]) -> Res<()> {
    let (cmd, rest) = args
        .split_first()
        .ok_or("usage: rizzdb-sqlbench load|run ...")?;
    let opts = options(rest)?;
    let one = |name: &str| -> Res<&str> {
        opts.get(name)
            .and_then(|v| v.first())
            .map(String::as_str)
            .ok_or(format!("--{name} is required"))
    };
    let storage = match one("storage")? {
        "row" => StorageKind::Row,
        "column" => StorageKind::Column,
        other => return Err(format!("--storage {other}: row or column")),
    };
    let query_memory_limit = parse_query_memory_limit(&opts)?;
    let workers = match opts.get("workers").and_then(|v| v.first()) {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|e| format!("--workers {raw}: {e}"))?,
        None if cmd == "load" => std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .clamp(1, 4),
        None => 1,
    };
    let config = DatabaseConfig {
        storage,
        workers,
        query_memory_limit,
        ..DatabaseConfig::embedded()
    };
    match cmd.as_str() {
        "load" => {
            let db = Database::create_with(one("dir")?, config).map_err(err)?;
            let schema = read(one("schema")?)?;
            let after = match opts.get("after").and_then(|v| v.first()) {
                Some(p) => read(p)?,
                None => String::new(),
            };
            let tables = opts.get("table").cloned().unwrap_or_default();
            let report = load(&db, &schema, &after, &tables)?;
            println!("{report}");
            db.close().map_err(err)
        }
        "run" => {
            let plan: Json =
                serde_json::from_str(&read(one("plan")?)?).map_err(|e| e.to_string())?;
            let t = Instant::now();
            let db = Database::open_with(one("dir")?, config).map_err(err)?;
            println!("{}", json!({"open_ms": ms(t.elapsed())}));
            for line in run(&db, &plan)? {
                println!("{line}");
            }
            println!("{}", json!({"peak_rss_kb": peak_rss_kb()}));
            Ok(())
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn err(e: rizzdb_core::Error) -> String {
    e.to_string()
}

fn read(path: &str) -> Res<String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e9).round() / 1e6
}

/// `--name value` pairs; a name may repeat.
fn options(args: &[String]) -> Res<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let name = a
            .strip_prefix("--")
            .ok_or(format!("unexpected argument {a}"))?;
        let value = it.next().ok_or(format!("{a} needs a value"))?;
        out.entry(name.to_owned()).or_default().push(value.clone());
    }
    Ok(out)
}

/// The statements of `text`, separated by `;`.
fn statements(text: &str) -> impl Iterator<Item = &str> {
    text.split(';').map(str::trim).filter(|s| !s.is_empty())
}

/// One field of a tab-separated file as a value of type `t` (`i`, `f`, `t`, `b`), matching the
/// target column's declared `DataType` width when known.
fn field(t: char, dt: Option<rizzdb_core::DataType>, s: &str) -> Res<Value> {
    if s.is_empty() && t != 't' {
        return Ok(Value::Null);
    }
    let bad = |e: &dyn std::fmt::Display| format!("field {s:?} as {t}: {e}");
    Ok(match t {
        'i' => match dt {
            Some(rizzdb_core::DataType::Int16) => Value::Int16(s.parse().map_err(|e| bad(&e))?),
            Some(rizzdb_core::DataType::Int32) => Value::Int32(s.parse().map_err(|e| bad(&e))?),
            _ => Value::Int64(s.parse().map_err(|e| bad(&e))?),
        },
        'f' => match dt {
            Some(rizzdb_core::DataType::Float32) => {
                Value::Float32(rizzdb_core::F32::new(s.parse().map_err(|e| bad(&e))?))
            }
            _ => Value::Float64(rizzdb_core::F64::new(s.parse().map_err(|e| bad(&e))?)),
        },
        't' => Value::Text(s.into()),
        'j' => Value::Json(rizzdb_core::Json::parse(s).map_err(|e| bad(&e))?),
        'b' => Value::Bool(match s {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(bad(&"not a boolean")),
        }),
        _ => return Err(format!("unknown column type {t}")),
    })
}

/// `load`: the schema, the tables' rows via `Database::bulk_load`, the statements after, then a
/// settled database. Returns a JSON line with the rows and the seconds of each step.
fn load(db: &Database, schema: &str, after: &str, tables: &[String]) -> Res<Json> {
    let t0 = Instant::now();
    for s in statements(schema) {
        db.execute(s).map_err(|e| format!("{s}: {e}"))?;
    }
    let mut rows = BTreeMap::new();
    let mut names = Vec::new();
    for spec in tables {
        let mut parts = spec.splitn(3, ':');
        let (Some(name), Some(types), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("--table {spec}: NAME:TYPES:FILE"));
        };
        let types: Vec<char> = types.chars().collect();
        let col_types: Vec<rizzdb_core::DataType> = {
            let eng = db.engine_arc();
            let tx = eng.begin_read_only();
            let tid = tx
                .table(&rizzdb_core::ObjectName::in_public(name))
                .map_err(err)?;
            tx.table_def(tid)
                .map_err(err)?
                .live_columns()
                .map(|(_, c)| c.data_type)
                .collect()
        };
        let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let mut reader = BufReader::with_capacity(256 << 10, file);
        let mut line = String::new();
        let mut row_idx = 0usize;
        let mut parse_err: Option<String> = None;
        let iter = std::iter::from_fn(|| {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => None,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut values = Vec::with_capacity(types.len());
                    for (idx, (s, t)) in trimmed.split('\t').zip(&types).enumerate() {
                        match field(*t, col_types.get(idx).copied(), s) {
                            Ok(v) => values.push(v),
                            Err(e) => {
                                parse_err = Some(e);
                                return None;
                            }
                        }
                    }
                    if values.len() != types.len() {
                        parse_err =
                            Some(format!("{path}: row {row_idx} has {} fields", values.len()));
                        return None;
                    }
                    row_idx += 1;
                    Some(values)
                }
                Err(e) => {
                    parse_err = Some(e.to_string());
                    None
                }
            }
        });
        let n = db.bulk_load(name, iter).map_err(err)?;
        if let Some(e) = parse_err {
            return Err(e);
        }
        rows.insert(name.to_owned(), n);
        names.push(name.to_owned());
    }
    let loaded = t0.elapsed();
    // The phases after the rows, each to its end: where a load's time goes.
    let mut phases = Vec::new();
    let mut phase = |name: &str, t: Instant| phases.push(json!([name, t.elapsed().as_secs_f64()]));
    let mut after_statements = Vec::new();
    let t = Instant::now();
    for s in statements(after) {
        let ts = Instant::now();
        db.execute(s).map_err(|e| format!("{s}: {e}"))?;
        let label = s
            .split('(')
            .next()
            .unwrap_or(s)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        after_statements.push(json!([label, ts.elapsed().as_secs_f64()]));
    }
    phase("after", t);
    for name in &names {
        let t = Instant::now();
        if !db
            .wait_indexes_ready(name, Duration::from_secs(1800))
            .map_err(err)?
        {
            return Err(format!("the indexes of {name} are not ready"));
        }
        phase("indexes", t);
    }
    let t = Instant::now();
    if !db.settle(Duration::from_secs(1800)).map_err(err)? {
        return Err("the maintenance did not settle".into());
    }
    phase("settle", t);
    let t = Instant::now();
    db.checkpoint().map_err(err)?;
    phase("checkpoint", t);
    Ok(json!({
        "rows": rows,
        "load_s": loaded.as_secs_f64(),
        "phases_s": phases,
        "after_statements_s": after_statements,
        "total_s": t0.elapsed().as_secs_f64(),
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int16(i) => json!(i),
        Value::Int32(i) => json!(i),
        Value::Int64(i) => json!(i),
        Value::Float32(f) => json!(f.get()),
        Value::Float64(f) => json!(f.get()),
        Value::Text(s) => json!(&**s),
        Value::Decimal(d) => json!(d.to_string()),
        other => json!(format!("{other:?}")),
    }
}

/// One statement: a `SELECT` (or `WITH`) for its rows, an `EXPLAIN` for its plan (one text
/// row per line), any other for the count of rows it changed (one row of one number; no row
/// for a DDL statement).
fn statement(db: &Database, sql: &str) -> Res<Vec<Vec<Value>>> {
    let word = sql.split_whitespace().next().unwrap_or("");
    if word.eq_ignore_ascii_case("SELECT") || word.eq_ignore_ascii_case("WITH") {
        return Ok(db.query(sql).map_err(err)?.into_raw());
    }
    Ok(match db.execute(sql).map_err(err)? {
        rizzdb::SqlResult::Affected(n) => vec![vec![Value::Int64(n as i64)]],
        rizzdb::SqlResult::Explain(plan) => {
            plan.lines().map(|l| vec![Value::Text(l.into())]).collect()
        }
        _ => Vec::new(),
    })
}

/// The statements of key `k` of query `q`.
fn texts<'a>(q: &'a Json, k: &str) -> Vec<&'a str> {
    q[k].as_array()
        .map(|a| a.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default()
}

/// The background statements of a query, each once and in turn, a start every `pace` at
/// most, until `stop` or the last one: the statements done, the seconds they took in all and
/// the first error. At least the first statement runs.
fn background(
    db: &Database,
    sql: &[&str],
    pace: Duration,
    stop: &std::sync::atomic::AtomicBool,
) -> (usize, f64, Option<String>) {
    let started = Instant::now();
    let mut done = 0;
    for (i, s) in sql.iter().enumerate() {
        // The first one always runs: a query too short to meet it still reports its error.
        if i > 0 && stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let t = Instant::now();
        if let Err(e) = statement(db, s) {
            return (done, started.elapsed().as_secs_f64(), Some(e));
        }
        done += 1;
        if let Some(rest) = pace.checked_sub(t.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    (done, started.elapsed().as_secs_f64(), None)
}

/// `run`: one JSON line per query of `plan`.
fn run(db: &Database, plan: &Json) -> Res<Vec<Json>> {
    let queries = plan["queries"]
        .as_array()
        .ok_or("the plan has no queries")?;
    Ok(queries.iter().map(|q| run_query(db, plan, q)).collect())
}

/// Runs `sql` partitioned across `writers` concurrent threads synchronized at a barrier,
/// stopping each worker past `budget` ms (after at least one statement). Reports per-commit
/// latencies in `ms` and total committed count and wall seconds in `concurrent`.
fn run_concurrent(db: &Database, name: &str, sql: &[&str], writers: usize, budget: f64) -> Json {
    if writers == 0 {
        return json!({"name": name, "error": "concurrent writers must be >= 1"});
    }
    let ready = std::sync::Barrier::new(writers);
    let go = std::sync::Barrier::new(writers);
    let started = std::sync::OnceLock::new();
    let per_worker: Vec<Res<Vec<f64>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..writers)
            .map(|tid| {
                let ready = &ready;
                let go = &go;
                let started = &started;
                scope.spawn(move || -> Res<Vec<f64>> {
                    let mut lat = Vec::new();
                    if ready.wait().is_leader() {
                        let _ = started.set(Instant::now());
                    }
                    go.wait();
                    let t0 = *started.get().expect("leader set start");
                    for (idx, s) in sql.iter().skip(tid).step_by(writers).enumerate() {
                        if idx > 0 && budget > 0.0 && ms(t0.elapsed()) >= budget {
                            break;
                        }
                        let t = Instant::now();
                        statement(db, s)?;
                        lat.push(ms(t.elapsed()));
                    }
                    Ok(lat)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("concurrent writer thread"))
            .collect()
    });
    let elapsed_s = started
        .get()
        .map_or(0.0, |t0| (t0.elapsed().as_secs_f64() * 1e6).round() / 1e6);
    let mut times = Vec::new();
    for res in per_worker {
        match res {
            Ok(lat) => times.extend(lat),
            Err(e) => return json!({"name": name, "error": format!("concurrent: {e}")}),
        }
    }
    json!({
        "name": name,
        "ms": times,
        "rows": [],
        "concurrent": {"writers": writers, "done": times.len(), "s": elapsed_s},
    })
}

/// One query of a plan. Its own `warmups` and `repeats` stand for the plan's. With
/// `background` statements, a second thread runs them (a start every `pace_ms`) from before
/// the first run until after the last, and the line reports how many it did and in what
/// time. With `concurrent`, `n` threads each run their disjoint slice of `sql` at once.
/// With a `check` statement, the line's rows are that statement's after the runs (what
/// the writes of the query left), else the first run's.
fn run_query(db: &Database, plan: &Json, q: &Json) -> Json {
    let count = |k: &str| q[k].as_u64().or(plan[k].as_u64()).unwrap_or(0) as usize;
    let (warmups, repeats) = (count("warmups"), count("repeats").max(1));
    let budget = q["budget_ms"]
        .as_f64()
        .or(plan["budget_ms"].as_f64())
        .unwrap_or(0.0);
    let name = q["name"].as_str().unwrap_or("?");
    let sql = texts(q, "sql");
    if sql.is_empty() {
        return json!({"name": name, "error": "no statement"});
    }
    if let Some(writers) = q["concurrent"].as_u64() {
        return run_concurrent(db, name, &sql, writers as usize, budget);
    }
    let behind = texts(q, "background");
    let pace = Duration::from_secs_f64(q["pace_ms"].as_f64().unwrap_or(0.0) / 1000.0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut times = Vec::new();
    let mut first = Vec::new();
    let mut failed = None;
    let writes = std::thread::scope(|scope| {
        let writer =
            (!behind.is_empty()).then(|| scope.spawn(|| background(db, &behind, pace, &stop)));
        let started = Instant::now();
        let mut k = 0;
        for run in 0..warmups + repeats {
            // A query slow against the budget warms up less (until a quarter of the budget)
            // and stops repeating once past the budget, with one reading at least.
            let spent = ms(started.elapsed());
            let measured = run >= warmups;
            let over = if measured {
                !times.is_empty() && spent > budget
            } else {
                spent > budget / 4.0
            };
            if budget > 0.0 && over {
                if measured {
                    break;
                }
                continue;
            }
            let t = Instant::now();
            let result = if run == warmups && std::env::var_os("RIZZDB_SQLBENCH_PROFILE").is_some()
            {
                let (r, prof) = rizzdb_core::profile::capture(|| statement(db, sql[k % sql.len()]));
                eprintln!("[profile] {name}: {prof}");
                r
            } else {
                statement(db, sql[k % sql.len()])
            };
            match result {
                Ok(rows) => {
                    if measured {
                        times.push(ms(t.elapsed()));
                    }
                    if k == 0 {
                        first = rows;
                    }
                    k += 1;
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.map(|w| w.join().expect("the background thread"))
    });
    if failed.is_none()
        && let Some(check) = q["check"].as_str()
    {
        match statement(db, check) {
            Ok(rows) => first = rows,
            Err(e) => failed = Some(e),
        }
    }
    if let Some((_, _, Some(e))) = &writes {
        failed.get_or_insert(format!("background: {e}"));
    }
    if let Some(e) = failed {
        return json!({"name": name, "error": e});
    }
    let mut line = json!({
        "name": name,
        "ms": times,
        "rows": first
            .iter()
            .map(|r| r.iter().map(to_json).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    });
    if let Some((done, seconds, _)) = writes {
        line["background"] = json!({"done": done, "s": seconds});
    }
    line
}

/// The process's peak resident memory (`VmHWM` of `/proc/self/status`), 0 where unknown.
fn peak_rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|l| l.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_tab_separated_rows_and_runs_a_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("t.tsv");
        std::fs::write(&data, "1\ta\ttrue\t1.5\n2\tb\tfalse\t\n3\t\ttrue\t2.5\n").expect("write");
        let db = Database::create_with(dir.path().join("db"), DatabaseConfig::embedded())
            .expect("create");
        let schema = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, b BOOL, f FLOAT);";
        let spec = format!("t:itbf:{}", data.display());
        let report = load(&db, schema, "", &[spec]).expect("load");
        assert_eq!(report["rows"]["t"], 3);

        let plan = json!({"warmups": 1, "repeats": 2, "queries": [
            {"name": "point", "sql": ["SELECT s FROM t WHERE id = 1", "SELECT s FROM t WHERE id = 2"]},
            {"name": "sum", "sql": ["SELECT COUNT(*) AS n, SUM(f) AS f FROM t WHERE b = true"]},
            {"name": "bad", "sql": ["SELECT nothing FROM t"]},
        ]});
        let lines = run(&db, &plan).expect("run");
        // Runs 0 (warm-up), 1 and 2 use statements 0, 1, 0: the rows are the first run's.
        assert_eq!(lines[0]["rows"], json!([["a"]]));
        assert_eq!(lines[0]["ms"].as_array().map(Vec::len), Some(2));
        assert_eq!(lines[1]["rows"], json!([[2, 4.0]]));
        assert!(lines[2]["error"].is_string());
    }

    #[test]
    fn a_plan_writes_checks_and_reads_beside_background_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create_with(dir.path().join("db"), DatabaseConfig::embedded())
            .expect("create");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .expect("table");
        db.execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)")
            .expect("rows");
        let inserts: Vec<String> = (100..160)
            .map(|i| format!("INSERT INTO t VALUES ({i}, 1)"))
            .collect();
        let plan = json!({"warmups": 2, "repeats": 5, "queries": [
            {"name": "updates", "warmups": 0, "repeats": 3,
             "sql": ["UPDATE t SET v = v + 1 WHERE id = 1", "UPDATE t SET v = v + 1 WHERE id = 2",
                     "UPDATE t SET v = v + 1 WHERE id <= 2"],
             "check": "SELECT SUM(v) AS s FROM t"},
            {"name": "delete", "warmups": 0, "repeats": 1, "sql": ["DELETE FROM t WHERE id = 3"]},
            {"name": "beside", "sql": ["SELECT COUNT(*) AS n FROM t WHERE id < 100"],
             "background": inserts, "pace_ms": 0.0, "check": "SELECT COUNT(*) AS n FROM t WHERE id < 100"},
            {"name": "bad write", "warmups": 0, "repeats": 1, "sql": ["UPDATE nothing SET v = 1"]},
            {"name": "bad background", "sql": ["SELECT COUNT(*) AS n FROM t"],
             "background": ["INSERT INTO t VALUES (1, 1)"]},
        ]});
        let lines = run(&db, &plan).expect("run");
        // Each update once, no warm-up: 10 + 20 + 30 and four increments.
        assert_eq!(lines[0]["rows"], json!([[64]]));
        assert_eq!(lines[0]["ms"].as_array().map(Vec::len), Some(3));
        // A write's own row is the count of rows it changed.
        assert_eq!(lines[1]["rows"], json!([[1]]));
        assert_eq!(lines[2]["rows"], json!([[2]]));
        assert_eq!(lines[2]["ms"].as_array().map(Vec::len), Some(5));
        let done = lines[2]["background"]["done"].as_u64().expect("done");
        assert!((1..=60).contains(&done), "{done}");
        let n = db
            .query("SELECT COUNT(*) AS n FROM t")
            .expect("count")
            .into_raw();
        assert_eq!(n, vec![vec![Value::Int64(2 + done as i64)]]);
        assert!(lines[3]["error"].is_string());
        assert!(
            lines[4]["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("background: ")),
            "{}",
            lines[4]
        );
    }

    #[test]
    fn a_plan_runs_concurrent_writers_and_reports_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create_with(dir.path().join("db"), DatabaseConfig::embedded())
            .expect("create");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .expect("table");
        let inserts: Vec<String> = (1..=32)
            .map(|i| format!("INSERT INTO t VALUES ({i}, {i})"))
            .collect();
        let plan = json!({"warmups": 0, "repeats": 1, "queries": [
            {"name": "4 writers", "sql": inserts, "concurrent": 4, "budget_ms": 5000},
            {"name": "dup error", "sql": ["INSERT INTO t VALUES (1, 1)", "INSERT INTO t VALUES (1, 1)"],
             "concurrent": 2, "budget_ms": 5000},
        ]});
        let lines = run(&db, &plan).expect("run");
        assert_eq!(lines[0]["concurrent"]["writers"], 4);
        assert_eq!(lines[0]["concurrent"]["done"], 32);
        assert_eq!(lines[0]["ms"].as_array().map(Vec::len), Some(32));
        let n = db
            .query("SELECT COUNT(*) AS n FROM t")
            .expect("count")
            .into_raw();
        assert_eq!(n, vec![vec![Value::Int64(32)]]);
        assert!(
            lines[1]["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("concurrent: ")),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn explain_returns_its_plan_lines_as_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create_with(dir.path().join("db"), DatabaseConfig::embedded())
            .expect("create");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .expect("table");
        let plan = json!({"repeats": 1, "queries": [
            {"name": "plan", "sql": ["EXPLAIN SELECT v FROM t WHERE id = 1"]},
            {"name": "analyze", "sql": ["EXPLAIN ANALYZE SELECT v FROM t WHERE id = 1"]},
        ]});
        for line in run(&db, &plan).expect("run") {
            let rows = line["rows"].as_array().expect("rows");
            assert!(!rows.is_empty(), "{line}");
            assert!(rows.iter().all(|r| r[0].is_string()), "{line}");
        }
    }

    #[test]
    fn fields_and_options() {
        assert_eq!(field('i', None, "").unwrap(), Value::Null);
        assert_eq!(
            field('i', Some(rizzdb_core::DataType::Int32), "7").unwrap(),
            Value::Int32(7)
        );
        assert_eq!(field('t', None, "").unwrap(), Value::Text("".into()));
        assert!(field('i', None, "x").is_err());
        assert!(field('b', None, "maybe").is_err());
        assert!(matches!(
            field('j', None, r#"{"a": 1}"#).unwrap(),
            Value::Json(_)
        ));
        assert!(field('j', None, "{").is_err());
        let o = options(&["--a".into(), "1".into(), "--a".into(), "2".into()]).unwrap();
        assert_eq!(o["a"], vec!["1".to_owned(), "2".to_owned()]);
        assert!(options(&["a".into()]).is_err());
        assert_eq!(parse_query_memory_limit(&o).unwrap(), None);

        let zero = options(&["--memory-mb".into(), "0".into()]).unwrap();
        assert_eq!(parse_query_memory_limit(&zero).unwrap(), None);

        let cap = options(&["--memory-mb".into(), "300".into()]).unwrap();
        assert_eq!(
            parse_query_memory_limit(&cap).unwrap(),
            Some(300 * 1024 * 1024)
        );
        let bad = options(&["--memory-mb".into(), "abc".into()]).unwrap();
        assert!(parse_query_memory_limit(&bad).is_err());
    }

    #[test]
    fn query_memory_limit_enforces_pool_cap_during_plan_execution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DatabaseConfig {
            query_memory_limit: Some(128 * 1024),
            ..DatabaseConfig::embedded()
        };
        let db = Database::create_with(dir.path().join("db"), cfg).expect("create");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, pad TEXT NOT NULL)")
            .expect("table");
        let big = "x".repeat(512);
        let rows: Vec<String> = (1..=64).map(|i| format!("({i}, '{big}')")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .expect("insert");
        // Concatenation builds new strings; a plain column pair would share the scanned
        // dictionary and stay small.
        let plan = json!({"warmups": 0, "repeats": 1, "queries": [
            {"name": "cross_explode", "sql": ["SELECT a.pad || b.pad FROM t a CROSS JOIN t b"]}
        ]});
        let lines = run(&db, &plan).expect("run");
        assert!(
            lines[0]["error"]
                .as_str()
                .is_some_and(|e| e.to_ascii_lowercase().contains("memory")),
            "expected memory budget error, got: {}",
            lines[0]
        );
    }

    #[test]
    fn ms_preserves_sub_microsecond_resolution() {
        assert_eq!(ms(Duration::from_nanos(6_342)), 0.006342);
        assert_eq!(ms(Duration::from_nanos(6_789)), 0.006789);
        assert_ne!(
            ms(Duration::from_nanos(6_200)),
            ms(Duration::from_nanos(6_400))
        );
        assert_eq!(
            ms(Duration::from_millis(12) + Duration::from_nanos(345_678)),
            12.345678
        );
    }

    #[test]
    fn load_reports_after_statements_s() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tsv = dir.path().join("items.tsv");
        std::fs::write(&tsv, "1\ta\n2\tb\n").expect("write tsv");
        let db =
            Database::create_with(dir.path().join("db"), DatabaseConfig::embedded()).expect("db");
        let schema = "CREATE TABLE items (id BIGINT PRIMARY KEY, label TEXT NOT NULL);";
        let after = "CREATE INDEX idx_items_label ON items (label);\nCREATE INDEX idx_items_bm ON items USING BITMAP (label);";
        let table = format!("items:it:{}", tsv.display());
        let report = load(&db, schema, after, &[table]).expect("load");
        let stmts = report["after_statements_s"]
            .as_array()
            .expect("after_statements_s array");
        assert_eq!(stmts.len(), 2);
        assert_eq!(
            stmts[0][0].as_str(),
            Some("CREATE INDEX idx_items_label ON items")
        );
        assert_eq!(
            stmts[1][0].as_str(),
            Some("CREATE INDEX idx_items_bm ON items USING BITMAP")
        );
        assert!(stmts[0][1].as_f64().is_some_and(|v| v >= 0.0));
        assert!(stmts[1][1].as_f64().is_some_and(|v| v >= 0.0));
    }
}
