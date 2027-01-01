//! Online builds of ordered indexes (docs/internals/indexes-and-segments.md decisions 1–3 and 6): the backfill of
//! an index created by [`EngineInner::create_ordered_index`], in bounded steps outside every
//! engine lock.
//!
//! A build is a per-index state machine driven by [`EngineInner::build_step`]: by its task
//! with an executor (`StorageTask::Build`), else by [`EngineInner::maintain`] and
//! [`EngineInner::wait_index_ready`].
//!
//! 1. **Scan** at a maintenance pin `S ≥ T0`: one chunk of rows per step (`work_batch`
//!    chains), each row's entry appended to a sort buffer of
//!    `LsmConfig::backfill_buffer_bytes`.
//! 2. **Spill:** a full buffer is sorted and written as a temporary run (all entries at `T0`).
//! 3. **Merge:** after the scan, the temporary runs are merged into the tree's last-level runs
//!    (with no spill the buffer is written directly), and the temporary runs retired.
//! 4. **Install** in one manifest edit (state `Backfilled`). While the table's `replay_from`
//!    is below `T0` (or it has no entry yet), a flushing checkpoint raises it first.
//! 5. **Ready:** `IndexReady` in a drained section (non-unique indexes; the completion flag
//!    and validation of unique ones are item 7b's).
//!
//! A step that fails retires the attempt's files, releases its pin and restarts the build
//! after the storage backoff (the build is idempotent: entries at `T0` from any `S`). A
//! storage whose indexes are complete when added (the reference storage) goes to step 5 at
//! once. After a crash, recovery restarts a `Building` index here and a `Backfilled` one at
//! step 5 (`EngineInner::start_index_builds`).

use std::sync::Arc;

use rizzdb_core::{Error, IndexDef, IndexId, Result, TableDef, TableId, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;

use crate::EngineInner;
use crate::clock::MonoTime;
use crate::executor::Step;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotPin, SnapshotRegistry};
use rizzdb_index::ordered::OrderedIx;
use rizzdb_sync::sync::Ordering;

/// Entry bytes counted per buffered entry beyond its key (the owner and the `Box`).
const ENTRY_OVERHEAD: usize = 16;

/// Maximum number of temporary backfill spill runs merged in a single pass.
///
/// Bounded further by `LsmConfig::max_open_runs` (clamped to `[2, MAX_BACKFILL_SPILL_FANIN]`) so
/// large online backfills stay strictly within open-file and merge-buffer limits (`docs/internals/memory-and-io.md`).
const MAX_BACKFILL_SPILL_FANIN: usize = 16;

/// RAII charge of an active online-backfill sort buffer against `StorageCounters`
/// (`memtable_total`, `key_log_total`, and `backfill_total`), automatically released on spill,
/// completion, error, or drop.
struct BackfillCharge {
    counters: Arc<crate::storage::StorageCounters>,
    bytes: usize,
}

impl BackfillCharge {
    fn new(counters: Arc<crate::storage::StorageCounters>) -> Self {
        Self { counters, bytes: 0 }
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn add(&mut self, added: usize) {
        if added == 0 {
            return;
        }
        self.bytes = self.bytes.saturating_add(added);
        self.counters.memtable_delta(added, 0);
        self.counters.key_log_delta(added, 0);
        self.counters.backfill_delta(added, 0);
    }

    fn clear(&mut self) {
        let old = std::mem::take(&mut self.bytes);
        if old > 0 {
            self.counters.memtable_delta(0, old);
            self.counters.key_log_delta(0, old);
            self.counters.backfill_delta(0, old);
        }
    }
}

impl Drop for BackfillCharge {
    fn drop(&mut self) {
        self.clear();
    }
}

/// One index build (behind its mutex).
pub(crate) struct BuildJob {
    index: IndexId,
    table: TableId,
    t0: Timestamp,
    ix: OrderedIx,
    /// The table's definition at `T0` (the index's columns as it encodes them).
    def: TableDef,
    /// Whether this is a unique index (the completion flag and validation follow the install).
    unique: bool,
    phase: Phase,
    /// Files this attempt created (retired if it fails).
    files: Vec<FileId>,
    failures: u32,
    retry_at: MonoTime,
}

/// What one step of [`EngineInner::build_advance`] did.
enum Advance {
    Stepped,
    /// The install waits for a flushing checkpoint (run outside the job's lock).
    NeedsCheckpoint,
    /// `IndexReady` is committed.
    Ready,
    /// Waits for `visible_ts` to reach the flag's `F` (item 7b).
    Waiting,
    /// The validation found a duplicate: the build fails and the index is dropped.
    Failed(Error),
}

/// Action returned by `build_step_inner` so follow-up DDL/checkpoint operations that may call
/// `TaskHandle::stop()` execute strictly outside `CloseState::gate`.
enum BuildStepAction {
    Done(Step, Option<Error>),
    DropWithFailure(Error),
    NeedsCheckpoint,
    MarkFailed(Error),
}

/// Contiguous byte-arena sort buffer for ordered-index backfill (eliminates per-row `Box<[u8]>`
/// heap allocations and halves per-entry memory overhead).
#[derive(Default)]
struct BackfillArena {
    bytes: Vec<u8>,
    entries: Vec<(u32, u32, u64)>,
}

impl BackfillArena {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn sort_unstable(&mut self) {
        let bytes = &self.bytes;
        self.entries.sort_unstable_by(|a, b| {
            let ka = &bytes[a.0 as usize..a.0 as usize + a.1 as usize];
            let kb = &bytes[b.0 as usize..b.0 as usize + b.1 as usize];
            ka.cmp(kb).then_with(|| a.2.cmp(&b.2))
        });
    }

