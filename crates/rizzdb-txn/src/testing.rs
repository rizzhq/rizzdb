//! Test and bench support. Not used by the engine itself.

pub mod fuzz;
pub mod index_oracle;
pub use fuzz::*;
pub use index_oracle::*;

use std::collections::BTreeMap;

use rizzdb_core::{Error, Result, Row, RowId, TableId, Timestamp};
use rizzdb_log::manifest::{LsmEntry, ManifestV2, TableComponent};
use rizzdb_log::{DurableState, MutationOp, Record, Vfs};

use crate::registry::MaintenancePurpose;
use crate::{EngineInner, EngineSource};
use rizzdb_sync::stream::Subscription;

/// The shadow validator (ADR-0017 amendment 8): a full [`DurableState`] fed from a
/// commit-stream subscription, which checks every committed record with
/// [`DurableState::validate_and_apply`], row-level rules included. The engine's durable layer
/// checks only the meta rules before the WAL append; this catches an engine bug that would make
/// the next recovery fail, at the commit that introduces it.
///
/// The subscription has unbounded capacity (it never disconnects). Harnesses call
/// [`ShadowValidator::drain`] periodically; dropping the validator drains it once more.
pub struct ShadowValidator {
    state: DurableState,
    subscription: std::sync::Arc<Subscription>,
    blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    records: u64,
    history: Option<History>,
}

impl std::fmt::Debug for ShadowValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowValidator")
            .field("state", &self.state)
            .field("subscription", &self.subscription)
            .field("records", &self.records)
            .field("history", &self.history)
            .finish_non_exhaustive()
    }
}

/// Per-row version chains kept by a validator (for install content checks via
/// [`ShadowValidator::state_at`]).
#[derive(Debug)]
struct History {
    /// The state's `visible_ts` at attach: `state_at` answers at or above it.
    since: Timestamp,
    /// `(table, row) → [(commit_ts, image or delete)]`, ascending.
    chains: BTreeMap<(TableId, RowId), Chain>,
}

/// One row's versions: `(commit_ts, image or delete)`, ascending.
type Chain = Vec<(Timestamp, Option<Row>)>;

/// What a manifest holds ([`manifest_contents`]): the manifest, its catalog and counters, and
/// every table's replay point with its rows there.
pub type ManifestContents = (
    ManifestV2,
    DurableState,
    BTreeMap<TableId, (Timestamp, TableRows)>,
);

/// Rows of one table: `RowId → (commit_ts, row)` (as in `TableState::rows`).
pub type TableRows = BTreeMap<RowId, (Timestamp, Row)>;

impl ShadowValidator {
    /// Attaches to `engine` at its current state (after `create`, or after recovery: the
    /// authorities then hold exactly the recovered state). Takes the commit section briefly
    /// for the header and the subscription, then reads the rows from a maintenance pin.
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned.
    pub fn attach(engine: &EngineInner) -> Result<Self> {
        let (header, pin, subscription) = engine.capture_header(MaintenancePurpose::Build, true)?;
        let subscription = subscription.expect("subscribed");
        let mut source = EngineSource {
            engine,
            ts: pin.ts(),
            hook: None,
        };
        let state = DurableState::from_source(&header, &mut source)?;
        drop(pin);
        Ok(Self {
            state,
            subscription,
            blob_reader: engine.blob_reader.clone(),
            records: 0,
            history: None,
        })
    }

    /// [`ShadowValidator::attach`], keeping every row's version chain from the attach point on
    /// (for [`ShadowValidator::state_at`]).
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned.
    pub fn attach_with_history(engine: &EngineInner) -> Result<Self> {
        let mut v = Self::attach(engine)?;
        let mut chains = BTreeMap::new();
        for (t, table) in &v.state.tables {
            for (id, (ts, row)) in &table.rows {
                chains.insert((*t, *id), vec![(*ts, Some(row.clone()))]);
            }
        }
        v.history = Some(History {
            since: v.state.visible_ts,
            chains,
        });
        Ok(v)
    }

    /// Every table's rows at `ts` (`visible_ts` of the attach ≤ `ts` ≤ the last drained
    /// record); `None` if the validator keeps no history or `ts` is below its start.
    pub fn state_at(&self, ts: Timestamp) -> Option<BTreeMap<TableId, TableRows>> {
        let h = self.history.as_ref()?;
        if ts < h.since || ts > self.state.visible_ts {
            return None;
        }
        let mut out: BTreeMap<TableId, TableRows> = self
            .state
            .tables
            .keys()
            .map(|t| (*t, TableRows::new()))
            .collect();
        for ((t, id), chain) in &h.chains {
            let n = chain.partition_point(|(v, _)| *v <= ts);
            if let Some((v, Some(row))) = n.checked_sub(1).map(|i| &chain[i]) {
                out.entry(*t).or_default().insert(*id, (*v, row.clone()));
            }
        }
        Some(out)
    }

    /// Whether row `id` of `table` has a committed version (a put or a delete) at `ts` with
    /// `after < ts ≤ upto`: `Some(true)` if one is recorded; `Some(false)` if none is and the
    /// history covers `(after, upto]` (`after` at or above its start, `upto` at most the last
    /// drained record); `None` without a history or outside it (used to verify rows of an
    /// index file's D set).
    pub fn mutated_in(
        &self,
        table: TableId,
        id: RowId,
        after: Timestamp,
        upto: Timestamp,
    ) -> Option<bool> {
        let h = self.history.as_ref()?;
        let found = h
            .chains
            .get(&(table, id))
            .is_some_and(|chain| chain.iter().any(|(v, _)| after < *v && *v <= upto));
        if found {
            Some(true)
        } else if after < h.since || upto > self.state.visible_ts {
            None
        } else {
            Some(false)
        }
    }

    /// Forgets versions no `state_at(≥ ts)` needs (memory of long runs).
    pub fn prune_history(&mut self, ts: Timestamp) {
        let Some(h) = self.history.as_mut() else {
            return;
        };
        if ts <= h.since {
            return;
        }
        h.chains.retain(|_, chain| {
            let n = chain.partition_point(|(v, _)| *v <= ts);
            if n > 1 {
                chain.drain(..n - 1);
            }
            !(chain.len() == 1 && chain[0].1.is_none() && chain[0].0 <= ts)
        });
        h.since = ts;
    }

    fn record_history(&mut self, published: &crate::Published) {
        let (Some(h), Record::Commit(c)) = (self.history.as_mut(), &published.record) else {
            return;
        };
        for (i, m) in c.mutations.iter().enumerate() {
            // A patch's version is its published after-image.
            let image = match &m.op {
                MutationOp::Put(row) => Some(row.clone()),
                MutationOp::Patch { .. } => published.images[i].clone(),
                MutationOp::Delete => None,
            };
            h.chains
                .entry((m.table, m.row_id))
                .or_default()
                .push((c.commit_ts, image));
        }
    }

