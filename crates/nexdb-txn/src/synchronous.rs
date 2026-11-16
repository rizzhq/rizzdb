//! The synchronous apply step of the commit section and its failure semantics (Phase 11 spec,
//! "Commit section, Phase 11 order", "Failure semantics"; ADR 0016).
//!
//! Writers of attached synchronous representations live in the commit section
//! ([`SyncReps`], `CommitSection::sync`) as trait objects, so this framework never names the
//! projection or index types. Every commit applies to each writer whose table it touches,
//! under `catch_unwind`: a panic disconnects only that representation (lifecycle
//! `Disconnected`, empty root, rebuilt by its task); then every attached writer's coverage
//! advances. Only a panic in the authority apply or the publication itself poisons the
//! engine ([`PoisonOnUnwind`]). Old roots and writers retired during a section are dropped
//! after the commit mutex is released ([`Retired`]).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64 as StdAtomicU64;

use nexdb_core::{Row, Timestamp};
use nexdb_log::Record;

use crate::locks::LockStats;
use crate::repr::RepId;
use crate::root::RepControl;
use crate::sync::{AtomicBool, Ordering};

/// The single writer of one attached synchronous representation (Phase 11 spec, "Single-writer
/// rule"): it changes the representation's published state only under the commit mutex.
pub(crate) trait SyncWriter: Send {
    /// The representation it writes.
    fn rep(&self) -> RepId;
    /// Its shared control state (`applied`, lifecycle, epoch).
    fn control(&self) -> &RepControl;
    /// Whether `record` touches this representation's table (catalog records: never).
    fn touches(&self, record: &Record) -> bool;
    /// Applies `record` to the writer's private state, publishing nothing (also the handover's
    /// catch-up and attach tail); may unwind. `images[i]` is mutation `i`'s after-image if it
    /// is a patch (Phase 22; empty for a catalog record).
    fn apply_private(&mut self, record: &Record, images: &[Option<Row>]);
    /// Publishes the private state as the new root; the previous root goes to `retired`.
    fn publish(&mut self, locks: &LockStats, retired: &mut Retired);
    /// Applies privately, then publishes the new root as its last action; may unwind (caught
    /// by the caller).
    fn apply(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
        locks: &LockStats,
        retired: &mut Retired,
    ) {
        self.apply_private(record, images);
        self.publish(locks, retired);
    }
    /// Raises `applied` (Release) after the writer applied the commit at `ts` (Phase 21 P1a:
    /// only commits that touch its table; `applied` is a catch-up position, not a read bound).
    fn advance(&self, ts: Timestamp) {
        self.control().advance(ts);
    }
    /// Disconnect: lifecycle `Disconnected`, then `Root::Empty`, then `epoch += 1`.
    fn disconnect(&self, locks: &LockStats, retired: &mut Retired);
    /// Attach (handover): publishes the private state, then `Attached`, then `applied`.
    fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp);
    /// For installs: downcast to the concrete writer.
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// The root this writer last published (its state between commits, so the root at
    /// `applied = visible_ts` in the commit section), for a checkpoint's write (Phase 14
    /// spec, "Checkpoint decisions"); O(1). `None` for test writers.
    fn persist_root(&self) -> Option<crate::persist::RepRoot> {
        None
    }
    /// Whether [`Self::persist_root`] returns a root (the checkpoint capture decides with this
    /// and takes the root only for a `Write`; code review of item 5a, L2). `false` for test
    /// writers, which the capture treats as not attached.
    fn persists(&self) -> bool {
        false
    }
}

/// Old roots and writers, dropped after the commit mutex is released (`CommitGuard::drop`),
/// so freeing an old generation never happens under the commit mutex.
#[derive(Default)]
pub(crate) struct Retired(Vec<Box<dyn Any + Send>>);

impl Retired {
    /// Keeps `value` alive until the commit mutex is released.
    pub fn push<T: Any + Send>(&mut self, value: T) {
        self.0.push(Box::new(value));
    }
}

/// The message of an injected representation panic (`TestHooks::inject_rep_panic`).
pub(crate) const INJECTED_PANIC: &str = "injected representation panic";

#[cfg(not(loom))]
std::thread_local! {
    static INJECT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(loom)]