    fn clear_and_shrink(&mut self) {
        self.bytes = Vec::new();
        self.entries = Vec::new();
    }
}

enum Phase {
    Start,
    Scan {
        pin: SnapshotPin,
        /// The read of the index's columns, opened by the first step and kept between the
        /// steps ([`crate::TableReader::scan_columns_owned`]).
        scan: Option<Box<dyn crate::ChunkedRead + Send>>,
        buffer: BackfillArena,
        charge: BackfillCharge,
        /// Temporary spill runs grouped by merge tier (`0` = raw buffer spill); whenever a tier
        /// reaches `fanin` runs, those `fanin` runs are compacted into one run of `tier + 1`.
        spills: Vec<(u8, RunRef)>,
    },
    /// Bounded-fan-in multi-pass merge of temporary spill runs into the tree's last-level runs.
    Merge {
        spills: Vec<RunRef>,
        scan_ts: Timestamp,
    },
    Install {
        runs: Vec<RunRef>,
        /// Snapshot timestamp at which the backfill scan read; `make_durable(scan_ts)` must
        /// succeed before `MANIFEST` persists `Backfilled` so unsynced `Async` commits cannot
        /// leave phantom entries after a crash (`ADR-0023`).
        scan_ts: Timestamp,
    },
    /// Item 7b: set the completion flag in the commit section (docs/internals/indexes-and-segments.md).
    Flag,
    /// Item 7b: one pass over the complete tree at a pin `V ≥ F` for two visible entries
    /// with one non-NULL prefix (docs/internals/indexes-and-segments.md).
    Validate {
        f: Timestamp,
        pin: Option<SnapshotPin>,
        after: Option<rizzdb_core::Key>,
        /// The last visible entry's prefix, if it had no NULL component.
        prev: Option<Box<[u8]>>,
    },
    Ready,
}

impl BuildJob {
    pub(crate) fn new(def: &IndexDef, table: &TableDef, t0: Timestamp) -> Self {
        Self {
            index: def.id,
            table: def.table,
            t0,
            ix: OrderedIx::new(def, table),
            def: table.clone(),
            unique: def.is_unique(),
            phase: Phase::Start,
            files: Vec::new(),
            failures: 0,
            retry_at: MonoTime::default(),
        }
    }
}

/// What a build reports (tests and measurements; `Engine::index_build_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct IndexBuildState {
    /// The step the build is in: 0 start, 1 scan, 2 install, 3 flag, 4 validate, 5 ready.
    pub phase: u8,
    /// The scan's maintenance pin, while it scans.
    pub pin_ts: Option<Timestamp>,
    /// Failed attempts in a row.
    pub failures: u32,
    /// Bytes of the index tree above its reserved last level (an LSM table's; the level above
    /// it grows past its target while the tree builds, docs/internals/indexes-and-segments.md).
    pub upper_bytes: Option<u64>,
}

impl EngineInner {
    /// Registers the build of index `def` (created at `t0` over `table`) and spawns its task.
    pub(crate) fn register_build(&self, def: &IndexDef, table: &TableDef, t0: Timestamp) {
        let job = Arc::new(crate::BuildJobMutex::new(BuildJob::new(def, table, t0)));
        self.builds.insert_active(def.id, job);
        self.spawn_build_task(def.id);
    }

    /// The registered builds (a leaf map lock).
    pub(crate) fn build_ids(&self) -> Vec<IndexId> {
        self.builds.active_ids()
    }

    fn build_job(&self, i: IndexId) -> Option<Arc<crate::BuildJobMutex>> {
        self.builds.active_job(i)
    }

    fn end_build(&self, i: IndexId) {
        self.builds.finish_active(i);
    }

    /// Resets a detached build job and retires any temporary spill files it owned.
    pub(crate) fn retire_build_job(&self, job: Arc<crate::BuildJobMutex>) {
        let (table, files) = {
            let mut job = job.lock();
            job.phase = Phase::Start;
            (job.table, std::mem::take(&mut job.files))
        };
        if let Some(lsm) = self.storage_of(table) {
            lsm.retire_files(&files);
        }
    }

    /// Ends index `i`'s build, if any, and retires its attempt's files (used on index drop).
    pub(crate) fn end_dropped_build(&self, i: IndexId) {
        if let Some(job) = self.build_job(i) {
            self.retire_build_job(job);
            self.end_build(i);
        }
        let task = self
            .tasks
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(|t| t.remove(&crate::StorageTask::Build(i)));
        if let Some(mut task) = task {
            self.close.assert_not_held();
            task.stop();
        }
    }

    /// **Test only:** a hook run before every scan chunk of a build (a held backfill).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_build_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .hooks
            .build_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// **Test only:** a hook run in an ordered create's drained section just before its
    /// `CreateIndex` append (a flush racing the create).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_create_index_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .hooks
            .create_index_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// **Test only:** a hook run in an index drop after its section, before the index leaves
    /// the engine's maps (a coverage wait racing the drop).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_drop_index_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .hooks
            .drop_index_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// **Test only:** the state of index `i`'s build (`None`: no build runs).
    #[doc(hidden)]
    pub fn index_build_state(&self, i: IndexId) -> Option<IndexBuildState> {
        let job = self.build_job(i)?;
        let job = job.lock();
        let (phase, pin_ts) = match &job.phase {
            Phase::Start => (0, None),
            Phase::Scan { pin, .. } => (1, Some(pin.ts())),
            Phase::Merge { .. } => (1, None),
            Phase::Install { .. } => (2, None),
            Phase::Flag => (3, None),
            Phase::Validate { pin, .. } => (4, pin.as_ref().map(SnapshotPin::ts)),
            Phase::Ready => (5, None),
        };
        let upper_bytes = self
            .storage_of(job.table)
            .and_then(|lsm| lsm.index_upper_bytes(i));
        Some(IndexBuildState {
            phase,
            pin_ts,
            failures: job.failures,
            upper_bytes,
        })
    }

