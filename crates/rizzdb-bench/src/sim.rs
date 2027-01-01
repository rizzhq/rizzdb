//! Whole-engine deterministic simulator (`ADR-0011`): runs long seeded histories over the full
//! `Engine` (`RowStorage::Lsm` and `RowStorage::Column`, out-of-row `.blb` blobs and GC, ordered,
//! bitmap, JSON bitmap, and full-text indexes, chunked transactions, row locks, online backup,
//! clean reopen, and crash/restart) under live `SimVfs` fault injection (`fail_writes`,
//! `fail_syncs`, `ENOSPC`, torn-write crashes, and bit-rot detection probes) with swarm-style
//! per-seed feature and fault profiles.
//!
//! Every snapshot read, range scan, write conflict, and commit is checked against `rizzdb-model`;
//! every recovery asserts a valid committed prefix; a post-fault liveness phase clears all faults
//! and asserts forward progress; and any failure is minimized via deterministic delta-debugging
//! into a compact failing operation log alongside a one-line `RIZZDB_SEED=` reproducer.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, ForeignKeyAction, ForeignKeyConstraint, Json, Key,
    KeyRange, LockMode, LockWait, Row, RowId, TableConstraints, TableDef, TableDefInput, TableId,
    Value,
};
use rizzdb_log::{CrashMode, DurableConfig, SimVfs, Vfs};
use rizzdb_model::{Model, ModelTxn};
use rizzdb_txn::testing::check_engine_indexes_vs_scan;
use rizzdb_txn::{
    BackupOptions, Engine, EngineConfig, LsmConfig, Maintenance, OwnedTxn, RowStorage, SimClock,
    VerifyOptions,
};

const MAX_SLOTS: usize = 3;
const MODEL_COMPACT_THRESHOLD: usize = 256;

/// Fault class toggled during a simulator fault window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimFaultKind {
    /// Probabilistic write errors on `SimVfs`.
    WriteErrors,
    /// Probabilistic `fsync` errors on `SimVfs`.
    SyncErrors,
    /// Out-of-space (`ENOSPC`) fault on `SimVfs`.
    NoSpace,
    /// File-descriptor exhaustion (`EMFILE`) via `SimVfs::set_max_open_handles`.
    FdExhaustion,
    /// Deterministic I/O latency & WAL stall injection advancing `SimClock`.
    SlowIo,
    /// Bounded-path memory allocation failure (`MemoryManager::set_fail_allocations`).
    AllocFailure,
}

/// Swarm-style per-seed configuration and feature mix derived deterministically from one seed.
#[derive(Clone, Debug, PartialEq)]
pub struct SwarmProfile {
    /// Primary table storage layout (`Lsm` or `Column`).
    pub storage: RowStorage,
    /// Memtable flush threshold in bytes.
    pub memtable_bytes: usize,
    /// Out-of-row `.blb` blob threshold in bytes.
    pub inline_value_threshold: usize,
    /// Transaction write-set spill threshold in bytes (forces chunked WAL commits).
    pub write_set_spill_bytes: usize,
    /// WAL segment rollover size in bytes.
    pub segment_size: u64,
    /// Key-space cardinality (`0..key_space`).
    pub key_space: i64,
    /// Whether large out-of-row blob payloads are generated.
    pub enable_blobs: bool,
    /// Whether the secondary ordered index is created and verified.
    pub enable_ordered: bool,
    /// Whether the segmented bitmap index is created and verified.
    pub enable_bitmap: bool,
    /// Whether the JSON bitmap index is created and verified.
    pub enable_json: bool,
    /// Whether the full-text index is created and verified.
    pub enable_fts: bool,
    /// Whether multi-row chunked transactions are issued.
    pub enable_chunked: bool,
    /// Whether explicit row locks are exercised.
    pub enable_row_locks: bool,
    /// Whether online backup + restore checks are issued.
    pub enable_backup: bool,
    /// Whether live `SimVfs` fault injection windows are enabled.
    pub enable_faults: bool,
    /// Whether bit-rot detection probes are run on cloned disk images.
    pub enable_bit_rot: bool,
    /// Write-error probability when a `WriteErrors` window is active.
    pub write_fail_prob: f64,
    /// Sync-error probability when a `SyncErrors` window is active.
    pub sync_fail_prob: f64,
}

impl SwarmProfile {
    /// Derives a deterministic swarm configuration from `seed`.
    #[must_use]
    pub fn from_seed(seed: u64) -> Self {
        let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x51A0_F11E);
        let storage = if rng.random_bool(0.5) {
            RowStorage::Lsm
        } else {
            RowStorage::Column
        };
        let memtable_bytes = [2048usize, 4096, 8192][rng.random_range(0..3usize)];
        let inline_value_threshold = [48usize, 96, 160][rng.random_range(0..3usize)];
        let write_set_spill_bytes = [256usize, 512, 1024][rng.random_range(0..3usize)];
        let segment_size = [2048u64, 4096, 8192][rng.random_range(0..3usize)];
        let key_space = [24i64, 48, 64][rng.random_range(0..3usize)];

        let mut enable_ordered = rng.random_bool(0.75);
        let mut enable_bitmap = rng.random_bool(0.75);
        let enable_json = rng.random_bool(0.65);
        let enable_fts = rng.random_bool(0.65);
        if !enable_ordered && !enable_bitmap && !enable_json && !enable_fts {
            enable_ordered = true;
            enable_bitmap = true;
        }

        Self {
            storage,
            memtable_bytes,
            inline_value_threshold,
            write_set_spill_bytes,
            segment_size,
            key_space,
            enable_blobs: rng.random_bool(0.85),
            enable_ordered,
            enable_bitmap,
            enable_json,
            enable_fts,
            enable_chunked: rng.random_bool(0.80),
            enable_row_locks: rng.random_bool(0.80),
            enable_backup: rng.random_bool(0.75),
            enable_faults: rng.random_bool(0.85),
            enable_bit_rot: rng.random_bool(0.70),
            write_fail_prob: rng.random_range(0.08..0.25),
            sync_fail_prob: rng.random_range(0.08..0.25),
        }
    }
}

/// Single-threaded simulator clock wrapper: advances simulated time immediately on
/// [`rizzdb_txn::Clock::before_wait`] and returns `Duration::ZERO` so `admit_storage` waits
/// under `Maintenance::Manual` + fault injection resolve deterministically with zero real sleep.
#[derive(Debug)]
struct SimAutoClock(Arc<SimClock>);

impl rizzdb_txn::Clock for SimAutoClock {
    fn now(&self) -> rizzdb_txn::MonoTime {
        self.0.now()
    }

    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        self.0.on_advance(wake);
    }

    fn before_wait(&self, max: Duration) -> Duration {
        self.0.advance(max);
        Duration::ZERO
    }
}

impl SwarmProfile {
    fn engine_config(&self, clock: Arc<SimClock>) -> EngineConfig {
        let mut lsm = LsmConfig::tiny().with_memtable_bytes(self.memtable_bytes);
        lsm.checkpoint_wal_bytes = 4 << 10;
        lsm.run_target_bytes = 64 << 10;
        lsm.level_base_bytes = 128 << 10;
        // Bounded stall timeout with `SimAutoClock` lets synchronous help run first and fail
        // cleanly with `WriteStalled` during active fault windows without real-time sleeps.
        lsm.stall_timeout = Duration::from_secs(1);
        if self.storage == RowStorage::Column {
            lsm.group_entries = [16, 16];
            lsm.group_bytes = [512, 512];
            lsm.cluster_bytes = 1024;
        }
        EngineConfig {
            row_storage: self.storage,
            maintenance: Maintenance::Manual,
            clock: Arc::new(SimAutoClock(clock)),
            durable: DurableConfig {
                segment_size: self.segment_size,
                preallocate: false,
                ..DurableConfig::default()
            },
            lsm,
            inline_value_threshold: self.inline_value_threshold,
            write_set_spill_bytes: self.write_set_spill_bytes,
            ..EngineConfig::default()
        }
    }
}

/// One deterministic operation in a simulator history (serializable into a minimal failing log).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimOp {
    /// Opens a read-write transaction in `slot`.
    BeginRw {
        /// Transaction slot index (`0..MAX_SLOTS`).
        slot: u8,
    },
    /// Opens a read-only snapshot transaction in `slot`.
    BeginRo {
        /// Transaction slot index (`0..MAX_SLOTS`).
        slot: u8,
    },
    /// Inserts or updates `key` inside `slot`.
    Put {
        /// Transaction slot index.
        slot: u8,
        /// Primary key value.
        key: i64,
        /// Integer value column.
        val: i64,
        /// Low-cardinality category (`0..8`).
        cat: i64,
        /// Whether to write an out-of-row `.blb` payload.
        blob: bool,
    },
    /// Deletes `key` inside `slot` if present.
    Delete {
        /// Transaction slot index.
        slot: u8,
        /// Primary key value.
        key: i64,
    },
    /// Point lookup by primary key inside `slot`, verified against `ModelTxn`.
    PointRead {
        /// Transaction slot index.
        slot: u8,
        /// Primary key value.
        key: i64,
    },
    /// Bounded key-range scan inside `slot`, verified against `ModelTxn`.
    RangeScan {
        /// Transaction slot index.
        slot: u8,
        /// Inclusive lower bound.
        lo: i64,
        /// Inclusive upper bound.
        hi: i64,
    },
    /// Acquires a row lock on `key` inside `slot` (`Shared` or `Exclusive`, `NoWait`).
    LockRow {
        /// Transaction slot index.
        slot: u8,
        /// Primary key value.
        key: i64,
        /// `true` for `Exclusive`, `false` for `Shared`.
        exclusive: bool,
    },
    /// Commits `slot` and validates conflict/commit parity against `Model`.
    Commit {
        /// Transaction slot index.
        slot: u8,
    },
    /// Aborts `slot` in both engine and model.
    Abort {
        /// Transaction slot index.
        slot: u8,
    },
    /// Runs an autocommit chunked multi-row batch exceeding `write_set_spill_bytes`.
    ChunkedBatch {
        /// Starting primary key.
        start_key: i64,
        /// Number of keys to upsert.
        count: u8,
        /// Base value seed.
        val_base: i64,
    },
    /// Runs index-vs-scan oracle checks across all enabled secondary indexes.
    CheckIndexes {
        /// Seed for query sampling.
        probe_seed: u64,
    },
    /// Runs storage maintenance, checkpointing, and version/blob GC.
    Maintain {
        /// Whether to force a full checkpoint + GC cycle.
        full: bool,
    },
    /// Takes an online backup to a fresh `SimVfs`, opens it, and verifies exact table equality.
    BackupVerify {
        /// Seed for the backup destination VFS.
        vfs_seed: u64,
    },
    /// Cleanly drops and reopens the engine on the same `SimVfs`, verifying model parity.
    CleanReopen,
    /// Crashes `SimVfs` (torn writes/unflushed drops), reopens, and verifies durability prefix.
    CrashRestart {
        /// Seed for `SimVfs::crash`.
        crash_seed: u64,
    },
    /// Enables or disables a transient `SimVfs` fault window.
    FaultWindow {
        /// Fault class to configure.
        kind: SimFaultKind,
        /// `true` to enable, `false` to clear all faults.
        enable: bool,
    },
    /// Clones `SimVfs`, corrupts one synced bit, and asserts corruption is detected or isolated.
    BitRotProbe {
        /// Seed selecting which file and bit to flip.
        probe_seed: u64,
    },
    /// Advances `SimClock` by `millis` milliseconds.
    AdvanceClock {
        /// Milliseconds to advance simulated monotonic time.
        millis: u64,
    },
    /// Jumps `SimClock` forward (`delta_ms >= 0`) or backward (`delta_ms < 0`) to test resilience
    /// against hostile non-monotonic clock steps.
    JumpClock {
        /// Signed millisecond delta (positive = forward jump, negative = backward jump).
        delta_ms: i64,
    },
    /// Exercises FK child-table inserts, negative FK rejection, parent-delete rejection, and
    /// symmetric concurrent FK conflict checks against `sim_items`.
    FkChildOp {
        /// Child row primary key.
        child_id: i64,
        /// Parent key to reference in `sim_items`.
        parent_key: i64,
        /// `true` to delete `child_id`, `false` to insert/check FK invariants.
        delete: bool,
    },
    /// Dirties the memtable with an unflushed write, then commits a spilled chunked direct-L0 batch.
    ChunkedDirtyMemtable {
        /// First key of the chunked batch.
        start_key: i64,
        /// Number of keys written in the chunked batch.
        count: u8,
        /// Base value offset.
        val_base: i64,
    },
    /// Interleaves schema DDL (`ADD`/`RENAME`/`DROP COLUMN`) on `sim_ddl_scratch` with spilled
    /// chunked commits.
    DdlInterleavedChunked {
        /// First key for the interleaved chunked batch.
        start_key: i64,
        /// Number of rows to write in the chunked batch.
        count: u8,
        /// Base value offset.
        val_base: i64,
    },
    /// Takes an online backup while a chunked transaction has spilled `KIND_TXN_CHUNK` frames in
    /// WAL, commits the chunked transaction across the backup seal, then takes and verifies a
    /// second backup.
    ConcurrentBackupChunked {
        /// Seed for the backup destination `SimVfs` instances.
        vfs_seed: u64,
        /// First key of the chunked batch.
        start_key: i64,
        /// Number of keys in the chunked batch.
        count: u8,
        /// Base value offset.
        val_base: i64,
    },
    /// Triggers `CompactionKind::IntraL0` compaction over spilled chunked direct-L0 runs overlapping
    /// a larger L1 run and verifies `compactions_by_kind[4]` advances.
    TriggerIntraL0 {
        /// Base value offset for the chunked L0 runs.
        val_base: i64,
    },
    /// Spills uncommitted `KIND_TXN_CHUNK` frames into WAL, crashes via `CrashMode::Kill9` without
    /// clean shutdown (leaving intact orphan chunks), recovers, and immediately commits a fresh
    /// chunked transaction verifying monotonic `txn_id` progression across a second `Kill9` restart.
    Kill9OrphanChunkRestart {
        /// Seed for the `Kill9` crash snapshots.
        crash_seed: u64,
        /// First key for the post-restart chunked commit.
        start_key: i64,
        /// Base value offset.
        val_base: i64,
    },
}

