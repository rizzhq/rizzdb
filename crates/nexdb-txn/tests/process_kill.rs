//! Process-kill test on a real directory (Phase 9 spec, exit criterion 5).
//!
//! The test re-executes its own binary as a child (`ROLE_VAR` selects the role). The child
//! commits single-row upserts on `StdVfs` and records every acknowledged commit timestamp in a
//! file outside the database directory; the parent kills it with `SIGKILL` at a random moment,
//! reopens the database and checks it against a model replayed from the same seed, and the
//! rebuilt projection and index against the row store. This checks
//! real `fsync`, `rename` and directory semantics, not power loss (that is `SimVfs`'s job).

#![cfg(unix)]
// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]
// The harness keeps its acknowledgement files and the temporary directory outside the engine,
// with std::fs (ADR 0011 constrains engine code).
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::{DurableConfig, StdVfs};
use nexdb_model::seed;
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, ThreadExecutor};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const TEST_NAME: &str = "process_kill_keeps_acknowledged_commits";
const TEST_NAME_LSM: &str = "process_kill_keeps_acknowledged_commits_with_lsm";
const TEST_NAME_COLUMN: &str = "process_kill_keeps_acknowledged_commits_with_column_tables";
const ROLE_VAR: &str = "NEXDB_PROCESS_KILL_CHILD";
const ITERATIONS: usize = 20;
/// A normal run takes about 2 s; reaching the cap fails the test.
const TIME_CAP: Duration = Duration::from_secs(120);
const KEYS: u64 = 64;
/// The child checkpoints after every this many commits.
const CHECKPOINT_EVERY: u64 = 7;

/// The engine of the child and of the parent's reopen. With an LSM storage (Phase 13b exit
/// criterion 3; Phase 15 criterion 3 for column tables): an LSM or column table with tiny
/// settings and a thread executor, so flushes, compactions and checkpoints of the storage tasks
/// run constantly beside the commits and kills land in them. Column tables get blocks of at most
/// 16 entries, so their runs hold several blocks.
fn config(storage: RowStorage) -> EngineConfig {
    let column = storage == RowStorage::Column;
    EngineConfig {
        durable: DurableConfig {
            // Small segments, so kills also land in rollovers.
            segment_size: 1024,
            phase_probe: None,
            ..DurableConfig::default()
        },
        row_storage: storage,
        lsm: LsmConfig {
            memtable_bytes: Some(4 << 10),
            run_target_bytes: 16 << 10,
            l0_trigger: 2,
            max_block_entries: if column {
                16
            } else {
                LsmConfig::default().max_block_entries
            },
            column_block_bytes: if column {
                256
            } else {
                LsmConfig::default().column_block_bytes
            },
            ..LsmConfig::default()
        },
        ..EngineConfig::default()
    }
}

fn kv() -> TableDefInput {
    TableDefInput {
        name: "kv".to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: ColumnId::ZERO,
    }
}

/// The key the commit at `ts` writes; it sets the key's value to `ts`.
fn key_at(seed: u64, ts: u64) -> i64 {
    // splitmix64
    let mut z = (seed ^ ts).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((z ^ (z >> 31)) % KEYS) as i64
}

/// The model: key -> value after every commit up to `visible`. Timestamps 1–3 are
/// `create_table`, `create_projection` and `create_index`.
fn model(seed: u64, visible: u64) -> BTreeMap<i64, i64> {
    (4..=visible)
        .map(|ts| (key_at(seed, ts), ts as i64))
        .collect()
}

const P: nexdb_core::ProjectionId = nexdb_core::ProjectionId::ZERO;
const I: nexdb_core::IndexId = nexdb_core::IndexId::ZERO;

/// Waits until the projection and the index cover `visible_ts` (no executor: maintenance runs
/// in the caller).
fn attach(engine: &Engine) {
    let ts = engine.visible_ts();
    assert!(engine.wait_for_coverage(P, ts, Duration::from_secs(10)));
    assert!(engine.wait_for_index(I, ts, Duration::from_secs(10)));
}

/// The rebuilt projection and index answer like the row store at `visible_ts`.
fn check_representations(engine: &Engine, t: TableId) {
    attach(engine);
    let tx = engine.begin_read_only();
    assert_eq!(
        tx.scan_projection(P, None).unwrap(),
        tx.scan_projected(P, None).unwrap(),
        "projection after recovery"
    );
    for (key, _) in contents(engine, t) {
        let v = Value::Int64(key);
        assert_eq!(
            tx.index_lookup(I, &v).unwrap(),
            tx.lookup_by_scan(I, &v).unwrap(),
            "index lookup of {key} after recovery"
        );
    }
}