    /// One step of index `i`'s build (see the module documentation): `Done` once it is ready
    /// or no longer exists, `Idle` while another caller steps it or it backs off. A build
    /// entry point (`crate::close`): `Done` after the close (the build resumes at the
    /// next open).
    pub fn build_step(&self, i: IndexId) -> Step {
        let action = {
            let Ok(_gate) = self.close.enter() else {
                return Step::Done;
            };
            self.build_step_inner(i)
        };
        // Follow-up DDL/checkpoint actions that may call `TaskHandle::stop()` run strictly
        // outside `CloseState::gate` so they cannot 3-way deadlock with `Engine::close()`.
        let (step, failure) = match action {
            BuildStepAction::Done(step, failure) => (step, failure),
            BuildStepAction::DropWithFailure(e) => {
                if let Err(ddl_err) = self.drop_index_with_failure(i, Some(e))
                    && !matches!(ddl_err, Error::UnknownIndex { .. } | Error::Closed)
                {
                    self.record_build_failure(i, ddl_err);
                    self.end_build(i);
                } else if self.close.is_closed() {
                    self.end_build(i);
                }
                (Step::Done, None)
            }
            BuildStepAction::NeedsCheckpoint => match self.checkpoint_flushing() {
                Ok(()) => (Step::Progress, None),
                Err(Error::Poisoned | Error::Closed) => (Step::Done, None),
                Err(e) => (Step::Idle, Some(e)),
            },
            BuildStepAction::MarkFailed(e) => {
                if let Err(ddl_err) = self.index_failed(i, e)
                    && !matches!(ddl_err, Error::Closed)
                {
                    self.record_build_failure(i, ddl_err);
                }
                self.end_build(i);
                (Step::Done, None)
            }
        };
        // A failed attempt records its error; a step that advances clears it,
        // and an ended build forgets it (a permanent failure goes to `wait_index_ready`).
        let task = crate::TaskName::Build(i);
        match (step, failure) {
            (_, Some(e)) => self.record_failure(task, e, 0),
            (Step::Progress, None) => self.record_success(task, || true),
            (Step::Done, None) => self.forget_failure(task),
            (Step::Idle, None) => {}
        }
        step
    }

    /// [`EngineInner::build_step`] without the recording: the step, or a follow-up action that
    /// must run outside `CloseState::gate`.
    fn build_step_inner(&self, i: IndexId) -> BuildStepAction {
        let Some(job) = self.build_job(i) else {
            return BuildStepAction::Done(Step::Done, None);
        };
        let Some(mut job) = job.try_lock() else {
            return BuildStepAction::Done(Step::Idle, None);
        };
        if self.poisoned() {
            return BuildStepAction::Done(Step::Done, None);
        }
        let latest = self.catalog_snapshot();
        let version = latest.catalog.latest_catalog_version();
        if latest.catalog.index_ready(version, i).is_some() {
            drop(job);
            self.end_build(i);
            return BuildStepAction::Done(Step::Done, None);
        }
        if latest.catalog.index_dropped(version, i)
            || latest.catalog.index_failed(version, i).is_some()
        {
            let files = std::mem::take(&mut job.files);
            if let Some(lsm) = self.storage_of(job.table) {
                lsm.retire_files(&files);
            }
            drop(job);
            self.end_build(i);
            return BuildStepAction::Done(Step::Done, None);
        }
        drop(latest);
        if job.failures > 0 && self.clock().now() < job.retry_at {
            return BuildStepAction::Done(Step::Idle, None);
        }
        match self.build_advance(&mut job) {
            Ok(Advance::Ready) => {
                drop(job);
                self.end_build(i);
                BuildStepAction::Done(Step::Done, None)
            }
            Ok(Advance::Stepped) => BuildStepAction::Done(Step::Progress, None),
            Ok(Advance::Waiting) => BuildStepAction::Done(Step::Idle, None),
            Ok(Advance::Failed(e)) => {
                // docs/internals/indexes-and-segments.md: drop the index (`DropIndex`) and publish `e` into
                // `build_failures` atomically inside `publish_ddl`, outside the job's mutex,
                // the maintenance rank, and `CloseState::gate`.
                drop(job);
                BuildStepAction::DropWithFailure(e)
            }
            Ok(Advance::NeedsCheckpoint) => {
                // Outside the job's mutex, the maintenance rank, and `CloseState::gate`.
                drop(job);
                BuildStepAction::NeedsCheckpoint
            }
            Err(Error::Poisoned | Error::Closed) => BuildStepAction::Done(Step::Done, None),
            Err(e) if !retryable(&e) => {
                // docs/internals/indexes-and-segments.md: a permanent error ends the build and commits `IndexFailed` (publishing
                // `e` into `build_failures` atomically after the index tree is detached and the
                // WAL record is durable, before waking `wait_index_ready`). Concurrent
                // `drop_index` / `drop_table` races return `UnknownIndex` / `UnknownTable` and
                // exit cleanly without recording a build failure.
                let files = std::mem::take(&mut job.files);
                if let Some(lsm) = self.storage_of(job.table) {
                    lsm.retire_files(&files);
                }
                drop(job);
                if matches!(e, Error::UnknownIndex { .. } | Error::UnknownTable { .. }) {
                    self.end_build(i);
                    return BuildStepAction::Done(Step::Done, None);
                }
                BuildStepAction::MarkFailed(e)
            }
            Err(e) => {
                // Restart the whole build after the backoff (docs/internals/indexes-and-segments.md consequences).
                let files = std::mem::take(&mut job.files);
                if let Some(lsm) = self.storage_of(job.table) {
                    lsm.retire_files(&files);
                }
                job.phase = Phase::Start;
                job.failures = job.failures.saturating_add(1);
                job.retry_at =
                    crate::lsm::retry_after(self.clock().now(), self.lsm_env.backoff, job.failures);
                drop(job);
                BuildStepAction::Done(Step::Idle, Some(e))
            }
        }
    }

    /// Records the failure of index `i`'s build for `wait_index_ready` and wakes its waiters.
    pub(crate) fn record_build_failure(&self, i: IndexId, e: Error) {
        self.builds.record_failure(i, e);
        self.lsm_env.progress.bump();
    }