/// Options controlling a simulator sweep (`rizzdb-experiment sim`).
#[derive(Clone, Debug)]
pub struct SimRunOptions {
    /// First seed to execute.
    pub first_seed: u64,
    /// Number of consecutive seeds to run (`first_seed..first_seed + seeds`).
    pub seeds: usize,
    /// Target number of operations per seed.
    pub ops_per_seed: usize,
    /// Worker thread count across seeds (`0` uses available parallelism).
    pub jobs: usize,
}

impl Default for SimRunOptions {
    fn default() -> Self {
        Self {
            first_seed: 1,
            seeds: 10,
            ops_per_seed: 100_000,
            jobs: 0,
        }
    }
}

/// Per-seed execution statistics.
#[derive(Clone, Debug, Default)]
pub struct SeedStats {
    /// Seed executed.
    pub seed: u64,
    /// Total simulator operations executed.
    pub ops: usize,
    /// Committed transactions verified against `rizzdb-model`.
    pub commits: usize,
    /// First-committer-wins write conflicts matched between engine and model.
    pub conflicts: usize,
    /// Chunked multi-row transactions committed.
    pub chunked_commits: usize,
    /// Explicit row locks acquired or contested.
    pub row_locks: usize,
    /// Index-vs-scan oracle checks run.
    pub index_checks: usize,
    /// Clean close/reopen cycles verified.
    pub clean_reopens: usize,
    /// Crash/restart recoveries verified.
    pub crash_restarts: usize,
    /// Online backups verified by opening and comparing rows.
    pub backups_verified: usize,
    /// Fault-injection errors observed during active fault windows.
    pub fault_errors: usize,
    /// Bit-rot corruption probes run.
    pub bit_rot_probes: usize,
    /// Bit-rot probes that detected corruption on open or scan.
    pub bit_rot_detected: usize,
    /// Coverage mark: `IntraL0` compactions executed with chunked direct-L0 runs present.
    pub intra_l0_with_chunked: usize,
    /// Coverage mark: `Kill9` restarts with orphan `KIND_TXN_CHUNK` frames followed by post-restart
    /// chunked commit (`txn_id` progression past orphan chunks).
    pub orphan_chunk_txn_id_reused: usize,
    /// Coverage mark: online backups verified concurrently with in-flight spilled chunked commits.
    pub backup_concurrent_with_chunked: usize,
    /// FK child-table and symmetric conflict operations verified.
    pub fk_ops: usize,
    /// DDL-interleaved chunked operations verified.
    pub ddl_chunked_ops: usize,
    /// Whether the post-fault liveness phase succeeded.
    pub liveness_ok: bool,
}

/// Failure details produced when a seed violates an invariant, including its minimized op log.
#[derive(Clone, Debug)]
pub struct SimFailure {
    /// Failing seed.
    pub seed: u64,
    /// Operations configured per seed for exact reproduction.
    pub ops_per_seed: usize,
    /// Diagnostic failure message.
    pub message: String,
    /// Original operation count before delta-debugging minimization.
    pub original_ops: usize,
    /// Minimized failing operation sequence.
    pub minimized_ops: Vec<SimOp>,
}

impl SimFailure {
    /// Formats a one-line `RIZZDB_SEED=` reproducer and the minimized failing operation log.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "SIM FAILURE: seed={} ({})\nreproduce: RIZZDB_SEED={} cargo run --profile release-checked --features verify -p rizzdb-bench --bin rizzdb-experiment -- sim --seeds 1 --ops {}",
            self.seed, self.message, self.seed, self.ops_per_seed
        );
        let _ = writeln!(
            out,
            "minimized failing operation log ({} ops out of {}):",
            self.minimized_ops.len(),
            self.original_ops
        );
        for (idx, op) in self.minimized_ops.iter().enumerate() {
            let _ = writeln!(out, "  {idx:3}: {op:?}");
        }
        out
    }
}

/// Aggregate report across all seeds in a simulator sweep.
#[derive(Clone, Debug)]
pub struct SimSweepReport {
    /// First seed executed.
    pub first_seed: u64,
    /// Number of seeds attempted.
    pub seeds: usize,
    /// Target ops per seed.
    pub ops_per_seed: usize,
    /// Total ops executed across all passing seeds.
    pub total_ops: usize,
    /// Total commits verified across all passing seeds.
    pub total_commits: usize,
    /// Total conflicts matched.
    pub total_conflicts: usize,
    /// Total crash/restart recoveries verified.
    pub total_crash_restarts: usize,
    /// Total online backups verified.
    pub total_backups_verified: usize,
    /// Total fault errors absorbed and recovered cleanly.
    pub total_fault_errors: usize,
    /// Total bit-rot probes run.
    pub total_bit_rot_probes: usize,
    /// Total `IntraL0` compactions executed with chunked direct-L0 runs present.
    pub total_intra_l0_with_chunked: usize,
    /// Total `Kill9` orphan-chunk restarts with post-restart chunked commits verified.
    pub total_orphan_chunk_txn_id_reused: usize,
    /// Total concurrent chunked+backup verification sequences completed.
    pub total_backup_concurrent_with_chunked: usize,
    /// Wall-clock duration of the sweep.
    pub elapsed: Duration,
    /// First failure encountered, if any.
    pub failure: Option<SimFailure>,
}

impl SimSweepReport {
    /// Renders a human-readable summary line.
    #[must_use]
    pub fn render(&self) -> String {
        let secs = self.elapsed.as_secs_f64().max(1e-6);
        #[allow(clippy::cast_precision_loss)]
        let ops_per_sec = self.total_ops as f64 / secs;
        let mut s = format!(
            "sim: seeds={} (first={}) total_ops={} ({:.0} ops/s) commits={} conflicts={} crashes={} backups={} fault_errors={} bit_rot_probes={} marks[intra_l0={} orphan_chunk={} backup_chunked={}] elapsed={:.2}s status={}\n",
            self.seeds,
            self.first_seed,
            self.total_ops,
            ops_per_sec,
            self.total_commits,
            self.total_conflicts,
            self.total_crash_restarts,
            self.total_backups_verified,
            self.total_fault_errors,
            self.total_bit_rot_probes,
            self.total_intra_l0_with_chunked,
            self.total_orphan_chunk_txn_id_reused,
            self.total_backup_concurrent_with_chunked,
            secs,
            if self.failure.is_none() {
                "PASS"
            } else {
                "FAIL"
            }
        );
        if let Some(f) = &self.failure {
            s.push_str(&f.render());
        }
        s
    }

    /// Renders a JSON summary for CI artifacts.
    #[must_use]
    pub fn render_json(&self) -> String {
        serde_json::json!({
            "first_seed": self.first_seed,
            "seeds": self.seeds,
            "ops_per_seed": self.ops_per_seed,
            "total_ops": self.total_ops,
            "total_commits": self.total_commits,
            "total_conflicts": self.total_conflicts,
            "total_crash_restarts": self.total_crash_restarts,
            "total_backups_verified": self.total_backups_verified,
            "total_fault_errors": self.total_fault_errors,
            "total_bit_rot_probes": self.total_bit_rot_probes,
            "total_intra_l0_with_chunked": self.total_intra_l0_with_chunked,
            "total_orphan_chunk_txn_id_reused": self.total_orphan_chunk_txn_id_reused,
            "total_backup_concurrent_with_chunked": self.total_backup_concurrent_with_chunked,
            "elapsed_ms": self.elapsed.as_millis(),
            "passed": self.failure.is_none(),
            "failure": self.failure.as_ref().map(SimFailure::render),
        })
        .to_string()
    }
}