    /// Validates and applies every record published since the last call; returns how many.
    ///
    /// # Panics
    ///
    /// On the first record that violates a rule, naming the record and the rule.
    pub fn drain(&mut self) -> usize {
        assert!(
            !self.subscription.disconnected(),
            "shadow validator: subscription disconnected"
        );
        let mut n = 0;
        loop {
            let batch = self.subscription.take(1_024);
            if batch.is_empty() {
                return n;
            }
            for published in batch {
                let has_blobs = match &published.record {
                    Record::Commit(c) => c
                        .mutations
                        .iter()
                        .any(|m| matches!(&m.op, MutationOp::Put(r) if r.has_blobs())),
                    Record::Catalog(_) => false,
                } || published
                    .images
                    .iter()
                    .any(|img| img.as_ref().is_some_and(Row::has_blobs));
                let owned;
                let resolved: &crate::Published = if has_blobs {
                    let reader = self.blob_reader.as_ref();
                    let mut p = crate::Published {
                        record: published.record.clone(),
                        images: published.images.clone(),
                    };
                    if let Record::Commit(c) = &mut p.record {
                        for m in &mut c.mutations {
                            if let MutationOp::Put(row) = &mut m.op
                                && row.has_blobs()
                            {
                                *row = row
                                    .resolve_all(reader)
                                    .expect("shadow validator: resolve blob in Put");
                            }
                        }
                    }
                    for img in &mut p.images {
                        if let Some(row) = img
                            && row.has_blobs()
                        {
                            *row = row
                                .resolve_all(reader)
                                .expect("shadow validator: resolve blob in image");
                        }
                    }
                    owned = p;
                    &owned
                } else {
                    &published
                };
                if let Err(reason) = self.state.validate_and_apply(&resolved.record) {
                    panic!(
                        "shadow validator: {} violates a record rule: {reason}",
                        resolved.record.describe()
                    );
                }
                self.record_history(resolved);
                n += 1;
                self.records += 1;
            }
        }
    }

    /// The validated state (at the last drained record).
    pub fn state(&self) -> &DurableState {
        &self.state
    }

    /// Records validated so far.
    pub fn records(&self) -> u64 {
        self.records
    }
}

impl Drop for ShadowValidator {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.drain();
        }
        self.subscription.cancel();
    }
}

/// **Test only:** individual read operation classes that [`ReadFaults`] can fault in isolation
/// (`ReadFaults::fail_op`, `ReadFaults::fail_op_times`).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReadOp {
    /// `TableReader::get`.
    Get,
    /// `TableReader::{index_get, index_get_projected}`.
    IndexGet,
    /// `TableReader::{index_probe, index_probes}` (primary-key and unique-index probes).
    IndexProbe,
    /// `TableReader::{index_entries, index_entries_rev, index_entries_count, index_range}`.
    IndexScan,
    /// `TableReader::multi_get`.
    MultiGet,
    /// `TableReader::{scan, scan_filtered, scan_with_json, scan_columns_owned}` and chunk steps.
    Scan,
    /// `Gc::retained_values`.
    RetainedValues,
    /// `DurableComponent::write_checkpoint`.
    WriteCheckpoint,
}

/// **Test only:** read-error injection for one table. Set as `TestHooks::read_faults`: the
/// engine wraps the named table's authority (at creation and at recovery) in an authority that
/// delegates everything and, while armed globally (`fail_reads`) or per [`ReadOp`] (`fail_op` /
/// `fail_op_times`), fails matching reads with `StorageCorrupted`, and the commit admission check
/// ([`crate::ApplySink::admit_write`]) with `Io`.
#[doc(hidden)]
pub struct ReadFaults {
    table: String,
    reads: std::sync::atomic::AtomicBool,
    admit: std::sync::atomic::AtomicBool,
    ops: std::sync::Mutex<std::collections::BTreeMap<ReadOp, Option<u64>>>,
    failures: std::sync::atomic::AtomicU64,
    on_read: std::sync::Mutex<Option<ReadHook>>,
    on_admit: std::sync::Mutex<Option<ReadHook>>,
}

/// Runs inside a faulted read, before it fails (deterministic interleavings).
pub type ReadHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// **Test only:** deterministic clock for simulation and crash tests that may halt `SimVfs`
/// (`ADR-0011`, `ADR-0017`). Before `vfs.halted()`, time tracks a real [`crate::SystemClock`]
/// plus any manual [`SimHaltClock::advance`] offset so multi-threaded background waits behave
/// normally; once `vfs.halted()` is reached, [`crate::Clock::before_wait`] advances simulated
/// time by `halt_step` (waking any registered `on_advance` waiters) and returns
/// `Duration::ZERO`, so 60 s `stall_timeout` waits on a halted device complete deterministically
/// without real-time sleeps.
#[doc(hidden)]
pub struct SimHaltClock {
    system: crate::SystemClock,
    sim: std::sync::Arc<rizzdb_sync::clock::SimClock>,
    vfs: rizzdb_log::SimVfs,
    halt_step: std::time::Duration,
}

impl std::fmt::Debug for SimHaltClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimHaltClock")
            .field("halt_step", &self.halt_step)
            .finish_non_exhaustive()
    }
}

impl SimHaltClock {
    /// A halt-aware test clock advancing by `5 s` per post-halt wait step.
    pub fn new(vfs: rizzdb_log::SimVfs) -> std::sync::Arc<Self> {
        Self::with_step(vfs, std::time::Duration::from_secs(5))
    }

    /// A halt-aware test clock advancing by `halt_step` (at least `1 ms`) per post-halt wait.
    pub fn with_step(
        vfs: rizzdb_log::SimVfs,
        halt_step: std::time::Duration,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            system: crate::SystemClock::new(),
            sim: rizzdb_sync::clock::SimClock::new(),
            vfs,
            halt_step: halt_step.max(std::time::Duration::from_millis(1)),
        })
    }

    /// Manually advances the simulated offset by `d` and wakes registered clock listeners.
    pub fn advance(&self, d: std::time::Duration) {
        self.sim.advance(d);
    }
}

impl crate::Clock for SimHaltClock {
    fn now(&self) -> crate::MonoTime {
        crate::MonoTime(self.system.now().0.saturating_add(self.sim.now().0))
    }

    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        self.sim.on_advance(wake);
    }

    fn before_wait(&self, max: std::time::Duration) -> std::time::Duration {
        if self.vfs.halted() {
            self.sim.advance(self.halt_step);
            std::time::Duration::ZERO
        } else {
            max
        }
    }
}

/// **Test only:** runs before and after each index root a facet read (`facet_counts_filtered`,
/// `bitmap_scan`, `facet_candidates`) captures, with the index's id and the [`FacetCapture`]
/// phase, outside every lock: a test commits or drops an index between the per-index captures
/// of one request, or rebuilds the index just before its capture (a plan's run then meets
/// `NotCovered`).
#[doc(hidden)]
#[derive(Default)]
pub struct FacetCaptureHook {
    hook: std::sync::Mutex<Option<FacetHook>>,
}

/// When a [`FacetCaptureHook`] runs: just before or just after the capture.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacetCapture {
    /// Before the index's root is captured.
    Before,
    /// After it was captured.
    After,
}

/// The closure of a [`FacetCaptureHook`].
pub type FacetHook = std::sync::Arc<dyn Fn(rizzdb_core::IndexId, FacetCapture) + Send + Sync>;

impl std::fmt::Debug for FacetCaptureHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FacetCaptureHook").finish_non_exhaustive()
    }
}

impl FacetCaptureHook {
    /// An unset hook, to pass in `TestHooks::facet_capture` and set once the engine exists.
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::default()
    }

    /// Sets (`Some`) or clears the closure.
    pub fn set(&self, hook: Option<FacetHook>) {
        *self
            .hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Runs the closure, if set, without holding the hook's mutex.
    pub(crate) fn run(&self, i: rizzdb_core::IndexId, phase: FacetCapture) {
        let hook = self
            .hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(i, phase);
        }
    }
}

