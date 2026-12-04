//! `rizzdb-sqlbench`: the embedded database driven by SQL from files, for comparisons with
//! other engines (`scripts/bench/compare/compare.py`).
//!
//! ```text
//! rizzdb-sqlbench load --dir DIR --storage row|column --schema FILE [--after FILE]
//!                      [--table NAME:TYPES:FILE]...
//! rizzdb-sqlbench run --dir DIR --storage row|column --plan FILE
//! ```
//!
//! `load` creates the database, runs the statements of `--schema` (separated by `;`), inserts
//! the rows of each tab-separated file (TYPES: one letter per column, `i` integer, `f` float,
//! `t` text, `b` boolean; an empty field is NULL), runs `--after` (indexes), then checkpoints,
//! compacts the loaded tables and waits for their indexes and the maintenance.
//!
//! `run` opens the database and runs the plan, a JSON object `{"warmups": n, "repeats": n,
//! "budget_ms": n, "queries": [{"name": "...", "sql": ["...", ...]}]}`: each query's statements
//! in turn (`warmups` unmeasured runs, then `repeats` measured ones; fewer of both for a query
//! that is slow against `budget_ms`; run `k` uses statement `k` modulo their number). It prints one JSON line per step: `{"open_ms": ...}`, then per query
//! `{"name", "ms": [...], "rows": [[...]]}` (the rows of the first run) or `{"name", "error"}`,
//! then `{"peak_rss_kb": ...}`. A time covers the statement from its text to its rows in memory.

// Measurement code: the wall clock and the caller's own files (ADR-0011 binds the engine).
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::Value;
use serde_json::{Value as Json, json};

/// Rows inserted per transaction by `load`.
const LOAD_BATCH: usize = 5_000;

type Res<T> = std::result::Result<T, String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = real_main(&args) {
        eprintln!("rizzdb-sqlbench: {e}");
        std::process::exit(1);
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
    let config = DatabaseConfig {
        storage,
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
    (d.as_secs_f64() * 1e6).round() / 1e3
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

/// One field of a tab-separated file as a value of type `t` (`i`, `f`, `t`, `b`).
fn field(t: char, s: &str) -> Res<Value> {
    if s.is_empty() && t != 't' {
        return Ok(Value::Null);
    }
    let bad = |e: &dyn std::fmt::Display| format!("field {s:?} as {t}: {e}");
    Ok(match t {
        'i' => Value::Int64(s.parse().map_err(|e| bad(&e))?),
        'f' => Value::Float64(rizzdb_core::F64::new(s.parse().map_err(|e| bad(&e))?)),
        't' => Value::Text(s.into()),
        'b' => Value::Bool(match s {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(bad(&"not a boolean")),
        }),
        _ => return Err(format!("unknown column type {t}")),
    })
}

/// `load`: the schema, the tables' rows, the statements after, then a settled database.
/// Returns a JSON line with the rows and the seconds of each step.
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
        let params: Vec<String> = (1..=types.len()).map(|i| format!("${i}")).collect();
        let insert = db
            .prepare(&format!(
                "INSERT INTO {name} VALUES ({})",
                params.join(", ")
            ))
            .map_err(err)?;
        let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let mut conn = db.connect();
        let mut n = 0usize;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|e| e.to_string())?;
            let values = line
                .split('\t')
                .zip(&types)
                .map(|(s, t)| field(*t, s))
                .collect::<Res<Vec<Value>>>()?;
            if values.len() != types.len() {
                return Err(format!("{path}: row {n} has {} fields", values.len()));
            }
            if n.is_multiple_of(LOAD_BATCH) {
                conn.begin().map_err(err)?;
            }
            conn.execute_prepared(&insert, &values).map_err(err)?;
            n += 1;
            if n.is_multiple_of(LOAD_BATCH) {
                conn.commit().map_err(err)?;
            }
        }
        if !n.is_multiple_of(LOAD_BATCH) {
            conn.commit().map_err(err)?;
        }
        rows.insert(name.to_owned(), n);
        names.push(name.to_owned());
    }
    let loaded = t0.elapsed();
    for s in statements(after) {
        db.execute(s).map_err(|e| format!("{s}: {e}"))?;
    }
    db.checkpoint().map_err(err)?;
    for name in &names {
        db.compact_table(name).map_err(err)?;
        if !db
            .wait_indexes_ready(name, Duration::from_secs(1800))
            .map_err(err)?
        {
            return Err(format!("the indexes of {name} are not ready"));
        }
    }
    if !db.settle(Duration::from_secs(1800)).map_err(err)? {
        return Err("the maintenance did not settle".into());
    }
    db.checkpoint().map_err(err)?;
    Ok(json!({
        "rows": rows,
        "load_s": loaded.as_secs_f64(),
        "total_s": t0.elapsed().as_secs_f64(),
    }))
}

fn to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int64(i) => json!(i),
        Value::Float64(f) => json!(f.get()),
        Value::Text(s) => json!(&**s),
        Value::Decimal(d) => json!(d.to_string()),
        other => json!(format!("{other:?}")),
    }
}

/// `run`: one JSON line per query of `plan`.
fn run(db: &Database, plan: &Json) -> Res<Vec<Json>> {
    let count = |k: &str| plan[k].as_u64().unwrap_or(0) as usize;
    let (warmups, repeats) = (count("warmups"), count("repeats").max(1));
    let budget = plan["budget_ms"].as_f64().unwrap_or(0.0);
    let queries = plan["queries"]
        .as_array()
        .ok_or("the plan has no queries")?;
    let mut out = Vec::new();
    for q in queries {
        let name = q["name"].as_str().unwrap_or("?");
        let sql: Vec<&str> = q["sql"]
            .as_array()
            .map(|a| a.iter().filter_map(Json::as_str).collect())
            .unwrap_or_default();
        if sql.is_empty() {
            out.push(json!({"name": name, "error": "no statement"}));
            continue;
        }
        let mut times = Vec::new();
        let mut first = Vec::new();
        let mut failed = None;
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
                continue;
            }
            let t = Instant::now();
            match db.query(sql[k % sql.len()]) {
                Ok(rows) => {
                    let rows = rows.into_raw();
                    if measured {
                        times.push(ms(t.elapsed()));
                    }
                    if k == 0 {
                        first = rows;
                    }
                    k += 1;
                }
                Err(e) => {
                    failed = Some(e.to_string());
                    break;
                }
            }
        }
        out.push(match failed {
            Some(e) => json!({"name": name, "error": e}),
            None => json!({
                "name": name,
                "ms": times,
                "rows": first
                    .iter()
                    .map(|r| r.iter().map(to_json).collect::<Vec<_>>())
                    .collect::<Vec<_>>(),
            }),
        });
    }
    Ok(out)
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
    fn fields_and_options() {
        assert_eq!(field('i', "").unwrap(), Value::Null);
        assert_eq!(field('t', "").unwrap(), Value::Text("".into()));
        assert!(field('i', "x").is_err());
        assert!(field('b', "maybe").is_err());
        let o = options(&["--a".into(), "1".into(), "--a".into(), "2".into()]).unwrap();
        assert_eq!(o["a"], vec!["1".to_owned(), "2".to_owned()]);
        assert!(options(&["a".into()]).is_err());
    }
}