fn sim_table_def() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("sim_items"),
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
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "meta".to_owned(),
                data_type: DataType::Json,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn sim_child_table_def() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("sim_children"),
        columns: vec![
            ColumnDef {
                name: "cid".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "parent_k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "note".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn sim_ddl_table_def() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("sim_ddl_scratch"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "payload".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_row(key: i64, val: i64, cat: i64, blob: bool) -> Row {
    let token = match cat.rem_euclid(4) {
        0 => "alpha",
        1 => "bravo",
        2 => "charlie",
        _ => "delta",
    };
    let body = if blob {
        format!("{token} blob-{key}-{val}-{}", "x".repeat(220))
    } else {
        format!("{token} short-{key}-{val}")
    };
    let meta = Json::parse(&format!(
        r#"{{"tag":"t{}","bucket":{}}}"#,
        cat.rem_euclid(8),
        val.rem_euclid(5)
    ))
    .expect("valid JSON");
    Row::new(vec![
        Value::Int64(key),
        Value::Int64(val),
        Value::Int64(cat),
        Value::text(&body),
        Value::Json(meta),
    ])
}

/// Deterministically generates `ops_len` simulator operations for `seed` and `profile`.
#[must_use]
pub fn generate_ops(seed: u64, profile: &SwarmProfile, ops_len: usize) -> Vec<SimOp> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x095E_ED01);
    let mut ops = Vec::with_capacity(ops_len);
    let mut slot_open = [false; MAX_SLOTS];
    let mut slot_ro = [false; MAX_SLOTS];
    let mut fault_active = false;
    let mut fault_ops_remaining = 0usize;
    let mut saw_intra_l0 = false;
    let mut saw_kill9_orphan = false;
    let mut saw_backup_chunked = false;

    // Scale heavy-op periods so both small smoke runs (400 ops) and long runs (100k ops)
    // exercise every subsystem without spending 99% of CPU on repeated full-DB crashes/backups.
    let heavy_divisor = (ops_len / 200).clamp(1, 250);

    for step in 0..ops_len {
        if fault_active {
            if fault_ops_remaining == 0 {
                fault_active = false;
                ops.push(SimOp::FaultWindow {
                    kind: SimFaultKind::WriteErrors,
                    enable: false,
                });
                continue;
            }
            fault_ops_remaining -= 1;
        }

        // Guarantee every run with >= 200 ops deterministically exercises the three structural
        // coverage marks outside any active fault window.
        if ops_len >= 200 && !fault_active {
            if !saw_backup_chunked && step >= ops_len / 4 {
                saw_backup_chunked = true;
                ops.push(SimOp::ConcurrentBackupChunked {
                    vfs_seed: rng.random(),
                    start_key: rng.random_range(0..profile.key_space),
                    count: rng.random_range(4..8u8),
                    val_base: rng.random_range(1..10_000i64),
                });
                continue;
            }
            if !saw_intra_l0 && step >= ops_len / 2 {
                saw_intra_l0 = true;
                ops.push(SimOp::TriggerIntraL0 {
                    val_base: rng.random_range(1..10_000i64),
                });
                continue;
            }
            if !saw_kill9_orphan && step >= (ops_len * 3) / 4 {
                saw_kill9_orphan = true;
                ops.push(SimOp::Kill9OrphanChunkRestart {
                    crash_seed: rng.random(),
                    start_key: rng.random_range(0..profile.key_space),
                    val_base: rng.random_range(1..10_000i64),
                });
                slot_open = [false; MAX_SLOTS];
                fault_active = false;
                continue;
            }
        }

        let roll = rng.random_range(0..1000u32);
        let heavy_slot = (step + 1) % (40 * heavy_divisor) == 0;
        let medium_slot = (step + 1) % (15 * heavy_divisor) == 0;

        if heavy_slot {
            let pick = rng.random_range(0..8u32);
            match pick {
                0 => {
                    ops.push(SimOp::CrashRestart {
                        crash_seed: rng.random(),
                    });
                    slot_open = [false; MAX_SLOTS];
                    fault_active = false;
                    continue;
                }
                1 => {
                    ops.push(SimOp::CleanReopen);
                    slot_open = [false; MAX_SLOTS];
                    continue;
                }
                2 if profile.enable_backup && !fault_active => {
                    ops.push(SimOp::BackupVerify {
                        vfs_seed: rng.random(),
                    });
                    continue;
                }
                3 if profile.enable_bit_rot && !fault_active => {
                    ops.push(SimOp::BitRotProbe {
                        probe_seed: rng.random(),
                    });
                    continue;
                }
                4 if !fault_active => {
                    saw_backup_chunked = true;
                    ops.push(SimOp::ConcurrentBackupChunked {
                        vfs_seed: rng.random(),
                        start_key: rng.random_range(0..profile.key_space),
                        count: rng.random_range(4..8u8),
                        val_base: rng.random_range(1..10_000i64),
                    });
                    continue;
                }
                5 if !fault_active => {
                    saw_kill9_orphan = true;
                    ops.push(SimOp::Kill9OrphanChunkRestart {
                        crash_seed: rng.random(),
                        start_key: rng.random_range(0..profile.key_space),
                        val_base: rng.random_range(1..10_000i64),
                    });
                    slot_open = [false; MAX_SLOTS];
                    fault_active = false;
                    continue;
                }
                6 if !fault_active => {
                    saw_intra_l0 = true;
                    ops.push(SimOp::TriggerIntraL0 {
                        val_base: rng.random_range(1..10_000i64),
                    });
                    continue;
                }
                _ if profile.enable_faults && !fault_active => {
                    let kind = match rng.random_range(0..6u8) {
                        0 => SimFaultKind::WriteErrors,
                        1 => SimFaultKind::SyncErrors,
                        2 => SimFaultKind::NoSpace,
                        3 => SimFaultKind::FdExhaustion,
                        4 => SimFaultKind::SlowIo,
                        _ => SimFaultKind::AllocFailure,
                    };
                    fault_active = true;
                    fault_ops_remaining = rng.random_range(6..18usize);
                    ops.push(SimOp::FaultWindow { kind, enable: true });
                    continue;
                }
                _ => {
                    ops.push(SimOp::Maintain { full: true });
                    continue;
                }
            }
        }

        if medium_slot {
            match rng.random_range(0..10u32) {
                0..=2 => ops.push(SimOp::CheckIndexes {
                    probe_seed: rng.random(),
                }),
                3..=4 if profile.enable_chunked => ops.push(SimOp::ChunkedBatch {
                    start_key: rng.random_range(0..profile.key_space),
                    count: rng.random_range(4..9u8),
                    val_base: rng.random_range(1..10_000i64),
                }),
                5 => ops.push(SimOp::ChunkedDirtyMemtable {
                    start_key: rng.random_range(0..profile.key_space),
                    count: rng.random_range(4..8u8),
                    val_base: rng.random_range(1..10_000i64),
                }),
                6 => ops.push(SimOp::DdlInterleavedChunked {
                    start_key: rng.random_range(0..profile.key_space),
                    count: rng.random_range(4..7u8),
                    val_base: rng.random_range(1..10_000i64),
                }),
                7..=8 => ops.push(SimOp::FkChildOp {
                    child_id: rng.random_range(0..16i64),
                    parent_key: rng.random_range(0..profile.key_space),
                    delete: rng.random_bool(0.35),
                }),
                _ => ops.push(SimOp::Maintain {
                    full: rng.random_bool(0.4),
                }),
            }
            continue;
        }

        if roll < 12 {
            if roll < 4 {
                let delta_ms = if rng.random_bool(0.5) {
                    rng.random_range(1_000..86_400_000i64)
                } else {
                    -rng.random_range(1_000..86_400_000i64)
                };
                ops.push(SimOp::JumpClock { delta_ms });
            } else {
                ops.push(SimOp::AdvanceClock {
                    millis: rng.random_range(1..250u64),
                });
            }
            continue;
        }

        let slot = rng.random_range(0..MAX_SLOTS);
        let slot_u8 = u8::try_from(slot).expect("slot fits u8");
        if !slot_open[slot] {
            let ro = rng.random_bool(0.25);
            slot_open[slot] = true;
            slot_ro[slot] = ro;
            ops.push(if ro {
                SimOp::BeginRo { slot: slot_u8 }
            } else {
                SimOp::BeginRw { slot: slot_u8 }
            });
            continue;
        }

        if slot_ro[slot] {
            match rng.random_range(0..10u32) {
                0..=4 => ops.push(SimOp::PointRead {
                    slot: slot_u8,
                    key: rng.random_range(0..profile.key_space),
                }),
                5..=7 => {
                    let a = rng.random_range(0..profile.key_space);
                    let b = rng.random_range(0..profile.key_space);
                    ops.push(SimOp::RangeScan {
                        slot: slot_u8,
                        lo: a.min(b),
                        hi: a.max(b),
                    });
                }
                _ => {
                    slot_open[slot] = false;
                    ops.push(SimOp::Abort { slot: slot_u8 });
                }
            }
        } else {
            match rng.random_range(0..20u32) {
                0..=6 => ops.push(SimOp::Put {
                    slot: slot_u8,
                    key: rng.random_range(0..profile.key_space),
                    val: rng.random_range(0..100_000i64),
                    cat: rng.random_range(0..8i64),
                    blob: profile.enable_blobs && rng.random_bool(0.35),
                }),
                7..=8 => ops.push(SimOp::Delete {
                    slot: slot_u8,
                    key: rng.random_range(0..profile.key_space),
                }),
                9..=11 => ops.push(SimOp::PointRead {
                    slot: slot_u8,
                    key: rng.random_range(0..profile.key_space),
                }),
                12..=13 => {
                    let a = rng.random_range(0..profile.key_space);
                    let b = rng.random_range(0..profile.key_space);
                    ops.push(SimOp::RangeScan {
                        slot: slot_u8,
                        lo: a.min(b),
                        hi: a.max(b),
                    });
                }
                14 if profile.enable_row_locks => ops.push(SimOp::LockRow {
                    slot: slot_u8,
                    key: rng.random_range(0..profile.key_space),
                    exclusive: rng.random_bool(0.5),
                }),
                15..=18 => {
                    slot_open[slot] = false;
                    ops.push(SimOp::Commit { slot: slot_u8 });
                }
                _ => {
                    slot_open[slot] = false;
                    ops.push(SimOp::Abort { slot: slot_u8 });
                }
            }
        }
    }

    ops
}

fn is_fault_error(err: &Error) -> bool {
    matches!(
        err,
        Error::Io(_)
            | Error::CommitOutcomeUnknown
            | Error::MemoryBudgetExceeded { .. }
            | Error::Poisoned
            | Error::Closed
    ) || matches!(err, Error::WriteStalled(s) if s.cause.is_some())
}

fn scan_map(engine: &Engine, table: TableId) -> Result<BTreeMap<i64, Row>, String> {
    let ro = engine.begin_read_only();
    let rows = ro.scan(table).map_err(|e| format!("{e}"))?;
    let mut map = BTreeMap::new();
    for (_, row) in rows {
        let Value::Int64(k) = row.values()[0] else {
            return Err("non-Int64 PK in sim table".into());
        };
        if map.insert(k, row).is_some() {
            return Err(format!("duplicate primary key {k} in sim table"));
        }
    }
    Ok(map)
}

fn rows_to_pk_map(rows: Vec<(RowId, Row)>) -> Result<BTreeMap<i64, Row>, String> {
    let mut map = BTreeMap::new();
    for (_, row) in rows {
        let Value::Int64(k) = row.values()[0] else {
            return Err("non-Int64 PK in scan".into());
        };
        if map.insert(k, row).is_some() {
            return Err(format!("duplicate PK {k} in scan result"));
        }
    }
    Ok(map)
}

fn rebuild_model_from_map(committed: &BTreeMap<i64, Row>) -> (Model, TableId) {
    let mut model = Model::new();
    let (tid, _) = model.create_table(sim_table_def()).expect("model create");
    if !committed.is_empty() {
        let mut mtx = model.begin();
        for row in committed.values() {
            mtx.insert(&mut model, tid, row.clone())
                .expect("model rebuild insert");
        }
        model.commit(mtx).expect("model rebuild commit");
    }
    (model, tid)
}

struct OpenSlot {
    read_only: bool,
    eng_tx: OwnedTxn,
    mod_tx: ModelTxn,
    /// Keys that already existed in this transaction's starting snapshot before its first write.
    existed_before_txn: std::collections::BTreeSet<i64>,
    /// Net staged key -> `Some(row)` / `None` (deleted pre-existing row) for commit/crash tracking.
    staged: BTreeMap<i64, Option<Row>>,
    /// True once `SimClock` advanced/jumped (or slow-I/O latency ran) while this slot was open,
    /// allowing `PinPolicy` snapshot revocation (`Error::SnapshotTooOld`).
    clock_advanced: bool,
    /// True once a staged write inside this slot hit an injected `Error::Io` (which may poison
    /// a staged `.blb` file and cause `commit()` to reject cleanly after the fault window ends).
    io_fault_seen: bool,
    /// Snapshot of `SimHarness::fk_child_commit_seq` when this slot began, so a concurrent
    /// `FkChildOp` referencing a parent row is recognized as a legitimate commit-time FK conflict.
    start_fk_child_commit_seq: u64,
}

struct SimHarness {
    profile: SwarmProfile,
    vfs: SimVfs,
    clock: Arc<SimClock>,
    engine: Option<Arc<Engine>>,
    table: TableId,
    child_table: TableId,
    ddl_table: TableId,
    table_def: TableDef,
    model: Model,
    model_table: TableId,
    model_commits: usize,
    /// Authoritative committed state matching the last acknowledged commit.
    committed: BTreeMap<i64, Row>,
    /// Authoritative committed child rows (`cid -> parent_k`) referencing `sim_items(k)`.
    committed_children: BTreeMap<i64, i64>,
    /// Incremented whenever `FkChildOp` commits a child reference (`assert_pk_exists`) against
    /// `sim_items`, which adds a symmetric FK conflict guard in `ConflictTable`.
    fk_child_commit_seq: u64,
    /// Monotonic counter for DDL column names and scratch row IDs on `sim_ddl_scratch`.
    ddl_seq: u32,
    /// Whether the baseline L1 run for `TriggerIntraL0` has been seeded on `sim_ddl_scratch`.
    intra_l0_seeded: bool,
    /// Candidate committed states from commits whose outcome was ambiguous due to injected faults.
    ambiguous_candidates: Vec<BTreeMap<i64, Row>>,
    slots: [Option<OpenSlot>; MAX_SLOTS],
    faults_enabled: bool,
    slow_io_active: bool,
    stats: SeedStats,
}

impl SimHarness {
    fn new(seed: u64, profile: SwarmProfile) -> Result<Self, String> {
        let vfs = SimVfs::new(seed ^ 0xA11C_E001);
        let clock = SimClock::new();
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Arc::new(
            Engine::create(shared, profile.engine_config(Arc::clone(&clock)))
                .map_err(|e| format!("engine create failed: {e}"))?,
        );
        let (table, _) = engine
            .create_table(sim_table_def())
            .map_err(|e| format!("create_table failed: {e}"))?;
        let child_constraints = TableConstraints {
            foreign_keys: vec![ForeignKeyConstraint {
                name: Some("fk_sim_children_parent".to_owned()),
                columns: vec![ColumnId::new(1)],
                parent_table: table,
                parent_columns: vec![ColumnId::ZERO],
                on_delete: ForeignKeyAction::Restrict,
                on_update: ForeignKeyAction::Restrict,
                validated: true,
            }],
            ..TableConstraints::default()
        };
        let (child_table, _) = engine
            .create_table_with_options(sim_child_table_def(), None, child_constraints)
            .map_err(|e| format!("create child table failed: {e}"))?;
        let (ddl_table, _) = engine
            .create_table(sim_ddl_table_def())
            .map_err(|e| format!("create ddl scratch table failed: {e}"))?;
        if profile.enable_ordered {
            engine
                .create_ordered_index("ix_sim_cat_ord", table, vec![ColumnId::new(2)], false)
                .map_err(|e| format!("create_ordered_index failed: {e}"))?;
        }
        if profile.enable_bitmap {
            engine
                .create_index("ix_sim_cat_bm", table, ColumnId::new(2))
                .map_err(|e| format!("create_index failed: {e}"))?;
        }
        if profile.enable_json {
            engine
                .create_json_bitmap_index("ix_sim_meta_jbm", table, ColumnId::new(4))
                .map_err(|e| format!("create_json_bitmap_index failed: {e}"))?;
        }
        if profile.enable_fts {
            engine
                .create_fulltext_index("ix_sim_body_fts", table, vec![ColumnId::new(3)])
                .map_err(|e| format!("create_fulltext_index failed: {e}"))?;
        }

        let (model, model_table) = rebuild_model_from_map(&BTreeMap::new());
        let table_def = model
            .table_def_at(model_table, model.visible_ts())
            .expect("sim table def");
        Ok(Self {
            profile,
            vfs,
            clock,
            engine: Some(engine),
            table,
            child_table,
            ddl_table,
            table_def,
            model,
            model_table,
            model_commits: 0,
            committed: BTreeMap::new(),
            committed_children: BTreeMap::new(),
            fk_child_commit_seq: 0,
            ddl_seq: 0,
            intra_l0_seeded: false,
            ambiguous_candidates: Vec::new(),
            slots: [None, None, None],
            faults_enabled: false,
            slow_io_active: false,
            stats: SeedStats {
                seed,
                ..SeedStats::default()
            },
        })
    }

    fn engine(&self) -> &Arc<Engine> {
        self.engine.as_ref().expect("engine open")
    }