impl std::fmt::Debug for ReadFaults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadFaults")
            .field("table", &self.table)
            .field("reads", &self.reads)
            .field("admit", &self.admit)
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl ReadFaults {
    /// Faults for the table named `table`, disarmed.
    pub fn new(table: &str) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            table: table.to_owned(),
            reads: std::sync::atomic::AtomicBool::new(false),
            admit: std::sync::atomic::AtomicBool::new(false),
            ops: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            failures: std::sync::atomic::AtomicU64::new(0),
            on_read: std::sync::Mutex::new(None),
            on_admit: std::sync::Mutex::new(None),
        })
    }

    /// Sets a hook that runs inside every admission check of the table, armed or not
    /// (stands in for a wait in `admit_write`, such as a write stall).
    pub fn set_on_admit(&self, hook: Option<ReadHook>) {
        *self
            .on_admit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Sets a hook that runs inside every faulted read, before it fails.
    pub fn set_on_read(&self, hook: Option<ReadHook>) {
        *self
            .on_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Arms or disarms all read faults.
    pub fn fail_reads(&self, on: bool) {
        self.reads.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Arms (`on = true`, persistent) or disarms (`on = false`) read faults for a single
    /// [`ReadOp`] without affecting other read methods on the table.
    pub fn fail_op(&self, op: ReadOp, on: bool) {
        let mut ops = self
            .ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if on {
            ops.insert(op, None);
        } else {
            ops.remove(&op);
        }
    }

    /// Arms `op` to fail the next `count` calls (`count == 0` disarms `op`).
    pub fn fail_op_times(&self, op: ReadOp, count: u64) {
        let mut ops = self
            .ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if count == 0 {
            ops.remove(&op);
        } else {
            ops.insert(op, Some(count));
        }
    }

    /// Clears all per-method [`ReadOp`] faults.
    pub fn clear_ops(&self) {
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Arms or disarms the admission fault (`Io` from `Txn::commit`'s `prepare`).
    pub fn fail_admit(&self, on: bool) {
        self.admit.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Errors returned so far.
    pub fn failures(&self) -> u64 {
        self.failures.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The error a faulted read returns.
    pub fn read_error(table: &str) -> rizzdb_core::Error {
        rizzdb_core::Error::StorageCorrupted {
            file: format!("fault:{table}"),
            offset: 0,
            reason: "injected read fault".to_owned(),
        }
    }

    fn should_fail_op(&self, op: ReadOp) -> bool {
        if self.reads.load(std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        let mut ops = self
            .ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match ops.get_mut(&op) {
            None => false,
            Some(None) => true,
            Some(Some(rem)) => {
                *rem -= 1;
                if *rem == 0 {
                    ops.remove(&op);
                }
                true
            }
        }
    }

    fn check_op(&self, op: ReadOp) -> Result<()> {
        if self.should_fail_op(op) {
            let hook = self
                .on_read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
            self.failures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(Self::read_error(&self.table));
        }
        Ok(())
    }

    /// Wraps `table` if it is the faulted table's ([`crate::Table::with_faults`]).
    pub(crate) fn wrap(
        faults: Option<&std::sync::Arc<Self>>,
        name: &str,
        table: crate::Table,
    ) -> crate::Table {
        match faults {
            Some(f) if f.table == name => table.with_faults(f.clone()),
            _ => table,
        }
    }
}

/// The wrapper of [`ReadFaults`]: the table's reader, sink, GC and durable component, with the
/// faults checked.
struct FaultyTable {
    reader: std::sync::Arc<dyn crate::TableReader>,
    sink: std::sync::Arc<dyn crate::ApplySink>,
    durable: std::sync::Arc<dyn crate::DurableComponent>,
    gc: std::sync::Arc<dyn crate::Gc>,
    faults: std::sync::Arc<ReadFaults>,
}

impl crate::Table {
    /// The read-fault test wrapper replaces `reader`, `sink`, `gc` and `durable`: read faults
    /// fire in the reads, in `retained_values` (index prunes) and in a full-state
    /// `write_checkpoint`; the admission fault in `admit_write`.
    pub(crate) fn with_faults(self, faults: std::sync::Arc<ReadFaults>) -> Self {
        self.with_wrapped(|reader, sink, durable, gc| {
            std::sync::Arc::new(FaultyTable {
                reader,
                sink,
                durable,
                gc,
                faults,
            })
        })
    }
}

mod faulty {
    use rizzdb_core::{ColumnId, IndexId, Result, Row, RowId, Timestamp, Value};

    use super::{FaultyTable, ReadOp};
    use crate::authority::{
        Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, TableComponent,
    };
    use crate::catalog::PruneStep;
    use crate::table::{
        ApplySink, ChunkedRead, DurableComponent, EstimateRequest, Fetched, Gc, IndexChunk,
        Projection, ReadCache, ReadChunk, ScanDir, ScanRequest, TableReader,
    };

    /// A chunked read whose every chunk checks `op` (`scan` and `key_range` cursors).
    struct FaultyCursor<'a> {
        inner: Box<dyn ChunkedRead + 'a>,
        faults: &'a super::ReadFaults,
        op: ReadOp,
    }

    impl ChunkedRead for FaultyCursor<'_> {
        fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
            self.faults.check_op(self.op)?;
            self.inner.next_chunk(max)
        }
    }

    /// [`FaultyCursor`] of a read that borrows nothing.
    struct OwnedFaultyCursor {
        inner: Box<dyn ChunkedRead + Send>,
        faults: std::sync::Arc<super::ReadFaults>,
        op: ReadOp,
    }

    impl ChunkedRead for OwnedFaultyCursor {
        fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
            self.faults.check_op(self.op)?;
            self.inner.next_chunk(max)
        }
    }

    impl TableReader for FaultyTable {
        fn lower(&self) -> Timestamp {
            self.reader.lower()
        }
        fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
            self.faults.check_op(ReadOp::Get)?;
            self.reader.get(ts, id)
        }
        fn multi_get(
            &self,
            ts: Timestamp,
            ids: &[RowId],
            projection: Projection<'_>,
            cache: ReadCache,
            res: Option<&rizzdb_core::ctx::SharedResources>,
        ) -> Result<Fetched> {
            self.faults.check_op(ReadOp::MultiGet)?;
            self.reader.multi_get(ts, ids, projection, cache, res)
        }
        fn multi_get_columns_with_json(
            &self,
            ts: Timestamp,
            ids: &[RowId],
            def: &rizzdb_core::TableDef,
            columns: &[ColumnId],
            json_projs: &[rizzdb_core::JsonPathProj],
            cache: ReadCache,
            res: Option<&rizzdb_core::ctx::SharedResources>,
        ) -> Result<rizzdb_core::Batch> {
            self.faults.check_op(ReadOp::MultiGet)?;
            self.reader
                .multi_get_columns_with_json(ts, ids, def, columns, json_projs, cache, res)
        }
        /// The inner table's cursor, with the read fault checked at the start and before
        /// every chunk.
        fn scan<'a>(
            &'a self,
            ts: Timestamp,
            req: ScanRequest<'a>,
        ) -> Result<Box<dyn ChunkedRead + 'a>> {
            self.faults.check_op(ReadOp::Scan)?;
            let inner = self.reader.scan(ts, req)?;
            Ok(Box::new(FaultyCursor {
                inner,
                faults: &self.faults,
                op: ReadOp::Scan,
            }))
        }
        fn scan_columns_owned(
            &self,
            ts: Timestamp,
            def: &rizzdb_core::TableDef,
            columns: &[rizzdb_core::ColumnId],
        ) -> Result<Box<dyn ChunkedRead + Send>> {
            self.faults.check_op(ReadOp::Scan)?;
            let inner = self.reader.scan_columns_owned(ts, def, columns)?;
            Ok(Box::new(OwnedFaultyCursor {
                inner,
                faults: self.faults.clone(),
                op: ReadOp::Scan,
            }))
        }
        fn index_get(
            &self,
            ts: Timestamp,
            index: IndexId,
            prefix: &rizzdb_core::Key,
            stored_slots: Option<&[usize]>,
        ) -> Result<Option<(RowId, Row)>> {
            self.faults.check_op(ReadOp::IndexGet)?;
            self.reader.index_get(ts, index, prefix, stored_slots)
        }
        fn index_probes(
            &self,
            ts: Timestamp,
            index: IndexId,
            prefixes: &[rizzdb_core::Key],
            out: &mut [Option<RowId>],
        ) -> Result<()> {
            self.faults.check_op(ReadOp::IndexProbe)?;
            self.reader.index_probes(ts, index, prefixes, out)
        }
        fn index_entries(
            &self,
            ts: Timestamp,
            index: IndexId,
            range: &rizzdb_core::KeyRange,
            cursor: Option<&rizzdb_core::Key>,
            dir: ScanDir,
            max: usize,
        ) -> Result<IndexChunk> {
            self.faults.check_op(ReadOp::IndexScan)?;
            self.reader
                .index_entries(ts, index, range, cursor, dir, max)
        }
        fn index_entries_count(
            &self,
            ts: Timestamp,
            index: IndexId,
            range: &rizzdb_core::KeyRange,
            shadowed: Option<&rizzdb_core::FxSet<RowId>>,
            res: &dyn rizzdb_core::ctx::Resources,
        ) -> Result<u64> {
            self.faults.check_op(ReadOp::IndexScan)?;
            self.reader
                .index_entries_count(ts, index, range, shadowed, res)
        }
        fn index_range<'a>(
            &'a self,
            ts: Timestamp,
            index: IndexId,
            range: &'a rizzdb_core::KeyRange,
            projection: Projection<'a>,
            res: Option<&rizzdb_core::ctx::SharedResources>,
        ) -> Result<Box<dyn ChunkedRead + 'a>> {
            self.faults.check_op(ReadOp::IndexScan)?;
            let inner = self.reader.index_range(ts, index, range, projection, res)?;
            Ok(Box::new(FaultyCursor {
                inner,
                faults: &self.faults,
                op: ReadOp::IndexScan,
            }))
        }
        fn estimate(&self, req: EstimateRequest<'_>) -> Option<u64> {
            self.reader.estimate(req)
        }
    }

    impl ApplySink for FaultyTable {
        fn sequence_allocated(&self) -> bool {
            self.sink.sequence_allocated()
        }
        fn allocate_sequence(&self) -> u64 {
            self.sink.allocate_sequence()
        }
        fn advance_sequence(&self, min_next: u64) {
            self.sink.advance_sequence(min_next);
        }
        fn supports_updates(&self) -> bool {
            self.sink.supports_updates()
        }
        fn admit_write(&self) -> Result<()> {
            let hook = self
                .faults
                .on_admit
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
            if self.faults.admit.load(std::sync::atomic::Ordering::SeqCst) {
                self.faults
                    .failures
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(rizzdb_core::Error::Io {
                    op: "admit_write",
                    file: format!("fault:{}", self.faults.table),
                    message: "injected I/O fault".to_owned(),
                });
            }
            self.sink.admit_write()
        }
        fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
            self.sink.apply(commit_ts, mutations);
        }
        fn applied_through(&self) -> Timestamp {
            self.sink.applied_through()
        }
        fn schema_changed(&self, def: &rizzdb_core::TableDef, ts: Timestamp) {
            self.sink.schema_changed(def, ts);
        }
        // Forward the ordered-index methods (the trait defaults refuse ordered indexes on a
        // faulted table).
        fn supports_ordered_indexes(&self) -> bool {
            self.sink.supports_ordered_indexes()
        }
        fn index_added(
            &self,
            def: &rizzdb_core::IndexDef,
            table: &rizzdb_core::TableDef,
            ts: Timestamp,
        ) -> Result<()> {
            self.sink.index_added(def, table, ts)
        }
        fn index_dropped(&self, index: IndexId, ts: Timestamp) {
            self.sink.index_dropped(index, ts);
        }
        fn index_backfilled(&self, index: IndexId) {
            self.sink.index_backfilled(index);
        }
        fn backfill_index(&self, index: IndexId) -> Result<()> {
            self.sink.backfill_index(index)
        }
        fn index_is_backfilled(&self, index: IndexId) -> bool {
            self.sink.index_is_backfilled(index)
        }
        fn set_index_complete_at(&self, index: IndexId, since: Timestamp) {
            self.sink.set_index_complete_at(index, since);
        }
        fn index_complete_since(&self, index: IndexId) -> Option<Timestamp> {
            self.sink.index_complete_since(index)
        }
    }

    impl Gc for FaultyTable {
        fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
            self.gc.prune(horizon, max)
        }
        fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
            self.gc.retained_bytes(version, conflict)
        }
        fn live_bytes(&self) -> u64 {
            self.gc.live_bytes()
        }
        fn retained_values(
            &self,
            horizon: Timestamp,
            column: ColumnId,
            default: &Value,
            rows: &[RowId],
            max: usize,
        ) -> Result<RetainedBatch> {
            self.faults.check_op(ReadOp::RetainedValues)?;
            self.gc.retained_values(horizon, column, default, rows, max)
        }
        fn collect_live_blob_ids(&self, out: &mut rizzdb_core::FxSet<rizzdb_log::files::FileId>) {
            self.gc.collect_live_blob_ids(out);
        }
    }

    impl DurableComponent for FaultyTable {
        fn component(&self) -> Option<TableComponent> {
            self.durable.component()
        }
        fn needs_write(&self) -> bool {
            self.durable.needs_write()
        }
        fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
            self.durable.begin_checkpoint(ts, next_sequence)
        }
        fn write_checkpoint(
            &self,
            ticket: &CheckpointTicket,
            pin_ts: Timestamp,
            files: &mut ComponentFiles<'_>,
        ) -> Result<ComponentEdit> {
            // The inner table reads itself; a faulted read fails the write as a real chunk
            // read would, after the file id was allocated (the engine retires it).
            if self.faults.should_fail_op(ReadOp::WriteCheckpoint) {
                files.allocate(rizzdb_log::files::FileKind::Table)?;
                let hook = self
                    .faults
                    .on_read
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(hook) = hook {
                    hook();
                }
                self.faults
                    .failures
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(super::ReadFaults::read_error(&self.faults.table));
            }
            self.durable.write_checkpoint(ticket, pin_ts, files)
        }
        fn installed(&self, entry: &TableComponent) {
            self.durable.installed(entry);
        }
        fn checkpoint_installed(&self, c: Timestamp) {
            self.durable.checkpoint_installed(c);
        }
        fn end_replay_at(&self, visible_ts: Timestamp, prune_horizon: Timestamp) {
            self.durable.end_replay_at(visible_ts, prune_horizon);
        }
    }
}