fn contents(engine: &Engine, t: TableId) -> BTreeMap<i64, i64> {
    engine
        .begin()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, row)| match row.values() {
            [Value::Int64(k), Value::Int64(v)] => (*k, *v),
            other => panic!("unexpected row {other:?}"),
        })
        .collect()
}

/// Complete 8-byte timestamps in `path`; a partial last entry is ignored.
fn timestamps(path: &Path) -> Vec<u64> {
    fs::read(path)
        .unwrap_or_default()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

fn append_ts(file: &mut File, ts: u64) {
    file.write_all(&ts.to_le_bytes()).unwrap();
}

/// The child: opens (or creates) the database and commits until it is killed. Before each
/// commit it records the timestamp in `started`; after `commit()` returns it records it in
/// `acked`. No sync is needed: `SIGKILL` keeps the page cache.
fn child(root: &Path, seed: u64, storage: RowStorage) -> ! {
    let vfs = Arc::new(StdVfs::new(root.join("db")).unwrap());
    let mut cfg = config(storage);
    if storage.is_lsm() {
        cfg.executor = Some(ThreadExecutor::new());
    }
    let engine = match Engine::open(vfs.clone(), cfg.clone()) {
        Ok(engine) => engine,
        Err(Error::NotADatabase) => Engine::create(vfs, cfg).unwrap(),
        Err(e) => panic!("open: {e:?}"),
    };
    // The shadow validator checks every committed record (Phase 10 spec, review finding 1).
    let mut validator = nexdb_txn::testing::ShadowValidator::attach(&engine).unwrap();
    let t = match engine.begin().table("kv") {
        Ok(t) => t,
        Err(_) => engine.create_table(kv()).unwrap().0,
    };
    // A projection and an index (timestamps 2 and 3), attached before the first commit of
    // every run, so every kill lands with attached synchronous representations (Phase 11
    // spec, "Persistence and recovery impact").
    if engine.begin().projection("kv_p").is_none() {
        engine
            .create_projection("kv_p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
            .unwrap();
        engine.create_index("kv_k", t, ColumnId::ZERO).unwrap();
    }
    attach(&engine);
    let open = |name: &str| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(name))
            .unwrap()
    };
    let (mut started, mut acked) = (open("started"), open("acked"));
    loop {
        let ts = engine.visible_ts().get() + 1;
        let key = Value::Int64(key_at(seed, ts));
        let row = Row::new(vec![key.clone(), Value::Int64(ts as i64)]);
        let mut tx = engine.begin();
        match tx.get_by_pk(t, &key).unwrap() {
            Some((rid, _)) => tx.update(t, rid, row).unwrap(),
            None => drop(tx.insert(t, row).unwrap()),
        }
        append_ts(&mut started, ts);
        assert_eq!(
            tx.commit().unwrap(),
            Some(Timestamp::new(ts)),
            "dense commits"
        );
        append_ts(&mut acked, ts);
        validator.drain();
        if ts % CHECKPOINT_EVERY == 0 {
            engine.checkpoint().unwrap();
        }
    }
}

struct TempDir(PathBuf);

/// Kills and reaps the child on drop, so a parent that panics before the kill does not leak a
/// process that keeps committing.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn process_kill_keeps_acknowledged_commits() {
    process_kill(TEST_NAME, RowStorage::Reference);
}

/// Phase 13b exit criterion 3: the same with an LSM table (tiny settings, storage tasks on a
/// thread executor), so kills land in flushes, compactions, run-merge installs and
/// checkpoints on a real directory.
#[test]
fn process_kill_keeps_acknowledged_commits_with_lsm() {
    process_kill(TEST_NAME_LSM, RowStorage::Lsm);
}

/// Phase 15 exit criterion 3: the same with a column-primary table.
#[test]
fn process_kill_keeps_acknowledged_commits_with_column_tables() {
    process_kill(TEST_NAME_COLUMN, RowStorage::Column);
}