    /// Merges a bounded batch of temporary backfill spill runs (`batch.len() <= fanin`) into
    /// either one intermediate spill run (`split = false`) or the tree's last-level runs
    /// (`split = true`), retiring the consumed temporary files immediately once merged.
    fn merge_backfill_spills(
        &self,
        lsm: &crate::table::LsmStorage,
        job: &mut BuildJob,
        batch: &[RunRef],
        split: bool,
    ) -> Result<Vec<RunRef>> {
        let est = batch
            .iter()
            .map(|r| r.file.len)
            .fold(0u64, u64::saturating_add)
            .saturating_mul(2);
        let mem = &self.lsm_env.memory;
        let cap = est.min(mem.remaining(rizzdb_core::MemoryClass::MaintenanceRecovery) / 2);
        let _merge_guard = (cap > 0)
            .then(|| mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, cap))
            .flatten();
        let mut it = lsm.backfill_merge(job.index, batch)?;
        let runs = lsm.backfill_write(
            job.index,
            job.t0,
            &mut *it,
            split,
            &self.checkpoint.manifest,
            &mut job.files,
        )?;
        drop(it);
        drop(_merge_guard);
        // The temporary runs are retired here once (the merge's handles have no retire hook).
        let temporary: Vec<FileId> = batch.iter().map(|r| r.file.id).collect();
        job.files.retain(|f| !temporary.contains(f));
        lsm.retire_files(&temporary);
        Ok(runs)
    }

    /// Advances `job` by one step.
    fn build_advance(&self, job: &mut BuildJob) -> Result<Advance> {
        let storage = self.storage_of(job.table);
        // A backfilled tree (or a storage whose indexes are complete when added) goes on at
        // the flag (unique) or `IndexReady`.
        let mut backfilled = {
            let store = self.catalog_snapshot();
            store
                .tables
                .get(&job.table)
                .ok_or(Error::UnknownTable { table: job.table })?
                .sink
                .index_is_backfilled(job.index)
        };
        if !backfilled && storage.is_none() && matches!(job.phase, Phase::Start) {
            let sink = {
                let store = self.catalog_snapshot();
                store
                    .tables
                    .get(&job.table)
                    .ok_or(Error::UnknownTable { table: job.table })?
                    .sink
                    .clone()
            };
            sink.backfill_index(job.index)?;
            backfilled = true;
        }
        if backfilled && matches!(job.phase, Phase::Start) {
            job.phase = if job.unique {
                Phase::Flag
            } else {
                Phase::Ready
            };
        }
        match std::mem::replace(&mut job.phase, Phase::Start) {
            Phase::Start => {
                let pin = SnapshotRegistry::pin_current(
                    &self.snapshots.registry,
                    &self.commit.visible_ts,
                    PinKind::Maintenance(MaintenancePurpose::Build),
                    self.clock(),
                );
                debug_assert!(pin.ts() >= job.t0, "a backfill snapshot at or above T0");
                job.phase = Phase::Scan {
                    pin,
                    scan: None,
                    buffer: BackfillArena::default(),
                    charge: BackfillCharge::new(self.lsm_env.counters.clone()),
                    spills: Vec::new(),
                };
                Ok(Advance::Stepped)
            }
            Phase::Scan {
                pin,
                scan,
                mut buffer,
                mut charge,
                mut spills,
            } => {
                let lsm = storage.ok_or_else(|| Error::Unsupported {
                    message: "a backfill of a storage without index trees".to_owned(),
                })?;
                #[cfg(feature = "testing")]
                {
                    let hook = self
                        .hooks
                        .build_hook
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                let reader = self
                    .catalog_snapshot()
                    .tables
                    .get(&job.table)
                    .ok_or(Error::UnknownTable { table: job.table })?
                    .reader
                    .clone();
                // Only the index's referenced columns are read, and the read goes on where the step
                // before left it.
                let ref_cols = job.ix.referenced_columns();
                let mut scan = match scan {
                    Some(scan) => scan,
                    None => reader.scan_columns_owned(pin.ts(), &job.def, ref_cols)?,
                };
                let chunk = scan.next_chunk(self.work_batch())?;
                let done = !chunk.more;
                let batch = chunk
                    .fetched
                    .into_batch()
                    .expect("a read of columns gives a batch");
                let ix_cols = job.ix.cols();
                let is_plain_full = !job.ix.is_partial() && !job.ix.has_expressions();
                let all_int64 = is_plain_full
                    && job.ix.plain_full_columns() == Some(ref_cols)
                    && ix_cols.len() == batch.columns.len()
                    && ix_cols.iter().zip(&batch.columns).all(|(ic, col)| {
                        ic.data_type == rizzdb_core::DataType::Int64
                            && matches!(col.data(), rizzdb_core::ColumnVec::Int64(_))
                    });
                let chunk_bytes = if all_int64 && !batch.row_ids.is_empty() {
                    let slices: Vec<(&[i64], &[bool])> = batch
                        .columns
                        .iter()
                        .map(|c| match c.data() {
                            rizzdb_core::ColumnVec::Int64(v) => (v.as_slice(), c.validity()),
                            _ => unreachable!("checked above"),
                        })
                        .collect();
                    let encoded = rizzdb_core::Key::encode_int64_index_batch(
                        ix_cols,
                        &slices,
                        &batch.row_ids,
                        &mut buffer.bytes,
                        &mut buffer.entries,
                    )?;
                    encoded.saturating_add(batch.row_ids.len().saturating_mul(ENTRY_OVERHEAD))
                } else if is_plain_full {
                    let plain_cols = job.ix.plain_full_columns().expect("plain full");
                    let pos_map: Vec<usize> = plain_cols
                        .iter()
                        .map(|c| {
                            ref_cols
                                .iter()
                                .position(|r| r == c)
                                .expect("referenced_columns contains every key column")
                        })
                        .collect();
                    let mut tuple = Vec::with_capacity(plain_cols.len());
                    let mut acc_bytes = 0usize;
                    for (j, id) in batch.row_ids.iter().enumerate() {
                        tuple.clear();
                        tuple.extend(pos_map.iter().map(|&p| batch.columns[p].get(j)));
                        let off =
                            u32::try_from(buffer.bytes.len()).map_err(|_| Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: "backfill key arena exceeds 4 GiB".to_owned(),
                            })?;
                        rizzdb_core::Key::encode_index_into(
                            ix_cols,
                            &tuple,
                            *id,
                            &mut buffer.bytes,
                        )?;
                        let len = buffer.bytes.len() - off as usize;
                        rizzdb_core::check_encoded_key_len(len)?;
                        acc_bytes = acc_bytes.saturating_add(len + ENTRY_OVERHEAD);
                        buffer.entries.push((off, len as u32, id.sequence));
                    }
                    acc_bytes
                } else {
                    let mut row_buf = vec![rizzdb_core::Value::Null; job.def.columns.len()];
                    let mut acc_bytes = 0usize;
                    for (j, id) in batch.row_ids.iter().enumerate() {
                        for (pos, &col_id) in ref_cols.iter().enumerate() {
                            row_buf[col_id.index()] = batch.columns[pos].get(j);
                        }
                        let Some(tuple) = job.ix.eval_slice(&row_buf)? else {
                            continue;
                        };
                        let off =
                            u32::try_from(buffer.bytes.len()).map_err(|_| Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: "backfill key arena exceeds 4 GiB".to_owned(),
                            })?;
                        rizzdb_core::Key::encode_index_into(
                            ix_cols,
                            &tuple,
                            *id,
                            &mut buffer.bytes,
                        )?;
                        let len = buffer.bytes.len() - off as usize;
                        rizzdb_core::check_encoded_key_len(len)?;
                        acc_bytes = acc_bytes.saturating_add(len + ENTRY_OVERHEAD);
                        buffer.entries.push((off, len as u32, id.sequence));
                    }
                    acc_bytes
                };
                charge.add(chunk_bytes);
                let limit = lsm.config().backfill_buffer_bytes.max(1);
                let fanin = lsm
                    .config()
                    .max_open_runs
                    .clamp(2, MAX_BACKFILL_SPILL_FANIN);
                if charge.bytes() >= limit || (done && !spills.is_empty() && !buffer.is_empty()) {
                    buffer.sort_unstable();
                    let runs = lsm.backfill_write_arena(
                        job.index,
                        job.t0,
                        &buffer.bytes,
                        &buffer.entries,
                        false,
                        &self.checkpoint.manifest,
                        &mut job.files,
                    )?;
                    buffer.clear_and_shrink();
                    spills.extend(runs.into_iter().map(|r| (0u8, r)));
                    charge.clear();
                    // Keep the number of live spill runs logarithmically bounded via tiered
                    // compaction: whenever a tier holds `fanin` runs, merge them into one run
                    // of `tier + 1` and immediately retire the consumed temporary files.
                    let mut tier = 0u8;
                    loop {
                        let count = spills.iter().filter(|(t, _)| *t == tier).count();
                        if count < fanin {
                            break;
                        }
                        let mut batch_runs = Vec::with_capacity(fanin);
                        let mut rest = Vec::with_capacity(spills.len() - fanin);
                        for (t, r) in spills.drain(..) {
                            if t == tier && batch_runs.len() < fanin {
                                batch_runs.push(r);
                            } else {
                                rest.push((t, r));
                            }
                        }
                        spills = rest;
                        let merged = self.merge_backfill_spills(&lsm, job, &batch_runs, false)?;
                        let next_tier = tier.saturating_add(1);
                        spills.extend(merged.into_iter().map(|r| (next_tier, r)));
                        tier = next_tier;
                    }
                }
                if !done {
                    job.phase = Phase::Scan {
                        pin,
                        scan: Some(scan),
                        buffer,
                        charge,
                        spills,
                    };
                    return Ok(Advance::Stepped);
                }
                let scan_ts = pin.ts();
                drop(pin);
                // Step 3: the last level's runs, from the spills or the one buffer.
                if spills.is_empty() {
                    buffer.sort_unstable();
                    let runs = lsm.backfill_write_arena(
                        job.index,
                        job.t0,
                        &buffer.bytes,
                        &buffer.entries,
                        true,
                        &self.checkpoint.manifest,
                        &mut job.files,
                    )?;
                    buffer.clear_and_shrink();
                    charge.clear();
                    job.phase = Phase::Install { runs, scan_ts };
                } else {
                    charge.clear();
                    // Order smallest tiers first so multi-pass merging compacts smaller runs
                    // together before touching higher tiers.
                    spills.sort_by_key(|(tier, _)| *tier);
                    let ordered: Vec<RunRef> = spills.into_iter().map(|(_, r)| r).collect();
                    if ordered.len() <= fanin {
                        let runs = self.merge_backfill_spills(&lsm, job, &ordered, true)?;
                        job.phase = Phase::Install { runs, scan_ts };
                    } else {
                        job.phase = Phase::Merge {
                            spills: ordered,
                            scan_ts,
                        };
                    }
                }
                Ok(Advance::Stepped)
            }
            Phase::Merge {
                mut spills,
                scan_ts,
            } => {
                let lsm = storage.ok_or_else(|| Error::Unsupported {
                    message: "a backfill of a storage without index trees".to_owned(),
                })?;
                let fanin = lsm
                    .config()
                    .max_open_runs
                    .clamp(2, MAX_BACKFILL_SPILL_FANIN);
                if spills.len() <= fanin {
                    let runs = self.merge_backfill_spills(&lsm, job, &spills, true)?;
                    job.phase = Phase::Install { runs, scan_ts };
                } else {
                    let batch: Vec<RunRef> = spills.drain(..fanin).collect();
                    let merged = self.merge_backfill_spills(&lsm, job, &batch, false)?;
                    spills.extend(merged);
                    job.phase = Phase::Merge { spills, scan_ts };
                }
                Ok(Advance::Stepped)
            }
            Phase::Install { runs, scan_ts } => {
                let lsm = storage.ok_or_else(|| Error::Unsupported {
                    message: "a backfill of a storage without index trees".to_owned(),
                })?;
                // ADR-0023 decision 3: the backfill runs reflect committed rows visible at
                // `scan_ts`, which may exceed `durable_ts` under `Durability::Async`. Sync the
                // WAL through `scan_ts` before `MANIFEST` persists `Backfilled` so a crash
                // cannot leave phantom entries in the index tree.
                self.lsm_env.make_durable(scan_ts)?;
                let installed =
                    match lsm.install_backfill(job.index, job.t0, &runs, &self.checkpoint.manifest)
                    {
                        Ok(installed) => installed,
                        Err(e) => {
                            // `install_backfill` retired the runs (review of 6b/7a, 5).
                            job.files.clear();
                            return Err(e);
                        }
                    };
                if installed {
                    // The runs are the manifest's now.
                    job.files.clear();
                    job.failures = 0;
                    self.reconcile_memory_budget();
                    job.phase = if job.unique {
                        Phase::Flag
                    } else {
                        Phase::Ready
                    };
                    Ok(Advance::Stepped)
                } else {
                    // No entry yet, or `replay_from` below `T0`: a flushing checkpoint names
                    // the table's memtables, then the install is retried.
                    job.phase = Phase::Install { runs, scan_ts };
                    Ok(Advance::NeedsCheckpoint)
                }
            }
            Phase::Flag => {
                // docs/internals/indexes-and-segments.md: an O(1) hold of the commit section sets the flag and
                // notes `F`, the last assigned commit timestamp. Every commit validated after
                // it sees the flag; every one up to `F` is in a snapshot at `F`.
                let section = self.ddl_section()?;
                // Review of 8, 7b, 9 (L2): a drop is a section too; one before this hold ends
                // the build here.
                if section
                    .catalog
                    .catalog
                    .index_dropped(section.catalog.catalog.latest_catalog_version(), job.index)
                {
                    return Err(Error::UnknownIndex { index: job.index });
                }
                let f = Timestamp::new(self.commit.assigned_ts.load(Ordering::Acquire));
                section
                    .catalog
                    .tables
                    .get(&job.table)
                    .ok_or(Error::UnknownTable { table: job.table })?
                    .sink
                    .set_index_complete_at(job.index, f);
                drop(section);
                job.phase = Phase::Validate {
                    f,
                    pin: None,
                    after: None,
                    prev: None,
                };
                Ok(Advance::Stepped)
            }
            Phase::Validate {
                f,
                pin,
                after,
                mut prev,
            } => {
                let pin = match pin {
                    Some(pin) => pin,
                    None if self.visible_ts() < f => {
                        job.phase = Phase::Validate {
                            f,
                            pin: None,
                            after,
                            prev,
                        };
                        return Ok(Advance::Waiting);
                    }
                    None => SnapshotRegistry::pin_current(
                        &self.snapshots.registry,
                        &self.commit.visible_ts,
                        PinKind::Maintenance(MaintenancePurpose::Build),
                        self.clock(),
                    ),
                };
                let reader = self
                    .catalog_snapshot()
                    .tables
                    .get(&job.table)
                    .ok_or(Error::UnknownTable { table: job.table })?
                    .reader
                    .clone();
                let chunk = reader.index_entries(
                    pin.ts(),
                    job.index,
                    &rizzdb_core::KeyRange::all(),
                    after.as_ref(),
                    crate::table::ScanDir::Forward,
                    self.work_batch(),
                )?;
                for (key, _) in &chunk.entries {
                    let (tuple, _) = job.ix.decode_checked(job.index, key)?;
                    let prefix = key
                        .index_sort_prefix(job.ix.cols())
                        .expect("decoded index entry has valid sort prefix");
                    if prev.as_deref() == Some(prefix) {
                        job.phase = Phase::Start;
                        return Ok(Advance::Failed(Error::UniqueViolation {
                            table: job.table,
                            index: job.index,
                        }));
                    }
                    let null = tuple.iter().any(|v| matches!(v, rizzdb_core::Value::Null));
                    prev = (!null).then(|| prefix.into());
                }
                job.phase = if chunk.more {
                    Phase::Validate {
                        f,
                        pin: Some(pin),
                        after: chunk.last,
                        prev,
                    }
                } else {
                    Phase::Ready
                };
                Ok(Advance::Stepped)
            }
            Phase::Ready => {
                self.index_ready(job.index)?;
                Ok(Advance::Ready)
            }
        }
    }

    /// When index `i`'s failed build attempt may be retried, if it backs off (`None` while
    /// another caller steps the job).
    pub(crate) fn build_retry_at(&self, i: IndexId) -> Option<crate::clock::MonoTime> {
        let job = self.build_job(i)?;
        let job = job.try_lock()?;
        (job.failures > 0).then_some(job.retry_at)
    }

    /// Spawns index `i`'s build task if there is an executor and the engine is not being
    /// dropped.
    pub(crate) fn spawn_build_task(&self, i: IndexId) {
        let Some(executor) = &self.tasks.executor else {
            return;
        };
        let weak = self.tasks.weak.clone();
        let tasks = self.tasks.storage_tasks.clone();
        let key = crate::StorageTask::Build(i);
        crate::spawn_into(&self.tasks.storage_tasks, key, false, || {
            executor.spawn(
                crate::TaskName::Build(i),
                Box::new(move || {
                    let step = weak.upgrade().map_or(Step::Done, |e| {
                        e.guarded_step(crate::TaskName::Build(i), |seen| {
                            let step = e.build_step(i);
                            // A backfill install is new work for the table's
                            // storage task; a failed attempt retries at its backoff's end.
                            e.wake_storage_news();
                            if step == Step::Idle {
                                e.wake_task_at(key, e.build_retry_at(i));
                            }
                            e.note_step(crate::TaskName::Build(i), step, false, seen);
                            step
                        })
                    });
                    // A finished build's handle leaves the engine's map, with the
                    // engine released first (a close that no longer finds the handle does not
                    // wait for this step, which then holds no engine reference).
                    if step == Step::Done {
                        let handle = lock_map(&tasks).as_mut().and_then(|m| m.remove(&key));
                        drop(handle);
                    }
                    step
                }),
            )
        });
        // A build that ended before its handle was inserted (its last step's removal found
        // nothing): the handle leaves here, stopped, so its last step has returned.
        if self.build_job(i).is_none() {
            let handle = lock_map(&self.tasks.storage_tasks)
                .as_mut()
                .and_then(|m| m.remove(&key));
            if let Some(mut handle) = handle {
                handle.stop();
            }
        }
    }

    /// Recovery (docs/internals/indexes-and-segments.md): at open, every ready ordered index is marked
    /// complete in its storage, and every one neither ready nor dropped gets its build (a
    /// `Backfilled` one goes straight to `IndexReady`).
    pub(crate) fn start_index_builds(&self) {
        let store = self.catalog_snapshot();
        let catalog = &store.catalog;
        let version = catalog.latest_catalog_version();
        let mut seen = rizzdb_core::FxSet::default();
        for entry in &catalog.indexes {
            let def = &entry.def;
            if !seen.insert(def.id) {
                continue;
            }
            if !def.is_ordered()
                || catalog.index_dropped(version, def.id)
                || catalog.index_failed(version, def.id).is_some()
            {
                continue;
            }
            let Some(table_handle) = store.tables.get(&def.table) else {
                continue;
            };
            let sink = &table_handle.sink;
            if catalog.index_ready(version, def.id).is_some() {
                sink.index_backfilled(def.id);
                sink.set_index_complete(def.id);
                continue;
            }
            let Ok(table) = catalog.table_def(entry.version, def.table) else {
                continue;
            };
            let table = table.clone();
            self.register_build(def, &table, entry.commit_ts);
        }
    }

    /// Waits until ordered index `i` is ready and returns its `T1` (docs/internals/indexes-and-segments.md).
    /// Without an executor it runs the build itself.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also once dropped), `Unsupported` for a bitmap index, `Poisoned`, the
    /// build's failure (`UniqueViolation`, `IndexBuildFailed`, or the in-session build error),
    /// `NotCovered` when `timeout` passes first, or `Closed` once the engine is closed (no task
    /// finishes the build any more; the close wakes this wait).
    pub fn wait_index_ready(&self, i: IndexId, timeout: std::time::Duration) -> Result<Timestamp> {
        let deadline = self.clock().now().saturating_add(timeout);
        loop {
            // Sample progress generation BEFORE reading `catalog_snapshot` / `visible_ts` so a
            // concurrent `index_ready` (`swap_for_ddl` -> `visible_ts.store(Release)` ->
            // `progress.bump()`) can never race with our wait.
            let seen = self.lsm_env.progress.generation();
            let mut awaiting_visible_ts = false;
            if let Some((e, wait_ts)) = self.builds.failure(i) {
                if wait_ts.is_none_or(|t| self.visible_ts() >= t) {
                    return Err(e);
                }
                awaiting_visible_ts = true;
            }
            let store = self.catalog_snapshot();
            let version = store.catalog.latest_catalog_version();
            let def = match store.catalog.index_def(version, i) {
                Ok(def) => def,
                Err(err @ Error::UnknownIndex { .. }) => {
                    // Re-check `IndexBuilds` after `catalog_snapshot()` (since `apply_ddl_drops`
                    // runs strictly before `swap_for_ddl`, any auto-drop failure is guaranteed
                    // visible here).
                    if let Some((e, wait_ts)) = self.builds.failure(i) {
                        if wait_ts.is_none_or(|t| self.visible_ts() >= t) {
                            return Err(e);
                        }
                        drop(store);
                        let slice = self
                            .clock()
                            .before_wait(std::time::Duration::from_millis(10));
                        if !slice.is_zero() {
                            self.lsm_env.progress.wait_unchanged(seen, slice);
                        }
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
            if !def.is_ordered() {
                return Err(Error::Unsupported {
                    message: format!("index {:?} is not an ordered index", def.name),
                });
            }
            if let Some(t1) = store.catalog.index_ready(version, i) {
                if self.visible_ts() >= t1 {
                    return Ok(t1);
                }
                awaiting_visible_ts = true;
            }
            if let Some((e, wait_ts)) = self.builds.failure(i) {
                if wait_ts.is_none_or(|t| self.visible_ts() >= t) {
                    return Err(e);
                }
                awaiting_visible_ts = true;
            } else if store.catalog.index_dropped(version, i) {
                return Err(Error::UnknownIndex { index: i });
            }
            if let Some((_, reason)) = store.catalog.index_failed(version, i) {
                return Err(Error::IndexBuildFailed {
                    index: i,
                    reason: reason.to_owned(),
                });
            }
            if self.poisoned() {
                return Err(Error::Poisoned);
            }
            self.close.check()?;
            let table = def.table;
            drop(store);
            if self.clock().now() >= deadline {
                return Err(Error::not_covered(table, self.visible_ts(), None));
            }
            // Sleep on the progress generation (bumped by builds, drops and `IndexReady` after
            // `visible_ts` advances) instead of spinning. When backed by a real concurrent worker
            // pool (not a deterministic single-threaded test executor), also help step this build
            // on the waiting thread so multi-index builds saturate caller + worker cores.
            let can_help = !awaiting_visible_ts
                && (!self.tasks.background.load(Ordering::Acquire)
                    || self
                        .tasks
                        .executor
                        .as_deref()
                        .is_some_and(|e| e.concurrent_workers() > 0));
            let step = if can_help {
                let s = self.build_step(i);
                if s != Step::Idle {
                    self.wake_storage_news();
                }
                if s == Step::Done {
                    let handle = lock_map(&self.tasks.storage_tasks)
                        .as_mut()
                        .and_then(|m| m.remove(&crate::StorageTask::Build(i)));
                    if let Some(mut handle) = handle {
                        handle.stop();
                    }
                }
                s
            } else {
                Step::Idle
            };
            if step == Step::Idle {
                let slice = self
                    .clock()
                    .before_wait(std::time::Duration::from_millis(10));
                if !slice.is_zero() {
                    self.lsm_env.progress.wait_unchanged(seen, slice);
                }
            }
        }
    }
}

/// Whether a build step's error is transient (the build restarts after the backoff); any
/// other error ends the build (review of 6b/7a, 4).
fn retryable(e: &Error) -> bool {
    matches!(
        e,
        Error::Io(_) | Error::SnapshotTooOld { .. } | Error::WriteStalled(_)
    )
}

/// Loom model of the completion flag (docs/internals/indexes-and-segments.md; spec "Concurrency": a probe that
/// loads the flag before or after the section's store). A writer loads the flag, probes, then
/// validates and takes a commit timestamp in the section; the builder sets the flag and notes
/// `F` (the last assigned timestamp) in one hold of the section. Every commit above `F` ran its
/// probe with the flag set, or was refused. The must-fail twin notes `F` in one hold and sets
/// the flag outside it, so a commit validated in between commits above `F` unchecked.
#[cfg(all(test, loom))]
mod loom_flag {
    use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, check_builder, lock};

    fn model(flag_in_section: bool) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        check_builder(
            "completion_flag_covers_every_commit_above_f",
            builder,
            4,
            move || {
                let section = Arc::new(Mutex::new(0u64));
                let flag = Arc::new(AtomicBool::new(false));
                let f = Arc::new(AtomicU64::new(u64::MAX));
                let (ws, wf) = (section.clone(), flag.clone());
                let writer = loom::thread::spawn(move || {
                    let probed = wf.load(Ordering::Acquire);
                    let mut ts = lock(&ws);
                    if wf.load(Ordering::Acquire) && !probed {
                        return None; // SchemaChanged
                    }
                    *ts += 1;
                    Some((*ts, probed))
                });
                let (bs, bf, bff) = (section.clone(), flag.clone(), f.clone());
                let build = loom::thread::spawn(move || {
                    if flag_in_section {
                        let ts = lock(&bs);
                        bf.store(true, Ordering::Release);
                        bff.store(*ts, Ordering::Release);
                    } else {
                        let noted = *lock(&bs);
                        bff.store(noted, Ordering::Release);
                        bf.store(true, Ordering::Release);
                    }
                });
                let committed = writer.join().unwrap();
                build.join().unwrap();
                let f = f.load(Ordering::Acquire);
                if let Some((ts, probed)) = committed {
                    assert!(
                        ts <= f || probed,
                        "a commit above F ({ts} > {f}) probed without the flag"
                    );
                }
            },
        );
    }

    #[test]
    fn loom_completion_flag_covers_every_commit_above_f() {
        model(true);
    }

    /// Must-fail check: the flag set outside the section that notes `F`.
    #[test]
    #[should_panic(expected = "probed without the flag")]
    fn loom_completion_flag_covers_every_commit_above_f_must_fail() {
        model(false);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum BuildLifecycle {
        Building,
        Ready,
        Failed,
        Dropped,
    }

    /// Multi-step online index build (`Flag` -> `Validate` -> `IndexReady` / `IndexFailed`) racing
    /// a concurrent writer and a concurrent `drop_index` (`docs/internals/indexes-and-segments.md`):
    /// - If `IndexReady` wins, `flag` stays set and every commit above `F` probed with `flag` set.
    /// - If `IndexFailed` or `DropIndex` wins, `flag` is cleared in the commit section and never
    ///   stranded `true`, nor can a dropped index transition to `Ready` or `Failed`.
    #[test]
    fn loom_index_build_completion_and_failure_race_writer_and_drop() {
        for validation_ok in [true, false] {
            let mut builder = loom::model::Builder::new();
            builder.preemption_bound = Some(2);
            check_builder(
                if validation_ok {
                    "index_build_ready_races_writer_and_drop"
                } else {
                    "index_build_failed_races_writer_and_drop"
                },
                builder,
                6,
                move || {
                    let section = Arc::new(Mutex::new((0u64, BuildLifecycle::Building)));
                    let flag = Arc::new(AtomicBool::new(false));
                    let f_ts = Arc::new(AtomicU64::new(u64::MAX));

                    // Builder thread: step 1 sets flag & notes F under section (unless dropped);
                    // step 2 validates outside section, then records Ready or Failed under section.
                    let (bs, bf, bff) = (section.clone(), flag.clone(), f_ts.clone());
                    let build = loom::thread::spawn(move || {
                        {
                            let s = lock(&bs);
                            if s.1 != BuildLifecycle::Building {
                                return;
                            }
                            bf.store(true, Ordering::Release);
                            bff.store(s.0, Ordering::Release);
                        }
                        loom::thread::yield_now();
                        let mut s = lock(&bs);
                        if s.1 != BuildLifecycle::Building {
                            return;
                        }
                        if validation_ok {
                            s.0 += 1; // IndexReady catalog record
                            s.1 = BuildLifecycle::Ready;
                        } else {
                            bf.store(false, Ordering::Release);
                            s.0 += 1; // IndexFailed catalog record
                            s.1 = BuildLifecycle::Failed;
                        }
                    });

                    // Concurrent writer thread: probes outside section, commits under section.
                    let (ws, wf) = (section.clone(), flag.clone());
                    let writer = loom::thread::spawn(move || {
                        let probed = wf.load(Ordering::Acquire);
                        let mut s = lock(&ws);
                        if matches!(s.1, BuildLifecycle::Building | BuildLifecycle::Ready)
                            && wf.load(Ordering::Acquire)
                            && !probed
                        {
                            return None; // SchemaChanged retry
                        }
                        s.0 += 1;
                        Some((s.0, probed))
                    });

                    // Concurrent `drop_index` thread: cancels/drops under section.
                    let (ds, df) = (section.clone(), flag.clone());
                    let dropper = loom::thread::spawn(move || {
                        let mut s = lock(&ds);
                        if s.1 != BuildLifecycle::Failed {
                            df.store(false, Ordering::Release);
                            s.0 += 1;
                            s.1 = BuildLifecycle::Dropped;
                        }
                    });

                    build.join().unwrap();
                    let committed = writer.join().unwrap();
                    dropper.join().unwrap();

                    let final_state = lock(&section).1;
                    let final_flag = flag.load(Ordering::Acquire);
                    match final_state {
                        BuildLifecycle::Dropped | BuildLifecycle::Failed => {
                            assert!(!final_flag, "dead/dropped index left completion flag set");
                        }
                        BuildLifecycle::Ready => {
                            assert!(final_flag);
                            let f = f_ts.load(Ordering::Acquire);
                            if let Some((cts, probed)) = committed {
                                assert!(cts <= f || probed);
                            }
                        }
                        BuildLifecycle::Building => unreachable!("builder and dropper both ran"),
                    }
                },
            );
        }
    }
}

/// Locks a task map (a leaf), ignoring poisoning.
fn lock_map<T>(map: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