/// What the newest valid manifest of `vfs` holds (for install content checks): the manifest,
/// its catalog and counters (a [`DurableState`] whose LSM tables have no rows), and every
/// table's rows at its component's replay point with that point — read from the full-state
/// file, or from the LSM entry's runs alone (no memtable, no WAL) at its `replay_from`. The
/// LSM read also checks that no run holds an entry above `replay_from` and that the key tree
/// at `replay_from` maps exactly the visible rows' primary keys to their `RowId`s.
///
/// # Errors
///
/// The manifest and file errors of recovery's plan and of the run reads; `StorageCorrupted`
/// naming the table for a content mismatch between the trees or a run beyond its entry.
pub fn manifest_contents(vfs: &std::sync::Arc<dyn Vfs>) -> Result<ManifestContents> {
    let (manifest, state) = rizzdb_log::testing::manifest_state_without_lsm_rows(vfs)?;
    let mut tables = BTreeMap::new();
    for (t, component) in &manifest.tables {
        let rows = match component {
            TableComponent::FullState(_) => state
                .tables
                .get(t)
                .map(|ts| ts.rows.clone())
                .unwrap_or_default(),
            TableComponent::Lsm(entry) => {
                let def = &state
                    .tables
                    .get(t)
                    .ok_or(Error::UnknownTable { table: *t })?
                    .def;
                lsm_rows(vfs.as_ref(), entry, def)?
            }
        };
        tables.insert(*t, (component.replay_from(), rows));
    }
    Ok((manifest, state, tables))
}