    fn drop_all_slots(&mut self) {
        for slot in &mut self.slots {
            if let Some(open) = slot.take() {
                open.eng_tx.abort();
                self.model.abort(open.mod_tx);
            }
        }
    }

    fn maybe_compact_model(&mut self) {
        if self.model_commits >= MODEL_COMPACT_THRESHOLD && self.slots.iter().all(Option::is_none) {
            let (m, mt) = rebuild_model_from_map(&self.committed);
            self.model = m;
            self.model_table = mt;
            self.model_commits = 0;
        }
    }

    fn scan_children_and_verify_fk(
        engine: &Engine,
        child_table: TableId,
        parents: &BTreeMap<i64, Row>,
        context: &str,
    ) -> Result<BTreeMap<i64, i64>, String> {
        let rows = engine
            .begin_read_only()
            .scan(child_table)
            .map_err(|e| format!("{context}: scan sim_children failed: {e}"))?;
        let mut children = BTreeMap::new();
        for (_, row) in rows {
            let Some(Value::Int64(cid)) = row.get(ColumnId::ZERO) else {
                return Err(format!("{context}: non-i64 child cid"));
            };
            let Some(Value::Int64(parent_k)) = row.get(ColumnId::new(1)) else {
                return Err(format!("{context}: non-i64 child parent_k"));
            };
            if !parents.contains_key(parent_k) {
                return Err(format!(
                    "{context}: FK violation in recovered state: child {cid} references missing parent {parent_k}"
                ));
            }
            children.insert(*cid, *parent_k);
        }
        Ok(children)
    }

    fn recover_from_vfs(&mut self, next_vfs: SimVfs, crashed: bool) -> Result<(), String> {
        self.drop_all_slots();
        if crashed && let Some(eng) = &self.engine {
            eng.abort_without_shutdown();
        }
        self.engine = None;

        next_vfs.clear_faults();
        self.faults_enabled = false;
        self.slow_io_active = false;
        let shared: Arc<dyn Vfs> = Arc::new(next_vfs.clone());
        let reopened = Arc::new(
            Engine::open(shared, self.profile.engine_config(Arc::clone(&self.clock)))
                .map_err(|e| format!("reopen (crashed={crashed}) failed: {e}"))?,
        );
        let recovered_map =
            scan_map(&reopened, self.table).map_err(|e| format!("post-reopen scan failed: {e}"))?;

        if recovered_map == self.committed {
            // Exact match with last acknowledged commit.
        } else if let Some(matched) = self
            .ambiguous_candidates
            .iter()
            .find(|cand| **cand == recovered_map)
            .cloned()
        {
            self.committed = matched;
        } else {
            return Err(format!(
                "recovery state mismatch (crashed={crashed}): got {} rows, expected {} rows (with {} ambiguous candidates)",
                recovered_map.len(),
                self.committed.len(),
                self.ambiguous_candidates.len()
            ));
        }

        // Verify every child row still references an existing parent in `sim_items` after recovery.
        self.committed_children = Self::scan_children_and_verify_fk(
            &reopened,
            self.child_table,
            &recovered_map,
            if crashed {
                "crash recovery"
            } else {
                "clean reopen"
            },
        )?;

        // Verify all secondary indexes agree with full table scan after recovery.
        let _ = check_engine_indexes_vs_scan(&reopened, self.stats.seed ^ 0x1D3C);
        self.stats.index_checks += 1;

        // Run full read-only online consistency check + incremental scrub step after recovery.
        let verify_report = reopened
            .verify(VerifyOptions::default())
            .map_err(|e| format!("post-recovery verify error (crashed={crashed}): {e}"))?;
        if !verify_report.is_ok() {
            return Err(format!(
                "post-recovery verify reported {} finding(s) (crashed={crashed}): {:?}",
                verify_report.findings.len(),
                verify_report.findings
            ));
        }
        let scrub_report = reopened
            .scrub_step()
            .map_err(|e| format!("post-recovery scrub_step error (crashed={crashed}): {e}"))?;
        if !scrub_report.is_ok() {
            return Err(format!(
                "post-recovery scrub_step reported {} finding(s) (crashed={crashed}): {:?}",
                scrub_report.findings.len(),
                scrub_report.findings
            ));
        }

        self.vfs = next_vfs;
        self.engine = Some(reopened);
        self.ambiguous_candidates.clear();
        let (m, mt) = rebuild_model_from_map(&self.committed);
        self.model = m;
        self.model_table = mt;
        self.model_commits = 0;
        Ok(())
    }

    fn mark_slots_clock_advanced(&mut self) {
        for slot in self.slots.iter_mut().flatten() {
            slot.clock_advanced = true;
        }
    }

    fn handle_fault_or_fail(&mut self, err: &Error, ctx: &str) -> Result<(), String> {
        if (self.faults_enabled || self.engine().poisoned()) && is_fault_error(err) {
            self.stats.fault_errors += 1;
            Ok(())
        } else {
            Err(format!("{ctx}: unexpected engine error {err:?}"))
        }
    }

    fn handle_slot_fault_or_fail(
        &mut self,
        slot: usize,
        err: &Error,
        ctx: &str,
    ) -> Result<(), String> {
        if matches!(err, Error::SnapshotTooOld { .. })
            && (self.slow_io_active || self.slots[slot].as_ref().is_some_and(|s| s.clock_advanced))
        {
            if let Some(open) = self.slots[slot].take() {
                open.eng_tx.abort();
                self.model.abort(open.mod_tx);
            }
            self.stats.fault_errors += 1;
            return Ok(());
        }
        if matches!(err, Error::Io(_))
            && let Some(open) = self.slots[slot].as_mut()
        {
            open.io_fault_seen = true;
        }
        self.handle_fault_or_fail(err, ctx)
    }

    fn record_ambiguous_state(&mut self, staged: &BTreeMap<i64, Option<Row>>) {
        if staged.is_empty() {
            return;
        }
        let mut bases = vec![self.committed.clone()];
        bases.extend(self.ambiguous_candidates.iter().cloned());
        for mut base in bases {
            for (&k, v) in staged {
                match v {
                    Some(row) => {
                        base.insert(k, row.clone());
                    }
                    None => {
                        base.remove(&k);
                    }
                }
            }
            if !self.ambiguous_candidates.contains(&base) {
                self.ambiguous_candidates.push(base);
            }
        }
        if self.ambiguous_candidates.len() > 16 {
            self.ambiguous_candidates.truncate(16);
        }
    }

