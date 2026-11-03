//! Test and bench support (Phase 10 spec, "Checkpoints from a pinned snapshot", review
//! finding 1). Not used by the engine itself.

use nexdb_core::Result;
use nexdb_log::DurableState;

use crate::registry::MaintenancePurpose;
use crate::stream::Subscription;
use crate::{EngineInner, EngineSource};

/// The shadow validator (ADR 0017 amendment 8): a full [`DurableState`] fed from a
/// commit-stream subscription, which checks every committed record with
/// [`DurableState::validate_and_apply`], row-level rules included. The engine's durable layer
/// checks only the meta rules before the WAL append; this catches an engine bug that would make
/// the next recovery fail, at the commit that introduces it.
///
/// The subscription has unbounded capacity (it never disconnects). Harnesses call
/// [`ShadowValidator::drain`] periodically; dropping the validator drains it once more.
#[derive(Debug)]
pub struct ShadowValidator {
    state: DurableState,
    subscription: std::sync::Arc<Subscription>,
    records: u64,
}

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
            records: 0,
        })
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
            for record in batch {
                if let Err(reason) = self.state.validate_and_apply(&record) {
                    panic!(
                        "shadow validator: {} violates a record rule: {reason}",
                        record.describe()
                    );
                }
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

/// **Test only:** read-error injection for one table (Phase 13b item 1, "a test authority that
/// fails a read"). Set as [`crate::EngineConfig::read_faults`]: the engine wraps the named
/// table's authority (at creation and at recovery) in an authority that delegates everything
/// and, while armed, fails every read (`get`, `get_by_key`, `key_owner`, `scan_chunk`,
/// `scan_key_range`, `retained_values`, and `write_checkpoint`, which reads) with
/// `StorageCorrupted`, and the commit admission check ([`crate::Authority::admit_write`]) with
/// `Io`. The reference and columnar authorities themselves never fail.
#[doc(hidden)]
pub struct ReadFaults {
    table: String,
    reads: std::sync::atomic::AtomicBool,
    admit: std::sync::atomic::AtomicBool,
    failures: std::sync::atomic::AtomicU64,
    on_read: std::sync::Mutex<Option<ReadHook>>,
    on_admit: std::sync::Mutex<Option<ReadHook>>,
}

/// Runs inside a faulted read, before it fails (deterministic interleavings).
pub type ReadHook = std::sync::Arc<dyn Fn() + Send + Sync>;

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
            failures: std::sync::atomic::AtomicU64::new(0),
            on_read: std::sync::Mutex::new(None),
            on_admit: std::sync::Mutex::new(None),
        })
    }

    /// Sets a hook that runs inside every admission check of the table, armed or not
    /// (stands in for a wait in `admit_write`, such as item 6's write stall).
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

    /// Arms or disarms the read faults.
    pub fn fail_reads(&self, on: bool) {
        self.reads.store(on, std::sync::atomic::Ordering::SeqCst);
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
    pub fn read_error(table: &str) -> nexdb_core::Error {
        nexdb_core::Error::StorageCorrupted {
            file: format!("fault:{table}"),
            offset: 0,
            reason: "injected read fault".to_owned(),
        }
    }

    fn check_read(&self) -> Result<()> {
        if self.reads.load(std::sync::atomic::Ordering::SeqCst) {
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

    /// Wraps `authority` if it is the faulted table's.
    pub(crate) fn wrap(
        faults: Option<&std::sync::Arc<Self>>,
        name: &str,
        authority: std::sync::Arc<dyn crate::Authority>,
    ) -> std::sync::Arc<dyn crate::Authority> {
        match faults {
            Some(f) if f.table == name => std::sync::Arc::new(FaultyAuthority {
                inner: authority,
                faults: f.clone(),
            }),
            _ => authority,
        }
    }
}

/// The wrapper of [`ReadFaults`].
struct FaultyAuthority {
    inner: std::sync::Arc<dyn crate::Authority>,
    faults: std::sync::Arc<ReadFaults>,
}

mod faulty {
    use nexdb_core::{
        ColumnId, KeyRange, Result, Row, RowChunk, RowId, SnapshotInterval, Timestamp, Value,
    };

    use super::FaultyAuthority;
    use crate::authority::{
        Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, TableComponent,
    };
    use crate::store::PruneStep;

    impl crate::Authority for FaultyAuthority {
        fn coverage(&self) -> SnapshotInterval {
            self.inner.coverage()
        }
        fn allocate_sequence(&self) -> u64 {
            self.inner.allocate_sequence()
        }
        fn supports_updates(&self) -> bool {
            self.inner.supports_updates()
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
                return Err(nexdb_core::Error::Io {
                    op: "admit_write",
                    file: format!("fault:{}", self.faults.table),
                    message: "injected I/O fault".to_owned(),
                });
            }
            self.inner.admit_write()
        }
        fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
            self.inner.apply(commit_ts, mutations);
        }
        fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
            self.faults.check_read()?;
            self.inner.get(ts, id)
        }
        fn get_by_key(&self, ts: Timestamp, key: &Value) -> Result<Option<(RowId, Row)>> {
            self.faults.check_read()?;
            self.inner.get_by_key(ts, key)
        }
        fn key_owner(&self, ts: Timestamp, key: &Value) -> Result<Option<RowId>> {
            self.faults.check_read()?;
            self.inner.key_owner(ts, key)
        }
        fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> Result<RowChunk> {
            self.faults.check_read()?;
            self.inner.scan_chunk(ts, after, max)
        }
        fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
            self.faults.check_read()?;
            self.inner.scan_key_range(ts, range)
        }
        fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
            self.inner.prune(horizon, max)
        }
        fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
            self.inner.retained_bytes(version, conflict)
        }
        fn live_bytes(&self) -> u64 {
            self.inner.live_bytes()
        }
        fn retained_values(
            &self,
            horizon: Timestamp,
            column: ColumnId,
            rows: &[RowId],
            max: usize,
        ) -> Result<RetainedBatch> {
            self.faults.check_read()?;
            self.inner.retained_values(horizon, column, rows, max)
        }
        fn component(&self) -> Option<TableComponent> {
            self.inner.component()
        }
        fn needs_write(&self) -> bool {
            self.inner.needs_write()
        }
        fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
            self.inner.begin_checkpoint(ts, next_sequence)
        }
        fn write_checkpoint(
            &self,
            ticket: &CheckpointTicket,
            pin_ts: Timestamp,
            files: &mut ComponentFiles<'_>,
        ) -> Result<ComponentEdit> {
            // The inner authority reads itself; a faulted read fails the write as a real
            // chunk read would, after the file id was allocated (the engine retires it).
            if self.faults.reads.load(std::sync::atomic::Ordering::SeqCst) {
                files.allocate()?;
                self.faults.check_read()?;
            }
            self.inner.write_checkpoint(ticket, pin_ts, files)
        }
        fn installed(&self, entry: &TableComponent) {
            self.inner.installed(entry);
        }
        fn end_replay(&self, visible_ts: Timestamp) {
            self.inner.end_replay(visible_ts);
        }
        fn version_count(&self) -> usize {
            self.inner.version_count()
        }
        fn key_count(&self) -> usize {
            self.inner.key_count()
        }
        fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
            self.inner.changed_after(id, ts)
        }
        fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
            self.inner.key_changed_after(key, ts)
        }
    }
}