/// Every put row of every row-tree run the durable manifest names for `table`, every version
/// (not merged), as stored.
///
/// # Errors
///
/// Read errors and decode failures of the manifest and the runs.
pub fn lsm_run_rows(vfs: &std::sync::Arc<dyn Vfs>, table: TableId) -> Result<Vec<Row>> {
    use rizzdb_lsm::{RunHandle, RunValue, Tree};
    let (manifest, state) = rizzdb_log::testing::manifest_state_without_lsm_rows(vfs)?;
    let Some(TableComponent::Lsm(entry)) = manifest.tables.get(&table) else {
        return Ok(Vec::new());
    };
    let format = crate::lsm::block_format(&state.tables[&table].def);
    let mut out = Vec::new();
    for run in entry.rows.levels.iter().flatten() {
        let h = RunHandle::open_format(vfs.as_ref(), run, Tree::Rows, table, &format)?;
        for b in 0..h.block_count() {
            let block = h.block(b)?;
            for i in 0..block.len() {
                let value = block.value(i).map_err(|r| h.corrupt_block(b, r))?;
                if let Some(RunValue::Row(r)) = value {
                    out.push(r.clone());
                }
            }
        }
    }
    Ok(out)
}

/// The rows an LSM entry's runs hold at its `replay_from` (see [`manifest_contents`]).
fn lsm_rows(vfs: &dyn Vfs, entry: &LsmEntry, def: &rizzdb_core::TableDef) -> Result<TableRows> {
    use rizzdb_lsm::{Levels, MergeCursor, RunHandle, RunValue, Tree};
    let table = entry.table;
    let bad = |reason: String| Error::StorageCorrupted {
        file: format!("table {table}"),
        offset: 0,
        reason,
    };
    let at = entry.replay_from;
    let open = |tree: Tree, levels: &rizzdb_log::manifest::LsmTree| {
        Levels::from_tree(tree, table, levels, |run| {
            if run.max_ts > at {
                return Err(bad(format!(
                    "run {:?} holds entries up to {} above replay_from {at}",
                    run.file.id, run.max_ts
                )));
            }
            Ok(std::sync::Arc::new(RunHandle::open_format(
                vfs,
                run,
                tree,
                table,
                &crate::lsm::block_format(def),
            )?))
        })
    };
    let row_levels = open(Tree::Rows, &entry.rows)?;
    let mut rows = TableRows::new();
    let mut cursor = MergeCursor::new(&[], &row_levels, std::ops::Bound::Unbounded)?;
    while let Some(kv) = cursor.next_key(at)? {
        let Some((ts, Some(value))) = kv.version else {
            continue;
        };
        let (Some(seq), RunValue::Row(row)) = (rizzdb_lsm::key::row_sequence(&kv.key), value)
        else {
            return Err(bad("a row-tree entry that is not a row".to_owned()));
        };
        rows.insert(RowId::new(seq), (ts, row));
    }
    if let Some(pk_id) = def.primary_key_index {
        let pk_entry = entry
            .indexes
            .iter()
            .find(|ix| ix.index == pk_id)
            .ok_or_else(|| {
                bad(format!(
                    "missing primary-key index tree {pk_id} in manifest"
                ))
            })?;
        let key_levels = open(Tree::Index(pk_id), &pk_entry.tree)?;
        let mut expected: BTreeMap<Vec<u8>, u64> = rows
            .iter()
            .filter_map(|(id, (_, row))| {
                def.key_of(row).map(|k| {
                    let mut full =
                        Vec::with_capacity(k.as_bytes().len() + rizzdb_core::key::ROW_SUFFIX);
                    full.extend_from_slice(k.as_bytes());
                    full.extend_from_slice(&id.sequence.to_be_bytes());
                    (full, id.sequence)
                })
            })
            .collect();
        let mut cursor = MergeCursor::new(&[], &key_levels, std::ops::Bound::Unbounded)?;
        while let Some(kv) = cursor.next_key(at)? {
            let Some((_, Some(value))) = kv.version else {
                continue;
            };
            let RunValue::Owner(seq) = value else {
                return Err(bad("a key-tree entry that is not an owner".to_owned()));
            };
            if expected.remove(&kv.key[..]) != Some(seq) {
                return Err(bad(format!(
                    "key {:?} maps to sequence {seq}, which does not hold it at {at}",
                    kv.key
                )));
            }
        }
        if let Some((key, seq)) = expected.into_iter().next() {
            return Err(bad(format!(
                "row {seq}'s key {key:?} is missing from the key tree at {at}"
            )));
        }
    }
    Ok(rows)
}

/// What [`check_derived_files`] checked: per manifest `index_segments` entry its key, its
/// `replay_from` timestamp, and the number of values/segments verified.
pub type DerivedChecked = Vec<(rizzdb_log::manifest::RepKey, Timestamp, usize)>;

/// Derived-segment content equality check: opens every `.seg` file referenced by
/// `manifest.index_segments` in the newest manifest in `vfs` and checks bitmap segments against
/// `rows_at(replay_from)` (the shadow state at the segment entry's `replay_from`, e.g.
/// [`ShadowValidator::state_at`]).
///
/// # Errors
///
/// The first violation, naming the entry; also a load or read error, or a `replay_from` that
/// `rows_at` cannot answer.
#[allow(clippy::type_complexity)]
pub fn check_derived_files(
    vfs: &std::sync::Arc<dyn Vfs>,
    rows_at: &dyn Fn(Timestamp) -> Option<BTreeMap<TableId, TableRows>>,
) -> std::result::Result<DerivedChecked, String> {
    check_derived_files_with(vfs, rows_at, &|_, _, _, _| None)
}