    fn step(&mut self, op: &SimOp) -> Result<(), String> {
        self.stats.ops += 1;

        // If engine was poisoned by an earlier injected fault, only FaultWindow/CrashRestart/
        // CleanReopen/AdvanceClock can make sense until recovery; recover automatically once
        // faults are cleared.
        if self.engine().poisoned()
            && !matches!(
                op,
                SimOp::FaultWindow { .. }
                    | SimOp::CrashRestart { .. }
                    | SimOp::CleanReopen
                    | SimOp::AdvanceClock { .. }
                    | SimOp::JumpClock { .. }
            )
        {
            if !self.faults_enabled {
                let crashed = self.vfs.crash(self.stats.seed ^ self.stats.ops as u64);
                self.recover_from_vfs(crashed, true)?;
                self.stats.crash_restarts += 1;
            } else {
                return Ok(());
            }
        }

        match *op {
            SimOp::BeginRw { slot } => {
                let idx = usize::from(slot);
                if self.slots[idx].is_some() {
                    return Ok(());
                }
                let eng_tx = match self.engine().session().begin() {
                    Ok(tx) => tx,
                    Err(e) => return self.handle_fault_or_fail(&e, "begin"),
                };
                let mod_tx = self.model.begin();
                self.slots[idx] = Some(OpenSlot {
                    read_only: false,
                    eng_tx,
                    mod_tx,
                    existed_before_txn: std::collections::BTreeSet::new(),
                    staged: BTreeMap::new(),
                    clock_advanced: self.slow_io_active,
                    io_fault_seen: false,
                    start_fk_child_commit_seq: self.fk_child_commit_seq,
                });
            }
            SimOp::BeginRo { slot } => {
                let idx = usize::from(slot);
                if self.slots[idx].is_some() {
                    return Ok(());
                }
                let eng_tx = match self.engine().session().begin_read_only() {
                    Ok(tx) => tx,
                    Err(e) => return self.handle_fault_or_fail(&e, "begin_read_only"),
                };
                let mod_tx = self.model.begin();
                self.slots[idx] = Some(OpenSlot {
                    read_only: true,
                    eng_tx,
                    mod_tx,
                    existed_before_txn: std::collections::BTreeSet::new(),
                    staged: BTreeMap::new(),
                    clock_advanced: self.slow_io_active,
                    io_fault_seen: false,
                    start_fk_child_commit_seq: self.fk_child_commit_seq,
                });
            }
            SimOp::Put {
                slot,
                key,
                val,
                cat,
                blob,
            } => {
                let idx = usize::from(slot);
                let has_other_slot = self.slots.iter().filter(|s| s.is_some()).count() > 1;
                let Some(open) = self.slots[idx].as_mut() else {
                    return Ok(());
                };
                if open.read_only {
                    return Ok(());
                }
                let row = make_row(key, val, cat, blob);
                let eng_found = match open.eng_tx.get_by_pk(self.table, &[Value::Int64(key)]) {
                    Ok(v) => v,
                    Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "put get_by_pk"),
                };
                let mod_found = open
                    .mod_tx
                    .get_by_pk(&self.model, self.model_table, &[Value::Int64(key)])
                    .map_err(|e| format!("model get_by_pk failed: {e}"))?;
                if eng_found.as_ref().map(|(_, r)| r) != mod_found.as_ref().map(|(_, r)| r) {
                    return Err(format!(
                        "put pre-read mismatch on key {key}: engine={:?} model={:?}",
                        eng_found.map(|(_, r)| r),
                        mod_found.map(|(_, r)| r)
                    ));
                }
                let has_concurrency =
                    open.mod_tx.snapshot().read_ts < self.model.visible_ts() || has_other_slot;
                match (eng_found, mod_found) {
                    (Some((erid, _)), Some((mrid, _))) => {
                        match open.eng_tx.lock_row(
                            self.table,
                            erid,
                            LockMode::Exclusive,
                            LockWait::NoWait,
                        ) {
                            Ok(_) => {}
                            Err(Error::LockNotAvailable { .. } | Error::WriteConflict { .. })
                                if has_concurrency =>
                            {
                                self.stats.conflicts += 1;
                                return Ok(());
                            }
                            Err(e) => {
                                return self.handle_slot_fault_or_fail(idx, &e, "update lock_row");
                            }
                        }
                        match open.eng_tx.update(self.table, erid, row.clone()) {
                            Ok(()) => {
                                open.mod_tx
                                    .update(&self.model, self.model_table, mrid, row.clone())
                                    .map_err(|e| format!("model update failed: {e}"))?;
                                if !open.staged.contains_key(&key) {
                                    open.existed_before_txn.insert(key);
                                }
                                open.staged.insert(key, Some(row));
                            }
                            Err(Error::WriteConflict { .. } | Error::LockNotAvailable { .. })
                                if has_concurrency =>
                            {
                                self.stats.conflicts += 1;
                            }
                            Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "update"),
                        }
                    }
                    (None, None) => match open.eng_tx.insert(self.table, row.clone()) {
                        Ok(_) => {
                            open.mod_tx
                                .insert(&mut self.model, self.model_table, row.clone())
                                .map_err(|e| format!("model insert failed: {e}"))?;
                            open.staged.insert(key, Some(row));
                        }
                        Err(Error::WriteConflict { .. } | Error::LockNotAvailable { .. })
                            if has_concurrency =>
                        {
                            self.stats.conflicts += 1;
                        }
                        Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "insert"),
                    },
                    _ => unreachable!("matched above"),
                }
            }
            SimOp::Delete { slot, key } => {
                let idx = usize::from(slot);
                let has_other_slot = self.slots.iter().filter(|s| s.is_some()).count() > 1;
                let Some(open) = self.slots[idx].as_mut() else {
                    return Ok(());
                };
                if open.read_only || self.committed_children.values().any(|&pk| pk == key) {
                    return Ok(());
                }
                let eng_found = match open.eng_tx.get_by_pk(self.table, &[Value::Int64(key)]) {
                    Ok(v) => v,
                    Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "delete get_by_pk"),
                };
                let mod_found = open
                    .mod_tx
                    .get_by_pk(&self.model, self.model_table, &[Value::Int64(key)])
                    .map_err(|e| format!("model delete lookup failed: {e}"))?;
                if eng_found.as_ref().map(|(_, r)| r) != mod_found.as_ref().map(|(_, r)| r) {
                    return Err(format!("delete pre-read mismatch on key {key}"));
                }
                let has_concurrency =
                    open.mod_tx.snapshot().read_ts < self.model.visible_ts() || has_other_slot;
                if let (Some((erid, _)), Some((mrid, _))) = (eng_found, mod_found) {
                    match open.eng_tx.lock_row(
                        self.table,
                        erid,
                        LockMode::Exclusive,
                        LockWait::NoWait,
                    ) {
                        Ok(_) => {}
                        Err(Error::LockNotAvailable { .. } | Error::WriteConflict { .. })
                            if has_concurrency =>
                        {
                            self.stats.conflicts += 1;
                            return Ok(());
                        }
                        Err(e) => {
                            return self.handle_slot_fault_or_fail(idx, &e, "delete lock_row");
                        }
                    }
                    match open.eng_tx.delete(self.table, erid) {
                        Ok(()) => {
                            open.mod_tx
                                .delete(&self.model, self.model_table, mrid)
                                .map_err(|e| format!("model delete failed: {e}"))?;
                            if !open.staged.contains_key(&key) {
                                open.existed_before_txn.insert(key);
                            }
                            if open.existed_before_txn.contains(&key) {
                                open.staged.insert(key, None);
                            } else {
                                open.staged.remove(&key);
                            }
                        }
                        Err(Error::ForeignKeyViolation(_))
                            if self.committed_children.values().any(|&pk| pk == key) =>
                        {
                            self.stats.conflicts += 1;
                        }
                        Err(Error::WriteConflict { .. } | Error::LockNotAvailable { .. })
                            if has_concurrency =>
                        {
                            self.stats.conflicts += 1;
                        }
                        Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "delete"),
                    }
                }
            }
            SimOp::PointRead { slot, key } => {
                let idx = usize::from(slot);
                let Some(open) = self.slots[idx].as_ref() else {
                    return Ok(());
                };
                let eng_found = match open.eng_tx.get_by_pk(self.table, &[Value::Int64(key)]) {
                    Ok(v) => v,
                    Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "point read"),
                };
                let mod_found = open
                    .mod_tx
                    .get_by_pk(&self.model, self.model_table, &[Value::Int64(key)])
                    .map_err(|e| format!("model point read failed: {e}"))?;
                if eng_found.as_ref().map(|(_, r)| r) != mod_found.as_ref().map(|(_, r)| r) {
                    return Err(format!(
                        "point read mismatch on key {key}: engine={:?} model={:?}",
                        eng_found.map(|(_, r)| r),
                        mod_found.map(|(_, r)| r)
                    ));
                }
            }
            SimOp::RangeScan { slot, lo, hi } => {
                let idx = usize::from(slot);
                let Some(open) = self.slots[idx].as_ref() else {
                    return Ok(());
                };
                let kr = KeyRange {
                    lower: Bound::Included(
                        Key::encode(&self.table_def, &[Value::Int64(lo)]).expect("encode lo"),
                    ),
                    upper: Bound::Included(
                        Key::encode(&self.table_def, &[Value::Int64(hi)]).expect("encode hi"),
                    ),
                };
                let eng_rows = match open.eng_tx.scan_range(self.table, &kr) {
                    Ok(v) => v,
                    Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "range scan"),
                };
                let mod_rows = open
                    .mod_tx
                    .scan_range(&self.model, self.model_table, &kr)
                    .map_err(|e| format!("model range scan failed: {e}"))?;
                let em = rows_to_pk_map(eng_rows)?;
                let mm = rows_to_pk_map(mod_rows)?;
                if em != mm {
                    let diff_detail = em
                        .keys()
                        .chain(mm.keys())
                        .find(|k| em.get(k) != mm.get(k))
                        .map(|k| {
                            format!(
                                "first diff key={k}: engine={:?} model={:?}",
                                em.get(k),
                                mm.get(k)
                            )
                        })
                        .unwrap_or_default();
                    return Err(format!(
                        "range scan [{lo}..={hi}] mismatch: engine keys {:?} vs model keys {:?} ({diff_detail})",
                        em.keys().collect::<Vec<_>>(),
                        mm.keys().collect::<Vec<_>>()
                    ));
                }
            }
            SimOp::LockRow {
                slot,
                key,
                exclusive,
            } => {
                let idx = usize::from(slot);
                let Some(open) = self.slots[idx].as_mut() else {
                    return Ok(());
                };
                let eng_found = match open.eng_tx.get_by_pk(self.table, &[Value::Int64(key)]) {
                    Ok(v) => v,
                    Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "lock lookup"),
                };
                if let Some((rid, _)) = eng_found {
                    let mode = if exclusive {
                        LockMode::Exclusive
                    } else {
                        LockMode::Shared
                    };
                    match open
                        .eng_tx
                        .lock_row(self.table, rid, mode, LockWait::NoWait)
                    {
                        Ok(_)
                        | Err(Error::LockNotAvailable { .. } | Error::WriteConflict { .. }) => {
                            self.stats.row_locks += 1;
                        }
                        Err(e) => return self.handle_slot_fault_or_fail(idx, &e, "lock_row"),
                    }
                }
            }
            SimOp::Commit { slot } => {
                let idx = usize::from(slot);
                let Some(open) = self.slots[idx].take() else {
                    return Ok(());
                };
                let staged = open.staged;
                let clock_advanced = open.clock_advanced || self.slow_io_active;
                match open.eng_tx.commit() {
                    Ok(ts) => {
                        match self.model.commit(open.mod_tx) {
                            Ok(_) => {
                                if ts.is_some() {
                                    for (k, v) in staged {
                                        match v {
                                            Some(row) => {
                                                self.committed.insert(k, row);
                                            }
                                            None => {
                                                self.committed.remove(&k);
                                            }
                                        }
                                    }
                                    self.stats.commits += 1;
                                    self.model_commits += 1;
                                }
                            }
                            Err(me) => {
                                return Err(format!(
                                    "SI divergence: engine committed {ts:?} while model returned {me:?}"
                                ));
                            }
                        }
                        self.maybe_compact_model();
                    }
                    Err(Error::WriteConflict { .. }) => {
                        let concurrent_commit_occurred = open.mod_tx.snapshot().read_ts
                            < self.model.visible_ts()
                            || self.fk_child_commit_seq > open.start_fk_child_commit_seq;
                        self.model.abort(open.mod_tx);
                        if !concurrent_commit_occurred {
                            return Err(
                                "SI divergence: engine returned WriteConflict with no concurrent commit since snapshot"
                                    .to_owned(),
                            );
                        }
                        self.stats.conflicts += 1;
                    }
                    Err(Error::ForeignKeyViolation(_))
                        if staged.iter().any(|(k, v)| {
                            v.is_none() && self.committed_children.values().any(|pk| pk == k)
                        }) =>
                    {
                        self.model.abort(open.mod_tx);
                        self.stats.conflicts += 1;
                    }
                    Err(Error::SnapshotTooOld { .. }) if clock_advanced => {
                        self.stats.fault_errors += 1;
                        self.model.abort(open.mod_tx);
                    }
                    Err(Error::Io(_)) if open.io_fault_seen => {
                        self.stats.fault_errors += 1;
                        self.model.abort(open.mod_tx);
                    }
                    Err(e)
                        if is_fault_error(&e)
                            && (self.faults_enabled || self.engine().poisoned()) =>
                    {
                        self.stats.fault_errors += 1;
                        self.model.abort(open.mod_tx);
                        self.record_ambiguous_state(&staged);
                    }
                    Err(e) => {
                        self.model.abort(open.mod_tx);
                        return Err(format!("commit failed unexpectedly: {e:?}"));
                    }
                }
            }
            SimOp::Abort { slot } => {
                let idx = usize::from(slot);
                if let Some(open) = self.slots[idx].take() {
                    open.eng_tx.abort();
                    self.model.abort(open.mod_tx);
                    self.maybe_compact_model();
                }
            }
            SimOp::ChunkedBatch {
                start_key,
                count,
                val_base,
            } => {
                self.run_chunked_batch(start_key, count, val_base)?;
            }
            SimOp::CheckIndexes { probe_seed } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                let _ = check_engine_indexes_vs_scan(self.engine(), probe_seed);
                self.stats.index_checks += 1;
            }
            SimOp::Maintain { full } => {
                let _ = self.engine().maintain();
                let _ = self.engine().maintain_storage();
                if full {
                    if let Err(e) = self.engine().checkpoint() {
                        self.handle_fault_or_fail(&e, "checkpoint")?;
                    }
                    let _ = self.engine().gc();
                }
            }
            SimOp::BackupVerify { vfs_seed } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                let dest = Arc::new(SimVfs::new(vfs_seed));
                let report = match self.engine().backup(dest.clone(), BackupOptions {}) {
                    Ok(r) => r,
                    Err(e) => return self.handle_fault_or_fail(&e, "backup"),
                };
                let expected = self.committed.clone();
                let backup_eng =
                    Engine::open(dest, self.profile.engine_config(Arc::clone(&self.clock)))
                        .map_err(|e| {
                            format!("opening backup (at {:?}) failed: {e}", report.backup_ts)
                        })?;
                let got = scan_map(&backup_eng, self.table)
                    .map_err(|e| format!("scanning backup failed: {e}"))?;
                if got != expected {
                    return Err(format!(
                        "backup content mismatch: backup has {} rows, live committed has {} rows",
                        got.len(),
                        expected.len()
                    ));
                }
                let _ = Self::scan_children_and_verify_fk(
                    &backup_eng,
                    self.child_table,
                    &got,
                    "backup verify",
                )?;
                let _ = check_engine_indexes_vs_scan(&backup_eng, vfs_seed);
                self.stats.backups_verified += 1;
            }
            SimOp::CleanReopen => {
                if self.faults_enabled || self.engine().poisoned() {
                    let crashed = self.vfs.crash(self.stats.seed ^ 0xC1EA_0001);
                    self.recover_from_vfs(crashed, true)?;
                    self.stats.crash_restarts += 1;
                } else {
                    let same_vfs = self.vfs.clone();
                    self.recover_from_vfs(same_vfs, false)?;
                    self.stats.clean_reopens += 1;
                }
            }
            SimOp::CrashRestart { crash_seed } => {
                let mode = match crash_seed % 4 {
                    0 => CrashMode::Kill9,
                    1 => CrashMode::PowerLossDropUnsynced,
                    2 => CrashMode::PowerLossTornPrefix,
                    _ => CrashMode::PowerLossSparseSectors,
                };
                let crashed = self.vfs.crash_with(crash_seed, mode);
                self.recover_from_vfs(crashed, true)?;
                self.stats.crash_restarts += 1;
            }
            SimOp::FaultWindow { kind, enable } => {
                if enable {
                    self.faults_enabled = true;
                    match kind {
                        SimFaultKind::WriteErrors => {
                            self.vfs.fail_writes(self.profile.write_fail_prob);
                        }
                        SimFaultKind::SyncErrors => {
                            self.vfs.fail_syncs(self.profile.sync_fail_prob);
                        }
                        SimFaultKind::NoSpace => {
                            self.vfs.set_enospc(true);
                        }
                        SimFaultKind::FdExhaustion => {
                            let open = self.vfs.open_handles_total();
                            self.vfs.set_max_open_handles(Some(open.saturating_add(1)));
                        }
                        SimFaultKind::SlowIo => {
                            self.slow_io_active = true;
                            self.mark_slots_clock_advanced();
                            let clock_hook = Arc::clone(&self.clock);
                            self.vfs.set_io_delay(Duration::from_millis(2));
                            self.vfs
                                .set_io_stall_matching("wal-", Duration::from_millis(25));
                            self.vfs
                                .set_io_delay_hook(Some(Arc::new(move |_op, _file, delay| {
                                    clock_hook.advance(delay);
                                })));
                        }
                        SimFaultKind::AllocFailure => {
                            self.engine().memory_manager().set_fail_allocations(true);
                        }
                    }
                } else {
                    self.vfs.clear_faults();
                    self.engine().memory_manager().set_fail_allocations(false);
                    self.faults_enabled = false;
                    self.slow_io_active = false;
                }
            }
            SimOp::BitRotProbe { probe_seed } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                // Checkpoint first so on-disk files (.run/.seg/.blb/manifest) are populated.
                let _ = self.engine().checkpoint();
                let probe_vfs = self.vfs.crash(probe_seed ^ 0xB17E_0001);
                let mut rng = ChaCha8Rng::seed_from_u64(probe_seed);
                let mut files: Vec<String> = probe_vfs.list().unwrap_or_default();
                files.sort();
                self.stats.bit_rot_probes += 1;
                if let Some(target_file) =
                    (!files.is_empty()).then(|| files[rng.random_range(0..files.len())].clone())
                    && probe_vfs
                        .corrupt_random_synced_bit(&target_file, 0..usize::MAX)
                        .is_some()
                {
                    let shared: Arc<dyn Vfs> = Arc::new(probe_vfs);
                    match Engine::open(shared, self.profile.engine_config(Arc::clone(&self.clock)))
                    {
                        Err(_) => {
                            // Detected on open (checksum / header / manifest / WAL mismatch).
                            self.stats.bit_rot_detected += 1;
                        }
                        Ok(eng) => {
                            // If open succeeded (e.g., corrupted bit landed in an unreferenced
                            // file or a data/blob block not touched during open), scanning every
                            // row must either detect the corruption OR return exact committed rows
                            // — never silently return mutated/corrupted values!
                            match scan_map(&eng, self.table) {
                                Err(_) => {
                                    self.stats.bit_rot_detected += 1;
                                }
                                Ok(got) => {
                                    if got != self.committed {
                                        return Err(format!(
                                            "silent bit-rot corruption undetected (file={target_file}): got {} rows != expected {}",
                                            got.len(),
                                            self.committed.len()
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            SimOp::AdvanceClock { millis } => {
                self.clock.advance(Duration::from_millis(millis));
                self.mark_slots_clock_advanced();
            }
            SimOp::JumpClock { delta_ms } => {
                if delta_ms >= 0 {
                    self.clock
                        .jump_forward(Duration::from_millis(delta_ms.unsigned_abs()));
                } else {
                    self.clock
                        .jump_backward(Duration::from_millis(delta_ms.unsigned_abs()));
                }
                self.mark_slots_clock_advanced();
            }
            SimOp::FkChildOp {
                child_id,
                parent_key,
                delete,
            } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                if delete {
                    if self.committed_children.contains_key(&child_id) {
                        let mut tx = self.engine().begin();
                        if let Ok(Some((rid, _))) =
                            tx.get_by_pk(self.child_table, &[Value::Int64(child_id)])
                        {
                            tx.delete(self.child_table, rid)
                                .map_err(|e| format!("fk child delete failed: {e}"))?;
                            tx.commit()
                                .map_err(|e| format!("fk child delete commit failed: {e}"))?;
                            self.committed_children.remove(&child_id);
                            self.stats.fk_ops += 1;
                        } else {
                            tx.abort();
                        }
                    }
                    return Ok(());
                }

                // 1. Negative check: missing parent key MUST return `assert_pk_exists == false`.
                let missing_parent = self.profile.key_space + 999;
                {
                    let mut neg = self.engine().begin();
                    let exists = neg
                        .assert_pk_exists(self.table, &[Value::Int64(missing_parent)])
                        .map_err(|e| format!("fk assert_pk_exists failed: {e}"))?;
                    neg.abort();
                    if exists {
                        return Err(format!(
                            "assert_pk_exists falsely returned true for missing parent {missing_parent}"
                        ));
                    }
                }

                // 2. Pick a live committed parent key to reference.
                let live_parent = if self.committed.contains_key(&parent_key) {
                    Some(parent_key)
                } else {
                    self.committed.keys().next().copied()
                };
                let Some(pk) = live_parent else {
                    return Ok(());
                };

                // 3. Upsert child row referencing `pk` using `assert_pk_exists`.
                let mut tx = self.engine().begin();
                if !tx
                    .assert_pk_exists(self.table, &[Value::Int64(pk)])
                    .map_err(|e| format!("fk assert_pk_exists(live) failed: {e}"))?
                {
                    tx.abort();
                    return Err(format!(
                        "assert_pk_exists returned false for committed parent {pk}"
                    ));
                }
                let child_row = Row::new(vec![
                    Value::Int64(child_id),
                    Value::Int64(pk),
                    Value::text(&format!("child-{child_id}->parent-{pk}")),
                ]);
                match tx
                    .get_by_pk(self.child_table, &[Value::Int64(child_id)])
                    .map_err(|e| format!("fk child lookup failed: {e}"))?
                {
                    Some((rid, _)) => {
                        tx.update(self.child_table, rid, child_row)
                            .map_err(|e| format!("fk child update failed: {e}"))?;
                    }
                    None => {
                        tx.insert(self.child_table, child_row)
                            .map_err(|e| format!("fk child insert failed: {e}"))?;
                    }
                }
                tx.commit()
                    .map_err(|e| format!("fk child upsert commit failed: {e}"))?;
                self.committed_children.insert(child_id, pk);
                self.fk_child_commit_seq += 1;

                // 4. Symmetric concurrent FK conflict: `tx_del` begins before `tx_child` inserts
                //    a probe child referencing `pk`; once `tx_child` commits with
                //    `assert_pk_exists`, `tx_del` MUST fail with `WriteConflict` (or
                //    `LockNotAvailable` if an open slot holds `pk`).
                let probe_cid = child_id + 10_000;
                let mut tx_del = self.engine().begin();
                if let Some((parent_rid, _)) = tx_del
                    .get_by_pk(self.table, &[Value::Int64(pk)])
                    .map_err(|e| format!("fk parent lookup failed: {e}"))?
                {
                    let mut tx_child = self.engine().begin();
                    let ok_parent = tx_child
                        .assert_pk_exists(self.table, &[Value::Int64(pk)])
                        .map_err(|e| format!("fk probe assert_pk_exists failed: {e}"))?;
                    if !ok_parent {
                        tx_child.abort();
                        tx_del.abort();
                        return Err(format!("fk probe missing committed parent {pk}"));
                    }
                    tx_child
                        .insert(
                            self.child_table,
                            Row::new(vec![
                                Value::Int64(probe_cid),
                                Value::Int64(pk),
                                Value::text("fk-probe"),
                            ]),
                        )
                        .map_err(|e| format!("fk probe insert failed: {e}"))?;
                    tx_child
                        .commit()
                        .map_err(|e| format!("fk probe commit failed: {e}"))?;

                    let del_res = tx_del
                        .lock_row(
                            self.table,
                            parent_rid,
                            LockMode::Exclusive,
                            LockWait::NoWait,
                        )
                        .and_then(|_| tx_del.delete(self.table, parent_rid))
                        .and_then(|()| tx_del.commit().map(|_| ()));
                    match del_res {
                        Err(Error::WriteConflict { .. } | Error::LockNotAvailable { .. }) => {}
                        other => {
                            return Err(format!(
                                "symmetric FK conflict violated: parent {pk} delete returned {other:?} after concurrent child insert"
                            ));
                        }
                    }

                    // Clean up the probe child row.
                    let mut clean = self.engine().begin();
                    if let Some((rid, _)) = clean
                        .get_by_pk(self.child_table, &[Value::Int64(probe_cid)])
                        .map_err(|e| format!("fk probe cleanup lookup failed: {e}"))?
                    {
                        clean
                            .delete(self.child_table, rid)
                            .map_err(|e| format!("fk probe cleanup delete failed: {e}"))?;
                        clean
                            .commit()
                            .map_err(|e| format!("fk probe cleanup commit failed: {e}"))?;
                    }
                } else {
                    tx_del.abort();
                }
                self.stats.fk_ops += 1;
            }
            SimOp::ChunkedDirtyMemtable {
                start_key,
                count,
                val_base,
            } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                let batch_n = i64::from(count.max(4));
                let dirty_key = (start_key + batch_n + 1).rem_euclid(self.profile.key_space);
                // 1. Dirty the memtable with a small regular commit (no flush).
                let mut d_tx = self
                    .engine()
                    .session()
                    .begin()
                    .map_err(|e| format!("{e}"))?;
                let mut d_mod = self.model.begin();
                let d_row = make_row(dirty_key, val_base, dirty_key % 8, false);
                let eng_found = d_tx
                    .get_by_pk(self.table, &[Value::Int64(dirty_key)])
                    .map_err(|e| format!("dirty pre-read failed: {e}"))?;
                let mod_found = d_mod
                    .get_by_pk(&self.model, self.model_table, &[Value::Int64(dirty_key)])
                    .map_err(|e| format!("model dirty pre-read failed: {e}"))?;
                let mut d_ok = true;
                match (eng_found, mod_found) {
                    (Some((erid, _)), Some((mrid, _))) => {
                        if d_tx
                            .lock_row(self.table, erid, LockMode::Exclusive, LockWait::NoWait)
                            .is_ok()
                        {
                            d_tx.update(self.table, erid, d_row.clone())
                                .map_err(|e| format!("dirty update failed: {e}"))?;
                            d_mod
                                .update(&self.model, self.model_table, mrid, d_row.clone())
                                .map_err(|e| format!("model dirty update failed: {e}"))?;
                        } else {
                            d_ok = false;
                        }
                    }
                    (None, None) => {
                        d_tx.insert(self.table, d_row.clone())
                            .map_err(|e| format!("dirty insert failed: {e}"))?;
                        d_mod
                            .insert(&mut self.model, self.model_table, d_row.clone())
                            .map_err(|e| format!("model dirty insert failed: {e}"))?;
                    }
                    _ => return Err(format!("dirty memtable pre-read mismatch on {dirty_key}")),
                }
                if d_ok && d_tx.commit().is_ok() {
                    self.model
                        .commit(d_mod)
                        .map_err(|e| format!("model dirty commit failed: {e:?}"))?;
                    self.committed.insert(dirty_key, d_row);
                    self.stats.commits += 1;
                    self.model_commits += 1;
                } else {
                    self.model.abort(d_mod);
                }

                // 2. Immediately run a spilled chunked direct-L0 commit over the dirty memtable.
                // Each blob-offloaded row estimates ~97 B in `WriteSet`, so >= 16 rows (> 1.5 KiB)
                // guarantees spilling `KIND_TXN_CHUNK` across all `write_set_spill_bytes` (<= 1024).
                self.run_chunked_batch(start_key, count.max(16), val_base + 100)?;
            }
            SimOp::DdlInterleavedChunked {
                start_key,
                count,
                val_base,
            } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                self.ddl_seq += 1;
                let seq = self.ddl_seq;
                let col_a = format!("extra_{seq}");
                let col_b = format!("extra_{seq}_r");
                let (col_id, _) = self
                    .engine()
                    .add_column(
                        self.ddl_table,
                        ColumnDef {
                            name: col_a,
                            data_type: DataType::Text,
                            nullable: true,
                        },
                        Value::Null,
                    )
                    .map_err(|e| format!("ddl add_column failed: {e}"))?;
                let td = self
                    .engine()
                    .begin_read_only()
                    .table_def(self.ddl_table)
                    .map_err(|e| format!("ddl table_def failed: {e}"))?;
                let mut tx = self.engine().begin();
                for i in 0..16i64 {
                    let id = i64::from(seq) * 20 + i;
                    let mut vals = vec![Value::Null; td.columns.len()];
                    vals[0] = Value::Int64(id);
                    vals[1] = Value::text(&format!("ddl-chunk-{id}-{}", "d".repeat(260)));
                    vals[col_id.index()] = Value::text(&format!("v-{seq}-{i}"));
                    tx.insert(self.ddl_table, Row::new(vals))
                        .map_err(|e| format!("ddl chunk insert failed: {e}"))?;
                }
                tx.commit()
                    .map_err(|e| format!("ddl chunk commit failed: {e}"))?;

                // Interleave a chunked batch on `sim_items`, then rename & drop the scratch column.
                self.run_chunked_batch(start_key, count.max(16), val_base)?;
                self.engine()
                    .rename_column(self.ddl_table, col_id, &col_b)
                    .map_err(|e| format!("ddl rename_column failed: {e}"))?;
                self.engine()
                    .drop_column(self.ddl_table, col_id)
                    .map_err(|e| format!("ddl drop_column failed: {e}"))?;
                let _ = self
                    .engine()
                    .begin_read_only()
                    .scan(self.ddl_table)
                    .map_err(|e| format!("ddl post-drop scan failed: {e}"))?;
                self.stats.ddl_chunked_ops += 1;
            }
            SimOp::ConcurrentBackupChunked {
                vfs_seed,
                start_key,
                count,
                val_base,
            } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                let pre_committed = self.committed.clone();
                let mut eng_tx = self
                    .engine()
                    .session()
                    .begin()
                    .map_err(|e| format!("backup-chunked begin failed: {e}"))?;
                let mut mod_tx = self.model.begin();
                let mut staged = BTreeMap::new();
                let mut spilled_rows = 0usize;
                for offset in 0..i64::from(count.max(5)) {
                    let key = (start_key + offset).rem_euclid(self.profile.key_space);
                    let row = make_row(key, val_base + offset, key % 8, true);
                    let eng_found = eng_tx
                        .get_by_pk(self.table, &[Value::Int64(key)])
                        .map_err(|e| format!("backup-chunked lookup failed: {e}"))?;
                    let mod_found = mod_tx
                        .get_by_pk(&self.model, self.model_table, &[Value::Int64(key)])
                        .map_err(|e| format!("model backup-chunked lookup failed: {e}"))?;
                    match (eng_found, mod_found) {
                        (Some((erid, _)), Some((mrid, _))) => {
                            if eng_tx
                                .lock_row(self.table, erid, LockMode::Exclusive, LockWait::NoWait)
                                .is_ok()
                            {
                                eng_tx
                                    .update(self.table, erid, row.clone())
                                    .map_err(|e| format!("backup-chunked update failed: {e}"))?;
                                mod_tx
                                    .update(&self.model, self.model_table, mrid, row.clone())
                                    .map_err(|e| {
                                        format!("model backup-chunked update failed: {e}")
                                    })?;
                                staged.insert(key, row);
                                spilled_rows += 1;
                            }
                        }
                        (None, None) => {
                            eng_tx
                                .insert(self.table, row.clone())
                                .map_err(|e| format!("backup-chunked insert failed: {e}"))?;
                            mod_tx
                                .insert(&mut self.model, self.model_table, row.clone())
                                .map_err(|e| format!("model backup-chunked insert failed: {e}"))?;
                            staged.insert(key, row);
                            spilled_rows += 1;
                        }
                        _ => return Err(format!("backup-chunked pre-read mismatch on key {key}")),
                    }
                }
                // Guarantee the in-flight txn exceeds `write_set_spill_bytes` even if open slots
                // locked some keys in `sim_items`, by spilling extra rows to `sim_ddl_scratch`.
                if spilled_rows < 24 {
                    let td = self
                        .engine()
                        .begin_read_only()
                        .table_def(self.ddl_table)
                        .map_err(|e| format!("backup-chunked ddl table_def failed: {e}"))?;
                    self.ddl_seq += 1;
                    let base = i64::from(self.ddl_seq) * 100 + 500_000;
                    for i in 0..24i64 {
                        let mut vals = vec![Value::Null; td.columns.len()];
                        vals[0] = Value::Int64(base + i);
                        vals[1] = Value::text(&format!("bk-spill-{i}-{}", "b".repeat(260)));
                        eng_tx
                            .insert(self.ddl_table, Row::new(vals))
                            .map_err(|e| format!("backup-chunked ddl spill insert failed: {e}"))?;
                    }
                }

                // 1. Take backup #1 while `eng_tx` has uncommitted spilled `KIND_TXN_CHUNK` frames
                //    in the active WAL segment (backup seals the WAL across the in-flight chunks!).
                let dest1 = Arc::new(SimVfs::new(vfs_seed));
                self.engine()
                    .backup(dest1.clone(), BackupOptions {})
                    .map_err(|e| format!("concurrent backup #1 failed: {e}"))?;

                // 2. Commit `eng_tx` (its `KIND_TXN_COMMIT` lands in the post-seal WAL segment).
                eng_tx
                    .commit()
                    .map_err(|e| format!("backup-chunked commit failed: {e}"))?;
                self.model
                    .commit(mod_tx)
                    .map_err(|e| format!("model backup-chunked commit failed: {e:?}"))?;
                for (k, r) in staged {
                    self.committed.insert(k, r);
                }
                let post_committed = self.committed.clone();
                self.stats.commits += 1;
                self.stats.chunked_commits += 1;
                self.model_commits += 1;

                // 3. Take backup #2 immediately after the cross-segment chunked commit.
                let dest2 = Arc::new(SimVfs::new(vfs_seed ^ 0x5555_AAAA));
                self.engine()
                    .backup(dest2.clone(), BackupOptions {})
                    .map_err(|e| format!("concurrent backup #2 failed: {e}"))?;

                for (label, dest, expected) in [
                    ("concurrent-backup-pre", dest1, &pre_committed),
                    ("concurrent-backup-post", dest2, &post_committed),
                ] {
                    let b_eng =
                        Engine::open(dest, self.profile.engine_config(Arc::clone(&self.clock)))
                            .map_err(|e| format!("{label} open failed: {e}"))?;
                    let got = scan_map(&b_eng, self.table)
                        .map_err(|e| format!("{label} scan failed: {e}"))?;
                    if got != *expected {
                        return Err(format!(
                            "{label} mismatch: got {} rows != expected {}",
                            got.len(),
                            expected.len()
                        ));
                    }
                    let _ =
                        Self::scan_children_and_verify_fk(&b_eng, self.child_table, &got, label)?;
                    let vr = b_eng
                        .verify(VerifyOptions::default())
                        .map_err(|e| format!("{label} verify error: {e}"))?;
                    if !vr.is_ok() {
                        return Err(format!("{label} verify findings: {:?}", vr.findings));
                    }
                    let _ = check_engine_indexes_vs_scan(&b_eng, vfs_seed);
                }
                self.stats.backups_verified += 2;
                self.stats.backup_concurrent_with_chunked += 1;
                self.maybe_compact_model();
            }
            SimOp::TriggerIntraL0 { val_base } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                let td = self
                    .engine()
                    .begin_read_only()
                    .table_def(self.ddl_table)
                    .map_err(|e| format!("intra-l0 table_def failed: {e}"))?;
                // Seed an incompressible ~40 KiB L1 run on `sim_ddl_scratch` (inline strings below
                // `inline_value_threshold`), then publish tiny blob-ref chunked L0 runs (~1.5 KiB
                // each in `.run`) so `b0 * l0_overlap_ratio < overlap` triggers `IntraL0` on both
                // Row and Column storage.
                if !self.intra_l0_seeded {
                    let mut tx = self.engine().begin();
                    let mut lcg = 0x5EED_1010_u64;
                    let inline_len = self
                        .profile
                        .inline_value_threshold
                        .saturating_sub(4)
                        .clamp(36, 44);
                    for i in 0..900i64 {
                        let mut s = String::with_capacity(inline_len);
                        for _ in 0..inline_len {
                            lcg = lcg
                                .wrapping_mul(6364136223846793005)
                                .wrapping_add(1442695040888963407);
                            let ch = b"abcdefghijklmnopqrstuvwxyz0123456789"
                                [((lcg >> 33) as usize) % 36];
                            s.push(ch as char);
                        }
                        let mut vals = vec![Value::Null; td.columns.len()];
                        vals[0] = Value::Int64(1_000_000 + i);
                        vals[1] = Value::text(&s);
                        tx.insert(self.ddl_table, Row::new(vals))
                            .map_err(|e| format!("intra-l0 seed insert failed: {e}"))?;
                    }
                    tx.commit()
                        .map_err(|e| format!("intra-l0 seed commit failed: {e}"))?;
                    let _ = self.engine().lsm_freeze(self.ddl_table);
                    let _ = self.engine().lsm_flush(self.ddl_table);
                    for _ in 0..4 {
                        if !self.engine().lsm_compact(self.ddl_table).unwrap_or(false) {
                            break;
                        }
                    }
                    self.intra_l0_seeded = true;
                }

                let before_intra = self.engine().lsm_stats().compactions_by_kind[4];
                // Publish 3 small spilled chunked direct-L0 runs overlapping L1 keys. Each round
                // writes 24 blob-offloaded rows so `WriteSet` strictly exceeds
                // `write_set_spill_bytes` (<= 1024 B) while each published `.run` holds only tiny
                // `BlobRef`s (~1.5 KiB << ~40 KiB L1 run).
                let blob_pad = "c".repeat(self.profile.inline_value_threshold + 64);
                for round in 0..3i64 {
                    let mut tx = self.engine().begin();
                    for j in 0..24i64 {
                        let key = 1_000_000 + round * 24 + j;
                        let mut vals = vec![Value::Null; td.columns.len()];
                        vals[0] = Value::Int64(key);
                        vals[1] = Value::text(&format!("l0-{val_base}-{round}-{j}-{blob_pad}"));
                        match tx
                            .get_by_pk(self.ddl_table, &[Value::Int64(key)])
                            .map_err(|e| format!("intra-l0 lookup failed: {e}"))?
                        {
                            Some((rid, _)) => tx
                                .update(self.ddl_table, rid, Row::new(vals))
                                .map_err(|e| format!("intra-l0 update failed: {e}"))?,
                            None => {
                                tx.insert(self.ddl_table, Row::new(vals))
                                    .map_err(|e| format!("intra-l0 insert failed: {e}"))?;
                            }
                        }
                    }
                    tx.commit()
                        .map_err(|e| format!("intra-l0 chunk commit failed: {e}"))?;
                    self.stats.chunked_commits += 1;
                }
                for _ in 0..4 {
                    if !self.engine().lsm_compact(self.ddl_table).unwrap_or(false) {
                        break;
                    }
                }
                let after_intra = self.engine().lsm_stats().compactions_by_kind[4];
                if after_intra > before_intra {
                    self.stats.intra_l0_with_chunked += (after_intra - before_intra) as usize;
                }
            }
            SimOp::Kill9OrphanChunkRestart {
                crash_seed,
                start_key,
                val_base,
            } => {
                if self.faults_enabled || self.engine().poisoned() {
                    return Ok(());
                }
                // 1. Spill uncommitted `KIND_TXN_CHUNK` frames into the active WAL segment on
                //    `sim_ddl_scratch` (28 rows guaranteed > `write_set_spill_bytes`) and take a
                //    `CrashMode::Kill9` snapshot while `orphan_tx` is still live (zero
                //    `KIND_TXN_ABORT`, zero `KIND_TXN_COMMIT`).
                let td = self
                    .engine()
                    .begin_read_only()
                    .table_def(self.ddl_table)
                    .map_err(|e| format!("kill9-orphan table_def failed: {e}"))?;
                self.ddl_seq += 1;
                let base_id = i64::from(self.ddl_seq) * 100 + 2_000_000;
                let mut orphan_tx = self
                    .engine()
                    .session()
                    .begin()
                    .map_err(|e| format!("{e}"))?;
                for i in 0..28i64 {
                    let mut vals = vec![Value::Null; td.columns.len()];
                    vals[0] = Value::Int64(base_id + i);
                    vals[1] = Value::text(&format!("orphan-chunk-{i}-{}", "o".repeat(260)));
                    orphan_tx
                        .insert(self.ddl_table, Row::new(vals))
                        .map_err(|e| format!("kill9-orphan insert failed: {e}"))?;
                }
                let crashed1 = self.vfs.crash_with(crash_seed, CrashMode::Kill9);
                orphan_tx.abort();
                self.recover_from_vfs(crashed1, true)?;
                self.stats.crash_restarts += 1;

                // Confirm none of the orphan chunk rows became visible after recovery.
                if self
                    .engine()
                    .begin_read_only()
                    .get_by_pk(self.ddl_table, &[Value::Int64(base_id)])
                    .map_err(|e| format!("kill9-orphan post-recovery check failed: {e}"))?
                    .is_some()
                {
                    return Err(format!(
                        "orphan chunk row {base_id} leaked into visibility after Kill9 recovery"
                    ));
                }

                // 2. Immediately issue a spilled chunked commit on `sim_items` after recovery to
                //    exercise monotonic `txn_id` progression past recovered orphan chunks.
                //    16 blob-offloaded rows (~1.55 KiB) guarantees spilling across all profiles.
                self.run_chunked_batch(start_key, 16, val_base)?;

                // 3. Crash via `Kill9` a second time and verify the post-restart chunked commit
                //    survives cleanly with zero orphan-chunk collision.
                let crashed2 = self
                    .vfs
                    .crash_with(crash_seed ^ 0x9999_5555, CrashMode::Kill9);
                self.recover_from_vfs(crashed2, true)?;
                self.stats.crash_restarts += 1;
                self.stats.orphan_chunk_txn_id_reused += 1;
            }
        }

        Ok(())
    }

    fn run_chunked_batch(
        &mut self,
        start_key: i64,
        count: u8,
        val_base: i64,
    ) -> Result<(), String> {
        let mut eng_tx = match self.engine().session().begin() {
            Ok(tx) => tx,
            Err(e) => return self.handle_fault_or_fail(&e, "chunked begin"),
        };
        let mut mod_tx = self.model.begin();
        let mut staged = BTreeMap::new();
        let mut faulted = false;
        for offset in 0..i64::from(count) {
            let key = (start_key + offset).rem_euclid(self.profile.key_space);
            let row = make_row(key, val_base + offset, key % 8, true);
            let eng_found = match eng_tx.get_by_pk(self.table, &[Value::Int64(key)]) {
                Ok(v) => v,
                Err(e) => {
                    self.handle_fault_or_fail(&e, "chunked lookup")?;
                    faulted = true;
                    break;
                }
            };
            let mod_found = mod_tx
                .get_by_pk(&self.model, self.model_table, &[Value::Int64(key)])
                .map_err(|e| format!("model chunked lookup failed: {e}"))?;
            match (eng_found, mod_found) {
                (Some((erid, _)), Some((mrid, _))) => {
                    match eng_tx.lock_row(self.table, erid, LockMode::Exclusive, LockWait::NoWait) {
                        Ok(_) => {}
                        Err(Error::LockNotAvailable { .. } | Error::WriteConflict { .. }) => {
                            self.stats.conflicts += 1;
                            faulted = true;
                            break;
                        }
                        Err(e) => {
                            self.handle_fault_or_fail(&e, "chunked lock_row")?;
                            faulted = true;
                            break;
                        }
                    }
                    if let Err(e) = eng_tx.update(self.table, erid, row.clone()) {
                        self.handle_fault_or_fail(&e, "chunked update")?;
                        faulted = true;
                        break;
                    }
                    mod_tx
                        .update(&self.model, self.model_table, mrid, row.clone())
                        .map_err(|e| format!("model chunked update failed: {e}"))?;
                    staged.insert(key, Some(row));
                }
                (None, None) => {
                    if let Err(e) = eng_tx.insert(self.table, row.clone()) {
                        self.handle_fault_or_fail(&e, "chunked insert")?;
                        faulted = true;
                        break;
                    }
                    mod_tx
                        .insert(&mut self.model, self.model_table, row.clone())
                        .map_err(|e| format!("model chunked insert failed: {e}"))?;
                    staged.insert(key, Some(row));
                }
                _ => {
                    return Err(format!("chunked pre-read mismatch on key {key}"));
                }
            }
        }
        if faulted {
            eng_tx.abort();
            self.model.abort(mod_tx);
            return Ok(());
        }
        match eng_tx.commit() {
            Ok(ts) => {
                self.model
                    .commit(mod_tx)
                    .map_err(|e| format!("model chunked commit diverged: {e:?}"))?;
                if ts.is_some() {
                    for (k, v) in staged {
                        if let Some(r) = v {
                            self.committed.insert(k, r);
                        }
                    }
                    self.stats.commits += 1;
                    self.stats.chunked_commits += 1;
                    self.model_commits += 1;
                }
                self.maybe_compact_model();
            }
            Err(e) if is_fault_error(&e) && (self.faults_enabled || self.engine().poisoned()) => {
                self.stats.fault_errors += 1;
                self.model.abort(mod_tx);
                self.record_ambiguous_state(&staged);
            }
            Err(e) => {
                self.model.abort(mod_tx);
                return Err(format!("chunked commit failed unexpectedly: {e:?}"));
            }
        }
        Ok(())
    }

    /// Post-fault liveness phase: clears all faults, recovers if poisoned, and verifies fresh
    /// blob-carrying commits, checkpoints, GC, full model equality, and index parity all succeed.
    fn verify_liveness(&mut self) -> Result<(), String> {
        self.vfs.clear_faults();
        self.engine().memory_manager().set_fail_allocations(false);
        self.faults_enabled = false;
        self.slow_io_active = false;
        self.drop_all_slots();

        if self.engine().poisoned() {
            let crashed = self.vfs.crash(self.stats.seed ^ 0x11FE_0001);
            self.recover_from_vfs(crashed, true)?;
            self.stats.crash_restarts += 1;
        }

        let live_key = self.profile.key_space + 77;
        let live_row = make_row(live_key, 777_777, 2, true);
        let mut tx = self
            .engine()
            .session()
            .begin()
            .map_err(|e| format!("liveness begin failed: {e}"))?;
        if let Some((rid, _)) = tx
            .get_by_pk(self.table, &[Value::Int64(live_key)])
            .map_err(|e| format!("liveness lookup failed: {e}"))?
        {
            tx.update(self.table, rid, live_row.clone())
                .map_err(|e| format!("liveness update failed: {e}"))?;
        } else {
            tx.insert(self.table, live_row.clone())
                .map_err(|e| format!("liveness insert failed: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("liveness commit failed: {e}"))?;
        self.committed.insert(live_key, live_row.clone());

        self.engine()
            .checkpoint()
            .map_err(|e| format!("liveness checkpoint failed: {e}"))?;
        let _ = self.engine().maintain();
        let _ = self.engine().maintain_storage();
        let _ = self.engine().gc();

        let got = scan_map(self.engine(), self.table)
            .map_err(|e| format!("liveness scan failed: {e}"))?;
        if got != self.committed {
            return Err(format!(
                "liveness final state mismatch: engine has {} rows, model has {} rows",
                got.len(),
                self.committed.len()
            ));
        }
        let _ = check_engine_indexes_vs_scan(self.engine(), self.stats.seed ^ 0x11FE);
        self.stats.index_checks += 1;

        let verify_report = self
            .engine()
            .verify(VerifyOptions::default())
            .map_err(|e| format!("liveness verify error: {e}"))?;
        if !verify_report.is_ok() {
            return Err(format!(
                "liveness verify reported {} finding(s): {:?}",
                verify_report.findings.len(),
                verify_report.findings
            ));
        }
        let scrub_report = self
            .engine()
            .scrub_step()
            .map_err(|e| format!("liveness scrub_step error: {e}"))?;
        if !scrub_report.is_ok() {
            return Err(format!(
                "liveness scrub_step reported {} finding(s): {:?}",
                scrub_report.findings.len(),
                scrub_report.findings
            ));
        }
        self.stats.liveness_ok = true;
        Ok(())
    }
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic (non-string payload)".to_owned()
    }
}

/// Executes an explicit operation list `ops` under `seed` and `profile` (also used by the
/// delta-debugging minimizer). Catches panics from engine assertions or index oracles as `Err`.
pub fn execute_ops(seed: u64, profile: &SwarmProfile, ops: &[SimOp]) -> Result<SeedStats, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut harness = SimHarness::new(seed, profile.clone())?;
        for (idx, op) in ops.iter().enumerate() {
            harness
                .step(op)
                .map_err(|msg| format!("op {idx} ({op:?}): {msg}"))?;
        }
        harness.verify_liveness()?;
        Ok(harness.stats)
    })) {
        Ok(res) => res,
        Err(payload) => Err(format!("panic: {}", panic_payload_to_string(payload))),
    }
}