fn process_kill(test_name: &str, storage: RowStorage) {
    let lsm = storage.is_lsm();
    if let Ok(raw) = std::env::var(ROLE_VAR) {
        let (seed, root) = raw.split_once(':').unwrap();
        child(Path::new(root), seed.parse().unwrap(), storage);
    }
    let seed = seed::history_seeds(1)[0];
    eprintln!("seed={seed} reproduce: NEXDB_SEED={seed} cargo nextest run {test_name}");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let root = TempDir(std::env::temp_dir().join(format!(
        "nexdb-process-kill-{}-{seed}-{}",
        std::process::id(),
        format!("{storage:?}").to_lowercase()
    )));
    let _ = fs::remove_dir_all(&root.0);
    fs::create_dir_all(&root.0).unwrap();
    let start = Instant::now();
    let mut visible = 0;
    let mut runs_seen = 0;
    let mut loaded_runs = 0;
    for iteration in 0..ITERATIONS {
        assert!(
            start.elapsed() <= TIME_CAP,
            "time cap {TIME_CAP:?} reached after {iteration} of {ITERATIONS} iterations"
        );
        for name in ["started", "acked"] {
            let _ = fs::remove_file(root.0.join(name));
        }
        let stderr = File::create(root.0.join("child.stderr")).unwrap();
        let mut proc = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_name, "--nocapture"])
                .env(ROLE_VAR, format!("{seed}:{}", root.0.display()))
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .unwrap(),
        );
        let child_log = || fs::read_to_string(root.0.join("child.stderr")).unwrap_or_default();
        // Readiness: the first acknowledgement of this run.
        let ready = Instant::now();
        while timestamps(&root.0.join("acked")).is_empty() {
            if let Some(status) = proc.0.try_wait().unwrap() {
                panic!("child exited early ({status}):\n{}", child_log());
            }
            assert!(
                ready.elapsed() < Duration::from_secs(20),
                "child not ready:\n{}",
                child_log()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let delay = Duration::from_micros(rng.random_range(0..150_000));
        std::thread::sleep(delay);
        if let Some(status) = proc.0.try_wait().unwrap() {
            panic!("child exited before the kill ({status}):\n{}", child_log());
        }
        proc.0.kill().unwrap(); // SIGKILL
        proc.0.wait().unwrap();

        let acked = timestamps(&root.0.join("acked"));
        let started = timestamps(&root.0.join("started"));
        let vfs: Arc<dyn nexdb_log::Vfs> = Arc::new(StdVfs::new(root.0.join("db")).unwrap());
        if lsm {
            // Runs the child's durable manifest names, read before the reopen (whose replay
            // spills and re-persist add runs of the parent's own; agent code review of item 7).
            let (manifest, _) = nexdb_log::testing::manifest_state_without_lsm_rows(&vfs).unwrap();
            let named: usize = manifest
                .tables
                .values()
                .map(|c| match c {
                    nexdb_log::manifest::TableComponent::Lsm(e) => {
                        e.rows.levels.iter().map(Vec::len).sum()
                    }
                    nexdb_log::manifest::TableComponent::FullState(_) => 0,
                })
                .sum();
            runs_seen = runs_seen.max(named);
        }
        // Phase 14 exit criterion 5: the representations the child's durable manifest persisted
        // are loaded at open, and none falls back for a content reason.
        let persisted: Vec<_> = nexdb_txn::testing::persisted_derived(&vfs)
            .unwrap()
            .into_iter()
            .collect();
        let engine = Engine::open(vfs, config(storage)).unwrap();
        let report = engine.recovery_report();
        assert_eq!(
            report.derived_loaded, persisted,
            "loaded representations: {:?}",
            report.derived_rebuilt
        );
        let fallbacks = nexdb_txn::testing::content_fallbacks(report);
        assert!(fallbacks.is_empty(), "rebuilt after a kill: {fallbacks:?}");
        loaded_runs += usize::from(!persisted.is_empty());
        let recovered = engine.visible_ts().get();
        eprintln!(
            "iteration {iteration}: delay {delay:?}, acknowledged up to {:?}, visible_ts {recovered}",
            acked.last()
        );
        assert!(
            recovered >= visible,
            "recovered {recovered} < previous {visible}"
        );
        assert!(
            acked.iter().all(|ts| *ts <= recovered),
            "acknowledged {:?} lost: visible_ts {recovered}",
            acked.last()
        );
        let limit = started
            .iter()
            .copied()
            .max()
            .unwrap_or(visible)
            .max(visible);
        assert!(
            recovered <= limit,
            "visible_ts {recovered} beyond the last started commit {limit}"
        );
        let t = engine.begin().table("kv").unwrap();
        let stored = engine.begin().table_def(t).unwrap().storage;
        assert_eq!(stored.is_lsm(), lsm, "{stored:?}");
        assert_eq!(
            stored == nexdb_core::TableStorage::Column,
            storage == RowStorage::Column
        );
        assert_eq!(
            contents(&engine, t),
            model(seed, recovered),
            "state at {recovered}"
        );
        check_representations(&engine, t);
        visible = recovered;
    }
    let elapsed = start.elapsed();
    eprintln!(
        "{ITERATIONS} iterations in {elapsed:?}, at most {runs_seen} row runs named by a child's \
         manifest, {loaded_runs} recoveries loaded persisted representations"
    );
    assert!(
        loaded_runs > 0,
        "some recovery loaded persisted representations"
    );
    assert!(
        !lsm || runs_seen > 0,
        "the child flushed runs and named them durably"
    );
    assert!(
        elapsed <= TIME_CAP,
        "time cap {TIME_CAP:?} exceeded: {elapsed:?}"
    );
}