/// [`check_derived_files`] with a version-history callback (retained for callers that also pass
/// `ShadowValidator::mutated_in`).
///
/// # Errors
///
/// As [`check_derived_files`].
#[allow(clippy::type_complexity)]
pub fn check_derived_files_with(
    vfs: &std::sync::Arc<dyn Vfs>,
    rows_at: &dyn Fn(Timestamp) -> Option<BTreeMap<TableId, TableRows>>,
    _mutated_in: &dyn Fn(TableId, RowId, Timestamp, Timestamp) -> Option<bool>,
) -> std::result::Result<DerivedChecked, String> {
    use rizzdb_core::IndexKind;
    use rizzdb_index::pbitmap::Candidates;
    use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
    use rizzdb_index::segment::delta::BitmapDelta;
    use rizzdb_index::segment::eval::BitmapSnapshot;
    use rizzdb_index::segment::fulltext::{FtsSegmentExpect, FtsSegmentReader};
    use rizzdb_index::segment::json_bitmap::{JsonBitmapSegmentReader, JsonSegmentExpect};
    use rizzdb_log::manifest::{IndexSegmentFamily, RepKey};

    let (manifest, state) =
        rizzdb_log::testing::manifest_state_without_lsm_rows(vfs).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (&idx_id, entry) in &manifest.index_segments {
        let key = RepKey::Index(idx_id);
        let fail = |what: String| format!("{key:?} (replay_from {}): {what}", entry.replay_from);
        let (def, _) = state
            .indexes
            .get(&idx_id)
            .ok_or_else(|| fail("missing index in catalog".to_owned()))?;
        let table = &state.tables[&def.table].def;
        match entry.family {
            IndexSegmentFamily::Bitmap => {
                let positions = PositionHeader::positions_of(def, table);
                let expect = BitmapSegmentExpect {
                    def: def.clone(),
                    positions: positions.clone(),
                };
                let mut base = None;
                let mut deltas = Vec::new();
                for seg in entry.segments() {
                    let reader = std::sync::Arc::new(
                        BitmapSegmentReader::open_uncached(
                            vfs.as_ref(),
                            seg,
                            &expect,
                            rizzdb_core::MemoryManager::unlimited(),
                        )
                        .map_err(|e| fail(format!("segment {}: {e}", seg.file.id.0)))?,
                    );
                    if seg.is_base {
                        base = Some(reader);
                    } else {
                        deltas.push(reader);
                    }
                }
                let at = entry.replay_from;
                let snap = BitmapSnapshot {
                    index: idx_id,
                    table: def.table,
                    positions,
                    base,
                    deltas,
                    frozen: Vec::new(),
                    active: BitmapDelta::empty(def.bitmap_positions().len()),
                    lower: at,
                    upper: at,
                };
                let rows = rows_at(at).ok_or_else(|| fail(format!("no state at {at}")))?;
                let live_rows = snap.live_rows_at_upper();
                let mut expected_live = Candidates::new();
                for (id, _) in rows.get(&def.table).into_iter().flatten() {
                    expected_live.insert(id.sequence);
                }
                if live_rows != expected_live {
                    return Err(fail(format!(
                        "live row set mismatch at {at}: segments have {} rows, shadow has {}",
                        live_rows.len(),
                        expected_live.len()
                    )));
                }
                let mut total_values = 0usize;
                let empty_dirty = Candidates::new();
                for (p, position) in def.bitmap_positions().iter().enumerate() {
                    let column = position.column.index();
                    let default = table.default_of(position.column);
                    let mut expected_by_val: BTreeMap<rizzdb_core::Value, Candidates> =
                        BTreeMap::new();
                    for (id, (_, row)) in rows.get(&def.table).into_iter().flatten() {
                        let code = position.code_of(row.get_or(column, default));
                        expected_by_val.entry(code).or_default().insert(id.sequence);
                    }
                    let got_counts = snap
                        .clean_value_counts(
                            p,
                            None,
                            &empty_dirty,
                            &rizzdb_core::ctx::Unmetered { micros: 0 },
                        )
                        .map_err(|e| fail(format!("position {p} counts: {e}")))?;
                    let want_counts: BTreeMap<rizzdb_core::Value, usize> = expected_by_val
                        .iter()
                        .map(|(v, bm)| (v.clone(), usize::try_from(bm.len()).expect("fits")))
                        .collect();
                    if got_counts != want_counts {
                        return Err(fail(format!(
                            "position {p} value counts differ at {at}: got {} values, want {}",
                            got_counts.len(),
                            want_counts.len()
                        )));
                    }
                    for (val, want_bm) in &expected_by_val {
                        let got_bm = snap
                            .effective_bitmap_at_upper(p, val)
                            .map_err(|e| fail(format!("position {p} value {val:?}: {e}")))?;
                        if got_bm != *want_bm {
                            return Err(fail(format!(
                                "position {p} value {val:?} bitmap mismatch at {at}"
                            )));
                        }
                    }
                    total_values += want_counts.len();
                }
                out.push((key, at, total_values));
            }
            IndexSegmentFamily::JsonBitmap => {
                let IndexKind::JsonBitmap { column } = def.kind else {
                    return Err(fail("catalog kind is not JsonBitmap".to_owned()));
                };
                for seg in entry.segments() {
                    let expect = JsonSegmentExpect {
                        index: idx_id,
                        table: def.table,
                        column,
                        is_base: seg.is_base,
                    };
                    JsonBitmapSegmentReader::open_uncached(
                        vfs.as_ref(),
                        seg,
                        &expect,
                        rizzdb_core::MemoryManager::unlimited(),
                    )
                    .map_err(|e| fail(format!("json segment {}: {e}", seg.file.id.0)))?;
                }
                out.push((key, entry.replay_from, entry.segments().count()));
            }
            IndexSegmentFamily::Fulltext => {
                let IndexKind::Fulltext { columns } = &def.kind else {
                    return Err(fail("catalog kind is not Fulltext".to_owned()));
                };
                for seg in entry.segments() {
                    let expect = FtsSegmentExpect {
                        index: idx_id,
                        table: def.table,
                        columns: columns.clone(),
                        is_base: seg.is_base,
                    };
                    FtsSegmentReader::open_uncached(
                        vfs.as_ref(),
                        seg,
                        &expect,
                        rizzdb_core::MemoryManager::unlimited(),
                    )
                    .map_err(|e| fail(format!("fts segment {}: {e}", seg.file.id.0)))?;
                }
                out.push((key, entry.replay_from, entry.segments().count()));
            }
        }
    }
    Ok(out)
}

/// The reasons a derived index may never be rebuilt for after a crash, since a crash never leaves
/// a manifest-referenced `.seg` file corrupt (files are synced before a manifest names them).
pub const CONTENT_FALLBACKS: [&str; 3] = [
    "bitmap segment load failed",
    "json segment load failed",
    "fts segment load failed",
];

/// The durable manifest a recovery starts from. Read before `Engine::open`.
#[derive(Clone, Debug)]
pub struct RecoveredManifest {
    /// The newest durable manifest.
    pub manifest: ManifestV2,
}

/// The manifest a recovery of `vfs` starts from ([`RecoveredManifest`]).
///
/// # Errors
///
/// As [`rizzdb_log::testing::manifest_state_without_lsm_rows`].
pub fn recovered_manifest(vfs: &std::sync::Arc<dyn Vfs>) -> Result<RecoveredManifest> {
    let (manifest, _) = rizzdb_log::testing::manifest_state_without_lsm_rows(vfs)?;
    Ok(RecoveredManifest { manifest })
}

/// The representations `report` lists as rebuilt for a [`CONTENT_FALLBACKS`] reason.
pub fn content_fallbacks(
    report: &rizzdb_log::RecoveryReport,
) -> Vec<(rizzdb_log::manifest::RepKey, String)> {
    report
        .derived_rebuilt
        .iter()
        .filter(|(_, why)| CONTENT_FALLBACKS.iter().any(|r| why.starts_with(r)))
        .cloned()
        .collect()
}