loom::thread_local! {
    static INJECT: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Clears the injection flag when the apply ends (or unwinds).
struct InjectGuard;

impl InjectGuard {
    fn set(inject: bool) -> Self {
        INJECT.with(|i| i.set(inject));
        Self
    }
}

impl Drop for InjectGuard {
    fn drop(&mut self) {
        INJECT.with(|i| i.set(false));
    }
}

/// Runs `f` with the injection flag set to `inject` (cleared when `f` returns or unwinds): the
/// commit-path apply and recovery's replay into loaded writers (Phase 14 step 3, reason
/// "replay panic").
pub(crate) fn with_injection<R>(inject: bool, f: impl FnOnce() -> R) -> R {
    let _inject = InjectGuard::set(inject);
    f()
}

/// Test hook (`TestHooks::inject_rep_panic`): a writer calls this in the middle of its
/// synchronous apply (after half of a record's mutations were appended, or for an index
/// after the first path copy); it panics when the hook names this representation and commit.
pub(crate) fn injection_point() {
    if INJECT.with(|i| i.replace(false)) {
        panic!("{INJECTED_PANIC}");
    }
}

/// Run-wide counters of the synchronous framework (Phase 11 spec, `SyncStats`).
#[derive(Debug, Default)]
pub struct SyncStats {
    /// Representations disconnected by a failed synchronous apply.
    pub disconnects: StdAtomicU64,
    /// Representations that became `Failed` after `max_rebuilds` consecutive failures.
    pub failed: StdAtomicU64,
    /// Failed build attempts (a panic or an authority read error in the build, a panic in
    /// its catch-up or its attach tail).
    pub build_failures: StdAtomicU64,
    /// Builds restarted from step 1: subscription overflow, or an epoch change (rebuild
    /// request) during the catch-up or at the attach.
    pub build_restarts: StdAtomicU64,
    /// Handover attaches.
    pub attaches: StdAtomicU64,
    /// Attaches retried because more than N records were queued (Phase 11 spec, step 5).
    pub attach_retries: StdAtomicU64,
    /// Most records an attach applied under the commit section (≤ N).
    pub max_attach_records: StdAtomicU64,
    /// Attaches that applied more than N records: the last of 3 attach attempts applies the
    /// whole queue, so a handover cannot retry forever behind queued commits (code review of
    /// items 6 and 7, finding 2).
    pub forced_attaches: StdAtomicU64,
    /// Most records one such forced attach applied under the commit section.
    pub max_forced_attach_records: StdAtomicU64,
    /// Handovers restarted (after `rebuild_backoff`) because the last attach attempt found more
    /// than 4 N mutations queued (code review of item 8, finding 1).
    pub attach_overflows: StdAtomicU64,
    /// Most mutations one forced attach applied under the commit section (≤ 4 N).
    pub max_forced_attach_mutations: StdAtomicU64,
    /// Committers that waited for a maintenance install (maintenance priority).
    pub priority_waits: StdAtomicU64,
    /// Generation swaps installed (compactions and rewrites; Phase 11 spec, "Generation
    /// swaps").
    pub swaps: StdAtomicU64,
    /// Swaps abandoned: the source generation or the epoch changed, or the build was
    /// cancelled.
    pub swaps_abandoned: StdAtomicU64,
    /// Catch-up rounds of generation builds, summed.
    pub swap_rounds: StdAtomicU64,
    /// Most catch-up rounds of one swap.
    pub max_swap_rounds: StdAtomicU64,
    /// Follower registrations (≤ N entries copied under the commit section each).
    pub follower_registrations: StdAtomicU64,
    /// Registrations retried because more than N entries were behind.
    pub registration_retries: StdAtomicU64,
    /// Most entries a follower registration copied under the commit section (≤ N, except a
    /// forced registration: see `max_forced_tail`).
    pub max_follower_tail: StdAtomicU64,
    /// Registrations that copied more than N entries: the last of
    /// `REGISTRATION_ATTEMPTS` (3) attempts copies the whole remaining tail, so a swap cannot
    /// retry forever behind queued multi-row commits (code review of items 6 and 7, finding 2).
    pub forced_registrations: StdAtomicU64,
    /// Most entries one such forced registration copied under the commit section.
    pub max_forced_tail: StdAtomicU64,
    /// Most registration attempts one swap took (≤ 3).
    pub max_registration_attempts: StdAtomicU64,
    /// Followers dropped after a panic in their append (the swap is retried later).
    pub followers_dropped: StdAtomicU64,
    /// Run merges installed.
    pub run_merges: StdAtomicU64,
    /// Most runs one run-merge install replaced (O(runs) under the commit section).
    pub max_run_install: StdAtomicU64,
    /// Most entries one tail seal sorted under the commit section (≤ N).
    pub max_seal: StdAtomicU64,
    /// Index prune installs (Phase 11 item 7).
    pub prune_installs: StdAtomicU64,
    /// Codes handled by index prune installs, in total.
    pub prune_codes: StdAtomicU64,
    /// Most codes one prune install handled (≤ N).
    pub max_prune_install: StdAtomicU64,
    /// Bitmap containers prune installs copied, in total (each at most 8 KiB).
    pub prune_containers: StdAtomicU64,
    /// Most containers one prune install copied (≤ `PRUNE_INSTALL_CONTAINERS`).
    pub max_prune_containers: StdAtomicU64,
    /// Persistent-map nodes prune installs copied, in total.
    pub prune_nodes: StdAtomicU64,
    /// Tails sealed into sorted runs by projection writers (each ≤ N entries sorted).
    pub seals: StdAtomicU64,
    /// Run merges installed, by the tier of the merged run (tier 7 counts tiers ≥ 7).
    pub run_merges_by_tier: [StdAtomicU64; 8],
    /// Synchronous applies under the commit section, per kind (`[projection, index]`;
    /// measurement only: counted with `EngineConfig::lock_stats` on).
    pub applies: [StdAtomicU64; 2],
    /// Mutations of the records those applies received, per kind (lock statistics only).
    pub apply_mutations: [StdAtomicU64; 2],
    /// Time spent in those applies, per kind, in nanoseconds (lock statistics only).
    pub apply_nanos: [StdAtomicU64; 2],
    /// Commit-section holds by maintenance installs (handover attach, follower registration,
    /// swap install, run-merge install, index prune install): incremented when one takes the
    /// section and again when it releases it, so it is odd while one holds it.
    pub maintenance_holds: StdAtomicU64,
    /// Committers' waits for the commit mutex (lock statistics only).
    pub commit_waits: WaitHistogram,
    /// The subset of `commit_waits` that overlapped a section held by a maintenance install
    /// (the commit-mutex wait attributable to maintenance; Phase 11 spec, latency run).
    pub maintenance_waits: WaitHistogram,
    /// Maintenance episodes in progress: a projection follower registered and not yet
    /// installed, or an index prune pass with at least one install (latency windows).
    pub maintenance_active: StdAtomicU64,
    /// Maintenance episodes started (with `maintenance_active`, tells whether a commit
    /// overlapped one).
    pub maintenance_episodes: StdAtomicU64,
}

/// A log2 histogram of durations (bucket `i > 0` counts `[2^(i-1), 2^i)` µs, as the lock
/// statistics).
#[derive(Debug, Default)]
pub struct WaitHistogram {
    buckets: [StdAtomicU64; crate::locks::BUCKETS],
}

impl WaitHistogram {
    /// Records one duration.
    pub(crate) fn record(&self, d: std::time::Duration) {
        self.buckets[crate::locks::bucket(d)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The counts per bucket.
    pub fn counts(&self) -> [u64; crate::locks::BUCKETS] {
        std::array::from_fn(|i| self.buckets[i].load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// Which `SyncStats` per-kind slot a representation uses (`[projection, index]`).
fn kind_slot(rep: RepId) -> usize {
    match rep {
        RepId::Projection(_) => 0,
        _ => 1,
    }
}

/// Counts one maintenance episode while it lives (`SyncStats::maintenance_active`).
pub(crate) struct Episode<'a>(&'a SyncStats);

impl<'a> Episode<'a> {
    /// Starts an episode.
    pub fn start(stats: &'a SyncStats) -> Self {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        stats.maintenance_episodes.fetch_add(1, relaxed);
        stats.maintenance_active.fetch_add(1, relaxed);
        Self(stats)
    }
}

impl Drop for Episode<'_> {
    fn drop(&mut self) {
        self.0
            .maintenance_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SyncStats {
    /// Resets the per-event maxima (measurement windows). `max_seal` is not reset: it
    /// reports the writers' lifetime maxima.
    pub fn reset_maxima(&self) {
        for m in [
            &self.max_attach_records,
            &self.max_forced_attach_records,
            &self.max_forced_attach_mutations,
            &self.max_swap_rounds,
            &self.max_follower_tail,
            &self.max_forced_tail,
            &self.max_registration_attempts,
            &self.max_run_install,
            &self.max_prune_install,
            &self.max_prune_containers,
        ] {
            m.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Records one index prune install: codes handled, containers and nodes copied.
    pub(crate) fn record_prune_install(&self, codes: usize, containers: u64, nodes: u64) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let codes = u64::try_from(codes).unwrap_or(u64::MAX);
        self.prune_installs.fetch_add(1, relaxed);
        self.prune_codes.fetch_add(codes, relaxed);
        self.max_prune_install.fetch_max(codes, relaxed);
        self.prune_containers.fetch_add(containers, relaxed);
        self.max_prune_containers.fetch_max(containers, relaxed);
        self.prune_nodes.fetch_add(nodes, relaxed);
    }
}

/// The writers of attached synchronous representations (`CommitSection::sync`).
#[derive(Default)]
pub(crate) struct SyncReps {
    writers: BTreeMap<RepId, Box<dyn SyncWriter>>,
    /// Retired during the current section; taken by `CommitGuard::drop`.
    pub retired: Retired,
    /// `TestHooks::inject_rep_panic`.
    inject: Option<(RepId, Timestamp)>,
}

impl SyncReps {
    /// No writers; `inject` is the panic-injection hook.
    pub fn new(inject: Option<(RepId, Timestamp)>) -> Self {
        Self {
            inject,
            ..Self::default()
        }
    }

    /// Step 3 of `Txn::publish`: applies `record` to every writer whose table it touches,
    /// each under `catch_unwind` (an unwind disconnects only that representation), and raises
    /// each of their `applied` to the record's `commit_ts`. Writers of other tables are not
    /// called (Phase 21 P1a, ADR 0024 decision 5): their coverage upper bound is `visible_ts`.
    #[allow(clippy::disallowed_methods)] // measurement only (Phase 10 spec, "Clock seam")
    pub fn apply(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
        locks: &LockStats,
        stats: &SyncStats,
    ) {
        let ts = record.commit_ts();
        let mut failed = Vec::new();
        let timed = locks.enabled();
        for (rep, writer) in &mut self.writers {
            if !writer.touches(record) {
                continue;
            }
            let inject = self.inject == Some((*rep, ts));
            let retired = &mut self.retired;
            let started = timed.then(std::time::Instant::now);
            let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _inject = InjectGuard::set(inject);
                writer.apply(record, images, locks, retired);
            }));
            if let Some(started) = started {
                let relaxed = std::sync::atomic::Ordering::Relaxed;
                let slot = kind_slot(*rep);
                let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let mutations = match record {
                    Record::Commit(c) => u64::try_from(c.mutations.len()).unwrap_or(u64::MAX),
                    Record::Catalog(_) => 0,
                };
                stats.applies[slot].fetch_add(1, relaxed);
                stats.apply_mutations[slot].fetch_add(mutations, relaxed);
                stats.apply_nanos[slot].fetch_add(nanos, relaxed);
            }
            if applied.is_err() {
                failed.push(*rep);
            } else {
                writer.advance(ts);
            }
        }
        for rep in failed {
            if let Some(writer) = self.writers.remove(&rep) {
                writer.disconnect(locks, &mut self.retired);
                self.retired.push(writer);
                stats
                    .disconnects
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Adds an attached writer (handover attach).
    pub fn insert(&mut self, writer: Box<dyn SyncWriter>) {
        let previous = self.writers.insert(writer.rep(), writer);
        debug_assert!(previous.is_none(), "one writer per representation");
    }

    /// Removes and retires `rep`'s writer (rebuild request); returns whether it was attached.
    pub fn retire(&mut self, rep: RepId) -> bool {
        match self.writers.remove(&rep) {
            Some(writer) => {
                self.retired.push(writer);
                true
            }
            None => false,
        }
    }

    /// The attached writer of `rep` (a representation is attached exactly while its writer
    /// is here), for a checkpoint's capture.
    pub fn get(&self, rep: RepId) -> Option<&dyn SyncWriter> {
        self.writers.get(&rep).map(|w| &**w)
    }

    /// The attached writer of `rep`, for an install (downcast with `as_any_mut`).
    pub fn get_mut(&mut self, rep: RepId) -> Option<&mut (dyn SyncWriter + 'static)> {
        self.writers.get_mut(&rep).map(|w| &mut **w)
    }

    /// Takes what was retired during the section (dropped after the commit mutex).
    pub fn take_retired(&mut self) -> Retired {
        std::mem::take(&mut self.retired)
    }
}

/// Sets the engine's poisoned flag if dropped while unwinding: wraps the authority apply and
/// the publication (ADR 0016: only an authority failure poisons; the std commit mutex is
/// poisoned by the same unwind).
pub(crate) struct PoisonOnUnwind<'a>(pub &'a AtomicBool);

impl Drop for PoisonOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

/// A test-only representation: per commit, the `(commit_ts, row sequence)` of every mutation
/// of one table, in the order applied (Phase 11 spec, item 5a's test-only `SyncWriter`).
#[cfg(test)]
pub(crate) mod testing {
    use std::collections::BTreeMap;

    use nexdb_core::{Row, TableId, Timestamp, Value};
    use nexdb_log::{MutationOp, Record};

    use super::{Retired, SyncWriter, injection_point};
    use crate::locks::{LockClass, LockStats};
    use crate::repr::RepId;
    use crate::root::{HasLower, RepControl, RepShared, Root};
    use crate::sync::Arc;

    /// A published log root: the table's rows (column 0) at `lower`, then every mutation
    /// above it as `(commit_ts, row sequence, value or None for a delete)`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Log {
        pub base: std::sync::Arc<BTreeMap<u64, i64>>,
        pub entries: std::sync::Arc<Vec<Entry>>,
        pub lower: Timestamp,
    }

    /// One logged mutation.
    pub(crate) type Entry = (Timestamp, u64, Option<i64>);

    impl HasLower for Log {
        fn lower(&self) -> Timestamp {
            self.lower
        }
    }

    impl Log {
        /// The entries visible at `ts`.
        pub fn at(&self, ts: Timestamp) -> Vec<(Timestamp, u64)> {
            self.entries
                .iter()
                .filter(|(t, _, _)| *t <= ts)
                .map(|(t, seq, _)| (*t, *seq))
                .collect()
        }

        /// The rows `(sequence, column 0)` visible at `ts` (`ts ≥ lower`).
        pub fn rows(&self, ts: Timestamp) -> Vec<(u64, i64)> {
            let mut rows = (*self.base).clone();
            for (_, seq, value) in self.entries.iter().filter(|(t, _, _)| *t <= ts) {
                match value {
                    Some(v) => rows.insert(*seq, *v),
                    None => rows.remove(seq),
                };
            }
            rows.into_iter().collect()
        }
    }

    /// Column 0 of a put, `None` for a delete.
    pub(crate) fn value(op: &MutationOp) -> Option<i64> {
        match op {
            MutationOp::Put(row) => match row.values()[0] {
                Value::Int64(v) => Some(v),
                _ => Some(0),
            },
            MutationOp::Patch { .. } => unreachable!("test records hold no patches"),
            MutationOp::Delete => None,
        }
    }

    /// Shared state of a test representation.
    pub(crate) type LogShared = RepShared<Log>;

    /// A new `Registered` test representation.
    pub(crate) fn shared() -> Arc<LogShared> {
        Arc::new(RepShared::new(LockClass::Projection))
    }

    /// What a dropped probe saw.
    pub(crate) type ProbeCheck = std::sync::Arc<dyn Fn() + Send + Sync>;

    /// The test writer.
    pub(crate) struct LogWriter {
        pub rep: RepId,
        pub table: TableId,
        pub shared: Arc<LogShared>,
        pub base: std::sync::Arc<BTreeMap<u64, i64>>,
        pub entries: Vec<Entry>,
        pub lower: Timestamp,
        /// Panics in the apply of this commit (loom models; engines use the injection hook).
        pub panic_at: Option<Timestamp>,
        /// Retired with every old root; runs when the retired list is dropped.
        pub probe: Option<ProbeCheck>,
        /// Panics in `attach`, after publishing the root (handover tests).
        pub attach_panic: bool,
    }

    /// Runs its check when dropped.
    struct Probe(ProbeCheck);

    impl Drop for Probe {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    impl LogWriter {
        pub fn new(rep: RepId, table: TableId, shared: Arc<LogShared>, lower: Timestamp) -> Self {
            Self {
                rep,
                table,
                shared,
                base: std::sync::Arc::default(),
                entries: Vec::new(),
                lower,
                panic_at: None,
                probe: None,
                attach_panic: false,
            }
        }

        fn root(&self) -> Arc<Root<Log>> {
            Arc::new(Root::Live(Log {
                base: self.base.clone(),
                entries: std::sync::Arc::new(self.entries.clone()),
                lower: self.lower,
            }))
        }
    }

    impl SyncWriter for LogWriter {
        fn rep(&self) -> RepId {
            self.rep
        }

        fn control(&self) -> &RepControl {
            self.shared.control()
        }

        fn touches(&self, record: &Record) -> bool {
            match record {
                Record::Commit(c) => c.mutations.iter().any(|m| m.table == self.table),
                Record::Catalog(_) => false,
            }
        }

        fn apply_private(&mut self, record: &Record, _images: &[Option<Row>]) {
            let Record::Commit(c) = record else {
                return;
            };
            let ts = c.commit_ts;
            assert!(
                self.entries.last().is_none_or(|(t, _, _)| *t < ts),
                "records arrive in commit order"
            );
            let mine: Vec<(u64, Option<i64>)> = c
                .mutations
                .iter()
                .filter(|m| m.table == self.table)
                .map(|m| (m.row_id.sequence, value(&m.op)))
                .collect();
            for (i, (seq, value)) in mine.iter().enumerate() {
                if i == mine.len() / 2 {
                    injection_point();
                    assert!(self.panic_at != Some(ts), "{}", super::INJECTED_PANIC);
                }
                self.entries.push((ts, *seq, *value));
            }
        }

        fn publish(&mut self, locks: &LockStats, retired: &mut Retired) {
            retired.push(self.shared.root.swap(locks, self.root()));
            if let Some(probe) = &self.probe {
                retired.push(Probe(probe.clone()));
            }
        }

        fn disconnect(&self, locks: &LockStats, retired: &mut Retired) {
            retired.push(self.shared.disconnect(locks));
        }

        fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp) {
            retired.push(self.shared.attach(locks, self.root(), applied));
            assert!(!self.attach_panic, "{}", super::INJECTED_PANIC);
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    /// Silences the panic message of injected panics (other panics still print).
    pub(crate) fn quiet_injected_panics() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let message = info
                    .payload()
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| info.payload().downcast_ref::<&str>().copied())
                    .unwrap_or("");
                if !message.contains(super::INJECTED_PANIC) {
                    previous(info);
                }
            }));
        });
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};

    use super::testing::{LogShared, LogWriter, quiet_injected_panics, shared};
    use super::*;
    use crate::root::Lifecycle;
    use crate::{Engine, EngineConfig, EngineInner};

    const A: TableId = TableId::ZERO;
    const B: TableId = TableId::new(1);

    fn table(name: &str) -> TableDefInput {
        TableDefInput {
            name: name.to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
        }
    }

    fn engine(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(nexdb_log::SimVfs::new(1)), config).unwrap();
        e.create_table(table("a")).unwrap();
        e.create_table(table("b")).unwrap();
        e
    }

    fn rep(n: u32) -> RepId {
        RepId::Projection(nexdb_core::ProjectionId::new(100 + n))
    }

    /// Attaches a fresh test writer on `table` at `visible_ts` (the handover's attach step,
    /// without a build: nothing is committed to the table before).
    fn attach(e: &EngineInner, rep: RepId, table: TableId) -> std::sync::Arc<LogShared> {
        attach_with(e, rep, table, |_| {})
    }

    fn attach_with(
        e: &EngineInner,
        rep: RepId,
        table: TableId,
        f: impl FnOnce(&mut LogWriter),
    ) -> std::sync::Arc<LogShared> {
        let shared = shared();
        let mut writer = LogWriter::new(rep, table, shared.clone(), e.visible_ts());
        f(&mut writer);
        let mut section = e.commit_section().unwrap();
        let visible = e.visible_ts();
        let section = &mut *section;
        writer.attach(&e.locks, &mut section.sync.retired, visible);
        section.sync.insert(Box::new(writer));
        shared
    }

    fn put(e: &Engine, t: TableId, k: i64) -> Timestamp {
        let mut tx = e.begin();
        tx.insert(t, Row::new(vec![Value::Int64(k)])).unwrap();
        tx.commit().unwrap().unwrap()
    }

    /// Writes rows `ks` to `t` in one commit.
    fn put_many(e: &Engine, t: TableId, ks: &[i64]) -> Timestamp {
        let mut tx = e.begin();
        for k in ks {
            tx.insert(t, Row::new(vec![Value::Int64(*k)])).unwrap();
        }
        tx.commit().unwrap().unwrap()
    }

    fn entries(e: &EngineInner, s: &LogShared, ts: Timestamp) -> Vec<(Timestamp, u64)> {
        s.covered(&e.locks, ts).unwrap().at(ts)
    }

    /// Applies in commit order; `applied` rises only with the commits that touch its table
    /// (Phase 21 P1a: no dense advance for unrelated commits and DDL); every fresh snapshot is
    /// covered without waiting.
    #[test]
    fn applies_in_commit_order_and_advances_only_with_its_table() {
        let e = engine(EngineConfig::default());
        let s = attach(&e, rep(0), A);
        let attached = s.applied();
        let mut expected = Vec::new();
        let mut last = attached;
        for i in 0..6 {
            if i % 2 == 0 {
                let ts = put(&e, A, i);
                expected.push((ts, u64::try_from(i / 2).unwrap()));
                last = ts;
            } else {
                put(&e, B, i);
            }
            assert_eq!(s.applied(), last, "raised only by commits to its table");
            let snapshot = e.begin_read_only().snapshot().read_ts;
            assert_eq!(
                entries(&e, &s, snapshot),
                expected,
                "fresh snapshot covered"
            );
        }
        e.create_table(table("c")).unwrap();
        e.create_projection("p", B, vec![ColumnId::ZERO]).unwrap();
        let (_, ddl) = e.create_index("i", B, ColumnId::ZERO).unwrap();
        assert_eq!(s.applied(), last, "DDL applies no writer");
        let snapshot = e.begin_read_only().snapshot().read_ts;
        assert_eq!(snapshot, ddl);
        assert_eq!(
            entries(&e, &s, ddl),
            expected,
            "fresh snapshot after DDL covered"
        );
        assert_eq!(s.lifecycle(), Lifecycle::Attached);
        // An older snapshot sees exactly the commits at or below it.
        assert_eq!(entries(&e, &s, expected[1].0), expected[..2].to_vec());
        // Below the lower bound nothing is covered.
        let lower = s.covered(&e.locks, ddl).unwrap().lower;
        if lower > Timestamp::ZERO {
            assert_eq!(
                s.covered(&e.locks, Timestamp::new(lower.get() - 1)).err(),
                Some(Some(nexdb_core::SnapshotInterval {
                    lower,
                    upper: last.max(lower)
                })),
                "a snapshot below the lower bound is not covered"
            );
        }
    }

    /// A panic in one writer's apply disconnects only it: the commit is durable and visible,
    /// the engine not poisoned, the other writer exact; the failed one is `Disconnected` with
    /// an empty root, its coverage stays below the failed commit, and its old root is freed
    /// once the last reader drops it.
    #[test]
    fn a_panic_in_apply_disconnects_only_that_writer() {
        quiet_injected_panics();
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                inject_rep_panic: Some((rep(0), Timestamp::new(4))),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let failing = attach(&e, rep(0), A);
        let other = attach(&e, rep(1), A);
        let before = put(&e, A, 1);
        assert_eq!(before, Timestamp::new(3));
        let reader = failing.covered(&e.locks, before).unwrap();
        let old = std::sync::Arc::downgrade(reader.arc());
        let ts = put_many(&e, A, &[2, 3]);
        assert_eq!(ts, Timestamp::new(4));
        assert!(!e.poisoned());
        assert_eq!(e.visible_ts(), ts);
        assert_eq!(
            e.sync_stats()
                .disconnects
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        // The failed representation.
        assert_eq!(failing.lifecycle(), Lifecycle::Disconnected);
        assert_eq!(
            failing.applied(),
            before,
            "coverage never includes the failed commit"
        );
        assert_eq!(failing.rebuilds(), 1);
        assert!(failing.covered(&e.locks, ts).is_err());
        assert!(failing.covered(&e.locks, before).is_err(), "empty root");
        assert!(matches!(
            &*failing.root.load(&e.locks),
            crate::root::Root::Empty
        ));
        assert_eq!(
            reader.at(before),
            vec![(before, 0)],
            "a reader finishes on its root"
        );
        assert!(old.upgrade().is_some());
        drop(reader);
        assert!(
            old.upgrade().is_none(),
            "old generation freed with its last reader"
        );
        // The other writer and the authority are exact.
        assert_eq!(entries(&e, &other, ts), vec![(before, 0), (ts, 1), (ts, 2)]);
        assert_eq!(e.begin_read_only().scan(A).unwrap().len(), 3);
        // Later commits keep working; the failed writer no longer advances.
        let later = put(&e, A, 4);
        assert_eq!(other.applied(), later);
        assert_eq!(failing.applied(), before);
    }

    /// Old roots retired during a section are dropped after the commit mutex is released.
    #[test]
    fn retired_roots_are_dropped_after_the_commit_mutex() {
        let e = engine(EngineConfig::default());
        let weak = std::sync::Arc::downgrade(&e.inner);
        let dropped = std::sync::Arc::new(AtomicUsize::new(0));
        let d = dropped.clone();
        attach_with(&e, rep(0), A, |w| {
            w.probe = Some(std::sync::Arc::new(move || {
                let e = weak.upgrade().unwrap();
                assert!(
                    !matches!(
                        e.commit.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ),
                    "a retired root dropped under the commit mutex"
                );
                assert!(!crate::locks::in_commit_section());
                d.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }));
        });
        for k in 0..3 {
            put(&e, A, k);
            assert_eq!(
                dropped.load(std::sync::atomic::Ordering::Relaxed),
                k as usize + 1
            );
        }
        put(&e, B, 9); // touches nothing: no new root
        assert_eq!(dropped.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    /// A panic in the authority apply poisons the engine: the commit panics, `poisoned()` is
    /// true and every later commit fails with `Poisoned`.
    #[test]
    fn an_authority_panic_poisons() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                inject_authority_panic: Some(Timestamp::new(3)),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let s = attach(&e, rep(0), A);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&e, A, 1)));
        assert!(caught.is_err());
        assert!(e.poisoned());
        assert!(
            e.poisoned.load(Ordering::Acquire),
            "the flag, not only the mutex"
        );
        let mut tx = e.begin();
        tx.insert(A, Row::new(vec![Value::Int64(2)])).unwrap();
        assert_eq!(tx.commit(), Err(nexdb_core::Error::Poisoned));
        assert_eq!(s.lifecycle(), Lifecycle::Attached);
        assert!(
            s.applied() < Timestamp::new(3),
            "never covers the failed commit"
        );
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use nexdb_core::{CatalogVersion, RowId, TableId, TxnId};
    use nexdb_log::{CommitRecord, MutationOp, RowMutation};

    use super::testing::{LogShared, LogWriter, quiet_injected_panics, shared};
    use super::*;
    use crate::sync::{Arc, AtomicU64};

    const T: TableId = TableId::ZERO;

    pub(crate) fn record(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(ts),
                op: MutationOp::Delete,
            }],
        })
    }

    /// A writer attached at 1 holding commit 1; `visible_ts = 1`.
    fn attached(panic_at: Option<Timestamp>) -> (Arc<LogShared>, SyncReps, Arc<AtomicU64>) {
        let shared = shared();
        let rep = RepId::Projection(nexdb_core::ProjectionId::ZERO);
        let mut writer = LogWriter::new(rep, T, shared.clone(), Timestamp::ZERO);
        writer.panic_at = panic_at;
        writer.apply_private(&record(1), &[None]);
        let mut sync = SyncReps::new(None);
        writer.attach(&LockStats::default(), &mut sync.retired, Timestamp::new(1));
        sync.insert(Box::new(writer));
        (shared, sync, Arc::new(AtomicU64::new(1)))
    }

    /// The commit's publication steps after the authority apply: synchronous apply (root,
    /// then `applied`), then `visible_ts` (the order of `Txn::publish`).
    fn commit(sync: &mut SyncReps, visible: &AtomicU64, ts: u64) {
        sync.apply(
            &record(ts),
            &[None],
            &LockStats::default(),
            &SyncStats::default(),
        );
        visible.store(ts, Ordering::Release);
    }

    /// Commit ∥ reader: a reader at a fresh `read_ts` is always covered, and its root holds
    /// every commit at or below it; so does a reader at the loaded `applied`. Fails with
    /// `applied` stored before the root, or `visible_ts` before `applied` (checked by hand).
    #[test]
    fn loom_fresh_snapshot_is_covered() {
        loom::model(|| {
            let (shared, mut sync, visible) = attached(None);
            let v = visible.clone();
            let writer = loom::thread::spawn(move || {
                commit(&mut sync, &v, 2);
                drop(sync);
            });
            let ts = Timestamp::new(visible.load(Ordering::Acquire));
            let root = shared
                .covered(&LockStats::default(), ts)
                .unwrap_or_else(|c| panic!("fresh snapshot {ts} not covered: {c:?}"));
            let expected: Vec<(Timestamp, u64)> =
                (1..=ts.get()).map(|t| (Timestamp::new(t), t)).collect();
            assert_eq!(root.at(ts), expected);
            drop(root);
            // A reader at the published coverage bound (as `read_at` may be) sees an exact
            // root too.
            let applied = shared.applied();
            let root = shared.covered(&LockStats::default(), applied).unwrap();
            assert!(
                root.at(applied).contains(&(applied, applied.get())),
                "coverage {applied} published before its root"
            );
            drop(root);
            writer.join().unwrap();
        });
    }

    /// The apply of commit 2 fails (a panic) and disconnects: a reader at 2 (after loading
    /// `visible_ts = 2`) is never covered; a reader at 1 gets the exact answer or `NotCovered`. Fails if `applied` is stored before
    /// the apply's result is known (checked by hand).
    #[test]
    fn loom_disconnect_never_claims_coverage() {
        quiet_injected_panics();
        loom::model(|| {
            let (shared, mut sync, visible) = attached(Some(Timestamp::new(2)));
            let v = visible.clone();
            let writer = loom::thread::spawn(move || {
                commit(&mut sync, &v, 2);
                drop(sync);
            });
            let locks = LockStats::default();
            let ts = Timestamp::new(visible.load(Ordering::Acquire));
            match shared.covered(&locks, ts) {
                Ok(root) => {
                    assert_eq!(ts, Timestamp::new(1), "the failed commit is never covered");
                    assert_eq!(root.at(ts), vec![(ts, 1)]);
                }
                Err(_) => {}
            }
            // Phase 21 P1a: a reader asks at 2 only once it loaded `visible_ts >= 2`.
            if visible.load(Ordering::Acquire) >= 2
                && let Ok(root) = shared.covered(&locks, Timestamp::new(2))
            {
                panic!(
                    "covered at the failed commit: {:?}",
                    root.at(Timestamp::new(2))
                );
            }
            writer.join().unwrap();
            assert_eq!(shared.lifecycle(), crate::root::Lifecycle::Disconnected);
            assert!(shared.covered(&locks, Timestamp::new(1)).is_err());
        });
    }
}
