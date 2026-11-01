//! The crash loop (Phase 7 spec, "Crash loop"): a deterministic single driver runs transactions
//! and maintenance until a halt, the file system crashes, the engine recovers and continues.
//! Each recovery must land on the last acknowledged commit `A`, or on `A + 1` when the commit in
//! flight had an unknown outcome; contents are compared by key (RowIds of lost inserts may
//! differ), and the rebuilt projection and index must answer like the row store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query};
use nexdb_core::{Error, Value};
use nexdb_log::SimVfs;
use nexdb_query::execute;
use nexdb_txn::Engine;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::shadow::{Change, Commit, change_of};
use crate::workload::{INDEX, PROJECTION, engine_config, setup};

/// Outcomes of a crash loop.
#[derive(Debug, Default)]
pub struct CrashStats {
    /// Crash/recover iterations.
    pub iterations: usize,
    /// Recoveries that landed on the last acknowledged commit.
    pub at_acknowledged: usize,
    /// Recoveries that included the in-flight commit (`A + 1`).
    pub with_in_flight: usize,
    /// Commits with an unknown outcome when the halt hit.
    pub unknown_outcomes: usize,
    /// Commits acknowledged across all iterations.
    pub commits: usize,
    /// Checkpoints written before a halt.
    pub checkpoints: usize,
}

type Contents = HashMap<i64, (Arc<str>, Option<i64>)>;

fn apply(contents: &mut Contents, changes: &[Change]) {
    for (key, change) in changes {
        match change {
            Some(row) => contents.insert(*key, row.clone()),
            None => contents.remove(key),
        };
    }
}

fn engine_contents(engine: &Engine) -> Contents {
    engine
        .begin()
        .scan(ITEMS)
        .expect("scan")
        .into_iter()
        .map(|(_, row)| {
            let (key, change) = change_of(&row);
            (key, change.expect("a row"))
        })
        .collect()
}

/// Checks the rebuilt representations against the expected contents.
fn check_representations(engine: &Engine, expected: &Contents) {
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(60);
    assert!(
        engine.wait_for_coverage(PROJECTION, ts, wait),
        "projection rebuilt"
    );
    assert!(engine.wait_for_index(INDEX, ts, wait), "index rebuilt");
    // Per category: count, SUM(value) (`None` if all values are NULL), keys.
    let mut per_category: BTreeMap<Arc<str>, (i64, Option<i64>, BTreeSet<i64>)> = BTreeMap::new();
    for (key, (cat, value)) in expected {
        let e = per_category.entry(cat.clone()).or_default();
        e.0 += 1;
        if let Some(v) = value {
            e.1 = Some(e.1.unwrap_or(0) + v);
        }
        e.2.insert(*key);
    }
    let tx = engine.begin();
    let q = Query::table("items")
        .group_by(["category"])
        .agg(nexdb_core::query::count_star())
        .agg(nexdb_core::query::sum("value"))
        .force_access_path(AccessPath::Column);
    let aggregates: BTreeMap<Arc<str>, (i64, Option<i64>)> = execute(&tx, &q)
        .expect("column aggregate")
        .rows
        .into_iter()
        .map(|r| {
            let (Value::Text(c), Value::Int64(n)) = (&r[0], &r[1]) else {
                panic!("shape")
            };
            let sum = match r[2] {
                Value::Int64(s) => Some(s),
                _ => None,
            };
            (c.clone(), (*n, sum))
        })
        .collect();
    let expected_aggregates: BTreeMap<Arc<str>, (i64, Option<i64>)> = per_category
        .iter()
        .map(|(c, (n, s, _))| (c.clone(), (*n, *s)))
        .collect();
    assert_eq!(
        aggregates, expected_aggregates,
        "column-path COUNT and SUM after recovery"
    );
    for (cat, (_, _, keys)) in &per_category {
        let found: BTreeSet<i64> = tx
            .index_lookup(INDEX, &Value::Text(cat.clone()))
            .expect("index lookup")
            .iter()
            .map(|(_, row)| change_of(row).0)
            .collect();
        assert_eq!(&found, keys, "index lookup of {cat} after recovery");
    }
}

