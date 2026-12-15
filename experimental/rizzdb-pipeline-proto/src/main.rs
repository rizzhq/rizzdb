//! `rizzdb-pipeline-proto --dir DB [--rounds 7] [--amount-max 1000000] [--threads 2,4]`
//!
//! Runs each query of [`rizzdb_pipeline_proto::queries`] on a database loaded by
//! `rizzdb-sqlbench load` (the tables of `scripts/bench/compare/compare.py`), `--rounds` times,
//! the variants alternated within a round, and prints one JSON line per query with the times
//! of each variant in ms:
//!
//! - `engine`: the statement through the current engine (`Database::query`);
//! - `pull`, `push`: the prototype over the engine's column scan;
//! - `pull-mem`, `push-mem`: the prototype over the same chunks held in memory (operators only);
//! - `push-mem-N`: the push pipelines on N threads.
//!
//! A variant whose groups differ from the engine's fails the run.

// Measurement code: the wall clock.
#![allow(clippy::disallowed_methods)]

use std::time::Instant;

use rizzdb_pipeline_proto::queries::{self, Groups, QuerySpec};
use rizzdb_pipeline_proto::source::{MemSource, Source, materialize, open_scan, resolve};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn timed(f: impl FnOnce() -> Groups) -> (f64, Groups) {
    let t = Instant::now();
    let out = f();
    (t.elapsed().as_secs_f64() * 1000.0, out)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = arg(&args, "--dir").expect("--dir DB");
    let rounds: usize = arg(&args, "--rounds").map_or(7, |v| v.parse().expect("--rounds"));
    let amount_max: i64 =
        arg(&args, "--amount-max").map_or(1_000_000, |v| v.parse().expect("--amount-max"));
    let threads: Vec<usize> = arg(&args, "--threads")
        .unwrap_or_else(|| "2,4".into())
        .split(',')
        .map(|v| v.parse().expect("--threads"))
        .collect();

    let db = rizzdb::Database::open(&dir).expect("open");
    let engine = db.engine_arc();
    for q in queries::queries(amount_max) {
        run_query(&db, &engine, &q, rounds, &threads);
    }
}

fn run_query(
    db: &rizzdb::Database,
    engine: &rizzdb_txn::Engine,
    q: &QuerySpec,
    rounds: usize,
    threads: &[usize],
) {
    let txn = engine.begin_read_only();
    let (ft, fcols) = resolve(&txn, "facts", &q.fact_cols).expect("facts");
    let built = q
        .join
        .as_ref()
        .map(|j| resolve(&txn, j.table, &j.cols).expect("build table"));
    let scan =
        |t, cols| -> Box<dyn Source + '_> { Box::new(open_scan(&txn, t, cols).expect("scan")) };
    let facts_scan = || scan(ft, &fcols);
    let build_cursor = || built.as_ref().map(|(t, cols)| scan(*t, cols));
    let facts = materialize(facts_scan()).expect("scan");
    let build = build_cursor().map(|b| materialize(b).expect("scan"));

    let mut names: Vec<String> = ["engine", "pull", "push", "pull-mem", "push-mem"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    names.extend(threads.iter().map(|n| format!("push-mem-{n}")));
    let mut times: Vec<Vec<f64>> = vec![Vec::new(); names.len()];
    let mut expected: Option<Groups> = None;
    // One unmeasured round first.
    for round in 0..=rounds {
        for v in 0..names.len() {
            // Alternate the order of the variants between rounds.
            let v = (v + round) % names.len();
            let (ms, groups) = match v {
                0 => timed(|| {
                    queries::groups_of_rows(q, db.query(&q.sql).expect("query").into_raw())
                }),
                1 => timed(|| queries::run_pull(q, facts_scan(), build_cursor()).expect("pull")),
                2 => timed(|| queries::run_push(q, facts_scan(), build_cursor()).expect("push")),
                3 => {
                    let (f, b) = (
                        MemSource::new(&facts),
                        build.as_ref().map(|c| MemSource::new(c)),
                    );
                    timed(|| {
                        let b: Option<Box<dyn Source + '_>> = b.as_ref().map(|b| Box::new(b) as _);
                        queries::run_pull(q, Box::new(&f), b).expect("pull")
                    })
                }
                4 => {
                    let (f, b) = (
                        MemSource::new(&facts),
                        build.as_ref().map(|c| MemSource::new(c)),
                    );
                    timed(|| {
                        let b: Option<Box<dyn Source + '_>> = b.as_ref().map(|b| Box::new(b) as _);
                        queries::run_push(q, Box::new(&f), b).expect("push")
                    })
                }
                n => {
                    let (f, b) = (
                        MemSource::new(&facts),
                        build.as_ref().map(|c| MemSource::new(c)),
                    );
                    timed(|| queries::run_push_parallel(q, &f, b.as_ref(), threads[n - 5]))
                }
            };
            match &expected {
                None if v == 0 => expected = Some(groups),
                Some(e) => assert!(
                    *e == groups,
                    "{}: {} differs from the engine",
                    q.name,
                    names[v]
                ),
                None => {}
            }
            if round > 0 {
                times[v].push((ms * 1000.0).round() / 1000.0);
            }
        }
    }
    let fields: Vec<String> = names
        .iter()
        .zip(&times)
        .map(|(n, t)| format!("\"{n}\": {t:?}"))
        .collect();
    let rows: usize = facts.iter().map(|c| c.len).sum();
    println!(
        "{{\"name\": \"{}\", \"rows\": {rows}, \"chunks\": {}, {}}}",
        q.name,
        facts.len(),
        fields.join(", ")
    );
}
