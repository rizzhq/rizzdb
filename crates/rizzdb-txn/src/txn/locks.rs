//! Transaction row-lock acquisition, timeout, and snapshot-refresh helpers (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{Error, Result, RowId, Snapshot, TableId, Timestamp, TxnId};
use rizzdb_sync::sync::Ordering;

use super::{Txn, TxnMutableState};
use crate::registry::PinKind;

impl<'e> Txn<'e> {
    /// Sets the `lock_timeout` used by subsequent row-lock waits in this transaction (`ADR-0082`).
    pub fn set_lock_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.lock_timeout = timeout;
    }

    /// The current `lock_timeout` of this transaction (`ADR-0082`).
    pub fn lock_timeout(&self) -> Option<std::time::Duration> {
        self.lock_timeout
    }

    /// Releases all row and table locks currently held by this transaction (called after publish).
    pub(crate) fn release_row_locks(&self) {
        let taken = self.state.row_locks.lock().take();
        drop(taken);
    }

    /// Acquires a row lock on `(table, id)` in `mode` with wait policy `wait` (`ADR-0082`).
    ///
    /// Rejects read-only transactions with `Error::ReadOnlyTransaction` (`25006`). After
    /// acquiring the lock, checks whether `(table, id)` has a committed version newer than
    /// `self.snapshot.read_ts`: for `SkipLocked`, releases the newly acquired lock and returns
    /// `Ok(LockOutcome::Skipped)`; otherwise returns `Err(Error::WriteConflict)` (`40001`).
    pub fn lock_row(
        &self,
        table: TableId,
        id: RowId,
        mode: rizzdb_core::LockMode,
        wait: rizzdb_core::LockWait,
    ) -> Result<rizzdb_core::LockOutcome> {
        self.writable()?;
        self.enter()?;

        // Staged tables created inside this transaction are transaction-private: no other
        // transaction can observe or lock their rows, so skip the global RowLockTable and
        // ConflictTable entirely (`ADR-0060`).
        let Some(committed_table) = self.base_committed_table(table) else {
            if table.is_staged() && self.catalog_view().tables.contains_key(&table) {
                return Ok(rizzdb_core::LockOutcome::Acquired);
            }
            return Err(Error::UnknownTable { table });
        };

        // Check if already held at >= mode (table-escalated or row-level), and read current
        // per-table lock state without holding `self.state.row_locks` across any lock-table wait.
        let (cur_table, already_covered, cur_table_rows, prev_row_mode, max_row_mode) = {
            let guard = self.state.row_locks.lock();
            if let Some(locks) = guard.as_ref() {
                // Only an explicit row lock of `Share` or stronger prevents concurrent committed
                // writes to `(table, id)` and already ran `row_changed_after`. Both an escalated
                // table lock AND an existing `KeyShare` lock (which allows concurrent non-key
                // `NoKeyUpdate` commits) cover the lock acquisition itself but MUST still run
                // `row_changed_after(table, id, read_ts)` below.
                let prev_row = locks.row_mode(committed_table, id);
                if prev_row.is_some_and(|m| m >= mode && m >= rizzdb_core::LockMode::Share) {
                    return Ok(rizzdb_core::LockOutcome::Acquired);
                }
                let tm = locks.table_mode(committed_table);
                let covered =
                    tm.is_some_and(|m| m.covers_row(mode)) || prev_row.is_some_and(|m| m >= mode);
                (
                    tm,
                    covered,
                    locks.table_row_count(committed_table),
                    prev_row,
                    locks.max_row_mode(committed_table),
                )
            } else {
                (None, false, 0, None, None)
            }
        };

        let stmt = self.statement();
        let clock = &*self.engine.config.clock;
        let max_locks = self.engine.config.max_row_locks_per_transaction;

        enum RollbackAction {
            None,
            Row {
                prev_row_mode: Option<rizzdb_core::LockMode>,
            },
            Table {
                prev_table_mode: Option<crate::lock_table::TableLockMode>,
            },
        }

        // Escalate to a table-level lock if already escalated (upgrading the escalated mode) or
        // once `max_row_locks_per_transaction` is reached on this table (`ADR-0082`).
        let already_escalated =
            cur_table.is_some_and(crate::lock_table::TableLockMode::is_escalated);
        let should_escalate =
            already_escalated || (prev_row_mode.is_none() && cur_table_rows >= max_locks);
        let (rollback_action, acquire_res) = if already_covered {
            (
                RollbackAction::None,
                crate::lock_table::AcquireResult::Immediate,
            )
        } else if should_escalate {
            // Never downgrade already-held row/table locks during escalation; preserve the weakest
            // escalated mode that covers both existing locks and `mode` (e.g. escalating `KeyShare`
            // row locks produces `TableLockMode::KeyShare`, staying compatible with non-key updates).
            let existing_max = cur_table
                .map(crate::lock_table::TableLockMode::row_mode)
                .into_iter()
                .chain(max_row_mode)
                .max();
            let target_row_mode = existing_max.map_or(mode, |m| m.max_mode(mode));
            let target_table_mode =
                crate::lock_table::TableLockMode::escalated_from_row(target_row_mode);
            let res = self.engine.row_locks.acquire_table_mode(
                self.txn_id,
                committed_table,
                target_table_mode,
                wait,
                self.lock_timeout,
                &stmt,
                clock,
            )?;
            let rollback = if matches!(
                res,
                crate::lock_table::AcquireResult::Immediate
                    | crate::lock_table::AcquireResult::AfterWait
            ) {
                let prev_rows = {
                    let mut guard = self.state.row_locks.lock();
                    let locks = guard.get_or_insert_with(|| {
                        Box::new(crate::lock_table::TxnLocks::new(
                            self.txn_id,
                            Arc::clone(&self.engine.row_locks),
                        ))
                    });
                    locks.record_table_escalation(committed_table, target_table_mode)
                };
                if !prev_rows.is_empty() {
                    self.engine
                        .row_locks
                        .release_rows(self.txn_id, committed_table, &prev_rows);
                }
                let prev_table_mode = if already_escalated {
                    cur_table
                } else {
                    existing_max.map(crate::lock_table::TableLockMode::escalated_from_row)
                };
                if prev_table_mode != Some(target_table_mode) {
                    RollbackAction::Table { prev_table_mode }
                } else {
                    RollbackAction::None
                }
            } else {
                RollbackAction::None
            };
            (rollback, res)
        } else {
            let intent = crate::lock_table::TableLockMode::from_row_intent(mode);
            let need_table_intent = !cur_table.is_some_and(|m| {
                use crate::lock_table::LockModeOps;
                m.covers(intent)
            });
            let res = self.engine.row_locks.acquire_row(
                self.txn_id,
                committed_table,
                id,
                mode,
                cur_table,
                wait,
                self.lock_timeout,
                &stmt,
                clock,
            )?;
            if matches!(
                res,
                crate::lock_table::AcquireResult::Immediate
                    | crate::lock_table::AcquireResult::AfterWait
            ) {
                let mut guard = self.state.row_locks.lock();
                let locks = guard.get_or_insert_with(|| {
                    Box::new(crate::lock_table::TxnLocks::new(
                        self.txn_id,
                        Arc::clone(&self.engine.row_locks),
                    ))
                });
                if let Err(e) = locks.record_row(committed_table, id, mode, &stmt) {
                    drop(guard);
                    self.engine.row_locks.restore_row_mode(
                        self.txn_id,
                        committed_table,
                        id,
                        prev_row_mode,
                    );
                    if need_table_intent {
                        self.engine.row_locks.restore_table_mode(
                            self.txn_id,
                            committed_table,
                            cur_table,
                        );
                    }
                    return Err(e);
                }
            }
            (RollbackAction::Row { prev_row_mode }, res)
        };

        if acquire_res == crate::lock_table::AcquireResult::Skipped {
            return Ok(rizzdb_core::LockOutcome::Skipped);
        }

        let rollback_acquired_lock = || match rollback_action {
            RollbackAction::None => {}
            RollbackAction::Row { prev_row_mode } => {
                self.engine.row_locks.restore_row_mode(
                    self.txn_id,
                    committed_table,
                    id,
                    prev_row_mode,
                );
                let table_update = {
                    let mut guard = self.state.row_locks.lock();
                    guard
                        .as_mut()
                        .and_then(|locks| locks.restore_row(committed_table, id, prev_row_mode))
                };
                if let Some(new_table_mode) = table_update {
                    self.engine.row_locks.restore_table_mode(
                        self.txn_id,
                        committed_table,
                        new_table_mode,
                    );
                }
            }
            RollbackAction::Table { prev_table_mode } => {
                self.engine.row_locks.restore_table_mode(
                    self.txn_id,
                    committed_table,
                    prev_table_mode,
                );
                let mut guard = self.state.row_locks.lock();
                if let Some(locks) = guard.as_mut() {
                    locks.restore_table_mode(committed_table, prev_table_mode);
                }
            }
        };

        // Post-acquire version check (`ADR-0082`): if any commit was sequenced after `read_ts`
        // (including already-sequenced commits not yet published to `visible_ts`), check whether
        // `(table, id)` has a committed version newer than our snapshot via `sequence_section()`,
        // and re-verify pin liveness so conflict-table pruning after an expired pin can never
        // hide a concurrent write.
        let latest = Timestamp::new(self.engine.commit.assigned_ts.load(Ordering::Acquire));
        if latest > self.snapshot.read_ts {
            let Some(section) = self.engine.sequence_section() else {
                rollback_acquired_lock();
                return Err(Error::Poisoned);
            };
            let changed =
                section
                    .conflicts
                    .row_changed_after(committed_table, id, self.snapshot.read_ts);
            drop(section);
            if let Err(e) = self.pin.check_live() {
                rollback_acquired_lock();
                return Err(e);
            }
            if changed {
                rollback_acquired_lock();
                if wait == rizzdb_core::LockWait::SkipLocked {
                    return Ok(rizzdb_core::LockOutcome::Skipped);
                }
                return Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Row(id),
                });
            }
        } else if let Err(e) = self.pin.check_live() {
            rollback_acquired_lock();
            return Err(e);
        }

        Ok(rizzdb_core::LockOutcome::Acquired)
    }

    /// Discards all uncommitted state and row/table locks of this transaction as one unit,
    /// allocates a fresh [`TxnId`], and re-pins it at the latest published snapshot (`ADR-0082`
    /// first-statement retry after lock wait).
    pub fn rollback_to_fresh_snapshot(&mut self) -> Result<()> {
        self.writable()?;

        // Exhaustive destructure guarantees any future field added to `Txn` must be explicitly
        // classified as preserved or reset on retry.
        let Self {
            pin,
            kind: _,
            snapshot,
            txn_id,
            durability: _,
            catalog,
            statement: _,
            lock_timeout: _,
            explicit_read_only: _,
            state,
            engine,
        } = self;

        // Replace all mutable state in one step: drops old `row_locks` under the old `txn_id`,
        // removes spill/blob files, releases `write_mem_guard`, and clears `delete_preimages`,
        // `writes`, `own_keys`, `indexes`, `key_refs`, `staged_ddl`, `savepoints`, and `undo`.
        *state = TxnMutableState::new(engine.lsm_env.memory.clone());

        // Allocate a fresh `TxnId` after releasing old locks so retried statements never reuse an
        // identity in the lock table or WAL spill paths.
        *txn_id = TxnId::new(engine.snapshots.next_txn_id.fetch_add(1, Ordering::Relaxed));

        // Re-pin at the latest published `visible_ts`.
        let new_pin = crate::registry::SnapshotRegistry::pin_current(
            &engine.snapshots.registry,
            &engine.commit.visible_ts,
            PinKind::ReadWrite,
            &*engine.config.clock,
        );
        let read_ts = new_pin.ts();
        let new_catalog = engine.catalog_snapshot();
        let catalog_version = new_catalog.catalog.catalog_version_at(read_ts);
        *pin = new_pin;
        *catalog = new_catalog;
        *snapshot = Snapshot {
            read_ts,
            catalog_version,
        };
        Ok(())
    }
}