/// Runs `iterations` crash/recover cycles on a `rows`-row database.
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn crash_loop(rows: i64, iterations: usize, seed: u64) -> CrashStats {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let zipf = Zipf::default();
    let mut vfs = SimVfs::new(seed);
    let mut engine = Engine::create(Arc::new(vfs.clone()), engine_config(None)).expect("create");
    let mut contents = Contents::new();
    for c in setup(&engine, rows, seed) {
        apply(&mut contents, &c.changes);
    }
    let mut next_id = rows;
    let mut stats = CrashStats::default();
    for _ in 0..iterations {
        vfs.halt_after(rng.random_range(20..2_000));
        let mut acknowledged = engine.visible_ts();
        let mut in_flight: Option<Commit> = None;
        'run: loop {
            if rng.random_bool(0.05) {
                engine.maintain();
            }
            if rng.random_bool(0.01) {
                engine.gc();
            }
            if rng.random_bool(0.003) {
                if engine.checkpoint().is_err() {
                    break 'run;
                }
                stats.checkpoints += 1;
            }
            let mut tx = engine.begin();
            let mut changes = Vec::new();
            for _ in 0..rng.random_range(1..=10) {
                let key = rng.random_range(0..next_id);
                let result = if rng.random_bool(0.2) {
                    let row = gen_row(&mut rng, &zipf, next_id);
                    next_id += 1;
                    changes.push(change_of(&row));
                    tx.insert(ITEMS, row).map(|_| ())
                } else {
                    match tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read") {
                        None => Ok(()),
                        Some((rid, _)) if rng.random_bool(0.15) => {
                            changes.push((key, None));
                            tx.delete(ITEMS, rid)
                        }
                        Some((rid, old)) => {
                            let mut values = old.values().to_vec();
                            values[2] = Value::Int64(rng.random_range(0..1_000_000));
                            if rng.random_bool(0.3) {
                                values[1] = Value::Text(zipf.name(zipf.sample(&mut rng)).clone());
                            }
                            let row = nexdb_core::Row::new(values);
                            changes.push(change_of(&row));
                            tx.update(ITEMS, rid, row)
                        }
                    }
                };
                result.expect("single driver: no conflicts");
            }
            if changes.is_empty() {
                continue;
            }
            match tx.commit() {
                Ok(Some(ts)) => {
                    assert_eq!(ts, acknowledged.next(), "dense commits");
                    acknowledged = ts;
                    apply(&mut contents, &changes);
                    stats.commits += 1;
                }
                Ok(None) => unreachable!("writes were made"),
                Err(Error::CommitOutcomeUnknown) => {
                    stats.unknown_outcomes += 1;
                    in_flight = Some(Commit {
                        ts: acknowledged.next(),
                        changes,
                    });
                    break 'run;
                }
                Err(Error::Poisoned | Error::Io { .. }) => break 'run,
                Err(e) => panic!("commit: {e:?}"),
            }
        }
        drop(engine);
        vfs = vfs.crash(rng.random());
        engine = Engine::open(Arc::new(vfs.clone()), engine_config(None)).expect("recover");
        let recovered = engine.visible_ts();
        if recovered == acknowledged {
            stats.at_acknowledged += 1;
        } else {
            let commit = in_flight
                .take()
                .unwrap_or_else(|| panic!("recovered {recovered}, acknowledged {acknowledged}"));
            assert_eq!(recovered, commit.ts, "recovery beyond the in-flight commit");
            apply(&mut contents, &commit.changes);
            stats.with_in_flight += 1;
        }
        assert_eq!(
            engine_contents(&engine),
            contents,
            "contents at {recovered}"
        );
        check_representations(&engine, &contents);
        stats.iterations += 1;
    }
    stats
}

/// Timings of one crash and recovery at scale (`recovery-1m`).
#[derive(Debug)]
pub struct RecoveryTimes {
    /// Rows.
    pub rows: i64,
    /// Writing the checkpoint before the crash.
    pub checkpoint: Duration,
    /// Durable checkpoint, manifest and WAL bytes on the file system before the crash.
    pub bytes: usize,
    /// `Engine::open` (checkpoint load, WAL replay, re-persist).
    pub open: Duration,
    /// Rebuilding the projection and the index after recovery (one maintenance round builds
    /// both).
    pub rebuild: Duration,
}

/// Loads `rows`, checkpoints, commits `tail` more transactions, crashes, recovers and rebuilds.
///
/// # Panics
///
/// On engine errors.
pub fn recovery_times(rows: i64, tail: usize, seed: u64) -> RecoveryTimes {
    let vfs = SimVfs::new(seed);
    let engine = Engine::create(Arc::new(vfs.clone()), engine_config(None)).expect("create");
    setup(&engine, rows, seed);
    let t = Instant::now();
    engine.checkpoint().expect("checkpoint");
    let checkpoint = t.elapsed();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    for _ in 0..tail {
        let mut tx = engine.begin();
        let key = rng.random_range(0..rows);
        if let Some((rid, old)) = tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read") {
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(rng.random_range(0..1_000_000));
            tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                .expect("update");
        }
        tx.commit().expect("commit");
    }
    drop(engine);
    let bytes = vfs.durable_bytes();
    let crashed = vfs.crash(seed);
    let t = Instant::now();
    let engine = Engine::open(Arc::new(crashed), engine_config(None)).expect("recover");
    let open = t.elapsed();
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(600);
    let t = Instant::now();
    assert!(engine.wait_for_coverage(PROJECTION, ts, wait));
    assert!(engine.wait_for_index(INDEX, ts, wait));
    let rebuild = t.elapsed();
    RecoveryTimes {
        rows,
        checkpoint,
        bytes,
        open,
        rebuild,
    }
}
