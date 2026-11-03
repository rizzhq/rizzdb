//! The crash loop (Phase 7 spec, "Crash loop"): a deterministic single driver runs transactions
//! and maintenance until a halt, the file system crashes, the engine recovers and continues.
//! Each recovery must land on the last acknowledged commit `A`, or on `A + 1` when the commit in
//! flight had an unknown outcome; contents are compared by key (RowIds of lost inserts may
//! differ), and the rebuilt projection and index must answer like the row store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query};
use nexdb_core::{Error, Timestamp, Value};
use nexdb_log::checkpoint::manifest_name;
use nexdb_log::files::file_name;
use nexdb_log::testing::manifest_state;
use nexdb_log::{DurableState, SimVfs, Vfs};
use nexdb_query::execute;
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, EngineInner};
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
    /// Commits made between the chunk reads of a checkpoint.
    pub interleaved_commits: usize,
    /// Recoveries that re-persisted (each checked for content equality like a checkpoint).
    pub repersists: usize,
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
        .rows()
        .map(|r| {
            let (Value::Text(c), Value::Int64(n)) = (r.get(0), r.get(1)) else {
                panic!("shape")
            };
            let sum = match r.get(2) {
                Value::Int64(s) => Some(s),
                _ => None,
            };
            (c, (n, sum))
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

/// The crash loop's engine: small WAL segments, so rollovers (and segment deletions by
/// checkpoint cleanup) happen often, and checkpoints read in chunks of 64 rows, so commits
/// interleave with them (Phase 10 spec, checkpoint/WAL interleaving).
fn crash_config() -> EngineConfig {
    let mut config = engine_config(None);
    config.durable.segment_size = 16 << 10;
    config.work_batch = 64;
    config
}

/// What the checkpoint hook committed while a checkpoint read its chunks.
#[derive(Default)]
struct Interleaved {
    /// Acknowledged commits, in order.
    acknowledged: Vec<Commit>,
    /// A commit with an unknown outcome (the engine is poisoned afterwards).
    in_flight: Option<Commit>,
}

/// A checkpoint hook that, before some chunk reads, commits a single-row update of a random
/// existing key below `keys` (Phase 10 spec: commits between a checkpoint's chunks, and WAL
/// rollovers while its cleanup runs).
fn interleaving_hook(
    keys: i64,
    seed: u64,
    out: Arc<std::sync::Mutex<Interleaved>>,
) -> nexdb_txn::CheckpointHook {
    let rng = std::sync::Mutex::new(ChaCha8Rng::seed_from_u64(seed));
    Arc::new(move |engine: &EngineInner| {
        let mut rng = rng.lock().expect("rng");
        let mut out = out.lock().expect("interleaved");
        if out.in_flight.is_some() || engine.poisoned() || !rng.random_bool(0.2) {
            return;
        }
        let key = rng.random_range(0..keys);
        let mut tx = engine.begin();
        let Some((rid, old)) = tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read") else {
            return;
        };
        let mut values = old.values().to_vec();
        values[2] = Value::Int64(rng.random_range(0..1_000_000));
        let row = nexdb_core::Row::new(values);
        let changes = vec![change_of(&row)];
        tx.update(ITEMS, rid, row).expect("update");
        let ts = engine.visible_ts().next();
        match tx.commit() {
            Ok(Some(ts)) => out.acknowledged.push(Commit { ts, changes }),
            Ok(None) => unreachable!("a write was made"),
            Err(Error::CommitOutcomeUnknown) => out.in_flight = Some(Commit { ts, changes }),
            Err(Error::Poisoned | Error::Io { .. }) => {}
            Err(e) => panic!("interleaved commit: {e:?}"),
        }
        // Only the checkpoint's maintenance pin keeps the versions its chunks read: a GC pass
        // here prunes everything else up to the new commit (review of items 6b–10, finding 1).
        engine.gc();
    })
}

/// Whether the newest manifest is at `ts`, it and the component files it names are durable,
/// and decoding them gives exactly `expected` (content equality, Phase 13a; it replaced byte
/// equality with the P0 encoding).
fn checkpoint_holds(vfs: &SimVfs, ts: Timestamp, expected: &DurableState) -> bool {
    // Reads what a crash now keeps (the manifest and its files were synced, directory
    // included, before the install returned), not the live file system: these reads must not
    // use up the halt budget (a halt inside the checkpoint's cleanup, whose errors are
    // ignored, lets the checkpoint succeed while later operations fail).
    let shared: Arc<dyn Vfs> = Arc::new(vfs.crash(0));
    let Ok((m, state)) = manifest_state(&shared) else {
        return false;
    };
    let durable = std::iter::once(manifest_name(m.n))
        .chain(m.files().map(|(kind, f)| file_name(f.id, kind)))
        .all(|name| {
            let current = shared.open(&name).and_then(|f| f.read_all()).ok();
            current.is_some() && vfs.durable_content(&name) == current
        });
    m.checkpoint_ts == ts && durable && &state == expected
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
    let mut engine = Engine::create(Arc::new(vfs.clone()), crash_config()).expect("create");
    let mut validator = ShadowValidator::attach(&engine).expect("validator");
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
                // The state the checkpoint must hold: the header is captured before the hook's
                // first commit, so at the current `visible_ts`.
                validator.drain();
                let expected = validator.state().clone();
                let ts = engine.visible_ts();
                let interleaved = Arc::new(std::sync::Mutex::new(Interleaved::default()));
                engine.set_checkpoint_hook(Some(interleaving_hook(
                    next_id,
                    rng.random(),
                    interleaved.clone(),
                )));
                let result = engine.checkpoint();
                engine.set_checkpoint_hook(None);
                let interleaved = std::mem::take(&mut *interleaved.lock().expect("interleaved"));
                for commit in interleaved.acknowledged {
                    assert_eq!(commit.ts, acknowledged.next(), "dense commits");
                    acknowledged = commit.ts;
                    apply(&mut contents, &commit.changes);
                    stats.commits += 1;
                    stats.interleaved_commits += 1;
                }
                if let Some(commit) = interleaved.in_flight {
                    stats.unknown_outcomes += 1;
                    in_flight = Some(commit);
                    break 'run;
                }
                if result.is_err() {
                    break 'run;
                }
                assert!(
                    checkpoint_holds(&vfs, ts, &expected),
                    "checkpoint at {ts} differs from the state at its visible_ts"
                );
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
        validator.drain();
        drop(validator);
        drop(engine);
        vfs = vfs.crash(rng.random());
        engine = Engine::open(Arc::new(vfs.clone()), crash_config()).expect("recover");
        validator = ShadowValidator::attach(&engine).expect("validator");
        let recovered = engine.visible_ts();
        if engine.recovery_report().checkpointed {
            // The re-persist is a checkpoint too: its durable files hold the recovered state.
            assert!(
                checkpoint_holds(&vfs, recovered, validator.state()),
                "re-persist at {recovered} differs from the recovered state"
            );
            stats.repersists += 1;
        }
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
