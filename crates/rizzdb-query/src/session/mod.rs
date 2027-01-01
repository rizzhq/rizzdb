//! Unified SQL session state machine shared by `rizzdb-server` (pgwire) and embedded
//! `rizzdb::Connection` (PostgreSQL `TBlockState` + `FirstSnapshotSet` model; ADR-0082).
//!
//! Centralizing transaction block states (`Idle`, `Implicit`, `Explicit`, `Aborted`), savepoint
//! stack management, session GUCs, per-session sequence state (`currval`/`lastval`), and
//! ADR-0082 lock-wait retries here guarantees that embedded and wire sessions obey identical
//! snapshot-stability, savepoint, and retry invariants.

use std::sync::{Arc, Mutex, Weak};
#[cfg(test)]
use std::time::Duration;

use rizzdb_core::{CatalogVersion, Error, Result, Timestamp, Value};
use rizzdb_txn::{Engine, OwnedTxn, TxnSavepoint};

use crate::{PreparedSql, SessionSeqState, SqlResult, Statement};

/// Maximum number of fresh-snapshot retries after a lock-wait `WriteConflict` (ADR-0082).
pub const MAX_LOCK_WAIT_RETRIES: usize = 64;

/// Maximum number of active nested savepoints in one transaction.
pub const MAX_SAVEPOINTS_PER_TXN: usize = 256;

/// Maximum length in bytes of a savepoint name.
pub const MAX_SAVEPOINT_NAME_BYTES: usize = 256;

/// Maximum length in bytes of a session GUC value.
pub const MAX_GUC_VALUE_BYTES: usize = 4096;

mod gucs;
pub use gucs::{GucAction, GucValues, SessionGucs};
#[cfg(kani)]
pub(crate) use gucs::{GucStackEntry, GucStackState};

/// PostgreSQL-style transaction block state (`TBlockState` in `xact.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnBlockState {
    /// Idle (`'I'`): no active transaction.
    Idle,
    /// Implicit transaction block started for a multi-statement Simple Query or an Extended Query
    /// execution before `Sync`.
    Implicit,
    /// Explicit transaction block started by `BEGIN` / `START TRANSACTION` (`'T'`).
    Explicit,
    /// Aborted explicit transaction block (`'E'`): commands rejected until `ROLLBACK`, `COMMIT`
    /// (which rolls back), or `ROLLBACK TO SAVEPOINT`.
    Aborted,
}

/// Outcome of a PostgreSQL-style `BEGIN` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginOutcome {
    /// Started a fresh explicit transaction from `Idle`.
    Started,
    /// Promoted an active `Implicit` transaction to `Explicit` without warning.
    Promoted,
    /// Already in an `Explicit` transaction (PostgreSQL emits warning `25001`).
    AlreadyInTransaction,
}

/// Outcome of a PostgreSQL-style `COMMIT` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Committed the active transaction, returning its commit timestamp (`None` if read-only).
    Committed(Option<Timestamp>),
    /// Rolled back an `Aborted` transaction block (PostgreSQL returns tag `ROLLBACK`).
    RolledBackAborted,
    /// No transaction was active (`Idle`).
    NoActiveTransaction,
}

/// Unified SQL session state machine shared by `rizzdb-server` and embedded `rizzdb::Connection`.
///
/// Holds a `Weak<Engine>` so an idle session never prevents `Database::close` from releasing the
/// engine; active transactions hold an [`OwnedTxn`] which pins the engine until commit/rollback.
pub struct SqlSession {
    engine: Weak<Engine>,
    txn: Option<OwnedTxn>,
    state: TxnBlockState,
    savepoints: Vec<(String, TxnSavepoint)>,
    gucs: SessionGucs,
    seq_state: Arc<Mutex<SessionSeqState>>,
}

fn aborted_txn_error() -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::InFailedSqlTransaction,
        message: "current transaction is aborted, commands ignored until end of transaction block"
            .to_owned(),
    }
}

impl SqlSession {
    /// Creates a new idle session attached weakly to `engine` with startup `gucs`.
    #[must_use]
    pub fn new(engine: Weak<Engine>, gucs: SessionGucs) -> Self {
        Self {
            engine,
            txn: None,
            state: TxnBlockState::Idle,
            savepoints: Vec::new(),
            gucs,
            // lock: leaf (held only to read/update per-session currval/lastval map)
            seq_state: Arc::new(Mutex::new(SessionSeqState::default())),
        }
    }

    /// Resolves the backing engine, returning [`Error::Closed`] if dropped or closed.
    pub fn engine(&self) -> Result<Arc<Engine>> {
        let engine = self.engine.upgrade().ok_or(Error::Closed)?;
        if engine.is_closed() {
            return Err(Error::Closed);
        }
        Ok(engine)
    }

    /// Current transaction block state.
    #[must_use]
    pub fn state(&self) -> TxnBlockState {
        self.state
    }