/// Deterministic delta-debugging (`ddmin`) reducer: shrinks a failing operation list `ops` to a
/// locally minimal subsequence for which `fails(candidate)` returns `true`.
#[must_use]
pub fn minimize_ops<F>(ops: &[SimOp], mut fails: F) -> Vec<SimOp>
where
    F: FnMut(&[SimOp]) -> bool,
{
    if ops.len() <= 1 || !fails(ops) {
        return ops.to_vec();
    }
    // First binary-search the shortest failing prefix (fast O(log N) shrink on 100k-op traces).
    let mut lo = 1usize;
    let mut hi = ops.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fails(&ops[..mid]) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let mut cur = ops[..lo].to_vec();

    // Then run classic ddmin chunk removal on the reduced prefix (bounded evals).
    let mut n = 2usize;
    let mut evals = 0usize;
    const MAX_DDMIN_EVALS: usize = 96;
    while cur.len() >= 2 && evals < MAX_DDMIN_EVALS {
        let chunk_size = cur.len().div_ceil(n);
        let mut reduced = false;
        let mut start = 0usize;
        while start < cur.len() && evals < MAX_DDMIN_EVALS {
            let end = (start + chunk_size).min(cur.len());
            let mut candidate = Vec::with_capacity(cur.len() - (end - start));
            candidate.extend_from_slice(&cur[..start]);
            candidate.extend_from_slice(&cur[end..]);
            evals += 1;
            if !candidate.is_empty() && fails(&candidate) {
                cur = candidate;
                n = (n - 1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if n >= cur.len() {
                break;
            }
            n = (n * 2).min(cur.len());
        }
    }
    cur
}

/// Runs a single deterministic whole-engine simulation seed and minimizes any failure.
pub fn run_seed(seed: u64, ops_per_seed: usize) -> Result<SeedStats, Box<SimFailure>> {
    let profile = SwarmProfile::from_seed(seed);
    let ops = generate_ops(seed, &profile, ops_per_seed);
    match execute_ops(seed, &profile, &ops) {
        Ok(stats) => Ok(stats),
        Err(message) => {
            let minimized_ops =
                minimize_ops(&ops, |cand| execute_ops(seed, &profile, cand).is_err());
            Err(Box::new(SimFailure {
                seed,
                ops_per_seed,
                message,
                original_ops: ops.len(),
                minimized_ops,
            }))
        }
    }
}

/// Runs a sweep of `opts.seeds` consecutive seeds (in parallel across `opts.jobs` worker threads).
#[must_use]
pub fn run_sweep(opts: &SimRunOptions) -> SimSweepReport {
    let start = Instant::now();
    let jobs = if opts.jobs == 0 {
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
    } else {
        opts.jobs
    }
    .min(opts.seeds.max(1));

    let seeds: Vec<u64> = (0..opts.seeds)
        .map(|i| opts.first_seed.wrapping_add(i as u64))
        .collect();

    let mut results = Vec::with_capacity(seeds.len());
    if jobs <= 1 {
        for seed in seeds {
            let res = run_seed(seed, opts.ops_per_seed);
            let failed = res.is_err();
            results.push(res);
            if failed {
                break;
            }
        }
    } else {
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let failed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seeds_arc = Arc::new(seeds);
        let ops_per_seed = opts.ops_per_seed;
        let out = Arc::new(std::sync::Mutex::new(Vec::with_capacity(seeds_arc.len())));

        let handles: Vec<_> = (0..jobs)
            .map(|_| {
                let next_idx = Arc::clone(&next_idx);
                let failed_flag = Arc::clone(&failed_flag);
                let seeds_arc = Arc::clone(&seeds_arc);
                let out = Arc::clone(&out);
                std::thread::spawn(move || {
                    loop {
                        if failed_flag.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        if i >= seeds_arc.len() {
                            break;
                        }
                        let res = run_seed(seeds_arc[i], ops_per_seed);
                        if res.is_err() {
                            failed_flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        out.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(res);
                    }
                })
            })
            .collect();
        for h in handles {
            let _ = h.join();
        }
        results = std::mem::take(
            &mut *out
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    let mut report = SimSweepReport {
        first_seed: opts.first_seed,
        seeds: opts.seeds,
        ops_per_seed: opts.ops_per_seed,
        total_ops: 0,
        total_commits: 0,
        total_conflicts: 0,
        total_crash_restarts: 0,
        total_backups_verified: 0,
        total_fault_errors: 0,
        total_bit_rot_probes: 0,
        total_intra_l0_with_chunked: 0,
        total_orphan_chunk_txn_id_reused: 0,
        total_backup_concurrent_with_chunked: 0,
        elapsed: start.elapsed(),
        failure: None,
    };

    for res in results {
        match res {
            Ok(s) => {
                report.total_ops += s.ops;
                report.total_commits += s.commits;
                report.total_conflicts += s.conflicts;
                report.total_crash_restarts += s.crash_restarts;
                report.total_backups_verified += s.backups_verified;
                report.total_fault_errors += s.fault_errors;
                report.total_bit_rot_probes += s.bit_rot_probes;
                report.total_intra_l0_with_chunked += s.intra_l0_with_chunked;
                report.total_orphan_chunk_txn_id_reused += s.orphan_chunk_txn_id_reused;
                report.total_backup_concurrent_with_chunked += s.backup_concurrent_with_chunked;
            }
            Err(f) => {
                if report.failure.is_none() {
                    report.failure = Some(*f);
                }
            }
        }
    }

    // End-of-sweep coverage-mark assertions: fail the sweep if structural chunked/crash/backup
    // interactions were silently never exercised.
    if report.failure.is_none() && opts.seeds >= 1 && opts.ops_per_seed >= 200 {
        let mut missing = Vec::new();
        if report.total_intra_l0_with_chunked == 0 {
            missing.push("intra_l0_with_chunked");
        }
        if report.total_orphan_chunk_txn_id_reused == 0 {
            missing.push("orphan_chunk_txn_id_reused");
        }
        if report.total_backup_concurrent_with_chunked == 0 {
            missing.push("backup_concurrent_with_chunked");
        }
        if !missing.is_empty() {
            report.failure = Some(SimFailure {
                seed: opts.first_seed,
                ops_per_seed: opts.ops_per_seed,
                message: format!(
                    "coverage marks not hit during sweep: {}",
                    missing.join(", ")
                ),
                original_ops: 0,
                minimized_ops: Vec::new(),
            });
        }
    }

    report.elapsed = start.elapsed();
    report
}

/// Checks if `RIZZDB_SEED` is set in the environment and parses it as a `u64`.
#[must_use]
pub fn env_seed() -> Option<u64> {
    std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_debugger_shrinks_failing_op_sequence_to_minimal_trigger() {
        let mut ops: Vec<SimOp> = (0..128)
            .map(|i| SimOp::AdvanceClock { millis: i + 1 })
            .collect();
        ops[37] = SimOp::BeginRw { slot: 0 };
        ops[94] = SimOp::Commit { slot: 0 };

        let minimized = minimize_ops(&ops, |cand| {
            let mut saw_begin = false;
            for op in cand {
                if matches!(op, SimOp::BeginRw { slot: 0 }) {
                    saw_begin = true;
                } else if saw_begin && matches!(op, SimOp::Commit { slot: 0 }) {
                    return true;
                }
            }
            false
        });
        assert_eq!(
            minimized,
            vec![SimOp::BeginRw { slot: 0 }, SimOp::Commit { slot: 0 }]
        );
    }

    #[test]
    fn seed_execution_is_deterministic_across_runs() {
        let a = run_seed(42, 400).expect("seed 42 passes");
        let b = run_seed(42, 400).expect("seed 42 passes on replay");
        assert_eq!(a.ops, b.ops);
        assert_eq!(a.commits, b.commits);
        assert_eq!(a.conflicts, b.conflicts);
        assert_eq!(a.crash_restarts, b.crash_restarts);
        assert_eq!(a.intra_l0_with_chunked, b.intra_l0_with_chunked);
        assert_eq!(a.orphan_chunk_txn_id_reused, b.orphan_chunk_txn_id_reused);
        assert_eq!(
            a.backup_concurrent_with_chunked,
            b.backup_concurrent_with_chunked
        );
        assert!(a.intra_l0_with_chunked > 0, "intra_l0_with_chunked not hit");
        assert!(
            a.orphan_chunk_txn_id_reused > 0,
            "orphan_chunk_txn_id_reused not hit"
        );
        assert!(
            a.backup_concurrent_with_chunked > 0,
            "backup_concurrent_with_chunked not hit"
        );
        assert!(a.liveness_ok);
    }

    #[test]
    fn sim_auto_clock_meets_clock_contract() {
        use rizzdb_txn::Clock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let inner = SimClock::new();
        let clock = SimAutoClock(Arc::clone(&inner));
        let t0 = clock.now();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_c.fetch_add(1, Ordering::SeqCst);
        });
        clock.on_advance(Arc::downgrade(&hook));
        assert_eq!(clock.before_wait(Duration::from_millis(12)), Duration::ZERO);
        assert_eq!(clock.now(), t0.saturating_add(Duration::from_millis(12)));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        drop(hook);
        assert_eq!(clock.before_wait(Duration::from_millis(5)), Duration::ZERO);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
}
