//! Test support of the index crate, compiled only with the `testing` feature (Phase 29c):
//!
//! - the test writer family (`Log`, `LogShared`, `LogWriter`, `shared`,
//!   `quiet_injected_panics`): a test-only representation that records, per commit, the
//!   `(commit_ts, row sequence)` of every mutation of one table in the order applied (Phase 11
//!   spec, item 5a's test-only `SyncWriter`), used by the framework's loom models and the
//!   engine's framework and handover tests;
//! - `fixture`: the engine-free fixture of the index file's decode tests (crafted files with
//!   valid envelopes and CRCs), shared with the engine's index-file tests.

pub mod fixture;

use std::collections::BTreeMap;

use rizzdb_core::{Row, TableId, Timestamp, Value};
use rizzdb_log::{MutationOp, Record};

use crate::rep::{HasLower, RepControl, RepId, RepShared, Root};
use crate::sync_rep::{INJECTED_PANIC, Retired, SyncWriter, injection_point};
use rizzdb_base::locks::{LockClass, LockStats};
use rizzdb_base::sync::Arc;

/// A published log root: the table's rows (column 0) at `lower`, then every mutation
/// above it as `(commit_ts, row sequence, value or None for a delete)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
    /// The table's rows at `lower`: row sequence → column 0.
    pub base: std::sync::Arc<BTreeMap<u64, i64>>,
    /// Every mutation above `lower`, in commit order.
    pub entries: std::sync::Arc<Vec<Entry>>,
    /// The lower bound of the root's coverage.
    pub lower: Timestamp,
}

/// One logged mutation.
pub type Entry = (Timestamp, u64, Option<i64>);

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
pub fn value(op: &MutationOp) -> Option<i64> {
    match op {
        // slot: the test tables' rows all have column 0 (`k`, the indexed key)
        MutationOp::Put(row) => match row.values()[0] {
            Value::Int64(v) => Some(v),
            _ => Some(0),
        },
        MutationOp::Patch { .. } => unreachable!("test records hold no patches"),
        MutationOp::Delete => None,
    }
}

/// Shared state of a test representation.
pub type LogShared = RepShared<Log>;

/// A new `Registered` test representation.
pub fn shared() -> Arc<LogShared> {
    Arc::new(RepShared::new(LockClass::Index))
}

/// What a dropped probe saw.
pub type ProbeCheck = std::sync::Arc<dyn Fn() + Send + Sync>;

/// The test writer.
pub struct LogWriter {
    /// The representation.
    pub rep: RepId,
    /// The table it logs.
    pub table: TableId,
    /// Its shared state.
    pub shared: Arc<LogShared>,
    /// The table's rows at `lower` (the build's base).
    pub base: std::sync::Arc<BTreeMap<u64, i64>>,
    /// Every mutation applied above `lower`.
    pub entries: Vec<Entry>,
    /// The lower bound of its coverage.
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
    /// An empty writer of `table` at `lower`.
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
                let message: &str = INJECTED_PANIC;
                assert!(self.panic_at != Some(ts), "{message}");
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
        let message: &str = INJECTED_PANIC;
        assert!(!self.attach_panic, "{message}");
    }
}

/// Installs the panic hook of [`quiet_injected_panics`] once.
static QUIET_ONCE: std::sync::Once = std::sync::Once::new();

/// Silences the panic message of injected panics (other panics still print).
pub fn quiet_injected_panics() {
    QUIET_ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let message = info
                .payload()
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| info.payload().downcast_ref::<&str>().copied())
                .unwrap_or("");
            if !message.contains(INJECTED_PANIC) {
                previous(info);
            }
        }));
    });
}