/// The representations the newest manifest in `vfs` persisted (kind 5 entries): what a
/// recovery of `vfs` must load.
///
/// # Errors
///
/// As [`rizzdb_log::testing::manifest_state_without_lsm_rows`].
pub fn persisted_derived(
    vfs: &std::sync::Arc<dyn Vfs>,
) -> Result<std::collections::BTreeSet<rizzdb_log::manifest::RepKey>> {
    let (manifest, _) = rizzdb_log::testing::manifest_state_without_lsm_rows(vfs)?;
    let mut keys: std::collections::BTreeSet<rizzdb_log::manifest::RepKey> = manifest
        .derived
        .iter()
        .filter(|(_, d)| matches!(d, rizzdb_log::manifest::DerivedState::Persisted(_)))
        .map(|(k, _)| *k)
        .collect();
    keys.extend(
        manifest
            .index_segments
            .keys()
            .copied()
            .map(rizzdb_log::manifest::RepKey::Index),
    );
    Ok(keys)
}

/// **Test only:** runs `f` with this thread's table-columns scans of LSM tables on the full
/// merge oracle (`merge_all`).
pub fn with_merge_all_scan<R>(f: impl FnOnce() -> R) -> R {
    crate::lsm::with_merge_all_scan(f)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use rizzdb_core::{ColumnDef, ColumnId, DataType, Key, Row, TableDefInput, Value};

    use super::ReadFaults;
    use crate::{Engine, EngineConfig, TestHooks};

    /// The faulted table's uniqueness probe (`TableReader::index_probe`) forwards and checks
    /// the read fault. No `Txn` write reaches the probe with faults armed (each reads the row
    /// or its key first), so the reader is called directly.
    #[test]
    fn the_faulted_uniqueness_probe_checks_the_fault() {
        let faults = ReadFaults::new("t");
        let e = Engine::create(
            std::sync::Arc::new(rizzdb_log::SimVfs::new(1)),
            EngineConfig {
                test: TestHooks {
                    read_faults: Some(faults.clone()),
                    ..TestHooks::default()
                },
                maintenance: crate::Maintenance::Manual,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let (t, _) = e
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![col("k"), col("v")],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (i, _) = e
            .create_ordered_index_empty("t_v", t, vec![ColumnId::new(1)], true)
            .unwrap();
        let mut tx = e.begin();
        let id = tx
            .insert(t, Row::new(vec![Value::Int64(1), Value::Int64(7)]))
            .unwrap();
        tx.commit().unwrap();
        let prefix = Key::encode_index_prefix(
            &[rizzdb_core::IndexColumn {
                data_type: DataType::Int64,
                nullable: false,
                desc: false,
            }],
            &[Value::Int64(7)],
        )
        .unwrap();
        let reader = e.table(t).unwrap().reader.clone();
        let ts = e.visible_ts();
        assert_eq!(reader.index_probe(ts, i, &prefix).unwrap(), Some(id));
        faults.fail_reads(true);
        assert_eq!(
            reader.index_probe(ts, i, &prefix).unwrap_err(),
            ReadFaults::read_error("t")
        );
    }

    #[allow(clippy::too_many_arguments, clippy::unwrap_used)]
    fn verify_table_traits_universal(
        label: &str,
        reader: &dyn crate::TableReader,
        sink: &dyn crate::ApplySink,
        gc: &dyn crate::Gc,
        def: &rizzdb_core::TableDef,
        ts: rizzdb_core::Timestamp,
    ) {
        use crate::table::{Fetched, Projection, ReadCache, RowIdRange, ScanDir, ScanRequest};
        use rizzdb_core::{Error, IndexId, KeyRange, RowId, ValueRange};
        use std::ops::Bound;

        // 1. Sequence allocation monotonicity & advance_sequence.
        let s0 = sink.allocate_sequence();
        assert!(sink.sequence_allocated(), "{label}: sequence_allocated");
        let s1 = sink.allocate_sequence();
        assert_eq!(s1, s0 + 1, "{label}: sequential allocation");
        sink.advance_sequence(s1 + 10);
        let s2 = sink.allocate_sequence();
        assert!(s2 >= s1 + 10, "{label}: advance_sequence must raise floor");
        assert!(reader.lower() <= ts, "{label}: lower <= read ts");

        // 2. Absent point & multi_get reads.
        assert_eq!(
            reader.get(ts, RowId::new(99_999)).unwrap(),
            None,
            "{label}: absent get"
        );
        let cols = [ColumnId::ZERO, ColumnId::new(1)];
        let json_projs = [rizzdb_core::JsonPathProj {
            column: ColumnId::new(2),
            path: "k".to_owned(),
            target_type: DataType::Int64,
        }];
        match reader
            .multi_get(ts, &[], Projection::Rows, ReadCache::NoFill, None)
            .unwrap()
        {
            Fetched::Rows(r) => assert!(r.is_empty(), "{label}: empty multi_get rows"),
            Fetched::Columns(_) => panic!("{label}: expected Fetched::Rows"),
        }
        match reader
            .multi_get(
                ts,
                &[],
                Projection::Columns {
                    def,
                    columns: &cols,
                },
                ReadCache::NoFill,
                None,
            )
            .unwrap()
        {
            Fetched::Columns(b) => {
                assert!(b.is_empty(), "{label}: empty multi_get cols");
                assert_eq!(b.columns.len(), cols.len(), "{label}: col count");
            }
            Fetched::Rows(_) => panic!("{label}: expected Fetched::Columns"),
        }
        let jb = reader
            .multi_get_columns_with_json(ts, &[], def, &cols, &json_projs, ReadCache::NoFill, None)
            .unwrap();
        assert!(jb.is_empty(), "{label}: empty multi_get_columns_with_json");
        assert_eq!(
            jb.columns.len(),
            cols.len() + json_projs.len(),
            "{label}: json batch col count"
        );

        // 3. Projection & filter validation errors.
        let bad_cols = [ColumnId::new(99)];
        assert!(
            matches!(
                reader.scan(
                    ts,
                    ScanRequest {
                        projection: Projection::Columns {
                            def,
                            columns: &bad_cols,
                        },
                        ..ScanRequest::rows(RowIdRange::all())
                    }
                ),
                Err(Error::UnknownColumnName { .. })
            ),
            "{label}: scan unknown column"
        );
        let filter = [ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(Value::Int64(0)),
            upper: Bound::Unbounded,
        }];
        assert!(
            matches!(
                reader.scan(
                    ts,
                    ScanRequest {
                        projection: Projection::Rows,
                        filter: &filter,
                        ..ScanRequest::rows(RowIdRange::all())
                    }
                ),
                Err(Error::Unsupported { .. })
            ),
            "{label}: Projection::Rows with filter must return Unsupported"
        );

        // 4. UnknownIndex eagerness on both empty and full ranges, and projection-before-index.
        let missing_ix = IndexId::new(99);
        let empty_range = KeyRange {
            lower: Bound::Included(Key::from_bytes(&[0x02])),
            upper: Bound::Included(Key::from_bytes(&[0x01])),
        };
        let full_range = KeyRange::all();
        assert!(
            matches!(
                reader.index_range(
                    ts,
                    missing_ix,
                    &full_range,
                    Projection::Columns {
                        def,
                        columns: &bad_cols,
                    },
                    None
                ),
                Err(Error::UnknownColumnName { .. })
            ),
            "{label}: index_range must check projection before UnknownIndex"
        );
        for range in [&empty_range, &full_range] {
            assert!(
                matches!(
                    reader.index_entries(ts, missing_ix, range, None, ScanDir::Forward, 8),
                    Err(Error::UnknownIndex { index }) if index == missing_ix
                ),
                "{label}: index_entries UnknownIndex"
            );
            assert!(
                matches!(
                    reader.index_entries_count(
                        ts,
                        missing_ix,
                        range,
                        None,
                        &rizzdb_core::ctx::Unmetered { micros: 0 }
                    ),
                    Err(Error::UnknownIndex { index }) if index == missing_ix
                ),
                "{label}: index_entries_count UnknownIndex"
            );
            assert!(
                matches!(
                    reader.index_range(ts, missing_ix, range, Projection::Rows, None),
                    Err(Error::UnknownIndex { index }) if index == missing_ix
                ),
                "{label}: index_range UnknownIndex"
            );
        }
        let dummy_key = Key::from_bytes(&[0x01]);
        assert!(
            matches!(
                reader.index_get(ts, missing_ix, &dummy_key, None),
                Err(Error::UnknownIndex { index }) if index == missing_ix
            ),
            "{label}: index_get UnknownIndex"
        );
        let mut out = [None];
        assert!(
            matches!(
                reader.index_probes(ts, missing_ix, std::slice::from_ref(&dummy_key), &mut out),
                Err(Error::UnknownIndex { index }) if index == missing_ix
            ),
            "{label}: index_probes UnknownIndex"
        );
        assert!(
            matches!(
                reader.index_probes(ts, missing_ix, &[], &mut []),
                Err(Error::UnknownIndex { index }) if index == missing_ix
            ),
            "{label}: empty index_probes UnknownIndex"
        );

        // 5. Gc contract surface invariants on an empty table.
        let step = gc.prune(ts, 16);
        assert!(!step.more, "{label}: empty prune must not report more");
        assert_eq!(
            gc.retained_bytes(ts, ts),
            0,
            "{label}: empty retained_bytes"
        );
        assert_eq!(gc.live_bytes(), 0, "{label}: empty live_bytes");
        let rv = gc
            .retained_values(ts, ColumnId::ZERO, &Value::Null, &[], 16)
            .unwrap();
        assert!(rv.rows.is_empty(), "{label}: empty retained_values");
        let mut blobs = rizzdb_core::FxSet::default();
        gc.collect_live_blob_ids(&mut blobs);
        assert!(blobs.is_empty(), "{label}: empty live_blob_ids");
    }

    #[test]
    fn table_reader_apply_sink_gc_conformance_all_four_impls() {
        use rizzdb_core::{IndexId, KeyRange, RowId, TableDef, TableId, TableStorage, Timestamp};
        use rizzdb_store::LsmAuthority;
        use rizzdb_store::reference::RefAuthority;

        let pk_ix = IndexId::ZERO;
        let def = TableDef {
            id: TableId::new(1),
            name: "contract_t".to_owned(),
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
                    name: "doc".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(pk_ix),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: Default::default(),
        };

        let vfs: std::sync::Arc<dyn rizzdb_log::Vfs> =
            std::sync::Arc::new(rizzdb_log::SimVfs::new(404));
        let cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
        let ecfg = EngineConfig::default();
        let counters = std::sync::Arc::new(crate::storage::StorageCounters::default());
        let env = crate::open::lsm_env(vfs, cp.retire_queue(), &ecfg, counters);
        let locks = std::sync::Arc::new(rizzdb_sync::locks::LockStats::new(false));
        let lsm = std::sync::Arc::new(LsmAuthority::new(
            def.clone(),
            Timestamp::ZERO,
            0,
            &ecfg.lsm,
            env,
            locks.clone(),
        ));
        let ref_auth =
            std::sync::Arc::new(RefAuthority::new(def.clone(), Timestamp::ZERO, 0, locks));
        let ephemeral = crate::table::EphemeralTable::new(&def, Timestamp::ZERO);
        let faults = ReadFaults::new("contract_t");
        let faulty = super::FaultyTable {
            reader: lsm.clone(),
            sink: lsm.clone(),
            durable: lsm.clone(),
            gc: lsm.clone(),
            faults: faults.clone(),
        };

        verify_table_traits_universal(
            "LsmAuthority",
            lsm.as_ref(),
            lsm.as_ref(),
            lsm.as_ref(),
            &def,
            Timestamp::new(1),
        );
        verify_table_traits_universal(
            "RefAuthority",
            ref_auth.as_ref(),
            ref_auth.as_ref(),
            ref_auth.as_ref(),
            &def,
            Timestamp::new(1),
        );
        verify_table_traits_universal(
            "EphemeralTable",
            &ephemeral,
            &ephemeral,
            &ephemeral,
            &def,
            Timestamp::new(1),
        );
        verify_table_traits_universal(
            "FaultyTable",
            &faulty,
            &faulty,
            &faulty,
            &def,
            Timestamp::new(1),
        );

        // Verify FaultyTable forwards backfill_index to the underlying authority (wrapping
        // RefAuthority, where index_added starts unbackfilled and backfill_index flips it to true).
        let sec_ix = IndexId::new(1);
        let sec_def = rizzdb_core::IndexDef {
            id: sec_ix,
            name: "contract_v_ix".to_owned(),
            table: def.id,
            kind: rizzdb_core::IndexKind::Ordered {
                columns: vec![ColumnId::new(1)],
                desc: vec![false],
                unique: false,
            },
        };
        let faulty_ref = super::FaultyTable {
            reader: ref_auth.clone(),
            sink: ref_auth.clone(),
            durable: ref_auth.clone(),
            gc: ref_auth.clone(),
            faults: ReadFaults::new("contract_ref"),
        };
        crate::ApplySink::index_added(&faulty_ref, &sec_def, &def, Timestamp::new(1)).unwrap();
        crate::ApplySink::backfill_index(&faulty_ref, sec_ix).unwrap();
        assert!(crate::ApplySink::index_is_backfilled(&faulty_ref, sec_ix));
        crate::ApplySink::index_added(&faulty, &sec_def, &def, Timestamp::new(1)).unwrap();
        crate::ApplySink::set_index_complete_at(&faulty, sec_ix, Timestamp::new(2));
        assert_eq!(
            crate::ApplySink::index_complete_since(&faulty, sec_ix),
            Some(Timestamp::new(2))
        );

        // Verify FaultyTable intercepts newly forwarded multi_get_columns_with_json & admit_write.
        faults.fail_reads(true);
        let cols = [ColumnId::ZERO];
        let json_projs = [rizzdb_core::JsonPathProj {
            column: ColumnId::new(2),
            path: "k".to_owned(),
            target_type: DataType::Int64,
        }];
        assert_eq!(
            crate::TableReader::multi_get_columns_with_json(
                &faulty,
                Timestamp::new(1),
                &[RowId::new(0)],
                &def,
                &cols,
                &json_projs,
                crate::table::ReadCache::NoFill,
                None,
            )
            .unwrap_err(),
            ReadFaults::read_error("contract_t")
        );
        assert_eq!(
            crate::TableReader::index_range(
                &faulty,
                Timestamp::new(1),
                pk_ix,
                &KeyRange::all(),
                crate::table::Projection::Rows,
                None,
            )
            .err()
            .unwrap(),
            ReadFaults::read_error("contract_t")
        );
        faults.fail_reads(false);
        faults.fail_admit(true);
        assert!(matches!(
            crate::ApplySink::admit_write(&faulty),
            Err(rizzdb_core::Error::Io {
                op: "admit_write",
                ..
            })
        ));
    }
}