    /// Whether the session is idle (no implicit, explicit, or aborted transaction block).
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.state == TxnBlockState::Idle
    }

    /// Whether an implicit transaction is currently open.
    #[must_use]
    pub fn is_implicit(&self) -> bool {
        self.state == TxnBlockState::Implicit
    }

    /// Whether an active (non-aborted) explicit transaction is currently open.
    #[must_use]
    pub fn is_explicit_active(&self) -> bool {
        self.state == TxnBlockState::Explicit
    }

    /// Whether the session is inside an explicit transaction block (active or aborted).
    #[must_use]
    pub fn is_explicit_block(&self) -> bool {
        matches!(self.state, TxnBlockState::Explicit | TxnBlockState::Aborted)
    }

    /// Whether the session is in an aborted explicit transaction block.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.state == TxnBlockState::Aborted
    }

    /// Whether any transaction block (implicit, explicit, or aborted) is open.
    #[must_use]
    pub fn in_transaction(&self) -> bool {
        self.state != TxnBlockState::Idle
    }

    /// Immutable reference to the active [`OwnedTxn`], if any.
    #[must_use]
    pub fn txn(&self) -> Option<&OwnedTxn> {
        self.txn.as_ref()
    }

    /// Mutable reference to the active [`OwnedTxn`], if any.
    pub fn txn_mut(&mut self) -> Option<&mut OwnedTxn> {
        self.txn.as_mut()
    }

    /// Mutable reference to the active `Option<OwnedTxn>` slot (for wire `COPY` handlers).
    pub fn txn_slot_mut(&mut self) -> &mut Option<OwnedTxn> {
        &mut self.txn
    }

    /// Session GUCs (read-only view).
    #[must_use]
    pub fn gucs(&self) -> &SessionGucs {
        &self.gucs
    }

    /// Sets or resets a single session/local GUC parameter through the single session authority,
    /// enforcing `GUC_NO_RESET` (`0A000`), `transaction_read_only` transition rules (`25001`),
    /// and read-only principal restrictions (`42501`).
    pub fn set_guc(
        &mut self,
        param: &str,
        value: Option<&str>,
        action: GucAction,
    ) -> Result<Option<(&'static str, String)>> {
        if param.eq_ignore_ascii_case("transaction_read_only") {
            let ro = match value {
                None => {
                    return Err(Error::Unsupported {
                        message: "parameter \"transaction_read_only\" cannot be reset".to_owned(),
                    });
                }
                Some(v) if v.trim().trim_matches('\'').eq_ignore_ascii_case("default") => {
                    return Err(Error::Unsupported {
                        message: "parameter \"transaction_read_only\" cannot be reset".to_owned(),
                    });
                }
                Some(v) => SessionGucs::parse_bool_guc("transaction_read_only", v)?,
            };
            self.set_transaction_read_only(ro)?;
            return Ok(None);
        }
        self.gucs.set_param_with_action(param, value, action)
    }

    /// Resets a single GUC parameter (`RESET <param>`), failing with `0A000` for parameters marked
    /// `GUC_NO_RESET` (such as `transaction_read_only`).
    pub fn reset_guc(&mut self, param: &str) -> Result<Option<(&'static str, String)>> {
        self.set_guc(param, None, GucAction::Set)
    }

    /// Resets all resettable GUCs (`RESET ALL` / `DISCARD ALL`), skipping `GUC_NO_RESET_ALL`
    /// parameters (such as `transaction_read_only`).
    pub fn reset_all_gucs(&mut self) -> Vec<(&'static str, String)> {
        self.gucs.reset_all()
    }

    /// Drains pending PostgreSQL `ParameterStatus` updates queued by `COMMIT` / `ROLLBACK` /
    /// savepoint transitions.
    pub fn take_param_statuses(&mut self) -> Vec<(&'static str, String)> {
        self.gucs.take_param_statuses()
    }

    /// Shared per-session `currval`/`lastval` state.
    #[must_use]
    pub fn seq_state(&self) -> &Arc<Mutex<SessionSeqState>> {
        &self.seq_state
    }

    /// Clears per-session `currval`/`lastval` sequence state (used by `DISCARD SEQUENCES`/`ALL`).
    pub fn reset_seq_state(&self) {
        if let Ok(mut seq) = self.seq_state.lock() {
            seq.by_seq.clear();
            seq.last = None;
        }
    }

    /// Current catalog version visible to this session (the active transaction's snapshot version
    /// when in a transaction, else the engine's latest committed catalog version).
    #[must_use]
    pub fn current_catalog_version(&self) -> CatalogVersion {
        if let Some(tx) = self.txn.as_ref() {
            tx.snapshot().catalog_version
        } else if let Some(engine) = self.engine.upgrade() {
            engine.catalog_version()
        } else {
            CatalogVersion::ZERO
        }
    }

    /// PostgreSQL `ReadyForQuery` status byte (`b'I'`, `b'T'`, or `b'E'`).
    #[must_use]
    pub fn ready_status(&self) -> u8 {
        debug_assert_ne!(
            self.state,
            TxnBlockState::Implicit,
            "implicit transaction must be committed or aborted before ReadyForQuery"
        );
        match self.state {
            TxnBlockState::Aborted => b'E',
            TxnBlockState::Explicit | TxnBlockState::Implicit => b'T',
            TxnBlockState::Idle => b'I',
        }
    }

    /// Rejects non-transaction-ending commands when in [`TxnBlockState::Aborted`].
    pub fn check_not_aborted(&self, is_txn_end: bool) -> Result<()> {
        if self.state == TxnBlockState::Aborted && !is_txn_end {
            return Err(aborted_txn_error());
        }
        Ok(())
    }

    /// Marks the active transaction's snapshot as used (e.g. before streaming row 0 of `SELECT` or
    /// `COPY TO STDOUT`, or on entering `COPY FROM STDIN`).
    pub fn mark_snapshot_used(&self) {
        if let Some(tx) = self.txn.as_ref() {
            tx.mark_snapshot_used();
        }
    }

    /// Starts an implicit transaction block from `Idle`.
    pub fn begin_implicit(&mut self) -> Result<()> {
        if self.state != TxnBlockState::Idle {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "cannot begin implicit transaction while another transaction is active"
                    .to_owned(),
            });
        }
        debug_assert!(self.txn.is_none());
        let engine = self.engine()?;
        let ro = self.gucs.is_principal_read_only() || self.gucs.default_transaction_read_only();
        self.txn = Some(if ro {
            let mut tx = engine.session().begin_read_only()?;
            tx.mark_explicit_read_only();
            tx
        } else {
            engine.session().begin()?
        });
        self.state = TxnBlockState::Implicit;
        self.savepoints.clear();
        self.gucs.at_start_txn_with_read_only(ro);
        Ok(())
    }

    /// Ensures an implicit transaction is open when `implicit_eligible && self.is_idle()`.
    pub fn ensure_implicit(&mut self, implicit_eligible: bool) -> Result<()> {
        if implicit_eligible && self.state == TxnBlockState::Idle {
            self.begin_implicit()?;
        }
        Ok(())
    }

    /// PostgreSQL-style `BEGIN` / `START TRANSACTION`: starts from `Idle`, promotes `Implicit`
    /// without warning, or reports [`BeginOutcome::AlreadyInTransaction`] if already `Explicit`.
    pub fn begin_explicit(&mut self) -> Result<BeginOutcome> {
        self.begin_explicit_with_mode(None)
    }

    /// PostgreSQL-style `BEGIN [READ ONLY | READ WRITE]` / `START TRANSACTION ...`.
    pub fn begin_explicit_with_mode(&mut self, read_only: Option<bool>) -> Result<BeginOutcome> {
        self.check_not_aborted(false)?;
        if self.gucs.is_principal_read_only() && read_only == Some(false) {
            return Err(Error::PermissionDenied {
                message: "cannot start read-write transaction for read-only user".to_owned(),
            });
        }
        match self.state {
            TxnBlockState::Explicit => Ok(BeginOutcome::AlreadyInTransaction),
            TxnBlockState::Implicit => {
                // Validate and apply any explicit read-only mode BEFORE promoting to `Explicit`
                // so a failed `BEGIN READ WRITE` (e.g. after a read-only implicit statement)
                // leaves the session in `Implicit` for clean implicit teardown instead of
                // stranding it in `'E'`.
                if let Some(ro) = read_only {
                    self.set_transaction_read_only(ro)?;
                }
                // Promote an active implicit transaction to an explicit transaction block without
                // warning, matching PostgreSQL's TBLOCK_IMPLICIT_INPROGRESS transition.
                self.state = TxnBlockState::Explicit;
                self.savepoints.clear();
                self.gucs.at_start_txn();
                Ok(BeginOutcome::Promoted)
            }
            TxnBlockState::Idle => {
                let engine = self.engine()?;
                let ro = self.gucs.is_principal_read_only()
                    || read_only.unwrap_or(self.gucs.default_transaction_read_only());
                self.txn = Some(if ro {
                    let mut tx = engine.session().begin_read_only()?;
                    tx.mark_explicit_read_only();
                    tx
                } else {
                    engine.session().begin()?
                });
                self.state = TxnBlockState::Explicit;
                self.savepoints.clear();
                self.gucs.at_start_txn_with_read_only(ro);
                Ok(BeginOutcome::Started)
            }
            TxnBlockState::Aborted => unreachable!("rejected by check_not_aborted"),
        }
    }

    /// Strict `BEGIN` for embedded Rust callers: fails if any transaction is already open.
    pub fn begin_explicit_strict(&mut self) -> Result<()> {
        self.begin_explicit_strict_with_mode(None)
    }

    /// Strict `BEGIN [READ ONLY | READ WRITE]` for embedded Rust callers.
    pub fn begin_explicit_strict_with_mode(&mut self, read_only: Option<bool>) -> Result<()> {
        if self.gucs.is_principal_read_only() && read_only == Some(false) {
            return Err(Error::PermissionDenied {
                message: "cannot start read-write transaction for read-only user".to_owned(),
            });
        }
        if self.state != TxnBlockState::Idle {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "a transaction is already active on this connection".to_owned(),
            });
        }
        let engine = self.engine()?;
        let ro = self.gucs.is_principal_read_only()
            || read_only.unwrap_or(self.gucs.default_transaction_read_only());
        self.txn = Some(if ro {
            let mut tx = engine.session().begin_read_only()?;
            tx.mark_explicit_read_only();
            tx
        } else {
            engine.session().begin()?
        });
        self.state = TxnBlockState::Explicit;
        self.savepoints.clear();
        self.gucs.at_start_txn_with_read_only(ro);
        Ok(())
    }

    /// Updates the current transaction's read-only mode (`SET TRANSACTION READ ONLY | READ WRITE`
    /// or `SET [LOCAL] transaction_read_only = on | off`).
    ///
    /// Matches PostgreSQL `check_transaction_read_only`:
    /// - Switching `READ WRITE` -> `READ ONLY` is always allowed (if no snapshot/savepoint has
    ///   been taken yet, the underlying txn is swapped to a read-only txn; otherwise the existing
    ///   txn is retained and `transaction_read_only` enforces `25006` on all subsequent writes).
    /// - Switching `READ ONLY` -> `READ WRITE` fails with SQLSTATE `25001`
    ///   (`ActiveSqlTransaction`) once a snapshot/query has run or inside a savepoint, and fails
    ///   unconditionally with SQLSTATE `42501` (`PermissionDenied`) for a read-only principal.
    pub fn set_transaction_read_only(&mut self, ro: bool) -> Result<()> {
        self.check_not_aborted(false)?;
        if self.gucs.is_principal_read_only() && !ro {
            return Err(Error::PermissionDenied {
                message: "cannot set transaction read-write mode for read-only user".to_owned(),
            });
        }
        let Some(tx) = self.txn.as_ref() else {
            return Ok(());
        };
        let cur_ro = self.gucs.effective_transaction_read_only();
        if !ro && cur_ro {
            if !self.savepoints.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
                    message:
                        "cannot set transaction read-write mode inside a read-only transaction"
                            .to_owned(),
                });
            }
            if !tx.can_retry_fresh_snapshot() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
                    message: "transaction read-write mode must be set before any query".to_owned(),
                });
            }
            if tx.kind() == rizzdb_txn::TxnKind::ReadOnly {
                let engine = self.engine()?;
                self.txn = None;
                self.txn = Some(engine.session().begin()?);
            }
        } else if ro
            && !cur_ro
            && tx.kind() != rizzdb_txn::TxnKind::ReadOnly
            && tx.can_retry_fresh_snapshot()
            && self.savepoints.is_empty()
        {
            let engine = self.engine()?;
            self.txn = None;
            let mut ro_tx = engine.session().begin_read_only()?;
            ro_tx.mark_explicit_read_only();
            self.txn = Some(ro_tx);
        }
        let _ = self.gucs.set_param_with_action(
            "transaction_read_only",
            Some(if ro { "on" } else { "off" }),
            GucAction::Local,
        )?;
        Ok(())
    }

    /// PostgreSQL-style `COMMIT`: commits `Explicit`/`Implicit`, rolls back `Aborted`, or returns
    /// [`CommitOutcome::NoActiveTransaction`] when `Idle`.
    pub fn commit_explicit(&mut self) -> Result<CommitOutcome> {
        self.savepoints.clear();
        match self.state {
            TxnBlockState::Aborted => {
                self.txn = None;
                self.state = TxnBlockState::Idle;
                let _ = self.gucs.at_eoxact(false, 1);
                Ok(CommitOutcome::RolledBackAborted)
            }
            TxnBlockState::Explicit | TxnBlockState::Implicit => {
                let tx = self.txn.take();
                self.state = TxnBlockState::Idle;
                let res = if let Some(tx) = tx {
                    tx.commit()
                } else {
                    Ok(None)
                };
                match res {
                    Ok(ts) => {
                        let _ = self.gucs.at_eoxact(true, 1);
                        Ok(CommitOutcome::Committed(ts))
                    }
                    Err(err) => {
                        let _ = self.gucs.at_eoxact(false, 1);
                        Err(err)
                    }
                }
            }
            TxnBlockState::Idle => Ok(CommitOutcome::NoActiveTransaction),
        }
    }

    /// Strict `COMMIT` for embedded Rust callers: returns [`Error::NoActiveTransaction`] if idle.
    pub fn commit_explicit_strict(&mut self) -> Result<Option<Timestamp>> {
        self.savepoints.clear();
        match self.state {
            TxnBlockState::Idle => Err(Error::NoActiveTransaction),
            TxnBlockState::Aborted => {
                self.txn = None;
                self.state = TxnBlockState::Idle;
                let _ = self.gucs.at_eoxact(false, 1);
                Err(aborted_txn_error())
            }
            TxnBlockState::Explicit | TxnBlockState::Implicit => {
                let Some(tx) = self.txn.take() else {
                    self.state = TxnBlockState::Idle;
                    let _ = self.gucs.at_eoxact(false, 1);
                    return Err(Error::NoActiveTransaction);
                };
                self.state = TxnBlockState::Idle;
                match tx.commit() {
                    Ok(ts) => {
                        let _ = self.gucs.at_eoxact(true, 1);
                        Ok(ts)
                    }
                    Err(err) => {
                        let _ = self.gucs.at_eoxact(false, 1);
                        Err(err)
                    }
                }
            }
        }
    }

    /// PostgreSQL-style `ROLLBACK`: unconditionally aborts any active/aborted transaction and
    /// returns to `Idle`.
    pub fn rollback_explicit(&mut self) {
        self.savepoints.clear();
        self.txn = None;
        self.state = TxnBlockState::Idle;
        let _ = self.gucs.at_eoxact(false, 1);
    }

    /// Strict `ROLLBACK` for embedded Rust callers: returns [`Error::NoActiveTransaction`] if idle.
    pub fn rollback_explicit_strict(&mut self) -> Result<()> {
        self.savepoints.clear();
        if self.state == TxnBlockState::Idle {
            return Err(Error::NoActiveTransaction);
        }
        self.txn = None;
        self.state = TxnBlockState::Idle;
        let _ = self.gucs.at_eoxact(false, 1);
        Ok(())
    }

    /// Immediately rolls back any active implicit transaction (no-op for `Explicit`/`Aborted`/`Idle`).
    pub fn abort_implicit(&mut self) {
        if self.state == TxnBlockState::Implicit {
            self.txn = None;
            self.state = TxnBlockState::Idle;
            self.savepoints.clear();
            let _ = self.gucs.at_eoxact(false, 1);
        }
    }

    /// Commits an active implicit transaction at a Simple Query end or Extended Query `Sync`
    /// boundary. No-op for `Idle`, `Explicit`, and `Aborted`.
    pub fn finish_implicit(&mut self, cancelled: bool) -> Result<()> {
        if self.state != TxnBlockState::Implicit {
            return Ok(());
        }
        let tx = self.txn.take();
        self.state = TxnBlockState::Idle;
        self.savepoints.clear();
        if cancelled {
            drop(tx);
            let _ = self.gucs.at_eoxact(false, 1);
            return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
        }
        if let Some(tx) = tx
            && let Err(err) = tx.commit()
        {
            let _ = self.gucs.at_eoxact(false, 1);
            return Err(err);
        }
        let _ = self.gucs.at_eoxact(true, 1);
        Ok(())
    }

    /// Records a statement error in PostgreSQL transaction block semantics:
    /// - `Explicit`: moves to `Aborted`; keeps `txn` alive only while savepoints exist so
    ///   `ROLLBACK TO SAVEPOINT` can recover `Aborted -> Explicit` while immediately releasing the
    ///   MVCC snapshot pin when no savepoints exist.
    /// - `Implicit`: immediately rolls back to `Idle`.
    /// - `Aborted` / `Idle`: unchanged.
    pub fn mark_error(&mut self) {
        match self.state {
            TxnBlockState::Explicit => {
                if self.savepoints.is_empty() {
                    self.txn = None;
                    let _ = self.gucs.at_eoxact(false, 1);
                }
                self.state = TxnBlockState::Aborted;
            }
            TxnBlockState::Implicit => {
                self.abort_implicit();
            }
            TxnBlockState::Aborted | TxnBlockState::Idle => {}
        }
    }

    /// Establishes a named savepoint inside the active explicit transaction (and marks the
    /// transaction snapshot used so no subsequent lock-wait conflict can invalidate it).
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.check_not_aborted(false)?;
        if self.state != TxnBlockState::Explicit {
            return Err(Error::NoActiveTransaction);
        }
        if name.len() > MAX_SAVEPOINT_NAME_BYTES {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "savepoint name exceeds maximum length ({MAX_SAVEPOINT_NAME_BYTES} bytes)"
                ),
            });
        }
        if self.savepoints.len() >= MAX_SAVEPOINTS_PER_TXN {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "too many active savepoints in transaction (limit {MAX_SAVEPOINTS_PER_TXN})"
                ),
            });
        }
        let Some(tx) = self.txn.as_mut() else {
            return Err(Error::NoActiveTransaction);
        };
        let sp = tx.savepoint();
        self.savepoints.push((name.to_owned(), sp));
        self.gucs.new_nest_level();
        Ok(())
    }

    /// Releases the most recent savepoint named `name` (exact-case match) and any savepoints
    /// established after it while keeping their writes in the active explicit transaction.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.check_not_aborted(false)?;
        if self.state != TxnBlockState::Explicit {
            return Err(Error::NoActiveTransaction);
        }
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        let top_level = self.savepoints.len() + 1;
        let target_level = idx + 2;
        let (_, sp) = self.savepoints.drain(idx..).next().expect("idx < len");
        if let Some(tx) = self.txn.as_mut() {
            tx.release_savepoint(sp);
        }
        for level in (target_level..=top_level).rev() {
            let _ = self.gucs.at_eoxact(true, level);
        }
        Ok(())
    }

    /// Rolls back writes made after the most recent savepoint named `name` (exact-case match),
    /// keeping the savepoint itself active and recovering `Aborted -> Explicit`.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        if !self.is_explicit_block() {
            return Err(Error::NoActiveTransaction);
        }
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        self.savepoints.truncate(idx + 1);
        let (saved_name, sp) = self.savepoints.pop().expect("idx < len");
        let tx = self
            .txn
            .as_mut()
            .expect("txn kept alive while savepoints exist");
        tx.rollback_to(sp);
        self.savepoints.push((saved_name, tx.savepoint()));
        self.state = TxnBlockState::Explicit;
        // Abort GUC frames from idx + 2 upward and re-enter idx + 2 because the named savepoint
        // remains active (matching PostgreSQL's RollbackAndReleaseCurrentSubTransaction + Push).
        let _ = self.gucs.at_eoxact(false, idx + 2);
        self.gucs.new_nest_level();
        Ok(())
    }

    /// Executes a [`PreparedSql`] statement inside this session with unified implicit-transaction
    /// promotion and ADR-0082 lock-wait retry semantics.
    ///
    /// - When `implicit_eligible && self.is_idle() && !prepared.is_maintenance()`, opens an
    ///   implicit transaction so `SELECT`, `SELECT ... FOR UPDATE/SHARE`, DML, and catalog DDL
    ///   share one snapshot and hold row locks across a multi-statement Simple Query or Extended
    ///   Query pipeline until `Sync`.
    /// - Inside an active transaction, samples `tx.can_retry_fresh_snapshot()` **before** running
    ///   the statement and allocates a fresh [`Statement`] via `make_statement` on every attempt.
    ///   Marks `tx.mark_snapshot_used()` on both success and non-retried failure so a subsequent
    ///   statement in embedded mode can never silently advance an already-observed snapshot.
    /// - In autocommit (`Idle`), retries locking `SELECT` and DML up to [`MAX_LOCK_WAIT_RETRIES`]
    ///   times with a fresh transaction and fresh [`Statement`] per attempt.
    ///
    /// Returns the [`SqlResult`] along with the winning [`Statement`] so callers can transfer
    /// result memory reservations (`Statement::keep`).
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedSql,
        params: &[Value],
        implicit_eligible: bool,
        mut make_statement: impl FnMut(&SessionGucs, &Arc<Mutex<SessionSeqState>>) -> Arc<Statement>,
    ) -> Result<(SqlResult, Arc<Statement>)> {
        self.check_not_aborted(false)?;
        if implicit_eligible && self.state == TxnBlockState::Idle && !prepared.is_maintenance() {
            self.begin_implicit()?;
        }
        let lock_timeout = self.gucs.lock_timeout();
        if let Some(tx) = self.txn.as_mut() {
            let mut attempt = 0usize;
            loop {
                tx.set_lock_timeout(lock_timeout);
                let retry_eligible = tx.can_retry_fresh_snapshot();
                let statement = make_statement(&self.gucs, &self.seq_state);
                let _entered = statement.enter(tx)?;
                match prepared.execute_in_txn(tx, params) {
                    Ok(res) => {
                        tx.mark_snapshot_used();
                        statement.finish()?;
                        return Ok((res, statement));
                    }
                    Err(Error::WriteConflict { .. })
                        if retry_eligible && attempt < MAX_LOCK_WAIT_RETRIES =>
                    {
                        drop(_entered);
                        tx.rollback_to_fresh_snapshot()?;
                        attempt += 1;
                    }
                    Err(e) => {
                        tx.mark_snapshot_used();
                        return Err(e);
                    }
                }
            }
        } else if self.gucs.effective_transaction_read_only()
            && (prepared.is_locking_select() || prepared.is_dml() || prepared.is_ddl())
        {
            Err(Error::ReadOnlyTransaction)
        } else if prepared.is_locking_select() || prepared.is_dml() {
            let engine = self.engine()?;
            let mut attempt = 0usize;
            loop {
                let mut tx = engine.session().begin()?;
                tx.set_lock_timeout(lock_timeout);
                let statement = make_statement(&self.gucs, &self.seq_state);
                let _entered = statement.enter(&tx)?;
                match prepared.execute_in_txn(&mut tx, params) {
                    Ok(res) => {
                        drop(_entered);
                        match tx.commit() {
                            Ok(_) => {
                                statement.finish()?;
                                return Ok((res, statement));
                            }
                            Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                                attempt += 1;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                        drop(_entered);
                        drop(tx);
                        attempt += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let engine = self.engine()?;
            let statement = make_statement(&self.gucs, &self.seq_state);
            let res = prepared.execute_with(&engine, params, &statement)?;
            Ok((res, statement))
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // multi-threaded lock-wait concurrency test
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use rizzdb_log::SimVfs;
    use rizzdb_txn::{Engine, EngineConfig};

    use super::*;
    use crate::prepare_sql;

    fn test_engine() -> Arc<Engine> {
        let vfs = Arc::new(SimVfs::new(42));
        Arc::new(Engine::create(vfs, EngineConfig::default()).expect("create engine"))
    }

    #[test]
    fn sql_session_tblock_transitions_and_savepoint_recovery() {
        let engine = test_engine();
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        assert_eq!(s.state(), TxnBlockState::Idle);
        assert_eq!(s.ready_status(), b'I');

        // Implicit promotion to explicit preserves transaction and clears no writes.
        s.begin_implicit().expect("implicit");
        assert_eq!(s.state(), TxnBlockState::Implicit);
        assert!(s.begin_implicit().is_err(), "cannot nest implicit txn");
        assert_eq!(s.begin_explicit().expect("promote"), BeginOutcome::Promoted);
        assert_eq!(s.state(), TxnBlockState::Explicit);
        assert_eq!(
            s.begin_explicit().expect("already"),
            BeginOutcome::AlreadyInTransaction
        );
        assert_eq!(s.ready_status(), b'T');

        // Without savepoints, mark_error drops the MVCC txn handle immediately while staying Aborted.
        s.mark_error();
        assert_eq!(s.state(), TxnBlockState::Aborted);
        assert_eq!(s.ready_status(), b'E');
        assert!(s.txn().is_none());
        assert!(s.check_not_aborted(false).is_err());
        assert!(s.check_not_aborted(true).is_ok());
        assert_eq!(
            s.commit_explicit().expect("commit aborted"),
            CommitOutcome::RolledBackAborted
        );
        assert_eq!(s.state(), TxnBlockState::Idle);

        // With savepoints, mark_error keeps the txn alive so ROLLBACK TO SAVEPOINT recovers Aborted -> Explicit.
        assert_eq!(s.begin_explicit().expect("begin"), BeginOutcome::Started);
        assert!(s.txn().expect("tx").can_retry_fresh_snapshot());
        assert!(!s.txn().expect("tx").snapshot_used());
        s.savepoint("sp1").expect("savepoint");
        assert!(
            s.txn().expect("tx").snapshot_used(),
            "SAVEPOINT must mark snapshot_used immediately"
        );
        assert!(
            !s.txn().expect("tx").can_retry_fresh_snapshot(),
            "SAVEPOINT must disable fresh-snapshot retry"
        );
        // Even after RELEASE SAVEPOINT empties the savepoint stack, snapshot_used stays true.
        s.release_savepoint("sp1").expect("release sp1");
        assert!(s.txn().expect("tx").snapshot_used());
        assert!(
            !s.txn().expect("tx").can_retry_fresh_snapshot(),
            "SAVEPOINT + RELEASE SAVEPOINT must still forbid fresh-snapshot retry"
        );

        s.savepoint("sp2").expect("savepoint sp2");
        s.mark_error();
        assert_eq!(s.state(), TxnBlockState::Aborted);
        assert!(s.txn().is_some());
        s.rollback_to_savepoint("sp2").expect("rollback to sp2");
        assert_eq!(s.state(), TxnBlockState::Explicit);
        assert_eq!(s.ready_status(), b'T');
        s.rollback_explicit();
        assert_eq!(s.state(), TxnBlockState::Idle);
    }

    #[test]
    fn sql_session_allocates_fresh_statement_per_retry_and_blocks_retry_after_snapshot_use() {
        let engine = test_engine();
        let create = prepare_sql("CREATE TABLE kv (id INT PRIMARY KEY, v INT)").expect("parse");
        let insert = prepare_sql("INSERT INTO kv VALUES (1, 10)").expect("parse");
        let update_holder = prepare_sql("UPDATE kv SET v = 20 WHERE id = 1").expect("parse");
        let update_waiter = prepare_sql("UPDATE kv SET v = v + 5 WHERE id = 1").expect("parse");
        let select = prepare_sql("SELECT v FROM kv WHERE id = 1").expect("parse");

        create.execute(&engine, &[]).expect("create");
        insert.execute(&engine, &[]).expect("insert");

        // 1. First statement in explicit BEGIN retries after lock wait, allocating a fresh
        //    Statement per attempt and observing the committed value (20 -> 25).
        let mut holder = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        holder.begin_explicit().expect("holder begin");
        holder
            .execute_prepared(&update_holder, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .expect("holder update");

        let engine2 = Arc::clone(&engine);
        let upd2 = update_waiter.clone();
        let started = Arc::new(Barrier::new(2));
        let started2 = Arc::clone(&started);
        let stmt_allocs = Arc::new(AtomicUsize::new(0));
        let stmt_allocs2 = Arc::clone(&stmt_allocs);

        let t = std::thread::spawn(move || {
            let mut waiter = SqlSession::new(Arc::downgrade(&engine2), SessionGucs::default());
            waiter.begin_explicit().expect("waiter begin");
            started2.wait();
            waiter
                .execute_prepared(&upd2, &[], false, |_, seq| {
                    stmt_allocs2.fetch_add(1, Ordering::Relaxed);
                    Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
                })
                .expect("waiter first-stmt retry succeeds");
            waiter.commit_explicit().expect("waiter commit");
        });

        started.wait();
        // Wait until waiter has begun and entered attempt 0 before committing holder.
        while stmt_allocs.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(25));
        holder.commit_explicit().expect("holder commit");
        t.join().expect("join waiter");

        assert!(
            stmt_allocs.load(Ordering::Relaxed) >= 2,
            "expected fresh Statement per ADR-0082 retry attempt, saw {}",
            stmt_allocs.load(Ordering::Relaxed)
        );
        let SqlResult::Query(rs) = select.execute(&engine, &[]).expect("select") else {
            panic!("expected query result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int32(25)]]);

        // 2. Marking snapshot used (e.g. COPY / SAVEPOINT / streaming SELECT) forbids retry and
        //    surfaces WriteConflict cleanly.
        holder.begin_explicit().expect("holder begin 2");
        holder
            .execute_prepared(&update_holder, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .expect("holder update 2");

        let engine3 = Arc::clone(&engine);
        let upd3 = update_waiter.clone();
        let started3 = Arc::new(Barrier::new(2));
        let started3_c = Arc::clone(&started3);
        let t2 = std::thread::spawn(move || {
            let mut waiter = SqlSession::new(Arc::downgrade(&engine3), SessionGucs::default());
            waiter.begin_explicit().expect("waiter2 begin");
            waiter.mark_snapshot_used();
            started3_c.wait();
            waiter
                .execute_prepared(&upd3, &[], false, |_, seq| {
                    Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
                })
                .map(|_| ())
        });

        started3.wait();
        std::thread::sleep(Duration::from_millis(25));
        holder.commit_explicit().expect("holder commit 2");
        let err = t2
            .join()
            .expect("join waiter2")
            .expect_err("must return WriteConflict after snapshot use");
        assert!(
            matches!(err, Error::WriteConflict { .. }),
            "expected WriteConflict, got {err:?}"
        );

        // 3. A failing first statement (e.g. DuplicateKey / DivisionByZero in embedded mode where
        //    the caller keeps the transaction open) MUST also mark snapshot_used so statement 2
        //    cannot silently advance the snapshot.
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        s.begin_explicit().expect("begin");
        let div_zero = prepare_sql("SELECT 1 / 0 FROM kv").expect("parse");
        assert!(
            s.execute_prepared(&div_zero, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .is_err()
        );
        assert!(s.txn().expect("tx").snapshot_used());
        assert!(!s.txn().expect("tx").can_retry_fresh_snapshot());
        s.rollback_explicit();
    }

    #[test]
    fn transactional_guc_stack_and_savepoint_transitions() {
        let vfs = Arc::new(SimVfs::new(0x90c5));
        let engine = Arc::new(Engine::create(vfs, EngineConfig::default()).expect("create"));
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());

        // 1. SET inside txn + ROLLBACK restores pre-txn value and queues GUC_REPORT update.
        s.set_guc("application_name", Some("base"), GucAction::Set)
            .unwrap();
        let _ = s.take_param_statuses();
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("in_txn"), GucAction::Set)
            .unwrap();
        s.set_guc("search_path", Some("s1, public"), GucAction::Set)
            .unwrap();
        assert_eq!(s.gucs().cur().application_name, "in_txn");
        assert_eq!(s.gucs().cur().search_path, "s1, public");
        s.rollback_explicit();
        assert_eq!(s.gucs().cur().application_name, "base");
        assert_eq!(s.gucs().cur().search_path, "\"$user\", public");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "base".to_owned())]
        );

        // 2. SET followed by SET LOCAL at same level (SetLocal + masked):
        //    COMMIT restores masked SET value; ROLLBACK restores pre-txn value.
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("outer_set"), GucAction::Set)
            .unwrap();
        s.set_guc("application_name", Some("inner_local"), GucAction::Local)
            .unwrap();
        assert_eq!(s.gucs().cur().application_name, "inner_local");
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "outer_set");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "outer_set".to_owned())]
        );

        // Repeat SET -> SET LOCAL -> ROLLBACK: restores "outer_set" (pre-txn).
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("set2"), GucAction::Set)
            .unwrap();
        s.set_guc("application_name", Some("local2"), GucAction::Local)
            .unwrap();
        s.rollback_explicit();
        assert_eq!(s.gucs().cur().application_name, "outer_set");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "outer_set".to_owned())]
        );

        // 3. Savepoints: ROLLBACK TO SAVEPOINT reverts child SET/SET LOCAL and keeps sp active;
        //    RELEASE SAVEPOINT merges child SET (survives COMMIT) and child LOCAL (reverts on COMMIT).
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("lvl1"), GucAction::Set)
            .unwrap();
        s.savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 2);
        s.set_guc("application_name", Some("sp1_set"), GucAction::Set)
            .unwrap();
        s.rollback_to_savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 2);
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // Now SET LOCAL inside sp1, RELEASE sp1 -> merges into lvl1 as SetLocal (masked = lvl1).
        s.set_guc("application_name", Some("sp1_local"), GucAction::Local)
            .unwrap();
        s.set_guc("search_path", Some("sp1_sp"), GucAction::Set)
            .unwrap();
        s.release_savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 1);
        assert_eq!(s.gucs().cur().application_name, "sp1_local");
        assert_eq!(s.gucs().cur().search_path, "sp1_sp");
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(s.gucs().cur().search_path, "sp1_sp");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // 4. Error abort (mark_error with no savepoints) restores GUC immediately.
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("will_abort"), GucAction::Set)
            .unwrap();
        s.mark_error();
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );
        s.rollback_explicit();

        // 5. COMMIT with 1 unreleased savepoint must revert SET LOCAL and emit ParameterStatus.
        s.begin_explicit().unwrap();
        s.savepoint("u1").unwrap();
        s.set_guc("application_name", Some("u1_local"), GucAction::Local)
            .unwrap();
        s.set_guc("statement_timeout", Some("100ms"), GucAction::Local)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().nest_level(), 0);
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(s.gucs().statement_timeout(), None);
        assert_eq!(
            s.take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // 6. COMMIT with 2 unreleased savepoints must fully unwind stack without corrupting next txn.
        s.begin_explicit().unwrap();
        s.savepoint("d1").unwrap();
        s.savepoint("d2").unwrap();
        s.set_guc("application_name", Some("deep_set"), GucAction::Set)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().nest_level(), 0);
        assert_eq!(s.gucs().cur().application_name, "deep_set");
        s.begin_explicit().unwrap();
        s.set_guc("application_name", Some("next_txn"), GucAction::Set)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "next_txn");
    }
}
